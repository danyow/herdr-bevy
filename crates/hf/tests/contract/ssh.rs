//! 约定：hb ssh 的子命令。
//!
//! 沙盒里放入固定的测试密钥（fixture/ssh-keys：运维签名密钥和各设备公钥），用真实的 ssh-keygen 签出几份策略
//! （启用且带隔离、外部发起端、容器挂载和纯 SSH 接收端；准备阶段；更低版本；签名被篡改；旧格式），再放一份回执日志。
//! 每个场景从同一份初始状态出发，比较 stdout、stderr、退出码，以及沙盒里写出的全部文件
//! （授权文件、本机接受的策略、固定的签名公钥、ssh 配置片段等），期望值在 golden/snapshots/ssh.json。
//!
//! 策略里的账户是运行测试的用户，签名随之变化：比较前把用户名换成 `<USER>`、签名块换成 `<SSHSIG>`。
//! receive 是远端经 SSH 调用的入口：覆盖 check/read/apply、错误的接收端、回退、签名不符、非 JSON、非 UTF-8 与 NaN。
//!
//! 本模块的公共小工具（JSON 排版、签名、目录快照、字节标准输入的运行）也供 ssh_write、role_rest 使用。

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Output, Sandbox, Snapshots, argparse_neutral, fixture_dir, hf_bin};

// ---- 公共小工具 ----

/// 运行测试的用户名（策略里的接收端账户必须与它一致）。
pub fn user() -> String {
    static U: OnceLock<String> = OnceLock::new();
    U.get_or_init(|| unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        assert!(!pw.is_null(), "读不到当前用户");
        std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
    })
    .clone()
}

/// 测试数据里固定出现的账户名；运行测试的用户与它们同名时，`<USER>` 归一化会混淆，测试跳过。
pub fn user_clashes() -> bool {
    let u = user();
    let clash = ["root", "alice", "bob", "agent", "external", "other", "k", "t", "x"].contains(&u.as_str());
    if clash {
        eprintln!("跳过：运行测试的用户 {u} 与测试数据里的账户同名");
    }
    clash
}

pub fn which(tool: &str) -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| !d.is_empty() && Path::new(d).join(tool).is_file())
}

fn escape_str(s: &str, ascii: bool, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ascii && (c as u32) > 0x7e) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dump(v: &Value, compact: bool, ascii: bool, sort: bool, indent: Option<usize>, level: usize, out: &mut String) {
    let (item_sep, key_sep) = if compact {
        (",", ":")
    } else if indent.is_some() {
        (",", ": ")
    } else {
        (", ", ": ")
    };
    let newline = |out: &mut String, level: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * level));
        }
    };
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => escape_str(s, ascii, out),
        Value::Array(a) if a.is_empty() => out.push_str("[]"),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                newline(out, level + 1);
                dump(x, compact, ascii, sort, indent, level + 1, out);
            }
            newline(out, level);
            out.push(']');
        }
        Value::Object(m) if m.is_empty() => out.push_str("{}"),
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            if sort {
                keys.sort();
            }
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                newline(out, level + 1);
                escape_str(k, ascii, out);
                out.push_str(key_sep);
                dump(&m[k], compact, ascii, sort, indent, level + 1, out);
            }
            newline(out, level);
            out.push('}');
        }
    }
}

/// JSON 排版：`compact` 用紧凑分隔符，`ascii` 把非 ASCII 写成 \uXXXX，`sort` 按键排序。
pub fn py_json(v: &Value, compact: bool, ascii: bool, sort: bool) -> String {
    let mut out = String::new();
    dump(v, compact, ascii, sort, None, 0, &mut out);
    out
}

/// 缩进 2、键排序的 JSON，非 ASCII 原样写出。
pub fn py_json_indent(v: &Value) -> String {
    let mut out = String::new();
    dump(v, false, false, true, Some(2), 0, &mut out);
    out
}

/// 策略的规范文本：排序键、紧凑、不转义非 ASCII，末尾换行。
pub fn to_json(v: &Value) -> String {
    py_json(v, true, false, true) + "\n"
}

/// 把 fixture/ssh-keys 的测试密钥复制到 `dir`，私钥设为 0600。
pub fn install_keys(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    for e in fs::read_dir(fixture_dir().join("ssh-keys")).unwrap().flatten() {
        let dest = dir.join(e.file_name());
        fs::copy(e.path(), &dest).unwrap();
        let private = !e.file_name().to_string_lossy().ends_with(".pub");
        crate::harness::set_mode(&dest, if private { 0o600 } else { 0o644 });
    }
}

/// 公钥文件的前两段（类型与正文）。
pub fn pub_key(private: &Path) -> String {
    let text = fs::read_to_string(format!("{}.pub", private.display())).unwrap();
    text.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

/// 用 ssh-keygen 签名策略，返回签名文档 {policy, signature}。
pub fn sign(key: &Path, data: &Value) -> Value {
    let mut c = Command::new("ssh-keygen");
    c.args(["-Y", "sign", "-n", "herdr-fleet-ssh", "-f"]).arg(key);
    let out = crate::harness::run_command(&mut c, Some(&to_json(data)), Duration::from_secs(30));
    assert_eq!(out.code, 0, "ssh-keygen 签名失败：{}", out.stderr);
    json!({"policy": data, "signature": out.stdout})
}

pub fn write_mode(path: &Path, text: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    crate::harness::set_mode(path, mode);
}

/// 复制目录树，保留符号链接与权限位。
pub fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let dest = to.join(e.file_name());
        // 列出之后才消失的临时文件不用复制。
        let Ok(meta) = fs::symlink_metadata(&p) else { continue };
        if meta.file_type().is_symlink() {
            symlink(fs::read_link(&p).unwrap(), &dest).unwrap();
        } else if meta.is_dir() {
            copy_tree(&p, &dest);
            fs::set_permissions(&dest, meta.permissions()).unwrap();
        } else {
            fs::copy(&p, &dest).unwrap();
        }
    }
}

/// 删除目录树；先把只读目录改回可写，免得留下残余。
pub fn remove_tree(path: &Path) {
    fn writable(p: &Path) {
        if let Ok(m) = fs::symlink_metadata(p)
            && m.is_dir()
        {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            if let Ok(entries) = fs::read_dir(p) {
                for e in entries.flatten() {
                    writable(&e.path());
                }
            }
        }
    }
    writable(path);
    let _ = fs::remove_dir_all(path);
}

/// 在沙盒环境里运行任意程序，标准输入可以是任意字节（None 时接 /dev/null）。
pub fn exec(b: &Sandbox, binary: &str, argv: &[&str], stdin: Option<&[u8]>, env: &[(&str, &str)], timeout: Duration) -> Output {
    let mut c = b.command(binary, argv, env);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = c.spawn().unwrap_or_else(|e| panic!("无法启动 {binary}：{e}"));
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
        String::from_utf8_lossy(&buf).into_owned()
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
            panic!("运行超时（{timeout:?}）：{binary} {argv:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
    Output { code, stdout: out_t.join().unwrap(), stderr: err_t.join().unwrap() }
}

/// 随运行用户变化的内容：SSH 签名块与用户名。
pub fn user_neutral(text: &str) -> String {
    static SIG: OnceLock<Regex> = OnceLock::new();
    static USER: OnceLock<Regex> = OnceLock::new();
    static DIGEST: OnceLock<Regex> = OnceLock::new();
    let text = SIG
        .get_or_init(|| Regex::new(r"-----BEGIN SSH SIGNATURE-----[^-]*-----END SSH SIGNATURE-----").unwrap())
        .replace_all(text, "<SSHSIG>");
    // 策略摘要随策略内容（含账户）变化。
    let text = DIGEST.get_or_init(|| Regex::new(r#"("digest": ?")[0-9a-f]{64}""#).unwrap()).replace_all(&text, "${1}<DIGEST>\"");
    USER.get_or_init(|| Regex::new(&format!(r"\b{}\b", regex::escape(&user()))).unwrap()).replace_all(&text, "<USER>").into_owned()
}

/// 沙盒内一组目录下的全部文件：相对 root 的路径 → 内容。不进入指向目录的符号链接，指向文件的符号链接按文件读。
pub fn walk(root: &Path, tops: &[&str], skip: &dyn Fn(&Path) -> bool) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<PathBuf> = tops.iter().map(|t| root.join(t)).collect();
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap();
            if skip(rel) {
                continue;
            }
            let Ok(link) = fs::symlink_metadata(&p) else { continue };
            if link.is_dir() {
                stack.push(p);
            } else if fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
                continue;
            } else {
                out.insert(rel.display().to_string(), fs::read(&p).unwrap_or_default());
            }
        }
    }
    out
}

/// after 相对 before 的变化：新增或改动的文件 → 内容，删除的文件 → null。
pub fn diff(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Value {
    let mut out = serde_json::Map::new();
    for (rel, text) in after {
        if before.get(rel) != Some(text) {
            out.insert(rel.clone(), json!(text));
        }
    }
    for rel in before.keys() {
        if !after.contains_key(rel) {
            out.insert(rel.clone(), Value::Null);
        }
    }
    Value::Object(out)
}

/// 一个场景的快照记录：标题前加场景名。
pub struct Records(pub Vec<(String, Value)>, String);

impl Records {
    pub fn new(scenario: &str) -> Self {
        Self(vec![], scenario.to_string())
    }

    pub fn push(&mut self, title: &str, record: Value) {
        self.0.push((format!("{}：{title}", self.1), record));
    }

    /// 因环境原因没有运行的用例：沿用快照里的记录（见 [`Snapshots::skip`]）。
    pub fn skip(&mut self, title: &str) {
        self.push(title, json!({SKIPPED: true}));
    }
}

const SKIPPED: &str = "<没有运行>";

/// 并行运行各场景（每个场景一个线程、各自的沙盒），把记录合成一份快照 golden/snapshots/<name>.json。
pub fn run_scenarios(name: &str, scenarios: &[(&str, fn() -> Vec<(String, Value)>)]) {
    let results: Vec<(String, std::thread::Result<Vec<(String, Value)>>)> = std::thread::scope(|s| {
        let handles: Vec<_> = scenarios.iter().map(|(n, f)| (n.to_string(), s.spawn(f))).collect();
        handles.into_iter().map(|(n, h)| (n, h.join())).collect()
    });
    let mut snap = Snapshots::open(name);
    let mut failures = vec![];
    for (scenario, result) in results {
        match result {
            Ok(records) => {
                for (title, record) in records {
                    if record == json!({SKIPPED: true}) {
                        snap.skip(&title);
                    } else {
                        snap.check(&title, record);
                    }
                }
            }
            Err(e) => {
                let msg =
                    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                failures.push(format!("[{scenario}] {msg}"));
            }
        }
    }
    if !failures.is_empty() {
        panic!("{} 个场景失败：\n\n{}", failures.len(), failures.join("\n\n"));
    }
    snap.finish();
}

// ---- 场景 ----

const FLEET: &str = r#"[nodes.ctl-linux]
user = "alice"
platform = "linux"
roles = ["controller", "workstation", "docker-host"]

[[nodes.ctl-linux.routes]]
name = "lan"
type = "ssh"
host = "192.0.2.10"

[nodes.ctl-linux.services.chromium]
label = "Chromium 桌面"
port = 3000

[nodes.mac-arm]
user = "alice"
platform = "macos"
roles = ["workstation", "workspace-hc"]

[[nodes.mac-arm.workspace.sources]]
source = "box"
paths = ["/srv/work"]

[[nodes.mac-arm.workspace.sources]]
source = "ctl"
paths = ["/srv/b"]

[[nodes.mac-arm.routes]]
name = "ssh"
type = "ssh"
host = "mac-arm"

[[nodes.mac-arm.routes]]
name = "ts"
type = "tailscale"
host = "100.64.0.5"

[[nodes.mac-arm.routes]]
name = "hop"
type = "ssh"
host = "10.1.2.3"
port = 2200
jump = "ctl"

[nodes.box-mnt]
user = "agent"
platform = "linux"
roles = ["workspace"]
parent = "ctl-linux"
container = "box"

[nodes.box-mnt.workspace]
provides = ["/srv/work"]

[[nodes.box-mnt.routes]]
name = "sshd"
type = "ssh"
host = "192.0.2.10"
port = 2322
jump = "ctl-linux"

[nodes.spare]
user = "alice"
platform = "linux"
roles = ["mobile"]

[ssh_hosts.vps-a]
user = "root"
platform = "linux"
roles = ["docker-host"]

[[ssh_hosts.vps-a.routes]]
name = "direct"
type = "ssh"
host = "198.51.100.7"

[node_aliases]
ctl-linux = "ctl"
mac-arm = "mac"
box-mnt = "box"
vps-a = "vps"
"#;

/// 回执日志（键的顺序固定）。
const JOURNAL: &str = r#"{"receipts": {"keys/ctl-linux": {"revision": 6, "status": "已验证", "detail": "授权已回读", "at": 1}, "keys/box-mnt": {"revision": 6, "status": "失败", "detail": "Permission denied (publickey)", "at": 1}, "keys/vps-a": {"revision": 5, "status": "已验证", "detail": "旧版本", "at": 1}, "network/mac-arm/tn": {"revision": 4, "status": "已验证", "detail": "设备批准已撤销", "at": 1}}, "previous": {}, "manual": {}}"#;

fn device(account: &str, roles: &[&str], keys: &[&str], extra: Value) -> Value {
    let mut d = json!({"kind": "hf", "account": account, "roles": roles, "keys": keys, "host_keys": [], "network": {}});
    for (k, v) in extra.as_object().unwrap() {
        d[k] = v.clone();
    }
    d
}

struct World {
    b: Sandbox,
    signer: PathBuf,
    signer_pub: String,
    other_signer: String,
    keys: BTreeMap<&'static str, String>,
    active: Value,
    draft: Value,
    snaps: usize,
    records: Records,
}

impl World {
    fn new(scenario: &str) -> Self {
        let b = Sandbox::new();
        fs::write(b.config.join("fleet/fleet.toml"), FLEET).unwrap();
        let keys_dir = b.root.join("keys");
        install_keys(&keys_dir);
        let signer = keys_dir.join("signer");
        let signer_pub = pub_key(&signer);
        let other_signer = pub_key(&keys_dir.join("other"));
        let keys: BTreeMap<&str, String> =
            ["ctl", "mac", "phone", "gone", "host"].into_iter().map(|n| (n, pub_key(&keys_dir.join(n)))).collect();
        let user = user();
        let grants = json!({"controller": ["*"], "mobile": ["workstation"], "workstation": ["*"], "retired-role": ["*"]});
        let devices = json!({
            "ctl-linux": device(&user, &["controller", "workstation"], &[&keys["ctl"]], json!({})),
            "mac-arm": device("alice", &["workstation"], &[], json!({"network": {
                "tn": {"kind": "tailscale", "resource": "dev1", "level": 3, "approval_checked": true},
                "fw": {"kind": "manual", "resource": "fw", "level": 2, "note": ""}}})),
            "box-mnt": {"kind": "mount", "account": user, "roles": [], "keys": [], "host_keys": [], "network": {},
                        "mount": {"parent": "ctl-linux", "container": "box", "path": "/srv/keys/box", "inside": "/run/keys/authorized_keys"}},
            "vps-a": {"kind": "ssh", "account": "root", "roles": [], "keys": [], "host_keys": [keys["host"]],
                      "endpoint": {"host": "198.51.100.7", "port": 22}, "network": {}},
            "phone": device("external", &["mobile"], &[&keys["phone"]], json!({"external": true, "alias": "我的手机"})),
            "gone": device("bob", &["workstation"], &[&keys["gone"]], json!({})),
        });
        let active = json!({
            "schema": 2, "revision": 6, "active": true, "devices": devices, "grants": grants,
            "forwarding": {"ctl-linux": {"box-mnt": [["192.0.2.10", 2322]]}},
            "isolation": {"mac-arm": {"level": 3, "reason": "设备丢失", "had_key": true, "since": 4}},
            "retired": [], "tunnels": {}, "legacy": [],
        });
        let catalog = json!({"controller": ["*"], "mobile": ["workstation"], "temp-controller": ["*"], "workspace-hc": ["@workspace-source"],
                             "workspace-mount": ["@workspace-source"], "workstation": ["*"]});
        // 准备阶段、授权表与角色目录一致；mac-arm 未纳管，spare 的角色与舰队不符。
        let draft = json!({
            "schema": 2, "revision": 3, "active": false, "grants": catalog, "forwarding": {}, "isolation": {},
            "devices": {"ctl-linux": device(&user, &["controller", "workstation"], &[&keys["ctl"]], json!({})),
                        "spare": device("alice", &[], &[], json!({})),
                        "phone": device("external", &["mobile"], &[&keys["phone"]], json!({"external": true, "alias": "phone"}))},
            "retired": [], "tunnels": {}, "legacy": [],
        });
        Self { b, signer, signer_pub, other_signer, keys, active, draft, snaps: 0, records: Records::new(scenario) }
    }

    fn write_policy(&self, data: &Value, pin: bool, operator: bool, journal: bool) {
        let document = sign(&self.signer, data);
        fs::write(self.b.config.join("fleet/ssh-access.json"), py_json_indent(&document) + "\n").unwrap();
        if pin {
            fs::write(self.b.config.join("ssh-authority.json"), to_json(&json!({"key": self.signer_pub, "minimum": 1}))).unwrap();
        }
        if operator {
            fs::copy(&self.signer, self.b.config.join("ssh-signing")).unwrap();
        }
        if journal {
            fs::write(self.b.state.join("ssh-operations.json"), JOURNAL).unwrap();
        }
    }

    fn snapshot(&mut self) -> PathBuf {
        let saved = self.b.root.join(format!("snap{}", self.snaps));
        self.snaps += 1;
        for name in ["config", "state", "home"] {
            copy_tree(&self.b.root.join(name), &saved.join(name));
        }
        saved
    }

    fn restore(&self, saved: &Path) {
        for name in ["config", "state", "home"] {
            remove_tree(&self.b.root.join(name));
            copy_tree(&saved.join(name), &self.b.root.join(name));
        }
    }

    fn norm(&self, text: &str) -> String {
        user_neutral(&self.b.normalize(text))
    }

    /// root 下 config、state、home 的全部文件（跳过 forward.jsonl 与锁文件），已归一化。
    fn files(&self, root: &Path) -> BTreeMap<String, String> {
        let skip = |rel: &Path| {
            let name = rel.file_name().unwrap().to_string_lossy();
            name == "forward.jsonl" || name.ends_with(".lock")
        };
        walk(root, &["config", "state", "home"], &skip)
            .into_iter()
            .map(|(rel, data)| (rel, String::from_utf8(data).map(|t| self.norm(&t)).unwrap_or_else(|_| "<binary>".into())))
            .collect()
    }

    /// 从 saved 出发依次运行 steps，记录每步的 [退出码, stdout, stderr] 与写出的文件。
    fn compare(&mut self, title: &str, steps: &[Vec<String>], saved: &Path, stdin: Option<&[u8]>, env: &[(&str, &str)]) {
        self.restore(saved);
        let mut outs = vec![];
        for argv in steps {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let r = exec(&self.b, &hf_bin(), &argv, stdin, env, Duration::from_secs(60));
            let stdout = if title == "多余内容" {
                self.b.normalize_extra_data_position(&r.stdout, stdin.expect("缺少 JSON 测试输入"), &user())
            } else {
                r.stdout.clone()
            };
            outs.push(json!([r.code, self.norm(&stdout), argparse_neutral(&self.norm(&r.stderr))]));
        }
        // 只记与起点不同的文件（删除的记为 null）：起点由本测试写入，完整的文件表等价于“起点 + 变化”。
        let record = json!({"steps": outs, "files": diff(&self.files(saved), &self.files(&self.b.root))});
        self.records.push(title, record);
    }

    fn compare1(&mut self, title: &str, argv: &[&str], saved: &Path) {
        self.compare(title, &[args(argv)], saved, None, &[]);
    }
}

pub fn args(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|s| s.to_string()).collect()
}

fn skip() -> bool {
    if !which("ssh-keygen") {
        eprintln!("跳过：需要 ssh-keygen");
        return true;
    }
    user_clashes()
}

fn world(scenario: &str) -> World {
    World::new(scenario)
}

/// 全部场景并行运行，记录合成一份快照 golden/snapshots/ssh.json。
#[test]
fn ssh() {
    if skip() {
        return;
    }
    run_scenarios(
        "ssh",
        &[
            ("uninitialized", uninitialized),
            ("active_policy", active_policy),
            ("draft_policy", draft_policy),
            ("pin", pin),
            ("key", key),
            ("receive", receive),
            ("usage", usage),
        ],
    );
}

fn uninitialized() -> Vec<(String, Value)> {
    let mut w = world("uninitialized");
    let saved = w.snapshot();
    for argv in [
        &["ssh", "status"][..],
        &["ssh", "status", "--json"],
        &["ssh", "external", "list"],
        &["ssh", "plan"],
        &["ssh", "plan", "--isolate", "mac"],
        &["ssh", "sync"],
        &["ssh", "isolate", "mac", "--reason", "r"],
    ] {
        w.compare1(&argv.join(" "), argv, &saved);
    }
    // 只有签名公钥：没有策略文件
    fs::write(w.b.config.join("ssh-authority.json"), to_json(&json!({"key": w.signer_pub, "minimum": 1}))).unwrap();
    fs::copy(&w.signer, w.b.config.join("ssh-signing")).unwrap();
    let saved = w.snapshot();
    for argv in [&["ssh", "status"][..], &["ssh", "sync"], &["ssh", "external", "list"]] {
        w.compare1(&format!("有签名公钥 {}", argv.join(" ")), argv, &saved);
    }
    w.records.0
}

fn active_policy() -> Vec<(String, Value)> {
    let mut w = world("active_policy");
    let active = w.active.clone();
    w.write_policy(&active, true, true, true);
    let saved = w.snapshot();
    let reads: &[&[&str]] = &[
        &["ssh", "status"],
        &["ssh", "status", "--json"],
        &["ssh", "external", "list"],
        &["ssh", "plan"],
        &["ssh", "plan", "--activate"],
        &["ssh", "plan", "--isolate", "ctl"],
        &["ssh", "plan", "--isolate", "ctl-linux", "--level", "sessions"],
        &["ssh", "plan", "--isolate", "我的手机"],
        &["ssh", "plan", "--isolate", "phone", "--level", "network"],
        &["ssh", "plan", "--isolate", "mac", "--level", "keys"],
        &["ssh", "plan", "--isolate", "mac", "--level", "network"],
        &["ssh", "plan", "--isolate", "box", "--level", "network"],
        &["ssh", "plan", "--isolate", "vps", "--level", "sessions"],
        &["ssh", "plan", "--isolate", "spare"],
        &["ssh", "plan", "--isolate", "nowhere"],
        &["ssh", "isolate", "ctl", "--reason", "x", "--level", "network"],
        &["ssh", "isolate", "box", "--reason", "x"],
        &["ssh", "sync"],
        &["ssh", "sync", "mac"],
        &["ssh", "sync", "ctl"],
        &["ssh", "sync", "spare"],
        &["ssh", "sync", "nope"],
    ];
    for argv in reads {
        w.compare1(&argv.join(" "), argv, &saved);
    }
    // 不是运维端：sync 报错，其余只读命令照常
    fs::remove_file(w.b.config.join("ssh-signing")).unwrap();
    let saved = w.snapshot();
    for argv in [&["ssh", "sync"][..], &["ssh", "status"]] {
        w.compare1(&format!("非运维端 {}", argv.join(" ")), argv, &saved);
    }
    // 回执日志损坏、仓库策略被替换成另一把密钥签的版本
    w.restore(&saved);
    fs::write(w.b.state.join("ssh-operations.json"), "[1").unwrap();
    let saved2 = w.snapshot();
    w.compare1("回执日志损坏", &["ssh", "status"], &saved2);
    w.restore(&saved);
    let document = sign(&w.b.root.join("keys/other"), &active);
    fs::write(w.b.config.join("fleet/ssh-access.json"), py_json(&document, false, true, false)).unwrap();
    let saved3 = w.snapshot();
    for argv in [&["ssh", "status"][..], &["ssh", "status", "--json"], &["ssh", "plan"], &["ssh", "external", "list"]] {
        w.compare1(&format!("签名不符 {}", argv.join(" ")), argv, &saved3);
    }
    w.records.0
}

fn draft_policy() -> Vec<(String, Value)> {
    let mut w = world("draft_policy");
    let draft = w.draft.clone();
    w.write_policy(&draft, true, true, false);
    let saved = w.snapshot();
    for argv in [
        &["ssh", "status"][..],
        &["ssh", "status", "--json"],
        &["ssh", "plan", "--activate"],
        &["ssh", "external", "list"],
        &["ssh", "plan", "--isolate", "ctl"],
        &["ssh", "sync"],
        &["ssh", "sync", "spare"],
        &["ssh", "sync", "ctl"],
    ] {
        w.compare1(&format!("准备阶段 {}", argv.join(" ")), argv, &saved);
    }
    // 没有外部发起端
    let mut data = draft.clone();
    data["devices"].as_object_mut().unwrap().shift_remove("phone");
    w.write_policy(&data, true, true, false);
    let saved = w.snapshot();
    w.compare1("没有外部发起端", &["ssh", "external", "list"], &saved);
    w.records.0
}

fn pin() -> Vec<(String, Value)> {
    let mut w = world("pin");
    let root = w.b.root.clone();
    let good = root.join("signer.pub");
    fs::write(&good, format!("{} 注释\n", w.signer_pub)).unwrap();
    let other = root.join("other.pub");
    fs::write(&other, format!("{}\n", w.other_signer)).unwrap();
    fs::write(root.join("rsa.pub"), "ssh-rsa AAAAB3NzaC1yc2E= x\n").unwrap();
    fs::write(root.join("bin.pub"), b"\xff\xfe").unwrap();
    let saved = w.snapshot();
    let (g, o) = (good.display().to_string(), other.display().to_string());
    let nope = root.join("nope.pub").display().to_string();
    let rsa = root.join("rsa.pub").display().to_string();
    let binp = root.join("bin.pub").display().to_string();
    let cases: Vec<Vec<Vec<&str>>> = vec![
        vec![vec!["ssh", "pin", &g]],
        vec![vec!["ssh", "pin", &g, "--minimum", "5"], vec!["ssh", "pin", &g, "--minimum", "2"]],
        vec![vec!["ssh", "pin", &g], vec!["ssh", "pin", &o]],
        vec![vec!["ssh", "pin", &g, "--minimum", "0"]],
        vec![vec!["ssh", "pin", &g, "--minimum", "-3"]],
        vec![vec!["ssh", "pin", &g, "--minimum", "x"]],
        vec![vec!["ssh", "pin", &g, "--minimum", " 7"]],
        vec![vec!["ssh", "pin", &g, "--min", "4"]],
        vec![vec!["ssh", "pin", &nope]],
        vec![vec!["ssh", "pin", &rsa]],
        vec![vec!["ssh", "pin", &binp]],
        vec![vec!["ssh", "pin", ""]],
        vec![vec!["ssh", "pin"]],
        vec![vec!["ssh", "pin", "a", "b"]],
        vec![vec!["ssh", "pin", "-h"]],
        vec![vec!["ssh", "pin", &g, "--minimum"]],
    ];
    for steps in cases {
        // 标题里的沙盒路径换成占位符，快照标题与运行位置无关。
        let title = w.b.normalize(&steps.iter().map(|a| a.join(" ")).collect::<Vec<_>>().join(" / "));
        let steps: Vec<Vec<String>> = steps.iter().map(|a| args(a)).collect();
        w.compare(&title, &steps, &saved, None, &[]);
    }
    let stdin = format!("{}\n", w.signer_pub);
    w.compare("标准输入", &[args(&["ssh", "pin", "-", "--minimum", "3"])], &saved, Some(stdin.as_bytes()), &[]);
    w.compare("标准输入非 UTF-8", &[args(&["ssh", "pin", "-"])], &saved, Some(b"\xff\xfe\n"), &[]);
    // 已固定的最低版本不是整数
    fs::write(w.b.config.join("ssh-authority.json"), to_json(&json!({"key": w.signer_pub, "minimum": 2.5}))).unwrap();
    let s = w.snapshot();
    w.compare("最低版本是浮点数", &[args(&["ssh", "pin", &g, "--minimum", "2"])], &s, None, &[]);
    fs::write(w.b.config.join("ssh-authority.json"), "{").unwrap();
    let s = w.snapshot();
    w.compare("签名公钥文件损坏", &[args(&["ssh", "pin", &g])], &s, None, &[]);
    w.records.0
}

fn key() -> Vec<(String, Value)> {
    // 生成的密钥随机：生成后再读回同一把公钥。
    let mut w = world("key");
    let saved = w.snapshot();
    let bin = hf_bin();
    let run = |w: &World, argv: &[&str]| exec(&w.b, &bin, argv, None, &[], Duration::from_secs(60));
    let folder = w.b.home.join(".ssh/hf-keys");
    let visible = |f: &Path| fs::read_dir(f).unwrap().flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).count();
    let made = run(&w, &["ssh", "key"]);
    assert_eq!(made.code, 0, "{}", made.stderr);
    let again = run(&w, &["ssh", "key"]);
    assert_eq!((again.code, again.stdout.as_str(), again.stderr.as_str()), (0, made.stdout.as_str(), ""));
    assert!(folder.join("latest.pub").is_file());
    assert_eq!(visible(&folder), 2);
    let fresh = run(&w, &["ssh", "key", "--new"]);
    assert_ne!(fresh.stdout, made.stdout);
    assert_eq!(visible(&folder), 3);
    // 私钥缺失、latest.pub 无效
    w.restore(&saved);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("latest.pub"), format!("{}\n", w.keys["ctl"])).unwrap();
    let s = w.snapshot();
    w.compare1("私钥缺失", &["ssh", "key"], &s);
    fs::write(folder.join("latest.pub"), "garbage\n").unwrap();
    let s = w.snapshot();
    w.compare1("公钥无效", &["ssh", "key"], &s);
    let s = w.snapshot();
    w.compare("用法", &[args(&["ssh", "key", "x"]), args(&["ssh", "key", "-h"])], &s, None, &[]);
    w.records.0
}

fn receive() -> Vec<(String, Value)> {
    let mut w = world("receive");
    let mut receiver = w.active.clone();
    receiver["isolation"] = json!({});
    receiver["devices"]["mac-arm"]["network"] = json!({});
    receiver["devices"]["ctl-linux"]["host_keys"] = json!([]);
    // 默认分隔符，非 ASCII 转义，保持插入顺序。
    let dumps = |v: &Value| py_json(v, false, true, false);
    let document = dumps(&sign(&w.signer, &receiver));
    let mut older = receiver.clone();
    older["revision"] = json!(5);
    let mut tampered = sign(&w.signer, &receiver);
    tampered["policy"]["revision"] = json!(7);
    let legacy = json!({"schema": 1, "revision": 9, "active": true, "devices": {}});
    w.write_policy(&receiver, true, false, false);
    fs::create_dir_all(w.b.home.join(".ssh")).unwrap();
    fs::write(w.b.home.join(".ssh/authorized_keys"), "ssh-ed25519 AAAA手工 manual\n").unwrap();
    let saved = w.snapshot();
    let doc = Some(document.as_bytes());
    for mode in ["check", "read", "apply"] {
        w.compare(&format!("receive {mode}"), &[args(&["ssh", "receive", mode, "--node", "ctl-linux"])], &saved, doc, &[]);
        w.compare(&format!("receive {mode} 无 --node"), &[args(&["ssh", "receive", mode])], &saved, doc, &[]);
    }
    let steps = [args(&["ssh", "receive", "apply"]), args(&["ssh", "receive", "apply"]), args(&["ssh", "receive", "check"])];
    w.compare("apply 后再 apply、check", &steps, &saved, doc, &[]);
    w.compare("apply 后回退", &[args(&["ssh", "receive", "apply"]), args(&["ssh", "status"])], &saved, doc, &[]);
    w.restore(&saved);
    let r = exec(&w.b, &hf_bin(), &["ssh", "receive", "apply"], doc, &[], Duration::from_secs(60));
    assert_eq!(r.code, 0, "{}", r.stderr);
    let applied = w.snapshot();
    let older_doc = dumps(&sign(&w.signer, &older));
    w.compare("低于已接受版本", &[args(&["ssh", "receive", "apply"])], &applied, Some(older_doc.as_bytes()), &[]);
    let mut changed = receiver.clone();
    changed["tunnels"] = json!({"t1": {"owner": "ctl-linux", "unit": "x.service", "nodes": ["ctl-linux"]}});
    let changed_doc = dumps(&sign(&w.signer, &changed));
    w.compare("同版本内容不同", &[args(&["ssh", "receive", "check"])], &applied, Some(changed_doc.as_bytes()), &[]);
    w.compare("已接受后 status", &[args(&["ssh", "status"]), args(&["ssh", "plan"])], &applied, None, &[]);
    let mut extra = sign(&w.signer, &receiver);
    extra["x"] = json!(1);
    let other_doc = dumps(&sign(&w.b.root.join("keys/other"), &receiver));
    let errors: Vec<(&str, Vec<&str>, String, Vec<(&str, &str)>)> = vec![
        ("接收端不符", vec!["ssh", "receive", "check", "--node", "mac-arm"], document.clone(), vec![]),
        ("未登记的接收端", vec!["ssh", "receive", "check"], document.clone(), vec![("HB_NODE", "cmd-node")]),
        ("纯 SSH 接收端", vec!["ssh", "receive", "read"], document.clone(), vec![("HB_NODE", "vps-a")]),
        ("容器挂载接收端", vec!["ssh", "receive", "apply"], document.clone(), vec![("HB_NODE", "box-mnt")]),
        ("账户不符", vec!["ssh", "receive", "check"], document.clone(), vec![("HB_NODE", "mac-arm")]),
        ("签名被篡改", vec!["ssh", "receive", "apply"], dumps(&tampered), vec![]),
        ("另一把密钥签名", vec!["ssh", "receive", "apply"], other_doc, vec![]),
        ("旧格式", vec!["ssh", "receive", "apply"], dumps(&sign(&w.signer, &legacy)), vec![]),
        ("字段多余", vec!["ssh", "receive", "check"], dumps(&extra), vec![]),
        ("签名不是字符串", vec!["ssh", "receive", "check"], dumps(&json!({"policy": receiver, "signature": 1})), vec![]),
        ("不是对象", vec!["ssh", "receive", "check"], "[1, 2]".into(), vec![]),
        ("字符串", vec!["ssh", "receive", "check"], "\"x\"".into(), vec![]),
        ("空输入", vec!["ssh", "receive", "check"], "".into(), vec![]),
        ("空白", vec!["ssh", "receive", "check"], " \n\t".into(), vec![]),
        ("非 JSON", vec!["ssh", "receive", "apply"], "garbage".into(), vec![]),
        ("多余内容", vec!["ssh", "receive", "apply"], format!("{document} x"), vec![]),
        // 截断：按 serde 的定位报错，所以不比较。
        ("NaN", vec!["ssh", "receive", "apply"], r#"{"policy": NaN, "signature": "x"}"#.into(), vec![]),
        ("浮点数", vec!["ssh", "receive", "check"], r#"{"policy": {"revision": 1.5}, "signature": "x"}"#.into(), vec![]),
        ("BOM", vec!["ssh", "receive", "check"], "\u{feff}{}".into(), vec![]),
        ("用法：模式", vec!["ssh", "receive", "bogus"], "".into(), vec![]),
        ("用法：缺模式", vec!["ssh", "receive"], "".into(), vec![]),
        ("用法：缩写", vec!["ssh", "receive", "check", "--no", "ctl-linux"], document.clone(), vec![]),
        ("用法：多余参数", vec!["ssh", "receive", "check", "x"], "".into(), vec![]),
        ("帮助", vec!["ssh", "receive", "--help"], "".into(), vec![]),
    ];
    for (title, argv, stdin, env) in &errors {
        w.compare(title, &[args(argv)], &saved, Some(stdin.as_bytes()), env);
    }
    w.compare("非 UTF-8", &[args(&["ssh", "receive", "apply"])], &saved, Some(b"{\"policy\": \"\xff\"}"), &[]);
    // 没有固定签名公钥
    fs::remove_file(w.b.config.join("ssh-authority.json")).unwrap();
    let unpinned = w.snapshot();
    for (i, stdin) in [document.as_str(), "[]", ""].into_iter().enumerate() {
        // 三次用同一组参数；快照标题要唯一，按输入编号。
        w.compare(&format!("未固定签名公钥 {}", i + 1), &[args(&["ssh", "receive", "apply"])], &unpinned, Some(stdin.as_bytes()), &[]);
    }
    w.records.0
}

fn usage() -> Vec<(String, Value)> {
    let mut w = world("usage");
    let active = w.active.clone();
    w.write_policy(&active, true, true, true);
    let saved = w.snapshot();
    let cases: &[&[&str]] = &[
        &["ssh", "status", "--js"],
        &["ssh", "status", "x"],
        &["ssh", "status", "--json=1"],
        &["ssh", "status", "-h"],
        &["ssh", "plan", "--level", "x"],
        &["ssh", "plan", "--isolate"],
        &["ssh", "plan", "-h"],
        &["ssh", "plan", "--iso", "ctl"],
        &["ssh", "isolate"],
        &["ssh", "isolate", "ctl"],
        &["ssh", "isolate", "-h"],
        &["ssh", "isolate", "ctl", "--reason=r", "--level=sessions"],
        &["ssh", "sync", "a", "b"],
        &["ssh", "sync", "-h"],
        &["ssh", "external", "list", "x"],
        &["ssh", "external", "list", "-h"],
        &["ssh", "external"],
        &["ssh", "external", "bogus"],
        &["ssh"],
        &["ssh", "bogus"],
        &["ssh", "key", "--new=1"],
        &["ssh", "status", "--", "--json"],
        &["ssh", "plan", "--level", "network", "--isolate", "vps"],
    ];
    for argv in cases {
        w.compare1(&argv.join(" "), argv, &saved);
    }
    w.records.0
}
