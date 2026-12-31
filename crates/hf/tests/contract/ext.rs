//! 约定：扩展机制（docs/extensions.md）。在沙盒里安装示例扩展 examples/ext-hello，走通登记、校验与全部扩展点。
//!
//! 示例扩展是编译出的可执行文件：在工作区根运行 `cargo test` 时由它自己的集成测试带着一起构建；
//! 单独测试 hb 时由 [`hello_bin`] 补建。

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::board_bc_common::{Board, poll, wait_osc};
use hf_testkit::ext::{self, DIR as EXT_DIR, FLEET, append, place, sha256 as sha};

use crate::harness::{Output, Sandbox, run_command, write_exec};
use crate::ptyscreen::Pty;

// ---- 设施 ----

fn newest(dir: &Path) -> SystemTime {
    let mut out = SystemTime::UNIX_EPOCH;
    for e in fs::read_dir(dir).unwrap().flatten() {
        let m = e.metadata().unwrap();
        out = out.max(if m.is_dir() { newest(&e.path()) } else { m.modified().unwrap() });
    }
    out
}

/// 示例扩展的可执行文件：与被测 hb 在同一个构建目录；没有构建或比源码旧时补建一次。
fn hello_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = Path::new(env!("CARGO_BIN_EXE_hb")).parent().unwrap();
        let bin = dir.join("hb-x-hello");
        let source = ["examples/ext-hello/src", "crates/hf-ext-sdk/src", "crates/hf-tui/src"].iter().map(|d| newest(&root.join(d))).max().unwrap();
        if !fs::metadata(&bin).is_ok_and(|m| m.modified().unwrap() >= source) {
            let mut c = Command::new(env!("CARGO"));
            c.args(["build", "--locked", "-p", "ext-hello"]).current_dir(&root);
            if dir.ends_with("release") {
                c.arg("--release");
            }
            let status = c.status().expect("无法运行 cargo");
            assert!(status.success() && bin.exists(), "没有构建出 {}", bin.display());
        }
        bin
    })
}

const CLAIMS: &str = "commands = [\"hello\"]\ninternal = [\"hello-device\"]\nroles = [\"greeter\"]\nnode_fields = [\"hello\"]\nnode_refs = [\"hello.targets\"]\nnode_secrets = [\"hello-keys\"]\n";

fn register(b: &Sandbox, sha: &str, claims: &str) {
    ext::register(b, "hello", sha, claims);
}

/// 装好并登记示例扩展的沙盒。
fn installed() -> Sandbox {
    let b = Sandbox::new();
    setup(&b, CLAIMS);
    b
}

/// 只装好，不登记。
pub fn place_hello(b: &Sandbox) -> PathBuf {
    place(b, hello_bin(), "hb-x-hello")
}

fn setup(b: &Sandbox, claims: &str) {
    let file = place_hello(b);
    register(b, &sha(&file), claims);
}

/// 去掉登记。
fn revoke(b: &Sandbox) {
    let text = b.read(FLEET).unwrap();
    b.write(FLEET, &text[..text.find("[ext.hello]").unwrap()]);
}

const ROLE: &str = r#"[components.greeter-unit]
label = "问候服务"
handler = "ext:hello/greeter"
resources = ["unit:greeter.service"]
data = ["path:/var/lib/greeter"]

[roles.greeter]
commands = ["hello greet", "hello env", "hello on"]
board = ["hello"]
components = ["greeter-unit"]
install = "have"
remove = "have"
on_remove = "停止服务，数据保留"
group = "工作"
summary = "运行问候服务"
requires = ["member"]
level = "confirm"
"#;

#[track_caller]
fn has(out: &Output, code: i32, words: &[&str]) {
    let all = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, code, "{all}");
    for w in words {
        assert!(all.contains(w), "缺少 {w:?}：{all}");
    }
}

fn state(b: &Sandbox, name: &str) -> Option<String> {
    b.read(&format!("state/ext/hello/{name}"))
}

// ---- 拒绝 ----

#[test]
fn refuses_unregistered() {
    let b = Sandbox::new();
    place(&b, hello_bin(), "hb-x-hello");
    has(&b.hf(&["hello"]), 2, &["hello"]);
    assert_eq!(b.hf(&["internal", "--has", "hello-device"]).code, 1);
    has(&b.hf(&["doctor"]), b.hf(&["doctor"]).code, &["hello", "没有登记"]);
    assert_eq!(state(&b, "beats"), None);
}

#[test]
fn refuses_wrong_hash() {
    let b = Sandbox::new();
    place(&b, hello_bin(), "hb-x-hello");
    register(&b, &"0".repeat(64), CLAIMS);
    has(&b.hf(&["hello"]), 1, &["扩展 hello 不可用", "SHA-256"]);
    has(&b.hf(&["internal", "--has", "hello-device"]), 4, &[]);
    has(&b.hf(&["internal", "hello-device"]), 96, &["hf-ext-unavailable hello"]);
}

#[test]
fn refuses_dotdot_name() {
    let b = Sandbox::new();
    let file = place(&b, hello_bin(), "hb-x-hello");
    // 名字里的 .. 会让路径落到扩展目录之外；登记本身就无效。
    let outside = b.root.join("home/.local/share/hb/evil");
    fs::copy(&file, &outside).unwrap();
    append(&b, FLEET, &format!("[ext.\"../evil\"]\nsha256 = \"{}\"\ncommands = [\"evil\"]", sha(&file)));
    let out = b.hf(&["evil"]);
    assert_ne!(out.code, 0);
    assert!(!out.stdout.contains("你好"), "{}", out.stdout);
    let doctor = b.hf(&["doctor"]);
    has(&doctor, doctor.code, &["../evil"]);
    // 直接用带 .. 的命令名也不行。
    assert_ne!(b.hf(&["../evil"]).code, 0);
}

#[test]
fn refuses_symlink() {
    let b = Sandbox::new();
    // 指向的文件哈希正确，仍然拒绝：链接目标随时可以换。
    let real = b.root.join("home/real-hello");
    fs::copy(hello_bin(), &real).unwrap();
    let dir = b.root.join(EXT_DIR);
    fs::create_dir_all(&dir).unwrap();
    symlink(&real, dir.join("hb-x-hello")).unwrap();
    register(&b, &sha(&real), CLAIMS);
    has(&b.hf(&["hello"]), 1, &["扩展 hello 不可用", "符号链接"]);
}

#[test]
fn refuses_group_writable_file() {
    let b = installed();
    let file = b.root.join(EXT_DIR).join("hb-x-hello");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o777)).unwrap();
    has(&b.hf(&["hello"]), 1, &["扩展 hello 不可用"]);
}

#[test]
fn revoked_registration_stops_at_once() {
    let b = installed();
    has(&b.hf(&["hello"]), 0, &["你好，ctl-linux"]);
    has(&b.hf(&["hello"]), 0, &[]);
    revoke(&b);
    has(&b.hf(&["hello"]), 2, &[]);
    assert_eq!(b.hf(&["internal", "--has", "hello-device"]).code, 1);
}

#[test]
fn replaced_file_is_refused() {
    let b = installed();
    has(&b.hf(&["hello"]), 0, &[]);
    let file = b.root.join(EXT_DIR).join("hb-x-hello");
    let out = run_command(Command::new("sh").args(["-c", "cp \"$1\" \"$1.new\" && printf x >> \"$1.new\" && mv \"$1.new\" \"$1\"", "sh"]).arg(&file), None, Duration::from_secs(10));
    assert_eq!(out.code, 0);
    has(&b.hf(&["hello"]), 1, &["扩展 hello 不可用"]);
}

#[test]
fn registered_but_missing_reports_need() {
    let b = Sandbox::new();
    register(&b, &"0".repeat(64), &format!("agents = [\"grok\"]\n{CLAIMS}"));
    has(&b.hf(&["hello"]), 1, &["需要扩展 hello，本机没有安装"]);
    has(&b.hf(&["internal", "--has", "hello-device"]), 4, &[]);
    has(&b.hf(&["internal", "hello-device"]), 96, &["hf-ext-unavailable hello"]);
    // 接管的 agent 缺扩展时不改用原生账号。
    write_exec(&b.bin.join("grok"), "#!/bin/sh\ntouch \"$HB_STATE_DIR/native\"\n");
    has(&b.hf(&["grok"]), 1, &["需要扩展 hello", "hb launch grok"]);
    assert_eq!(b.read("state/native"), None);
}

#[test]
fn refuses_newer_interface() {
    let b = installed();
    has(&b.hf(&["hello"]), 0, &[]);
    // 清单按文件哈希缓存；把缓存改成要求更高的版本，等同于一个更新的扩展。
    let cache = fs::read_dir(b.state.join("ext")).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("manifest-")).unwrap();
    let mut manifest: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    manifest["interface"] = json!(999);
    fs::write(&cache, manifest.to_string()).unwrap();
    has(&b.hf(&["hello"]), 1, &["扩展 hello 不可用", "999", "升级"]);
}

#[test]
fn builtin_commands_win() {
    let b = Sandbox::new();
    let before = b.hf(&["--version"]);
    let nodes = b.hf(&["node"]);
    setup(&b, "commands = [\"version\", \"node\", \"hello\"]\ninternal = [\"node-exec\"]\n");
    assert_eq!(b.hf(&["--version"]), before);
    let after = b.hf(&["node"]);
    assert_eq!((after.code, after.stdout), (nodes.code, nodes.stdout));
    assert_eq!(b.hf(&["internal", "--has", "node-exec"]).code, 0);
    has(&b.hf(&["doctor"]), b.hf(&["doctor"]).code, &["与内置的重名"]);
}

// ---- 命令、设备端命令与 agent ----

#[test]
fn command_runs_with_core_environment() {
    let b = installed();
    has(&b.hf(&["hello", "greet", "alice"]), 0, &["你好，alice"]);
    has(&b.hf(&["hello", "bogus"]), 2, &["用法"]);
    let out = b.hf(&["hello", "env"]);
    let env: BTreeMap<&str, &str> = out.stdout.lines().filter_map(|l| l.split_once('=')).collect();
    assert_eq!((env["HB_EXT_NAME"], env["HB_EXT_NODE"], env["HB_EXT_INTERFACE"]), ("hello", "ctl-linux", "1"));
    assert_eq!(env["HB_CONFIG_DIR"], b.config.display().to_string());
    assert_eq!(env["HB_STATE_DIR"], b.state.display().to_string());
    assert!(env["HB_BIN"].ends_with("/hb") && !env.contains_key("HB_EXT_RESULT"));
    has(&b.hf(&["--help"]), 0, &["hello", "示例扩展：问候"]);
    // 经核心在另一台设备上执行（夹具里的 cmd-node 走本机命令线路）。
    has(&b.hf(&["hello", "on", "cmd-node"]), 0, &[if cfg!(target_os = "macos") { "你好，Darwin" } else { "你好，Linux" }]);
}

#[test]
fn internal_command_forwards_arguments_and_exit_code() {
    let b = installed();
    has(&b.hf(&["internal", "--has", "hello-device"]), 0, &[]);
    has(&b.hf(&["internal", "hello-device", "7", "a b"]), 7, &["hello-device 收到 2 个参数"]);
    // 没有扩展登记的名字：--has 返回 1。防火墙扩展点同理，部署脚本据此区分“人工维护”和“不可用”。
    has(&b.hf(&["internal", "--has", "firewall"]), 1, &[]);
    let missing = Sandbox::new();
    register(&missing, &"0".repeat(64), "internal = [\"firewall\"]\n");
    has(&missing.hf(&["internal", "--has", "firewall"]), 4, &[]);
}

#[test]
fn agent_is_taken_over_only_when_registered() {
    let b = Sandbox::new();
    write_exec(&b.bin.join("grok"), "#!/bin/sh\necho \"agent $* site=$HELLO_SITE set=$HB_EXT_SET\"\n");
    let native = b.hf(&["grok", "--x"]);
    assert!(!native.stdout.contains("site=demo"), "{native:?}");
    setup(&b, &format!("agents = [\"grok\"]\n{CLAIMS}"));
    let out = b.hf(&["grok", "--x"]);
    has(&out, 0, &["--x site=demo set=\n"]);
    // 扩展拒绝时不启动 agent。
    append(&b, FLEET, "[hello]\nfail = [\"launch-env\"]");
    let out = b.hf(&["grok", "--x"]);
    assert_ne!(out.code, 0);
    assert!(!out.stdout.contains("site=") && out.stderr.contains("按配置模拟失败"), "{out:?}");
}

/// 没有扩展接管时，`hb <agent>` 就是 `hb launch <agent>`；指定站点则报错，不改用原生账号。
#[test]
fn agents_run_natively_without_extension() {
    let b = Sandbox::new();
    for agent in ["claude", "codex", "gemini", "grok"] {
        write_exec(&b.bin.join(agent), &format!("#!/bin/sh\necho \"{agent} $*\"\n"));
        let native = b.hf(&[agent, "--x"]);
        has(&native, 0, &[&format!("{agent} "), "--x"]);
        assert_eq!(native.stdout, b.hf(&["launch", agent, "--x"]).stdout);
        let site = b.hf(&["launch", "--relay-site", "demo", agent, "--x"]);
        assert!(site.code != 0 && site.stdout.is_empty() && !site.stderr.trim().is_empty(), "{site:?}");
    }
    // 舰队配置里有核心不认识的段落时照常工作，也不警告。
    let before = b.hf(&["status"]);
    append(&b, FLEET, "[other_tool]\nurl = \"https://example.com\"\n[[other_tool.items]]\nname = \"a\"\n");
    let after = b.hf(&["status"]);
    assert_eq!((after.code, after.stderr), (before.code, before.stderr));
}

#[test]
fn bundle_is_rebuilt_by_core() {
    let b = installed();
    // 核心在进程内取用部署包：用沙盒的环境再运行一次本测试程序，由下面的 bundle_probe 调用库函数。
    let probe = |env: &[(&str, &str)]| {
        let exe = std::env::current_exe().unwrap();
        b.run_bin(exe.to_str().unwrap(), &["--exact", "ext::bundle_probe", "--nocapture"], None, env, Duration::from_secs(30))
    };
    let out = probe(&[("HB_TEST_BUNDLE", "hello-kit")]);
    has(&out, 0, &["hello-kit/install.sh true 21", "hello-kit/conf/hello.toml false 12"]);
    has(&probe(&[("HB_TEST_BUNDLE", "bogus")]), 0, &["没有扩展提供"]);
}

/// 只由 bundle_is_rebuilt_by_core 在子进程里使用，平时什么也不做。
#[test]
fn bundle_probe() {
    let Ok(name) = std::env::var("HB_TEST_BUNDLE") else { return };
    match hf::ext::bundle(&name) {
        Some(files) => files.unwrap().iter().for_each(|f| println!("{} {} {}", f.path, f.exec, f.data.len())),
        None => println!("没有扩展提供 {name}"),
    }
}

// ---- 角色 ----

/// 给 ctl-linux 加上 greeter 角色。
fn with_role(b: &Sandbox) {
    b.write("config/fleet/roles.d/hello.toml", ROLE);
    let text = b.read(FLEET).unwrap();
    b.write(FLEET, &text.replace("\"workstation\", \"docker-host\"]", "\"workstation\", \"docker-host\", \"greeter\"]"));
}

fn findings(out: &Output) -> Vec<Value> {
    out.json()["findings"].as_array().unwrap().clone()
}

#[test]
fn role_overlay_check_and_init() {
    let b = installed();
    with_role(&b);
    has(&b.hf(&["role", "catalog", "check"]), 0, &["角色目录有效"]);
    has(&b.hf(&["role", "ls"]), 0, &["greeter", "运行问候服务"]);
    has(&b.hf(&["role", "map", "greeter"]), 0, &["问候服务"]);
    let mine = |out: &Output| findings(out).into_iter().find(|f| f["role"] == "greeter").unwrap_or_else(|| panic!("{out:?}"));
    let found = mine(&b.hf(&["role", "check", "ctl-linux", "--static", "--json"]));
    assert_eq!((found["state"].as_str(), found["detail"].as_str()), (Some("missing"), Some("问候服务没有安装")));
    assert_eq!(found["init"], json!({"id": "ext:hello/greeter", "label": "安装问候服务", "level": "confirm"}));
    // 处理器装好之后核对通过。
    let direct = b.run_bin(b.root.join(EXT_DIR).join("hb-x-hello").to_str().unwrap(), &["role", "install", "greeter", "--device", "ctl-linux"], None,
        &[("HB_EXT_NAME", "hello")], Duration::from_secs(20));
    has(&direct, 0, &["在 ctl-linux 上安装问候服务"]);
    let found = mine(&b.hf(&["role", "check", "ctl-linux", "--static", "--json"]));
    assert_eq!(found["state"], "ok");
}

#[test]
fn role_check_reports_failure_and_missing_extension() {
    let b = installed();
    with_role(&b);
    append(&b, FLEET, "[hello]\nfail = [\"role-check\"]");
    let out = b.hf(&["role", "check", "ctl-linux", "--static", "--json"]);
    let rows = findings(&out);
    assert!(rows.iter().any(|f| f["check"] == "ext:hello" && f["state"] == "unknown" && f["detail"].as_str().unwrap().contains("按配置模拟失败")), "{out:?}");
    assert!(rows.iter().any(|f| f["role"] == "member"), "其余核对项照常输出：{out:?}");
    // 本机没装：标为未核对，不当作通过。
    fs::remove_file(b.root.join(EXT_DIR).join("hb-x-hello")).unwrap();
    let rows = findings(&b.hf(&["role", "check", "ctl-linux", "--static", "--json"]));
    assert!(rows.iter().any(|f| f["role"] == "greeter" && f["state"] == "unknown" && f["detail"].as_str().unwrap().contains("没有安装，未核对")), "{rows:?}");
}

#[test]
fn role_change_asks_extension_first() {
    let b = installed();
    b.write("config/fleet/roles.d/hello.toml", ROLE);
    let preview = b.hf(&["role", "change", "ctl-linux", "--add", "greeter"]);
    has(&preview, 0, &["[将安装] 问候服务"]);
    append(&b, FLEET, "[hello]\nbusy = [\"ctl-linux\"]");
    has(&b.hf(&["role", "change", "ctl-linux", "--add", "greeter"]), 1, &["[阻止执行] 问候服务正在使用中"]);
    let apply = b.hf(&["role", "change", "ctl-linux", "--add", "greeter", "--apply", "--confirm"]);
    has(&apply, 1, &["声明未更新：问候服务正在使用中"]);
    assert_eq!(state(&b, "greeter-ctl-linux"), None);
}

#[test]
fn overlay_errors_name_file_and_line() {
    let b = Sandbox::new();
    b.write("config/fleet/roles.d/a.toml", "# 覆盖内置角色\n\n[roles.member]\nsummary = \"我的 member\"\n");
    has(&b.hf(&["role", "ls"]), 1, &["roles.d/a.toml 第 3 行：角色 member 是内置角色，不能覆盖"]);
    has(&b.hf(&["role", "check", "ctl-linux", "--static"]), 1, &["roles.d/a.toml 第 3 行"]);
    // 其余读取配置的地方忽略出错的文件并警告，照常工作。
    has(&b.hf(&["node"]), 0, &[]);
    // 冲突按双向处理：叠加角色声明与内置角色冲突。
    b.write("config/fleet/roles.d/a.toml", "[roles.quiet]\nsummary = \"安静\"\nconflicts = [\"workstation\"]\n");
    let text = b.read(FLEET).unwrap();
    b.write(FLEET, &text.replace("\"workstation\", \"docker-host\"]", "\"workstation\", \"docker-host\", \"quiet\"]"));
    has(&b.hf(&["role", "check", "ctl-linux", "--static"]), 2, &["quiet", "workstation", "互斥"]);
}

/// 角色要求的服务：services_any 登记任意一项即可；登记了却没有声明角色时提示补上。
#[test]
fn overlay_role_with_any_service() {
    const PLAY: &str = "[roles.play]\ngroup = \"服务\"\nsummary = \"试玩桌面\"\nshort = \"试玩\"\nservices_any = [\"play-a\", \"play-b\"]\nservices_label = \"试玩桌面\"\ndesktop_services = [\"play-a\", \"play-b\"]\n";
    let b = Sandbox::new();
    b.write("config/fleet/roles.d/play.toml", PLAY);
    let check = |b: &Sandbox| b.hf(&["role", "check", "ctl-linux", "--static"]).stdout;
    assert!(!check(&b).contains("play"), "没有声明也没有登记时不出现");
    let bare = b.read(FLEET).unwrap();
    let service = "\n[nodes.ctl-linux.services.play-b]\nport = 6090\n";
    b.write(FLEET, &format!("{bare}{service}"));
    let text = check(&b);
    assert!(text.contains("已登记试玩桌面，缺少 play 角色"), "{text}");
    let declared = bare.replace("\"workstation\", \"docker-host\"]", "\"workstation\", \"docker-host\", \"play\"]");
    assert_ne!(declared, bare);
    b.write(FLEET, &declared);
    let text = check(&b);
    assert!(text.contains("未登记 play-a、play-b 中任何服务"), "{text}");
    b.write(FLEET, &format!("{declared}{service}"));
    let text = check(&b);
    assert!(!text.contains("中任何服务") && !text.contains("缺少 play"), "{text}");
}

// ---- 巡检、配置、技能手册、自检 ----

#[test]
fn patrol_collects_alerts() {
    let b = installed();
    let out = b.hf(&["role", "patrol", "--json"]);
    let v = out.json();
    assert_eq!(v["alerts"][0]["title"], "问候无人回应");
    assert_eq!(v["maintained"], json!(["整理了问候名单"]));
    assert!(!v["new"].to_string().contains("问候"), "告警不计入新增：{v}");
    let text = b.hf(&["role", "patrol"]);
    has(&text, text.code, &["[告警] 问候无人回应：已问候  次 → hb hello", "[已维护] 整理了问候名单"]);
}

#[test]
fn without_extensions_patrol_state_is_unchanged() {
    let b = Sandbox::new();
    let v = b.hf(&["role", "patrol", "--json"]).json();
    assert!(v.get("alerts").is_none() && v.get("maintained").is_none(), "{v}");
}

#[test]
fn config_check_blocks_bad_config() {
    let b = installed();
    let out = b.hf(&["config", "set", "hello.targets", "\"mac-arm\""]);
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("hello.targets 应为设备名数组"), "{out:?}");
    assert!(!b.read(FLEET).unwrap().contains("targets = \"mac-arm\""));
    // 没装时跳过并提示。
    fs::remove_file(b.root.join(EXT_DIR).join("hb-x-hello")).unwrap();
    let out = b.hf(&["config", "set", "hello.targets", "[\"mac-arm\"]"]);
    assert!(out.stderr.contains("扩展 hello 本机没有安装，跳过"), "{out:?}");
    assert!(b.read(FLEET).unwrap().contains("mac-arm\"]"));
}

#[test]
fn rename_follows_node_refs() {
    let b = installed();
    append(&b, FLEET, "[hello]\ntargets = [\"ctl-linux\", \"vps-a\"]");
    let out = b.hf(&["fleet", "rename", "vps-a", "vps-b"]);
    has(&out, 0, &["hello.targets"]);
    has(&b.hf(&["fleet", "rename", "vps-a", "vps-b", "--apply"]), 0, &[]);
    assert!(b.read(FLEET).unwrap().contains("targets = [\"ctl-linux\", \"vps-b\"]"));
}

#[test]
fn skill_and_doctor_mention_extension() {
    let b = Sandbox::new();
    let plain = b.hf(&["--skill"]).stdout;
    setup(&b, CLAIMS);
    let text = b.hf(&["--skill"]).stdout;
    let row = text.find("| 示例 | `hb hello`").expect("表格行");
    let rule = text.find("- 示例扩展：无需确认").expect("规则");
    assert!(text.find("## 各领域入口").unwrap() < row && row < text.find("## 必须先征得用户同意的操作").unwrap());
    assert!(rule > text.find("## 必须先征得用户同意的操作").unwrap() && rule < text.find("## 常见问题").unwrap());
    // 命令排在内置命令之后。
    let command = text.find("- `hb hello`：示例扩展的问候\n  - `greet`：向每个名字问候一次\n").expect("命令速查");
    assert!(!text[command + 1..].contains("\n- `hb "), "{text}");
    let rest: String = text.lines().filter(|l| !l.starts_with("| 示例 |") && !l.starts_with("- 示例扩展") && !l.contains("示例扩展的问候") && !l.starts_with("  - `greet`")).map(|l| format!("{l}\n")).collect();
    assert_eq!(rest, plain);
    let out = b.hf(&["doctor"]);
    has(&out, out.code, &[&format!("扩展 hello {}", env!("CARGO_PKG_VERSION"))]);
}

// ---- 守护进程 ----

/// 非控制端的守护进程，结束时收走。
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon(b: &Sandbox) -> Daemon {
    let log = fs::File::create(b.root.join("daemon.log")).unwrap();
    let mut c = b.command(&crate::harness::hf_bin(), &["daemon"], &[]);
    c.stdin(std::process::Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
    Daemon(c.spawn().unwrap())
}

fn alive(pid: &str) -> bool {
    crate::harness::running(pid.trim().parse().unwrap())
}

#[test]
fn daemon_runs_ticks_and_services() {
    let b = installed();
    // 只跑桥接部分，不触发控制端的定时任务。
    b.write("config/node.toml", "name = \"ctl-linux\"\ncontroller = false\n");
    let d = daemon(&b);
    let log = || b.read("daemon.log").unwrap_or_default();
    assert!(poll(20.0, || state(&b, "beats").is_some() && state(&b, "echo.pid").is_some()), "{}", log());
    assert!(poll(10.0, || log().contains("扩展 hello beat：第 1 次问候")), "{}", log());
    // 服务与成功的任务，标准错误都逐行原样进入日志。
    assert!(log().lines().any(|l| l == "问候名单已更新"), "{}", log());
    assert!(poll(10.0, || log().lines().any(|l| l == "问候服务已就绪")), "{}", log());
    let pid = state(&b, "echo.pid").unwrap();
    assert!(alive(&pid));
    // 服务异常退出后重启。
    unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    assert!(poll(20.0, || state(&b, "echo.pid").is_some_and(|p| p != pid && alive(&p))), "{}", log());
    // 撤销登记后停掉。
    let pid = state(&b, "echo.pid").unwrap();
    let text = b.read(FLEET).unwrap();
    revoke(&b);
    assert!(poll(20.0, || !alive(&pid)), "{}", log());
    // 守护进程被直接杀死时，服务靠标准输入关闭退出，不留孤儿进程。
    b.write(FLEET, &text);
    assert!(poll(20.0, || state(&b, "echo.pid").is_some_and(|p| p != pid && alive(&p))), "{}", log());
    let pid = state(&b, "echo.pid").unwrap();
    drop(d);
    assert!(poll(15.0, || !alive(&pid)));
}

#[test]
fn tick_skips_when_another_copy_runs() {
    let b = installed();
    let run = |tick: &str| {
        b.run_bin(b.root.join(EXT_DIR).join("hb-x-hello").to_str().unwrap(), &["tick", tick], None, &[("HB_EXT_NAME", "hello")], Duration::from_secs(20))
    };
    has(&run("beat"), 0, &["第 1 次问候"]);
    let lock = hf_ext_sdk::lock::FileLock::try_acquire(&b.state.join("ext/hello-beat.lock")).unwrap().expect("锁应当空闲");
    assert_eq!(run("beat").stdout, "");
    drop(lock);
    // 并行测试此刻若正在启动子进程，新进程在 exec 之前还带着这把锁的描述符，锁会晚一点才真正放开。
    let mut out = run("beat");
    for _ in 0..50 {
        if !out.stdout.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        out = run("beat");
    }
    has(&out, 0, &["第 2 次问候"]);
}

// ---- 看板 ----

fn board_sandbox() -> Board {
    let board = Board::new();
    setup(&board.b, CLAIMS);
    board
}

/// 看板启动的扩展进程。
fn ext_pids(p: &Pty) -> Vec<u32> {
    crate::harness::processes().into_iter().filter(|x| x.parent == p.pid() && x.name == "hb-x-hello").map(|x| x.pid).collect()
}

const PAGE: &str = "后台写入";

#[test]
fn board_tab_round_trip() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "overview"], &[("HERDR_ENV", "1")]);
    p.wait("总览");
    // 新分组排在现有分组之后，从总览反向绕过去就是它。
    assert!(p.find("示例").unwrap().0 > p.find("SSH").unwrap().0);
    p.key("shift+tab");
    let text = p.wait(PAGE);
    assert!(text.contains("你好，vps-east") && text.contains("SSH") && text.contains("herdr-bevy — hb"), "外框与内置页签相同：{text}");
    let pid = ext_pids(&p);
    assert_eq!(pid.len(), 1);
    // 输入框。
    p.key("/");
    p.key("bob");
    p.key("enter");
    p.wait("你好，bob");
    // 拖选复制走同一份剪贴板逻辑。
    let (x, y) = p.find("你好，vps-east").unwrap();
    p.drag((x, y), (x + 13, y), true);
    assert_eq!(wait_osc(&p, 1, 5.0).last().map(String::as_str), Some("你好，vps-east"));
    // 帮助页与内置页签上打开的相同：有本页按键，也有各页按键和常用命令。
    p.key("?");
    let text = p.wait("当前页");
    assert!(text.contains("↑↓ 选择  Enter 问候  Esc 返回") && text.contains("总览") && text.contains("Enter 去处理"), "{text}");
    p.key("end");
    p.wait("示例扩展的问候");
    p.key("escape");
    // Tab 绕回总览，再回来：仍是同一个进程，内容保留。
    p.key("tab");
    p.wait_for("回到内置页签", |t| !t.contains(PAGE), 10.0);
    p.key("shift+tab");
    let text = p.wait(PAGE);
    assert!(text.contains("你好，bob"), "{text}");
    assert_eq!(ext_pids(&p), pid);
    // 扩展跳到内置页签。
    p.key("m");
    p.wait_for("机器页", |t| !t.contains(PAGE), 10.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
    assert!(!alive(&pid[0].to_string()), "看板退出后扩展进程应结束");
}

#[test]
fn board_quits_from_extension_tab() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "greetings"], &[]);
    p.wait(PAGE);
    let pid = ext_pids(&p);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
    assert!(pid.len() == 1 && !alive(&pid[0].to_string()));
}

#[test]
fn board_recovers_after_extension_crash() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "hello"], &[]);
    p.wait(PAGE);
    p.key("X");
    let text = p.wait("异常结束");
    assert!(text.contains("退出码 3") && text.contains("示例扩展按 X 模拟崩溃") && text.contains("Enter 重试"), "{text}");
    p.key("enter");
    p.wait(PAGE);
    p.key("X");
    p.wait("异常结束");
    p.key("tab");
    p.wait_for("切到别的页签", |t| !t.contains("异常结束"), 10.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn board_core_killed_leaves_no_extension() {
    let board = board_sandbox();
    let p = board.open(&["board", "--tab", "hello"], &[]);
    p.wait(PAGE);
    let pid = ext_pids(&p);
    unsafe { libc::kill(p.pid() as i32, libc::SIGKILL) };
    assert!(poll(5.0, || !alive(&pid[0].to_string())), "核心崩溃时扩展据控制通道关闭退出");
}

/// 忽略 SIGHUP 后，终端断开只能靠界面库自己发现；不能卡在读取里空转。
#[test]
fn board_exits_when_terminal_is_gone() {
    let board = board_sandbox();
    for (tab, text) in [("overview", "总览"), ("hello", PAGE)] {
        let mut env = board.b.env.clone();
        env.insert("TERM".into(), "xterm-256color".into());
        let bin = crate::harness::hf_bin();
        let mut p = Pty::spawn(&["/bin/sh", "-c", "trap '' HUP; exec \"$0\" board --tab \"$1\"", &bin, tab], &env, &board.b.home);
        p.wait(text);
        let mut pids = ext_pids(&p);
        assert_eq!(pids.len(), usize::from(tab == "hello"));
        p.hang_up();
        assert!(p.exited(10.0).is_some(), "{tab}：看板应退出");
        assert!(poll(5.0, || { pids.retain(|x| alive(&x.to_string())); pids.is_empty() }), "扩展应退出");
    }
}

#[test]
fn board_write_continues_after_leaving_tab() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "hello"], &[]);
    p.wait(PAGE);
    p.key_pause("w", 0.05);
    p.key_pause("m", 0.05);
    assert!(poll(0.8, || !p.text().contains("模拟崩溃")), "{}", p.text());
    assert_eq!(state(&board.b, "written"), None, "写入应在离开之后才完成");
    // 后台操作的结果由核心显示为通知。
    p.wait("后台写入完成");
    assert_eq!(state(&board.b, "written").as_deref(), Some("完成"));
}

#[test]
fn board_shows_revoked_extension_as_error() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "hello"], &[]);
    p.wait(PAGE);
    p.key("m");
    p.wait_for("机器页", |t| !t.contains(PAGE), 10.0);
    let pid = ext_pids(&p);
    revoke(&board.b);
    p.key("shift+tab");
    p.wait_for("上一个分组", |t| !t.contains(PAGE), 5.0);
    p.send(":", 0.3);
    p.key("escape");
    // 逐组往回走到示例。
    for _ in 0..12 {
        if p.text().contains("没有登记") {
            break;
        }
        p.key_pause("shift+tab", 0.5);
    }
    p.wait("没有登记");
    assert!(!alive(&pid[0].to_string()));
}

/// 轮询屏幕，返回从发出按键到出现文字的毫秒数。
fn measure(p: &mut Pty, key: &str, done: impl Fn(&str) -> bool) -> f64 {
    std::thread::sleep(Duration::from_millis(400));
    assert!(!done(&p.text()), "按键之前就已满足：{}", p.text());
    let start = Instant::now();
    p.key_pause(key, 0.0);
    while !done(&p.text()) {
        assert!(start.elapsed() < Duration::from_secs(10), "{}", p.text());
        std::thread::sleep(Duration::from_millis(1));
    }
    start.elapsed().as_secs_f64() * 1000.0
}

/// 切换延迟。只打印数字；首次超过 150 毫秒时应实现后台预启动，这里用宽得多的上限防止退化。
#[test]
fn board_switch_latency() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "overview"], &[]);
    p.wait("总览");
    let first = measure(&mut p, "shift+tab", |t| t.contains(PAGE) && t.contains("你好，vps-east"));
    let back = measure(&mut p, "tab", |t| !t.contains(PAGE) && t.contains("Enter 去处理"));
    let mut again = Vec::new();
    for _ in 0..5 {
        again.push(measure(&mut p, "shift+tab", |t| t.contains(PAGE) && t.contains("你好，vps-east")));
            measure(&mut p, "tab", |t| !t.contains(PAGE) && t.contains("Enter 去处理"));
        }
    let again = again.iter().sum::<f64>() / again.len() as f64;
    println!("页签切换延迟：内置→扩展 首次 {first:.0} 毫秒，再次平均 {again:.0} 毫秒；扩展→内置 {back:.0} 毫秒");
    assert!(first < 1500.0 && again < 1000.0 && back < 1000.0);
}

#[test]
fn role_change_runs_extension_handler() {
    let b = installed();
    b.write("config/fleet/roles.d/hello.toml", ROLE);
    let out = b.hf(&["role", "change", "ctl-linux", "--add", "greeter", "--apply", "--confirm"]);
    has(&out, 0, &["▶ 安装 问候服务", "在 ctl-linux 上安装问候服务（组件 greeter-unit）", "完成，声明已更新"]);
    assert_eq!(state(&b, "greeter-ctl-linux").as_deref(), Some("greeter-unit"));
    assert!(b.read(FLEET).unwrap().contains("\"greeter\""));
    let out = b.hf(&["role", "change", "ctl-linux", "--remove", "greeter", "--apply", "--confirm"]);
    has(&out, 0, &["停用 ctl-linux 上的问候服务"]);
    assert_eq!(state(&b, "greeter-ctl-linux"), None);
}

#[test]
fn residue_uses_extension_inventory() {
    let b = installed();
    let v = b.hf(&["role", "residue", "ctl-linux", "--json", "--all"]);
    assert!(v.stdout.contains("path:/opt/hello"), "{v:?}");
    append(&b, FLEET, "[hello]\nfail = [\"inventory\"]");
    let v = b.hf(&["role", "residue", "ctl-linux", "--json", "--all"]);
    assert!(!v.stdout.contains("path:/opt/hello") && v.stdout.contains("inventory 失败：按配置模拟失败"), "{v:?}");
}

/// 按配置的前缀统计 rootless Podman；前缀不是普通名字时当作没有配置。
#[test]
fn residue_counts_podman_by_configured_prefix() {
    let b = installed();
    b.write("bin/id", "#!/bin/sh\ncase $1 in -un) echo alice;; -u) echo 1000;; *) exec /usr/bin/id \"$@\";; esac\n");
    b.write("bin/podman", "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/../podman.log\"\ncase \"$2\" in ps) printf 'running\\nrunning\\nexited\\n';; volume) echo app-data;; esac\n");
    let run = || b.hf(&["role", "residue", "ctl-linux", "--json", "--all"]);
    append(&b, FLEET, "[residue.inventory.ctl-linux]\npodman_prefix = \"app-\"");
    let v = run();
    let log = b.read("podman.log").unwrap_or_default();
    assert!(v.stdout.contains("podman:app-*"), "{v:?}");
    assert_eq!(log.matches("name=^app-").count(), 2, "{log}");
    b.write("podman.log", "");
    let text = b.read(FLEET).unwrap().replace("\"app-\"", "\"app-.*|x\"");
    b.write(FLEET, &text);
    let v = run();
    assert!(!v.stdout.contains("podman:"), "{v:?}");
    assert_eq!(b.read("podman.log").as_deref(), Some(""));
}

#[test]
fn board_shows_overview_and_device_rows() {
    let board = board_sandbox();
    let mut p = board.open(&["board", "--tab", "overview"], &[]);
    p.wait("示例扩展已启用");
    drop(p);
    p = board.open(&["board", "--tab", "machines"], &[]);
    p.wait("📱 平板  未登记 SSH  无订阅  在线");
    p.key("q");
    p.exited(10.0);
}

#[test]
fn board_role_change_waits_for_extension() {
    let board = board_sandbox();
    board.b.write("config/fleet/roles.d/hello.toml", ROLE);
    append(&board.b, FLEET, "[hello]\nbusy = [\"ctl-linux\", \"mac-arm\", \"box-mnt\", \"vps-a\"]");
    let mut p = board.open(&["board", "--tab", "roles-matrix"], &[]);
    p.wait("变更角色");
    let at = p.find("mac ").unwrap_or_else(|| panic!("{}", p.text()));
    p.click(at);
    p.key("enter");
    p.wait("变更角色：");
    // 找到 greeter 行并勾选。
    for _ in 0..60 {
        let (_, y) = p.find("greeter").unwrap_or((0, 0));
        if y > 0 && p.reversed_text(y).contains("greeter") {
            break;
        }
        p.key_pause("down", 0.08);
    }
    p.key("space");
    p.wait("问候服务正在使用中");
    p.wait("存在阻止项，不能执行");
}

/// rcvw_clash 用例里的沙盒：假的 age、订阅缓存与 [clash_compose]，再装上示例扩展。
fn clash_sandbox(title: &str) -> (Sandbox, Value) {
    let data = crate::cases::load("rcvw_clash");
    let case = data["cases"].as_array().unwrap().iter().find(|c| c["title"] == title).unwrap().clone();
    let b = Sandbox::new();
    crate::cases::prepare(&b, &data, &case["files"]);
    setup(&b, CLAIMS);
    (b, case)
}

#[test]
fn subscription_nodes_come_from_extension() {
    let (b, _) = clash_sandbox("compose 别名与写文件");
    let out = b.hf(&["clash", "compose", "mac", "--write", "~/out/c.yaml"]);
    let text = b.read("home/out/c.yaml").unwrap_or_else(|| panic!("{out:?}"));
    assert!(text.contains("示例节点") && text.contains("192.0.2.10"), "{text}");
    let (b, _) = clash_sandbox("compose 核对通过与流量取整");
    has(&b.hf(&["clash", "publish", "ctl-linux", "--url"]), 0, &["已发布：https://example.com/hello/ctl-linux"]);
    // 扩展失败时操作失败，不退回内置实现。
    append(&b, FLEET, "[hello]\nfail = [\"subscription\"]");
    has(&b.hf(&["clash", "publish", "ctl-linux"]), 1, &["subscription 失败：按配置模拟失败"]);
}

#[test]
fn isolated_node_gets_only_its_own_section() {
    let (b, _) = clash_sandbox("compose 别名与写文件");
    let text = b.read(FLEET).unwrap();
    assert!(text.contains("[nodes.mac-arm]"), "{text}");
    b.write(FLEET, &text.replacen("[nodes.mac-arm]", "[nodes.mac-arm]\nsecret_recipient = \"age1fakemac\"", 1));
    let age = b.bin.join("age");
    let put = |data: &Value| {
        let sealed = b.run_bin(age.to_str().unwrap(), &["-a", "-r", "x"], Some(&data.to_string()), &[], Duration::from_secs(10));
        b.write("config/fleet/secrets.age", &sealed.stdout);
    };
    let section = json!({"version": 1, "nodes": {"mac-arm": {"token": "mine"}, "ctl-linux": {"token": "other"}}});
    put(&json!({"hello-keys": section, "unrelated": "shared"}));
    let out = b.run(&["secret", "set", "x"], Some("y"), &[]);
    has(&out, 0, &[]);
    let own = b.read("config/fleet/node-secrets/mac-arm.age").unwrap();
    assert!(own.contains("mine") && !own.contains("other") && !own.contains("shared"), "{own}");
    // 结构不符时停止写入，什么都不改。
    put(&json!({"hello-keys": {"mac-arm": "mine"}}));
    let before = b.read("config/fleet/secrets.age");
    has(&b.run(&["secret", "set", "x"], Some("y"), &[]), 1, &["hello-keys", "已停止写入"]);
    assert_eq!((b.read("config/fleet/secrets.age"), b.read("config/fleet/node-secrets/mac-arm.age").unwrap()), (before, own));
}

#[test]
fn daemon_patrol_asks_extension_and_stops_on_bad_overlay() {
    let b = installed();
    let tick = |b: &Sandbox| b.run(&["daemon"], None, &[("HB_DAEMON_TICK", "patrol")]);
    append(&b, FLEET, "[patrol]\nenabled = true");
    b.write("config/fleet/roles.d/a.toml", "[roles.member]\nsummary = \"x\"\n");
    has(&tick(&b), 0, &["角色巡检失败：roles.d/a.toml 第 1 行"]);
    assert_eq!(b.read("state/patrol.json"), None, "角色不全时不能得出结论");
    fs::remove_file(b.root.join("config/fleet/roles.d/a.toml")).unwrap();
    has(&tick(&b), 0, &["，问候 告警 1 项，问候 自动维护 1 项"]);
    let v: Value = serde_json::from_str(&b.read("state/patrol.json").unwrap()).unwrap();
    assert_eq!((v["alerts"].as_array().unwrap().len(), v["alerts"][0]["source"].as_str(), v["alerts"][0]["tab"].as_str()), (1, Some("hello"), Some("hello")));
    // 扩展附加的状态写进快照，核心自己的键不受影响。
    assert!(v["hello"].is_string() && v["summary"].is_object(), "{v}");
}

// ---- 防火墙扩展点 ----

/// 部署脚本用的函数库：按 `--has` 的回答决定调用、提示人工处理还是中止。
#[test]
fn firewall_library_follows_probe_result() {
    let b = Sandbox::new();
    // 按 HB_TEST_HAS 回答探测，其余调用原样打印参数并以 HB_TEST_CODE 退出。
    b.write(
        "bin/fake-hf",
        "#!/bin/sh\nif [ \"$2\" = --has ]; then for p in $HB_TEST_HAS; do [ \"${p%%=*}\" = \"$3\" ] && exit \"${p#*=}\"; done; exit 1; fi\necho \"调用 $*\"; exit \"${HB_TEST_CODE:-0}\"\n",
    );
    let lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/firewall/firewall.sh");
    let script = format!("set -eu; . '{}'; hf_firewall_probe \"$1\"; echo 动手; hf_firewall 'TCP 1' web on 192.0.2.1 1 2", lib.display());
    let hf = b.bin.join("fake-hf").display().to_string();
    let run = |hf: &str, env: &[(&str, &str)]| b.run_bin("/bin/sh", &["-c", &script, "sh", hf], None, env, Duration::from_secs(20));
    let manual = "动手\n防火墙由人工维护，请确认已放行 TCP 1\n";

    let out = run(&hf, &[("HB_TEST_HAS", "firewall=0")]);
    assert_eq!((out.code, out.stdout.as_str()), (0, "动手\n调用 internal firewall web on 192.0.2.1 1 2\n"));
    // 扩展失败时部署失败；3 表示这台设备不归它管。
    assert_eq!(run(&hf, &[("HB_TEST_HAS", "firewall=0"), ("HB_TEST_CODE", "1")]).code, 1);
    let out = run(&hf, &[("HB_TEST_HAS", "firewall=0"), ("HB_TEST_CODE", "3")]);
    assert!(out.code == 0 && out.stdout.ends_with("请确认已放行 TCP 1\n"), "{out:?}");
    // 没有扩展、连 hb 都没有：人工维护。
    for hf in [hf.as_str(), ""] {
        let out = run(hf, &[]);
        assert_eq!((out.code, out.stdout.as_str()), (0, manual));
    }
    // 登记了但不可用，或控制端要求必须有：动手之前中止。
    let out = run(&hf, &[("HB_TEST_HAS", "firewall=4")]);
    assert!(out.code == 96 && out.stdout.is_empty() && out.stderr.contains("hf-ext-unavailable"), "{out:?}");
    let out = run(&hf, &[("HF_FIREWALL_REQUIRED", "1"), ("HF_FIREWALL_EXT", "wall")]);
    assert!(out.code == 96 && out.stdout.is_empty() && out.stderr.contains("hf-ext-unavailable wall\n"), "{out:?}");
    // 控制端给出的旧名字：新名字没有时才试；没有受管防火墙的旧设备仍由人工处理。
    let out = run(&hf, &[("HF_FIREWALL_NAMES", "firewall wall-old"), ("HF_FIREWALL_REQUIRED", "1"), ("HB_TEST_HAS", "wall-old=0")]);
    assert_eq!((out.code, out.stdout.as_str()), (0, manual));
}
