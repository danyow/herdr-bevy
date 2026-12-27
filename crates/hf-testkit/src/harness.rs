//! 约定测试的公共设施：只通过可执行文件做黑盒调用。
//!
//! 被测程序默认是本次构建的 `hb`；设置 `HB_BIN` 可换成别的可执行文件，用同一套金样核对它。
//!
//! 每次调用都在独立沙盒里进行：临时 HOME、HB_CONFIG_DIR、HB_STATE_DIR 和固定的 HB_NODE，复制虚构的舰队配置，
//! 并把 ssh、tailscale、hc、herdr 等会联网或改动本机的工具换成立即失败的桩。
//!
//! 金样在 golden/ 下。设置 `HB_CONTRACT_UPDATE=1` 时按当前输出重写金样；只在有意改变输出、且改动经过评审时使用。
//! 每个测试文件的逐条用例记录在一份快照里（golden/snapshots/<名>.json），见 [`Snapshots`]。

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{attach, plain};

/// 会联网、动真实会话或改系统的外部工具，一律换成立即失败的桩。
pub const STUBS: &[&str] = &[
    "ssh", "scp", "sftp", "ssh-keyscan", "tailscale", "hc", "herdr", "docker", "curl", "wget", "rclone", "gh", "sshpass",
    "systemctl", "launchctl", "sudo", "journalctl", "pgrep", "easytier-core", "easytier-cli", "mihomo", "wg", "wg-quick", "ip", "uv", "xdg-open", "open",
    "claude", "codex",
];

/// hb 认识的 agent 命令（与 crates/hf/src/agents.rs 的 commands 一致，见 agent_commands_match_hf 测试）。
/// 宿主装在 /usr/bin 里的 agent（例如 VS Code 带的 /usr/bin/copilot）会被 hb 探测到，让 skill status 等输出随宿主变化。
pub const AGENT_COMMANDS: &[&str] = &[
    "agy", "aider", "amp", "amp-local", "antigravity", "antigravity-cli", "claude", "cline", "codex", "copilot", "crush",
    "cursor", "cursor-agent", "devin", "devin-cli", "droid", "dsh", "gemini", "ghcs", "github-copilot", "grok",
    "grok-build", "hermes", "hermes-agent", "kilo", "kilo-code", "kimi", "kimi-code", "kiro", "kiro-cli", "maki",
    "mastra-code", "mastracode", "omp", "open-code", "opencode", "pi", "qoder", "qodercli", "qoderclicn", "qodercn",
    "qwen", "qwen-code",
];
/// macOS 上会碰到剪贴板、钥匙串、系统设置或软件安装的工具，同样换成桩。
pub const MACOS_STUBS: &[&str] = &["pbcopy", "pbpaste", "osascript", "security", "networksetup", "defaults", "brew"];
const SYSTEM_DIRS: &[&str] = &["/usr/bin", "/bin"];

/// 核心仓库的根目录。以 git 依赖使用时是 cargo 检出的那一份。
fn core_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("找不到核心仓库的根目录")
}

/// 正在测试的包的目录（cargo 运行测试时设置）；直接运行测试程序时按核心处理。
pub fn package_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| core_root().join("crates/hf"))
}

/// 约定测试数据目录（fixture、golden、spec 所在）：被测包自己的 tests/contract。
pub fn data_dir() -> PathBuf {
    package_dir().join("tests/contract")
}
/// 虚构的舰队配置；扩展没有自己的 fixture 时用核心的。
pub fn fixture_dir() -> PathBuf {
    let own = data_dir().join("fixture");
    if own.is_dir() { own } else { core_root().join("crates/hf/tests/contract/fixture") }
}
pub fn golden_dir() -> PathBuf {
    data_dir().join("golden")
}
pub fn update() -> bool {
    std::env::var("HB_CONTRACT_UPDATE").as_deref() == Ok("1")
}

/// 设备上的 hb 桩：只把设备端内部子命令 `hb internal …` 交给被测 hb 执行，
/// 其余像未知命令一样失败。
pub fn internal_hf_stub() -> String {
    let real = hf_bin().replace('\'', "'\\''");
    format!("#!/bin/sh\n[ \"$1\" = internal ] && exec '{real}' \"$@\"\necho \"contract stub: hb $*\" >&2\nexit 127\n")
}

/// 被测程序：HB_BIN 优先，否则用本次构建的 hb。
pub fn hf_bin() -> String {
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| match std::env::var("HB_BIN") {
        Ok(v) if !v.is_empty() => {
            if v.contains('/') {
                fs::canonicalize(&v).map(|p| p.display().to_string()).unwrap_or(v)
            } else {
                v
            }
        }
        _ => built_hf().display().to_string(),
    })
    .clone()
}

/// 本次构建的核心。测试核心时 cargo 已经把它构建好了；
/// 测试扩展时在核心仓库里构建一次（没有改动时 cargo 很快返回），产物放在扩展所用的构建目录。
fn built_hf() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let exe = std::env::current_exe().expect("无法取得测试程序的路径");
        // 测试程序在 <profile>/deps/ 下；较新的 cargo 放在 <profile>/build/<包>/<哈希>/out/ 下。
        let profile = exe
            .ancestors()
            .find(|d| d.ends_with("deps") || d.ends_with("build"))
            .and_then(Path::parent)
            .expect("测试程序不在 cargo 的构建目录里");
        if !package_dir().ends_with("crates/hf") {
            let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            // 编译期读取包版本等变量的依赖不受本测试的环境影响：cargo 会自己重新设置。
            c.args(["build", "--locked", "-p", "hf", "--bin", "hb", "--target-dir"]).arg(profile.parent().unwrap()).current_dir(core_root());
            if profile.ends_with("release") {
                c.arg("--release");
            }
            assert!(c.status().expect("无法运行 cargo").success(), "核心构建失败");
        }
        let bin = profile.join("hb");
        assert!(bin.is_file(), "没有找到被测的核心 {}；可用 HB_BIN 指定", bin.display());
        bin
    })
}

/// 附加的扩展的可执行文件（见 attach.rs），用于直接运行扩展自己的入口。
pub fn ext_bin() -> String {
    let ext = crate::attach::attached().expect("没有附加扩展");
    ext.dir.join(format!("hb-x-{}", ext.name)).display().to_string()
}

/// 被测的是本次构建的 hb（没有用 HB_BIN 换成别的程序）。只适用于本次构建的用例据此跳过。
pub fn testing_rust() -> bool {
    hf_bin() == built_hf().to_string_lossy()
}

fn pid_alive(pid: u32) -> bool {
    if cfg!(target_os = "macos") {
        return unsafe { libc::kill(pid as i32, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

/// 进程表里的一项：进程号、父进程号、状态字母、程序名（不含目录）。
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub state: char,
    pub name: String,
}

/// 当前的全部进程：Linux 读 /proc，macOS 用 ps。
pub fn processes() -> Vec<Process> {
    if cfg!(target_os = "macos") {
        let out = Command::new("/bin/ps").args(["-axo", "pid=,ppid=,stat=,comm="]).output().expect("无法运行 ps");
        let parse = |line: &str| {
            let mut words = line.split_whitespace();
            let (pid, parent, state) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?, words.next()?.chars().next()?);
            let name = words.collect::<Vec<_>>().join(" ").rsplit('/').next()?.to_string();
            Some(Process { pid, parent, state, name })
        };
        return String::from_utf8_lossy(&out.stdout).lines().filter_map(parse).collect();
    }
    let parse = |e: fs::DirEntry| {
        let pid = e.file_name().to_str()?.parse().ok()?;
        let stat = fs::read_to_string(e.path().join("stat")).ok()?;
        let (head, tail) = stat.rsplit_once(')')?;
        let mut words = tail.split_whitespace();
        let (state, parent) = (words.next()?.chars().next()?, words.next()?.parse().ok()?);
        Some(Process { pid, parent, state, name: head.split_once('(')?.1.to_string() })
    };
    fs::read_dir("/proc").unwrap().flatten().filter_map(parse).collect()
}

/// 进程是否还在运行；僵尸进程（已退出、尚未回收）视为不在。
pub fn running(pid: u32) -> bool {
    processes().iter().any(|p| p.pid == pid && p.state != 'Z')
}

/// 测试进程退出时清掉供全部沙盒共用的系统命令目录。
extern "C" fn cleanup_system_path() {
    let root = std::env::temp_dir().join(format!("hf-contract-sys-{}", std::process::id()));
    let _ = fs::remove_dir_all(root);
}

/// 不让沙盒看到的系统命令：agent 命令，以及 age（有的用例要求没有 age，需要它的用例自己把它放进沙盒）。
fn hidden_command(name: &str) -> bool {
    AGENT_COMMANDS.contains(&name) || ["age", "age-keygen"].contains(&name)
}

/// 沙盒 PATH 里的系统目录。宿主系统目录里装了这些命令时，改用一份去掉它们的符号链接目录（每个测试进程建一次）。
pub fn system_path() -> String {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let hidden = std::env::var_os("HB_CONTRACT_FORCE_SYS_FILTER").is_some() || SYSTEM_DIRS.iter().any(|d| {
            AGENT_COMMANDS.iter().chain(&["age", "age-keygen"]).any(|c| !STUBS.contains(c) && fs::symlink_metadata(format!("{d}/{c}")).is_ok())
        });
        if !hidden {
            return SYSTEM_DIRS.join(":");
        }
        let tmp = std::env::temp_dir();
        // 清掉已退出的测试进程留下的目录。
        if let Ok(entries) = fs::read_dir(&tmp) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(pid) = name.strip_prefix("hf-contract-sys-").and_then(|p| p.parse::<u32>().ok())
                    && !pid_alive(pid)
                {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
        }
        let root = tmp.join(format!("hf-contract-sys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // 所有测试结束后执行，避免长驻 Runner 的私有临时目录遗留条目。
        assert_eq!(unsafe { libc::atexit(cleanup_system_path) }, 0, "无法注册测试临时目录清理");
        let mut dirs = vec![];
        for d in SYSTEM_DIRS {
            let target = root.join(d.trim_start_matches('/').replace('/', "-"));
            fs::create_dir_all(&target).unwrap();
            for e in fs::read_dir(d).unwrap().flatten() {
                let name = e.file_name();
                if !hidden_command(name.to_string_lossy().as_ref()) {
                    let _ = symlink(e.path(), target.join(&name));
                }
            }
            dirs.push(target.display().to_string());
        }
        dirs.join(":")
    })
    .clone()
}

/// 被测程序的版本号（`hb --version` 的输出）。
pub fn hf_version() -> String {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        let out = Command::new(hf_bin()).arg("--version").output().expect("无法运行 hb --version");
        String::from_utf8_lossy(&out.stdout).split_whitespace().last().unwrap_or_default().to_string()
    })
    .clone()
}

/// 被测程序自己的版本号换成 `<VERSION>`，发版改版本号时快照不用跟着重写。
pub fn version_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let v = hf_version();
    if v.is_empty() {
        return text.to_string();
    }
    // 只换独立的版本号：前后不是数字或点（避免 10.2.38、0.2.381 之类误伤）。
    RE.get_or_init(|| Regex::new(&format!(r"(^|[^0-9.]){}($|[^0-9])", regex::escape(&v))).unwrap())
        .replace_all(text, "${1}<VERSION>${2}")
        .into_owned()
}

/// 仅对由当前时间生成的日期使用相对写法。固定夹具中的日期按原文比对，避免快照每天漂移。
pub fn time_neutral(text: &str) -> String {
    static DATE: OnceLock<Regex> = OnceLock::new();
    let today = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 86400) as i64;
    let text = DATE.get_or_init(|| Regex::new(r"\b(\d{4})-(\d\d)-(\d\d)\b").unwrap()).replace_all(text, |c: &regex::Captures| {
        let (y, m, d): (i64, i64, i64) = (c[1].parse().unwrap(), c[2].parse().unwrap(), c[3].parse().unwrap());
        if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return c[0].to_string();
        }
        let n = days_from_civil(y, m, d) - today;
        match n {
            0 => "<今天>".to_string(),
            1..=400 => format!("<今天+{n}>"),
            -400..=-1 => format!("<今天{n}>"),
            _ => c[0].to_string(),
        }
    });
    days_neutral(&text)
}

fn days_neutral(text: &str) -> String {
    static DAYS: OnceLock<Regex> = OnceLock::new();
    DAYS.get_or_init(|| Regex::new(r"-?\b\d{4,}( ?)天").unwrap()).replace_all(text, "<N>${1}天").into_owned()
}

/// 公历日期 → 自 1970-01-01 起的天数。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn time_neutral_value(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(days_neutral(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(time_neutral_value).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (days_neutral(&k), time_neutral_value(v))).collect()),
        other => other,
    }
}

/// 过滤后的系统目录换回原路径（/usr/bin、/bin），快照不随宿主是否装了 agent 变化。
pub fn sys_neutral(text: &str) -> String {
    let sys = system_path();
    let mut text = text.to_string();
    for (filtered, orig) in sys.split(':').zip(SYSTEM_DIRS) {
        if filtered != *orig {
            text = text.replace(filtered, orig);
        }
    }
    text
}

/// 一次调用的结果。stdout、stderr 已按 UTF-8（替换无效字节）解码。
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("输出不是 JSON（{e}）：{}", &self.stdout))
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 定宽的 36 进制（不足补 0）。
fn base36(mut n: u64, width: usize) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = vec![b'0'; width];
    for slot in out.iter_mut().rev() {
        *slot = digits[(n % 36) as usize];
        n /= 36;
    }
    assert_eq!(n, 0, "沙盒序号超出 {width} 位 36 进制");
    String::from_utf8(out).unwrap()
}

/// 一次性运行环境，离开作用域时删除。
pub struct Sandbox {
    pub root: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub home: PathBuf,
    pub bin: PathBuf,
    pub env: BTreeMap<String, String>,
}

/// 被测程序会按绝对路径找到的宿主 npm。macOS 上整个测试进程已经看不到它们，见 confine.rs。
pub fn host_npm() -> Vec<&'static str> {
    if cfg!(target_os = "macos") {
        return vec![];
    }
    ["/opt/homebrew/bin/npm", "/usr/local/bin/npm", "/usr/bin/npm"].into_iter().filter(|p| Path::new(p).exists()).collect()
}

impl Sandbox {
    /// 复制 fixture/config 作为舰队配置，本机节点 ctl-linux。
    pub fn new() -> Self {
        Self::with("config", "ctl-linux")
    }

    /// `fixture` 为空时配置目录为空。
    pub fn with(fixture: &str, node: &str) -> Self {
        fix_umask();
        #[cfg(target_os = "macos")]
        {
            // 测试扩展时会先构建核心，可能要下载依赖，必须在隔离之前完成。
            hf_bin();
            crate::confine::confine();
        }
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // 路径定长且尽量短：被测程序有按长度截断或折行的输出（带沙盒路径的报错、看板列宽），路径长度不能随
        // 进程号位数变化。固定放在 /tmp、不跟随 TMPDIR（工作区容器的 TMPDIR 在持久盘上，路径长度不同）。
        // macOS 的 /tmp 是指向 /private/tmp 的链接，程序取当前目录得到的是后者：直接用真实路径，名字缩短到总长相同。
        let root = if cfg!(target_os = "macos") {
            PathBuf::from("/private/tmp").join(format!("h{}{}", base36(std::process::id().into(), 4), base36(n, 3)))
        } else {
            PathBuf::from("/tmp").join(format!("hfc-{:07}-{}", std::process::id(), base36(n, 4)))
        };
        let _ = fs::remove_dir_all(&root);
        let config = root.join("config");
        if fixture.is_empty() {
            fs::create_dir_all(&config).unwrap();
        } else {
            copy_dir(&fixture_dir().join(fixture), &config);
        }
        let state = root.join("state");
        let home = root.join("home");
        let bin = root.join("bin");
        for p in [&state, &home, &bin, &home.join("run")] {
            fs::create_dir_all(p).unwrap();
        }
        // 一次子进程写好全部桩（原因见 write_exec）。
        let mut c = Command::new("/bin/sh");
        c.args(["-c", r#"d=$1; shift; for t; do printf '#!/bin/sh\necho "contract stub: %s $*" >&2\nexit 127\n' "$t" > "$d/$t" && chmod 755 "$d/$t" || exit 1; done"#, "sh"]);
        c.arg(&bin).args(STUBS);
        if cfg!(target_os = "macos") {
            c.args(MACOS_STUBS);
        }
        let out = run_command(&mut c, None, Duration::from_secs(30));
        assert_eq!(out.code, 0, "无法写入桩：{}", out.stderr);
        // 固定权限探测和空日志，测试不得依赖宿主用户的 sudo 或日志状态。
        write_exec(&bin.join("sudo"), "#!/bin/sh\n[ \"$1 $2\" = '-n true' ] && exit 0\nexit 1\n");
        write_exec(&bin.join("journalctl"), "#!/bin/sh\necho -- No entries --\n");
        // 残留扫描按根分区占用率告警；宿主机磁盘将满时会多出告警，所以固定根分区的读数（占用一半）。
        write_exec(&bin.join("df"), "#!/bin/sh\nif [ \"$*\" = '-Pk /' ]; then\n  echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'\n  echo '/dev/root 104857600 52428800 52428800 50% /'\n  exit 0\nfi\nexec /bin/df \"$@\"\n");
        write_exec(&bin.join("pgrep"), "#!/bin/sh\ncase \"$*\" in *'[h]f daemon'*) exit 0;; esac\nexec /usr/bin/pgrep \"$@\"\n");
        if cfg!(target_os = "macos") {
            // 系统代理与主网卡随宿主变化：固定成没有代理、没有上联网卡。
            write_exec(&bin.join("scutil"), "#!/bin/sh\ncat >/dev/null\necho '<dictionary> {'\necho '}'\n");
        }
        let mut env = BTreeMap::new();
        for (k, v) in [
            ("HOME", home.display().to_string()),
            // 不含 /usr/local/bin：那里常装着 claude 等工具，会让输出随宿主变化；系统目录里的 agent 也滤掉。
            ("PATH", format!("{}:{}", bin.display(), system_path())),
            ("HB_CONFIG_DIR", config.display().to_string()),
            ("HB_STATE_DIR", state.display().to_string()),
            ("HB_NODE", node.to_string()),
            ("HB_NO_SERVICE", "1".into()),
            // 夹具配置大多不登记 config_source，用虚构的默认来源覆盖专用 key 与拉取流程。
            ("HB_CONFIG_SOURCE", "git@github.com:alice/fleet-config.git".into()),
            // 选路前不按需探测：沙盒里的舰队是虚构的，不应去连真实网络。
            ("HB_ROUTE_PROBE", "0".into()),
            ("XDG_RUNTIME_DIR", home.join("run").display().to_string()),
            ("LANG", "C.UTF-8".into()),
            ("LC_ALL", "C.UTF-8".into()),
            ("TZ", "UTC".into()),
            ("TERM", "dumb".into()),
            ("NO_COLOR", "1".into()),
            // git 在仓库外报错时不因 /tmp 单独挂载而改用“up to mount point”的说法。
            ("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1".into()),
            // CRLF 用例的初始提交要与宿主 Git 全局配置无关。
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
            ("GIT_CONFIG_COUNT", "2".into()),
            ("GIT_CONFIG_KEY_0", "core.autocrlf".into()),
            ("GIT_CONFIG_VALUE_0", "input".into()),
            // 新版 git 提交后会在后台做维护，短暂出现的锁文件会让复制沙盒目录的测试偶尔失败。
            ("GIT_CONFIG_KEY_1", "maintenance.auto".into()),
            ("GIT_CONFIG_VALUE_1", "false".into()),
        ] {
            env.insert(k.to_string(), v);
        }
        let b = Self { root, config, state, home, bin, env };
        b.attach()
    }

    fn attach(mut self) -> Self {
        if let Some(ext) = attach::attached() {
            self.env.extend(ext.env());
        }
        self
    }

    pub fn root_str(&self) -> String {
        self.root.display().to_string()
    }

    /// 用例里假的远端 hb 用 GNU 写法 `sed -i 's…' 文件` 改配置，macOS 的 sed 不认：放一个转换写法的桩。
    /// 只给用到它的模块调用，产品脚本里若误用这种写法，其他测试仍会失败。
    pub fn gnu_sed(&self) {
        if cfg!(target_os = "macos") {
            write_exec(&self.bin.join("sed"), "#!/bin/sh\n[ \"$1\" = -i ] && { shift; exec /usr/bin/sed -i '' \"$@\"; }\nexec /usr/bin/sed \"$@\"\n");
        }
    }

    /// 把 `{root}` 换成沙盒根目录、`{version}` 换成被测程序的版本号。
    pub fn expand(&self, text: &str) -> String {
        text.replace("{root}", &self.root_str()).replace("{version}", &hf_version())
    }

    /// 写入沙盒内文件（相对 root）；`bin/` 下的文件设为可执行（经 write_exec）。
    pub fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.root.join(rel);
        if rel.starts_with("bin/") {
            write_exec(&path, content);
        } else {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
        }
        path
    }

    /// 读取沙盒内文件（相对 root），不存在时为 None。
    pub fn read(&self, rel: &str) -> Option<String> {
        plain::read(self.root.join(rel)).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn command(&self, binary: &str, argv: &[&str], env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(binary);
        c.args(argv).env_clear().envs(&self.env).current_dir(&self.home);
        for (k, v) in env {
            c.env(k, v);
        }
        attach::prepare(c.get_envs().find(|(k, _)| *k == "HB_CONFIG_DIR").and_then(|(_, v)| v));
        c
    }

    /// 运行被测程序。stdin 为 None 时接 /dev/null。超时 60 秒。
    pub fn run(&self, argv: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Output {
        self.run_bin(&hf_bin(), argv, stdin, env, Duration::from_secs(60))
    }

    /// 无标准输入、无额外环境变量。
    pub fn hf(&self, argv: &[&str]) -> Output {
        self.run(argv, None, &[])
    }

    pub fn run_bin(&self, binary: &str, argv: &[&str], stdin: Option<&str>, env: &[(&str, &str)], timeout: Duration) -> Output {
        let mut c = self.command(binary, argv, env);
        run_command(&mut c, stdin, timeout)
    }

    /// 把沙盒路径和被测程序路径换成占位符，便于和金样比较。
    pub fn normalize(&self, text: &str) -> String {
        let text = as_bin(&hf_bin(), text);
        // 本机 socket 和运行配置目录的 UID 随运行测试的账号变化，快照使用原有固定值。
        let socket = format!("/run/clash-verge-service/users/{}/", unsafe { libc::geteuid() });
        let runtime = format!("/var/lib/clash-verge-service/users/{}/", unsafe { libc::geteuid() });
        version_neutral(&sys_neutral(&text)).replace(&self.root_str(), "<SANDBOX>")
            .replace(&socket, "/run/clash-verge-service/users/1000/")
            .replace(&runtime, "/var/lib/clash-verge-service/users/1000/")
    }

    /// 单个角色用例需要模拟没有 npm 的机器，隔离绝对路径避免读取宿主程序。
    pub fn run_without_host_npm(&self, argv: &[&str], stdin: Option<&str>, env: &[(&str, &str)]) -> Output {
        let paths = host_npm();
        if paths.is_empty() {
            return self.run(argv, stdin, env);
        }
        // 用户命名空间中的宿主设备可能不可打开；创建私有 /dev 后再遮蔽宿主 npm。
        let mut c = self.command("bwrap", &["--bind", "/", "/", "--dev", "/dev"], env);
        for path in paths {
            c.args(["--ro-bind", "/dev/null", path]);
        }
        c.arg("--").arg(hf_bin()).args(argv);
        run_command(&mut c, stdin, Duration::from_secs(60))
    }

    /// 为角色探测准备明确不可写的 CLI，避免宿主机是否安装 CLI 影响结果。
    pub fn stale_agent_fixtures(&self) -> PathBuf {
        let dir = self.home.join(".local/bin");
        fs::create_dir_all(&dir).unwrap();
        for name in ["claude", "codex"] {
            symlink("/usr/bin/true", dir.join(name)).unwrap();
        }
        dir
    }

    /// 按测试输入长度验证多余 JSON 内容的位置，再映射到历史快照的固定用户名。
    pub fn normalize_extra_data_position(&self, text: &str, input: &[u8], username: &str) -> String {
        let input = std::str::from_utf8(input).unwrap();
        let prefix = input.strip_suffix('x').expect("测试输入必须以多余的 x 结束");
        let actual = prefix.chars().count();
        let canonical = prefix.replace(username, "tester").chars().count();
        let from = format!("column {} (char {})", actual + 1, actual);
        let to = format!("column {} (char {})", canonical + 1, canonical);
        assert!(text.contains(&from), "多余内容的位置不匹配：{text}");
        text.replace(&from, &to)
    }

    /// 沙盒下 `dir`（相对 root）里全部文件：相对 root 的路径 → 归一化后的内容。`skip_git` 时跳过 .git 目录。
    pub fn files(&self, dir: &str, skip_git: bool) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let base = self.root.join(dir);
        let mut stack = vec![base];
        while let Some(d) = stack.pop() {
            let Ok(entries) = plain::read_dir(&d) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if skip_git && e.file_name() == ".git" {
                    continue;
                }
                // 不进入指向目录的符号链接，指向文件的符号链接按文件读。
                let Ok(link) = fs::symlink_metadata(&p) else { continue };
                if link.is_dir() {
                    stack.push(p);
                } else if fs::metadata(&p).is_ok_and(|m| m.is_file()) {
                    let rel = p.strip_prefix(&self.root).unwrap().display().to_string();
                    let text = String::from_utf8_lossy(&plain::read(&p).unwrap_or_default()).into_owned();
                    out.insert(rel, self.normalize(&text));
                }
            }
        }
        out
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 运行命令并收集输出；超时则结束进程并 panic。
pub fn run_command(c: &mut Command, stdin: Option<&str>, timeout: Duration) -> Output {
    attach::start(c);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = c.spawn().unwrap_or_else(|e| panic!("无法启动 {c:?}：{e}"));
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().unwrap();
        let data = input.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    let out_pipe = child.stdout.take().unwrap();
    let err_pipe = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || read_all(out_pipe));
    let err_t = std::thread::spawn(move || read_all(err_pipe));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("运行超时（{timeout:?}）：{c:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_t.join().unwrap();
    let stderr = err_t.join().unwrap();
    attach::finish(c);
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
    Output { code, stdout, stderr }
}

fn read_all(mut r: impl std::io::Read) -> String {
    let mut buf = vec![];
    let _ = r.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// 写入可执行文件。由子进程写：本进程写的话，别的测试线程恰好在 fork 时会把写句柄带进子进程，
/// 子进程 exec 之前，被测程序执行这个文件会失败（ETXTBSY，“Text file busy”）。
pub fn write_exec(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut c = Command::new("/bin/sh");
    c.args(["-c", r#"rm -f "$1" && cat > "$1" && chmod 755 "$1""#, "sh"]).arg(path);
    let out = run_command(&mut c, Some(content), Duration::from_secs(30));
    assert_eq!(out.code, 0, "无法写入 {}：{}", path.display(), out.stderr);
}

/// 测试进程的 umask 固定为 022：快照里有文件权限位，不能随宿主（常见 002 或 022）变化。
pub fn fix_umask() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| unsafe {
        libc::umask(0o022);
    });
}

/// 改权限位；文件可执行时，等到没有进程以可写方式占着它才返回，理由同 [`write_exec`]。
/// 在本进程里写可执行文件的地方都用它，不直接用 `fs::set_permissions`。
pub fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(target_os = "linux")]
    if mode & 0o111 != 0 && path.is_file() {
        use std::os::fd::AsRawFd;
        let Ok(file) = fs::File::open(path) else { return };
        // 文件被任何进程以可写方式打开时，内核不给读租约。
        for _ in 0..500 {
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } == 0 {
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
                return;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn is_exec(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

/// 复制目录；文件权限统一为 0644（原本可执行的为 0755），目录 0755。
pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    set_mode(to, 0o755);
    for e in fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dest = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &dest);
        } else {
            fs::copy(&p, &dest).unwrap();
            // 权限随检出时的 umask 而不同，统一设定。
            set_mode(&dest, if is_exec(&p) { 0o755 } else { 0o644 });
        }
    }
}

// ---- 文本归一化 ----

/// 被测程序写入自身路径的地方（shell.sh、rc 区块等）替换成占位符。
pub fn as_bin(binary: &str, text: &str) -> String {
    let real = if binary.contains('/') {
        fs::canonicalize(binary).map(|p| p.display().to_string()).unwrap_or(binary.to_string())
    } else {
        binary.to_string()
    };
    let mut text = text.replace(&real, "<HB_BIN>");
    if let Some(parent) = Path::new(&real).parent().filter(|p| !p.as_os_str().is_empty()) {
        text = text.replace(&parent.display().to_string(), "<HB_BIN_DIR>");
    }
    text
}

/// argparse 风格的 “(choose from …)” 有带引号和不带引号两种写法；比较前统一去掉引号。
pub fn argparse_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(choose from ([^)]*)\)").unwrap())
        .replace_all(text, |c: &regex::Captures| format!("(choose from {})", c[1].replace('\'', "")))
        .into_owned()
}

/// 延迟扫描写入的时间戳与缓存时间随运行时刻变化，比较前统一抹掉。
pub fn latency_neutral(text: &str) -> String {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    static CACHE: OnceLock<Regex> = OnceLock::new();
    let t = TIMES
        .get_or_init(|| Regex::new(r#""(updated_at|started_at|t)": -?[0-9][0-9.e+-]*"#).unwrap())
        .replace_all(text, "\"$1\": 0");
    CACHE.get_or_init(|| Regex::new(r"缓存：\d{4}-\d\d-\d\d \d\d:\d\d").unwrap()).replace_all(&t, "缓存：<时间>").into_owned()
}

/// 延迟缓存的结果按完成顺序写入（来源内并行），比较前按键排序并抹掉时间戳。
pub fn latency_file(text: &str) -> String {
    fn scrub(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, v)| (k.clone(), if ["updated_at", "started_at", "t"].contains(&k.as_str()) { json!(0) } else { scrub(v) }))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(scrub).collect()),
            _ => v.clone(),
        }
    }
    match serde_json::from_str::<Value>(text) {
        Ok(v) => to_sorted_compact(&scrub(&v)),
        Err(_) => text.to_string(),
    }
}

/// 空白（含换行）折叠为一个空格并去掉首尾空白。
pub fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---- JSON ----

/// 抹掉时间戳等每次运行都会变化的值，保留类型。
pub fn scrub(value: &Value) -> Value {
    fn inner(v: &Value, key: &str) -> Value {
        static TS: OnceLock<Regex> = OnceLock::new();
        let ts = TS.get_or_init(|| Regex::new(r"(^|_)(at|ts|time|observed_at|updated|checked|mtime)$").unwrap());
        match v {
            Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), inner(v, k))).collect()),
            Value::Array(a) => Value::Array(a.iter().map(|x| inner(x, key)).collect()),
            Value::Number(n) if ts.is_match(key) && n.as_f64().is_some_and(|f| f > 1e9) => json!("<TS>"),
            _ => v.clone(),
        }
    }
    inner(value, "")
}

/// 只保留结构和类型：键集合、元素形状。用于取决于宿主环境的输出。
pub fn shape(value: &Value) -> Value {
    match value {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), shape(&m[k]))).collect())
        }
        Value::Array(a) => {
            let mut shapes: Vec<Value> = vec![];
            for item in a {
                let s = shape(item);
                if !shapes.contains(&s) {
                    shapes.push(s);
                }
            }
            Value::Array(shapes)
        }
        Value::Bool(_) => json!("bool"),
        Value::Number(_) => json!("number"),
        Value::Null => json!("null"),
        Value::String(_) => json!("str"),
    }
}

/// 结构比较：键集合一致；实际列表里每种元素形状都要出现在金样里，空列表视为匹配。
pub fn shape_matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            e.len() == a.len() && e.iter().all(|(k, ev)| a.get(k).is_some_and(|av| shape_matches(ev, av)))
        }
        (Value::Object(_), _) | (_, Value::Object(_)) => false,
        (Value::Array(e), Value::Array(a)) => a.iter().all(|av| e.iter().any(|ev| shape_matches(ev, av))),
        (Value::Array(_), _) | (_, Value::Array(_)) => false,
        _ => expected == actual,
    }
}

fn sort_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sort_value(&m[k]))).collect::<Map<_, _>>())
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_value).collect()),
        _ => v.clone(),
    }
}

fn to_sorted_compact(v: &Value) -> String {
    serde_json::to_string(&sort_value(v)).unwrap()
}

/// 键排序、缩进 1 格、非 ASCII 原样写出的 JSON，末尾带换行。
pub fn pretty(v: &Value) -> String {
    let mut buf = vec![];
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    serde::Serialize::serialize(&sort_value(v), &mut ser).unwrap();
    String::from_utf8(buf).unwrap() + "\n"
}

/// 读取 JSON 金样（相对 golden/）；HB_CONTRACT_UPDATE=1 时先写入。返回期望值。
pub fn golden_json(name: &str, actual: &Value) -> Value {
    let path = golden_dir().join(name);
    if update() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, pretty(actual)).unwrap();
    }
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("缺少金样 {}：{e}（用 HB_CONTRACT_UPDATE=1 生成）", path.display()));
    serde_json::from_str(&text).unwrap()
}

/// 读取文本金样（相对 golden/）；HB_CONTRACT_UPDATE=1 时先写入。
pub fn golden_text(name: &str, actual: &str) -> String {
    let path = golden_dir().join(name);
    if update() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
    }
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("缺少金样 {}：{e}（用 HB_CONTRACT_UPDATE=1 生成）", path.display()))
}

/// 冻结的命令树（crates/hf/assets/cli.json，二进制也嵌入它）。
pub fn cli_spec() -> Value {
    serde_json::from_str(include_str!("../../hf/assets/cli.json")).unwrap()
}

// ---- 快照 ----

/// 一个测试文件的用例快照：golden/snapshots/<名>.json，用例标题 → 记录（任意 JSON）。
///
/// `check` 逐条比较并收集差异，`finish` 统一报告；
/// HB_CONTRACT_UPDATE=1 时 `finish` 改为重写快照文件。标题必须唯一。
pub struct Snapshots {
    name: String,
    expected: Map<String, Value>,
    actual: Map<String, Value>,
    failures: Vec<String>,
}

impl Snapshots {
    pub fn open(name: &str) -> Self {
        let path = Self::path_of(name);
        let mut expected = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| panic!("{} 不是 JSON：{e}", path.display())),
            Err(_) if update() => Map::new(),
            Err(e) => panic!("缺少快照 {}：{e}（用 HB_CONTRACT_UPDATE=1 生成）", path.display()),
        };
        if let Ok(text) = fs::read_to_string(Self::macos_path(name))
            && cfg!(target_os = "macos")
        {
            let own: Map<String, Value> = serde_json::from_str(&text).unwrap_or_else(|e| panic!("快照 {name} 的 macOS 部分不是 JSON：{e}"));
            expected.extend(own);
        }
        Self { name: name.into(), expected, actual: Map::new(), failures: vec![] }
    }

    fn path_of(name: &str) -> PathBuf {
        golden_dir().join("snapshots").join(format!("{name}.json"))
    }

    /// 只在 macOS 上使用的部分：输出本来就随平台不同的用例，覆盖同名记录。
    fn macos_path(name: &str) -> PathBuf {
        golden_dir().join("snapshots/macos").join(format!("{name}.json"))
    }

    /// 在 macOS 上重写快照：只写与通用快照不同的用例，通用快照不动。
    fn update_macos(self) {
        let path = Self::macos_path(&self.name);
        let base: Map<String, Value> = serde_json::from_str(&fs::read_to_string(Self::path_of(&self.name)).unwrap()).unwrap();
        let own: Map<String, Value> = self.actual.into_iter().filter(|(k, v)| base.get(k) != Some(v)).collect();
        if own.is_empty() {
            let _ = fs::remove_file(&path);
            return;
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, pretty(&Value::Object(own))).unwrap();
    }

    pub fn check(&mut self, title: &str, actual: Value) {
        let actual = time_neutral_value(actual);
        assert!(!self.actual.contains_key(title), "快照 {} 的用例标题重复：{title}", self.name);
        if !update() {
            match self.expected.get(title) {
                None => self.failures.push(format!("{title}：快照里没有这个用例")),
                Some(e) if *e != actual => {
                    self.failures.push(format!("{title}：输出与快照不同\n期望：{}\n实际：{}", pretty(e), pretty(&actual)))
                }
                _ => {}
            }
        }
        self.actual.insert(title.into(), actual);
    }

    /// 与 [`Snapshots::check`] 相同，但用 `same(期望, 实际)` 判断是否相符（用于允许近似的内容，例如截断位置不同）。
    /// 快照里写入的总是实际值。
    pub fn check_with(&mut self, title: &str, actual: Value, same: impl Fn(&Value, &Value) -> bool) {
        let actual = time_neutral_value(actual);
        assert!(!self.actual.contains_key(title), "快照 {} 的用例标题重复：{title}", self.name);
        if !update() {
            match self.expected.get(title) {
                None => self.failures.push(format!("{title}：快照里没有这个用例")),
                Some(e) if !same(e, &actual) => {
                    self.failures.push(format!("{title}：输出与快照不同\n期望：{}\n实际：{}", pretty(e), pretty(&actual)))
                }
                _ => {}
            }
        }
        self.actual.insert(title.into(), actual);
    }

    /// 本次有意不运行的用例（缺少 bwrap 等工具或可选的系统文件时跳过）：沿用快照里的记录，不算缺失；
    /// HB_CONTRACT_UPDATE=1 时保留原记录。
    pub fn skip(&mut self, title: &str) {
        assert!(!self.actual.contains_key(title), "快照 {} 的用例标题重复：{title}", self.name);
        if let Some(e) = self.expected.get(title) {
            self.actual.insert(title.into(), e.clone());
        }
    }

    /// 快照里该用例的期望记录（没有时为 None）。某些列允许近似（如列宽截断位置不同）时，
    /// 近似相等就沿用快照值再 `check`。
    pub fn expected(&self, title: &str) -> Option<&Value> {
        self.expected.get(title)
    }

    /// 运行结果 → 快照记录：[退出码, stdout, stderr]，可附加文件表。
    pub fn record(out: &Output) -> Value {
        json!([out.code, out.stdout, out.stderr])
    }

    pub fn finish(self) {
        if update() && cfg!(target_os = "macos") {
            return self.update_macos();
        }
        if update() {
            let path = Self::path_of(&self.name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, pretty(&Value::Object(self.actual))).unwrap();
            return;
        }
        let mut failures = self.failures;
        for k in self.expected.keys() {
            if !self.actual.contains_key(k) {
                failures.push(format!("{k}：快照里有、但这次没有运行"));
            }
        }
        if !failures.is_empty() {
            panic!("快照 {} 有 {} 处不符：\n\n{}", self.name, failures.len(), failures.join("\n\n"));
        }
    }
}

/// 多条子用例的失败收集器：全部跑完再统一报告。
#[derive(Default)]
pub struct SubTests {
    failures: Vec<String>,
}

impl SubTests {
    pub fn run(&mut self, title: &str, f: impl FnOnce()) {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            self.failures.push(format!("[{title}] {msg}"));
        }
    }

    pub fn finish(self) {
        if !self.failures.is_empty() {
            panic!("{} 个子用例失败：\n\n{}", self.failures.len(), self.failures.join("\n\n"));
        }
    }
}

/// git 在仓库外报错时，文字随临时目录是否单独挂载而变（“or any parent up to mount point …”外加一行
/// “Stopping at filesystem boundary …”）；统一成不跨文件系统时的说法。换行也可能已转义成 `\n`（写进 JSON 的报错）。
pub fn git_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"not a git repository \(or any parent up to mount point [^)]*\)(\n|\\n)Stopping at filesystem boundary \(GIT_DISCOVERY_ACROSS_FILESYSTEM not set\)\.",
        )
        .unwrap()
    })
    .replace_all(text, "not a git repository (or any of the parent directories): .git")
    .into_owned()
}

// ---- 原始字节 ----

/// 一次调用的原始结果：stdout、stderr 不解码（参数、输入或输出不是 UTF-8 的用例用）。
#[derive(Debug, Clone, PartialEq)]
pub struct RawOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// 与 [`run_command`] 相同，但标准输入与输出都按字节处理。
pub fn run_command_raw(c: &mut Command, stdin: Option<&[u8]>, timeout: Duration) -> RawOutput {
    attach::start(c);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = c.spawn().unwrap_or_else(|e| panic!("无法启动 {c:?}：{e}"));
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().unwrap();
        let data = input.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&data);
        });
    }
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let read = |r: &mut dyn std::io::Read| {
        let mut buf = vec![];
        let _ = r.read_to_end(&mut buf);
        buf
    };
    let out_t = std::thread::spawn(move || read(&mut out_pipe));
    let err_t = std::thread::spawn(move || read(&mut err_pipe));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("运行超时（{timeout:?}）：{c:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    attach::finish(c);
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
    RawOutput { code, stdout: out_t.join().unwrap(), stderr: err_t.join().unwrap() }
}

/// 按 surrogateescape 规则解码：合法 UTF-8 原样保留，无效字节写成 `\udcXX`。
pub fn surrogate_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(good).unwrap());
                let n = e.error_len().unwrap_or(bad.len());
                for b in &bad[..n] {
                    out.push_str(&format!("\\udc{b:02x}"));
                }
                rest = &bad[n..];
            }
        }
    }
    out
}

/// 一个必定拒绝连接的本机端口：占住但不监听，整个测试进程期间不会被并行的测试拿去监听。每次调用给出不同的端口。
///
/// macOS 不回应发往“已绑定、未监听”端口的连接（会等到超时），改为取临时端口范围以外的空闲端口，系统不会把它分给别的测试。
pub fn closed_port() -> u16 {
    if cfg!(target_os = "macos") {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = u64::from(std::process::id()) * 64 + NEXT.fetch_add(1, Ordering::Relaxed);
            let port = 20000 + (n % 25000) as u16;
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return port;
            }
        }
    }
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        assert!(fd >= 0);
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let mut addr: libc::sockaddr_in = std::mem::zeroed();
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let raw = (&raw mut addr).cast::<libc::sockaddr>();
        assert_eq!(libc::bind(fd, raw, len), 0);
        assert_eq!(libc::getsockname(fd, raw, &mut len), 0);
        // 描述符有意不关闭，端口才一直被占着。
        u16::from_be(addr.sin_port)
    }
}

/// 测试用的发布签名：每个测试进程生成一次，私钥只在临时目录里。
fn release_signer() -> &'static (PathBuf, String) {
    static KEY: std::sync::OnceLock<(PathBuf, String)> = std::sync::OnceLock::new();
    KEY.get_or_init(|| new_signer("signer"))
}

fn new_signer(name: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("hb-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let key = dir.join("key");
    let done = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"]).arg(&key).status().unwrap();
    assert!(done.success());
    let public = fs::read_to_string(dir.join("key.pub")).unwrap();
    (key, public.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
}

fn sign_with(dir: &Path, key: &Path) {
    let sums = dir.join("SHA256SUMS");
    let _ = fs::remove_file(dir.join("SHA256SUMS.sig"));
    let done = Command::new("ssh-keygen").args(["-q", "-Y", "sign", "-n", "herdr-bevy-release", "-f"]).arg(key).arg(&sums).stderr(std::process::Stdio::null()).status().unwrap();
    assert!(done.success(), "签名失败：{}", sums.display());
}

/// 传给 HB_RELEASE_KEY 的公钥。
pub fn release_key() -> &'static str {
    &release_signer().1
}

/// 给目录里的 SHA256SUMS 签名。
pub fn sign_sums(dir: &Path) {
    sign_with(dir, &release_signer().0);
}

/// 用另一把密钥签名，应当被拒绝。
pub fn sign_sums_as_stranger(dir: &Path) {
    let (key, _) = new_signer("stranger");
    sign_with(dir, &key);
    let _ = fs::remove_dir_all(key.parent().unwrap());
}
