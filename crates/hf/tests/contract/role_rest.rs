//! 约定：hb role change/sync/init 的执行（--apply），以及有 SSH 授权策略时的 fleet trust、hostkey、
//! promote/demote <机器>、role retire/revoke 与 role set/add/rm。
//!
//! - 舰队场景（cases/role_rest.json）：沿用舰队写操作的记账桩（hc exec 以 remote/<机器> 为 HOME 在本机执行），
//!   远端 hb 换成认识 shell-path、daemon ensure、role hooks、skill、rules、backup push、promote/demote 的假程序，
//!   版本号与被测程序相同；curl 仍是立即失败的桩，安装脚本不会联网。
//! - 策略场景沿用 ssh_write 的世界（真实 ssh-keygen 签名的策略、真实 age、git 配置仓库、记账的 ssh、hc、docker），
//!   远端 hb 对 promote/demote/fleet sync 给出固定回复，其余交给被测程序（ssh receive）。
//! 全部操作只发生在沙盒里；期望值在 golden/snapshots/role_rest.json（舰队场景）与 role_rest_policy.json（策略场景）。
//!
//! 本模块的导出世界读写工具（[`apply`]、[`git_repo`]、[`misc_files`]、[`misc_run`]）也供 zero_role 使用。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, argparse_neutral, git_neutral, hf_bin, hf_version, run_command, testing_rust};
use crate::ssh::{Records, diff, exec, run_scenarios, walk, which, write_mode};
use crate::ssh_write::World;

// ---- 导出世界的读写 ----

pub fn load(name: &str) -> Value {
    let path = crate::harness::data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// 把导出的文件变化写进沙盒：files（文本里的 {version} 换成被测程序的版本号，或 base64 字节）连同权限位、
/// removed 删除、dirs 新建目录（带权限位的最后设置）。
pub fn apply(b: &Sandbox, d: &Value) {
    for (rel, f) in d["files"].as_object().unwrap() {
        let path = b.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data = match f.get("text") {
            Some(t) => t.as_str().unwrap().replace("{version}", &hf_version()).into_bytes(),
            None => base64::engine::general_purpose::STANDARD.decode(f["b64"].as_str().unwrap()).unwrap(),
        };
        // 只读文件可能已存在：先放开再写。
        if path.exists() {
            crate::harness::set_mode(&path, 0o644);
        }
        fs::write(&path, data).unwrap();
        crate::harness::set_mode(&path, f["mode"].as_u64().unwrap() as u32);
    }
    for rel in d["removed"].as_array().unwrap() {
        fs::remove_file(b.root.join(rel.as_str().unwrap())).unwrap();
    }
    for (rel, mode) in d["dirs"].as_object().unwrap() {
        let path = b.root.join(rel);
        fs::create_dir_all(&path).unwrap();
        if let Some(m) = mode.as_u64() {
            crate::harness::set_mode(&path, m as u32);
        }
    }
}

/// 舰队测试用的 git 环境：固定作者与时间，不读宿主的 git 配置。
pub const FLEET_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@x"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@x"),
    ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

/// 配置目录 fleet/ 建成 git 仓库并提交全部文件。
pub fn git_repo(b: &Sandbox) {
    for argv in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "初始"]] {
        let mut c = Command::new("git");
        c.arg("-C").arg(b.config.join("fleet")).args(argv).envs(FLEET_GIT_ENV.iter().copied());
        let out = run_command(&mut c, None, Duration::from_secs(60));
        assert_eq!(out.code, 0, "git {argv:?}：{}", out.stderr);
    }
}

/// 提交哈希与时间戳，以及随临时目录所在文件系统变化的 git 报错。
pub fn misc_scrub(text: &str) -> String {
    let text = git_neutral(text);
    static SHA: OnceLock<Regex> = OnceLock::new();
    static TS: OnceLock<Regex> = OnceLock::new();
    let text = SHA.get_or_init(|| Regex::new(r"\b[0-9a-f]{40}\b").unwrap()).replace_all(&text, "<SHA>");
    TS.get_or_init(|| Regex::new(r#"(": )1[0-9]{9}(\.[0-9]+)?"#).unwrap()).replace_all(&text, "${1}<TS>").into_owned()
}

/// 沙盒内全部文件（不含 bin/、.git、forward.jsonl），已归一化；部署私钥随机，只记 `<KEY>`；备份文件名里的时间戳抹平。
/// argv 是 role 子命令时，hc.log 去掉并行核对读取机器列表的行并按行排序（调用顺序不固定）。
pub fn misc_files(b: &Sandbox, argv: &[&str]) -> BTreeMap<String, String> {
    static KEY_FILE: OnceLock<Regex> = OnceLock::new();
    static BAK: OnceLock<Regex> = OnceLock::new();
    let key_file = KEY_FILE.get_or_init(|| Regex::new(r"^home/\.ssh/hf-(config|github|source)-deploy").unwrap());
    let bak = BAK.get_or_init(|| Regex::new(r"\.hf-[0-9]+\.bak$").unwrap());
    let skip = |rel: &Path| {
        let rel = rel.display().to_string();
        rel == "bin"
            || rel.starts_with("bin/")
            || format!("/{rel}/").contains("/.git/")
            || rel.ends_with("/forward.jsonl")
            || rel == "forward.jsonl"
    };
    let role = argv.first() == Some(&"role");
    let sorted = role || argv.contains(&"distribute") || argv.first() == Some(&"monitor");
    let mut out = BTreeMap::new();
    for (rel, data) in walk(&b.root, &["."], &skip) {
        let mut text =
            if key_file.is_match(&rel) { "<KEY>".to_string() } else { misc_scrub(&b.normalize(&String::from_utf8_lossy(&data))) };
        if rel == "hc.log" {
            let mut lines: Vec<&str> = text.split_inclusive('\n').filter(|l| !role || *l != "hc machine ls --json\n").collect();
            if sorted {
                lines.sort();
            }
            text = lines.concat();
        }
        out.insert(bak.replace(&rel, ".hf-<TS>.bak").into_owned(), text);
    }
    out
}

/// 运行一次并归一化输出：返回 [退出码, stdout, stderr]。
pub fn misc_run(b: &Sandbox, argv: &[&str], env: &[(&str, &str)], stdin: Option<&str>) -> (i32, String, String) {
    let r = exec(b, &hf_bin(), argv, stdin.map(str::as_bytes), env, Duration::from_secs(120));
    (r.code, misc_scrub(&b.normalize(&r.stdout)), misc_scrub(&argparse_neutral(&b.normalize(&r.stderr))))
}

/// 远端脚本在本机执行时会读主机名与机器架构（生成密钥的注释、下载的发布包等），换成固定值，快照不随宿主变化。
const HOSTNAME: &str = "#!/bin/sh\necho sandbox-host\n";
const UNAME: &str = "#!/bin/sh\ncase \"$*\" in -m) echo x86_64;; -s) echo Linux;; *) PATH=/usr/bin:/bin exec uname \"$@\";; esac\n";

/// 导出的世界 + 用例准备：写入世界与固定主机名、架构的桩，写入用例变化，需要时建配置仓库。
pub fn prepare(b: &Sandbox, world: &Value, case: &Value) {
    apply(b, world);
    b.gnu_sed();
    write_mode(&b.bin.join("hostname"), HOSTNAME, 0o755);
    write_mode(&b.bin.join("uname"), UNAME, 0o755);
    apply(b, &case["setup"]);
    if case["git"] == json!(true) {
        git_repo(b);
    }
}

pub fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

/// 舰队场景：init/sync/change 的执行。记录 [退出码, stdout, stderr, 相对运行前变化的文件]。
fn apply_cases() -> Vec<(String, Value)> {
    let data = load("role_rest");
    let mut records = Records::new("舰队");
    for case in data["cases"].as_array().unwrap() {
        let mut b = Sandbox::new();
        prepare(&b, &data["world"], case);
        if cfg!(target_os = "macos") {
            // macOS 的 sh 是 bash，没有 SHELL 时会填上运行者的登录 shell（zsh 不读 .profile）；固定成与 Linux 相同的 sh。
            b.env.insert("SHELL".into(), "/bin/sh".into());
        }
        let argv = strings(&case["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env: Vec<(String, String)> =
            case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().into())).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let before = misc_files(&b, &argv);
        let (code, out, err) = misc_run(&b, &argv, &env, case["stdin"].as_str());
        let files = diff(&before, &misc_files(&b, &argv));
        records.push(case["title"].as_str().unwrap(), json!([code, out, err, files]));
    }
    records.0
}

// ---- 策略场景 ----

/// 策略场景的远端 hb：提权、取消控制端与补全网格给出固定回复，其余（ssh receive 等）交给被测程序。
const POLICY_REMOTE_HF: &str = r#"#!/bin/sh
cfg="$HOME/.config/hb/node.toml"
case "$1 $2" in
"promote ") mkdir -p "$(dirname "$cfg")"; printf 'name = "%s"\ncontroller = true\n' "$HB_NODE" > "$cfg"; echo "已提权"; exit 0;;
"demote ") mkdir -p "$(dirname "$cfg")"; printf 'name = "%s"\ncontroller = false\n' "$HB_NODE" > "$cfg"; echo "已取消控制端"; exit 0;;
"fleet sync") echo "已添加 hc 机器 ctl-linux"; exit 0;;
esac
exec @REF@ "$@"
"#;

/// 读主机公钥的 ssh：只做密钥交换（PreferredAuthentications=none）时把固定的主机公钥写入临时 known_hosts，其余交给记账的 ssh。
const HOSTKEY_SSH: &str = r#"#!/bin/sh
root=$(dirname "$(dirname "$0")")
case " $* " in *PreferredAuthentications=none*)
  kh=; alias=
  for a in "$@"; do case "$a" in UserKnownHostsFile=*) kh=${a#UserKnownHostsFile=};; HostKeyAlias=*) alias=${a#HostKeyAlias=};; esac; done
  printf 'hostkey %s\n' "$alias" >> "$root/calls/hostkey.log"
  [ -n "$kh" ] && printf '%s %s\n' "$alias" "$(cat "$root/hostkeys/192.0.2.10")" > "$kh"
  echo "Permission denied (none)." >&2; exit 255;;
esac
exec "$root/bin/ssh-real" "$@"
"#;

/// 本机已接收 SSH 授权策略的世界：远端 mac-arm、spare 的 hb 换成 POLICY_REMOTE_HF，ssh 外面套一层读主机公钥的桩，
/// 声明了角色的设备补上形态，spare 改为工作站。
fn policy_world(scenario: &str) -> World {
    let mut w = World::new(scenario);
    let root = w.b.root.clone();
    let real = fs::canonicalize(hf_bin()).unwrap().display().to_string();
    for node in ["mac-arm", "spare"] {
        let target = root.join("remote").join(node).join(".local/bin/hb");
        fs::remove_file(&target).unwrap();
        write_mode(&target, &POLICY_REMOTE_HF.replace("@REF@", &real), 0o755);
    }
    fs::rename(w.b.bin.join("ssh"), w.b.bin.join("ssh-real")).unwrap();
    write_mode(&w.b.bin.join("ssh"), HOSTKEY_SSH, 0o755);
    w.fleet = w
        .fleet
        .replace("platform = \"linux\"\nroles", "platform = \"linux\"\nform = \"pc\"\nroles")
        .replace("platform = \"macos\"\nroles", "platform = \"macos\"\nform = \"pc\"\nroles")
        .replace("roles = [\"mobile\"]", "roles = [\"workstation\"]");
    let mut paths = vec![w.b.config.join("fleet/fleet.toml")];
    for e in fs::read_dir(root.join("remote")).unwrap().flatten() {
        let p = e.path().join("config/fleet/fleet.toml");
        if p.exists() {
            paths.push(p);
        }
    }
    for p in paths {
        fs::write(p, &w.fleet).unwrap();
    }
    w.git(&["commit", "-q", "-am", "补上形态"]);
    // 发布时 config apply 用真实 ssh-keygen 生成的 Deploy Key 每次不同，不比较；拉取时间抹平。
    w.skip_file = |rel| {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"\.ssh/hf-[a-z]+-deploy").unwrap()).is_match(rel)
    };
    w.file_scrub = |text| {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r#""(pulled|at)": (<TS>|[0-9]+)(\.[0-9]+)?"#).unwrap()).replace_all(text, "\"$1\": <TS>").into_owned()
    };
    w
}

fn operator_world(w: &World, active: bool) {
    w.operator(&w.policy(active, 5), true, true);
}

/// 本机是在线、守护进程在运行、窗格进入 hc 的控制端；mac-arm 实际也是控制端。
fn healthy(w: &World) {
    let home = &w.b.home;
    write_mode(&w.b.bin.join("pgrep"), "#!/bin/sh\nexit 0\n", 0o755);
    let shell = "[terminal]\ndefault_shell = \"/x/hf-pane-shell\"\n";
    write_mode(&home.join(".config/herdr/config.toml"), shell, 0o644);
    write_mode(&home.join(".config/hb/node.toml"), "name = \"ctl-linux\"\ncontroller = true\n", 0o644);
    let mac = w.b.root.join("remote/mac-arm");
    write_mode(&mac.join(".config/herdr/config.toml"), shell, 0o644);
    write_mode(&mac.join(".config/hb/node.toml"), "name = \"mac-arm\"\ncontroller = true\n", 0o644);
}

fn take(w: &mut World) -> Vec<(String, Value)> {
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn trust() -> Vec<(String, Value)> {
    let mut w = policy_world("trust");
    operator_world(&w, true);
    let saved = w.snapshot();
    w.compare("trust 运维端", &[&["fleet", "trust"], &["ssh", "status"]], &saved);
    w.restore(&saved);
    for name in ["ssh-signing", "ssh-signing.pub"] {
        fs::remove_file(w.b.config.join(name)).unwrap();
    }
    let s = w.snapshot();
    w.compare("trust 非运维端", &[&["fleet", "trust"]], &s);
    w.restore(&saved);
    fs::write(w.b.state.join("ssh-operations.json"), "{\"receipts\": []}").unwrap();
    let s = w.snapshot();
    w.compare_tb("trust 回执日志异常 转交", &[&["fleet", "trust"]], &s);
    take(&mut w)
}

fn promote() -> Vec<(String, Value)> {
    let mut w = policy_world("promote");
    operator_world(&w, true);
    let saved = w.snapshot();
    w.compare("promote 远端", &[&["fleet", "promote", "mac-arm"]], &saved);
    w.compare("demote 远端", &[&["fleet", "demote", "mac-arm"]], &saved);
    // 与“promote 远端”同一起点。
    w.compare("promote 草稿策略", &[&["fleet", "promote", "mac-arm"]], &saved);
    take(&mut w)
}

fn hostkey() -> Vec<(String, Value)> {
    let mut w = policy_world("hostkey");
    operator_world(&w, true);
    let saved = w.snapshot();
    w.compare_in("hostkey 纳管机器", &[&["fleet", "hostkey", "mac-arm"]], &saved, "yes\n");
    w.compare_in("hostkey 未纳管", &[&["fleet", "hostkey", "spare"]], &saved, "yes\n");
    w.compare_in("hostkey 取消", &[&["fleet", "hostkey", "mac-arm"]], &saved, "no\n");
    w.restore(&saved);
    // 不检查这一步的结果。
    exec(&w.b, &hf_bin(), &["ssh", "isolate", "mac", "--reason", "丢失", "--apply"], None, &[], Duration::from_secs(120));
    let s = w.snapshot();
    w.compare_in("hostkey 隔离中", &[&["fleet", "hostkey", "mac-arm"]], &s, "yes\n");
    take(&mut w)
}

fn roles() -> Vec<(String, Value)> {
    let mut w = policy_world("roles");
    operator_world(&w, true);
    let saved = w.snapshot();
    w.compare("role add 运维端", &[&["role", "add", "mac", "controller"], &["ssh", "status"]], &saved);
    w.compare("role set 无变化", &[&["role", "set", "mac-arm", "workstation"]], &saved);
    w.compare("role rm 未纳管", &[&["role", "rm", "spare", "workstation"]], &saved);
    w.compare("role rm 控制端", &[&["role", "rm", "ctl", "controller"]], &saved);
    w.restore(&saved);
    for name in ["ssh-signing", "ssh-signing.pub"] {
        fs::remove_file(w.b.config.join(name)).unwrap();
    }
    let s = w.snapshot();
    w.compare("role add 非运维端", &[&["role", "add", "mac", "controller"]], &s);
    w.restore(&saved);
    operator_world(&w, false);
    let s = w.snapshot();
    w.compare("role add 草稿策略", &[&["role", "add", "mac", "controller"]], &s);
    w.restore(&saved);
    fs::write(w.b.state.join("ssh-operations.json"), "{\"receipts\": []}").unwrap();
    // 写入角色后要同步 SSH 授权：回执日志结构异常时在写入之前报错退出。
    if testing_rust() {
        let before = w.files(&w.b.root);
        let r = exec(
            &w.b,
            &hf_bin(),
            &["role", "add", "mac", "controller"],
            None,
            &[("HB_PY", "/nonexistent/hb-py")],
            Duration::from_secs(120),
        );
        assert_eq!((r.code, r.stdout.as_str()), (1, ""));
        assert!(r.stderr.starts_with("hb: SSH 回执日志结构异常"), "{}", r.stderr);
        assert_eq!(w.files(&w.b.root), before);
    }
    take(&mut w)
}

fn operate() -> Vec<(String, Value)> {
    let mut w = policy_world("operate");
    operator_world(&w, true);
    healthy(&w);
    let saved = w.snapshot();
    w.compare("role revoke 执行", &[&["role", "revoke", "mac-arm", "--apply"]], &saved);
    // 收回角色后，它原来能登录的机器也要收到新策略，不能只更新它自己。
    w.compare("role rm 收回登录权限", &[&["role", "rm", "mac-arm", "workstation"], &["ssh", "sync"]], &saved);
    w.compare("role revoke 预览", &[&["role", "revoke", "mac-arm"]], &saved);
    w.compare("role retire 被阻止", &[&["role", "retire", "ctl-linux", "controller", "--apply"]], &saved);
    take(&mut w)
}

/// 舰队场景：期望值在 golden/snapshots/role_rest.json。
#[test]
fn role_rest() {
    assert!(which("git"), "需要 git");
    run_scenarios("role_rest", &[("舰队", apply_cases)]);
}

/// 策略场景另需 ssh-keygen 与 age（没有时跳过），单独一份快照 golden/snapshots/role_rest_policy.json。
#[test]
fn role_rest_policy() {
    if crate::ssh_write::skip() {
        return;
    }
    run_scenarios(
        "role_rest_policy",
        &[("trust", trust), ("promote", promote), ("hostkey", hostkey), ("roles", roles), ("operate", operate)],
    );
}

/// 临时控制端开关：开、重复开、关、重复关、离线，以及谁能操作。直接断言结果，不用快照。
#[test]
fn role_temp_switch() {
    if crate::ssh_write::skip() {
        return;
    }
    let mut w = policy_world("temp");
    // 离线设备也声明角色与形态，才能走到开关。
    w.fleet = w.fleet.replace("[nodes.down-node]\n", "[nodes.down-node]\nform = \"pc\"\nroles = [\"workstation\"]\n");
    fs::write(w.b.config.join("fleet/fleet.toml"), &w.fleet).unwrap();
    w.git(&["commit", "-q", "-am", "离线设备的角色"]);
    operator_world(&w, true);
    healthy(&w);
    fs::write(w.b.root.join("remote/mac-arm/.config/hb/node.toml"), "name = \"mac-arm\"\ncontroller = false\n").unwrap();
    let saved = w.snapshot();
    let run = |argv: &[&str]| {
        let r = exec(&w.b, &hf_bin(), argv, None, &[], Duration::from_secs(120));
        (r.code, format!("{}{}", r.stdout, r.stderr))
    };
    let config = || fs::read_to_string(w.b.config.join("fleet/fleet.toml")).unwrap();
    let node = || fs::read_to_string(w.b.root.join("remote/mac-arm/.config/hb/node.toml")).unwrap();
    let granted = |device: &str| {
        let doc: Value = serde_json::from_str(&fs::read_to_string(w.b.config.join("fleet/ssh-access.json")).unwrap()).unwrap();
        doc["policy"]["devices"][device]["roles"].to_string().contains("temp-controller")
    };
    let on = ["role", "temp", "on", "mac", "--reason", "主控重装", "--until", "主控恢复"];
    let on_apply = [&on[..], &["--apply"]].concat();

    // 预览与缺少说明都不改动任何文件。
    let before = config();
    let (code, out) = run(&on);
    assert!(code == 0 && out.contains("当前只是预览"), "{out}");
    let (code, out) = run(&["role", "temp", "on", "mac", "--apply"]);
    assert!(code == 1 && out.contains("--reason"), "{out}");
    let (code, out) = run(&["role", "temp", "on", "down-node", "--reason", "a", "--until", "b", "--apply"]);
    assert!(code == 1 && out.contains("连不上，没有做任何改动"), "{out}");
    let (code, out) = run(&["role", "temp", "off", "ctl", "--apply"]);
    assert!(code == 1 && out.contains("是长期控制端"), "{out}");
    assert_eq!(config(), before);

    // 打开，再打开一次只更新说明。
    let (_, out) = run(&on_apply);
    assert!(config().contains("\"temp-controller\"") && config().contains("主控重装") && config().contains("主控恢复"), "{out}");
    assert!(node().contains("controller = true"), "{out}");
    assert!(granted("mac-arm"), "{out}");
    let (code, out) = run(&["role", "temp", "ls"]);
    assert!(code == 0 && out.contains("已打开") && out.contains("主控重装"), "{out}");
    let (code, out) = run(&["role", "temp", "on", "mac", "--until", "下周", "--apply"]);
    assert!(code == 0 && out.contains("说明已更新"), "{out}");
    assert!(config().contains("主控重装") && config().contains("下周"));

    // 关闭后声明、说明、授权都收回；重复关闭没有副作用。
    let (_, out) = run(&["role", "temp", "off", "mac", "--apply"]);
    assert!(!config().contains("temp-controller") && !config().contains("主控重装"), "{out}");
    assert!(node().contains("controller = false"), "{out}");
    assert!(!granted("mac-arm") && out.contains("hb fleet trust 补发"), "{out}");
    let after = config();
    let (code, out) = run(&["role", "temp", "off", "mac", "--apply"]);
    assert!(code == 0 && out.contains("没有需要关闭的"), "{out}");
    assert_eq!(config(), after);

    // 离线设备：授权先收回，设备上的步骤如实报告未完成。
    w.restore(&saved);
    fs::write(w.b.config.join("fleet/fleet.toml"), w.fleet.replace("[nodes.down-node]\nform = \"pc\"\nroles = [\"workstation\"]", "[nodes.down-node]\nform = \"pc\"\nroles = [\"workstation\", \"temp-controller\"]")).unwrap();
    let (code, out) = run(&["role", "temp", "off", "down-node", "--apply"]);
    assert!(code == 1 && out.contains("没有全部完成") && out.contains("设备上还没有取消控制端"), "{out}");
    assert!(!config().contains("temp-controller"), "{out}");

    // 没有健康的长期控制端时不能关闭。
    w.restore(&saved);
    fs::write(w.b.config.join("fleet/fleet.toml"), w.fleet.replace("[nodes.down-node]\nform = \"pc\"\nroles = [\"workstation\"]", "[nodes.down-node]\nform = \"pc\"\nroles = [\"workstation\", \"temp-controller\"]")).unwrap();
    write_mode(&w.b.bin.join("pgrep"), "#!/bin/sh\nexit 1\n", 0o755);
    let (code, out) = run(&["role", "temp", "off", "down-node", "--apply"]);
    assert!(code == 1 && out.contains("没有其他已验证健康的长期控制端"), "{out}");
    assert!(config().contains("temp-controller"));

    // 本机是临时控制端：不能续期、不能打开别的机器，绕道 role add 与 fleet promote 也不行。
    w.restore(&saved);
    let temp = w.fleet.replace("roles = [\"controller\", \"workstation\", \"docker-host\"]", "roles = [\"temp-controller\", \"workstation\", \"docker-host\"]");
    assert_ne!(temp, w.fleet);
    fs::write(w.b.config.join("fleet/fleet.toml"), &temp).unwrap();
    for argv in [
        &["role", "temp", "on", "ctl", "--reason", "a", "--until", "b", "--apply"][..],
        &on_apply[..],
        &["role", "add", "mac", "temp-controller"],
        &["role", "set", "mac", "controller"],
        &["role", "change", "mac", "--add", "temp-controller", "--apply", "--confirm"],
        &["fleet", "promote", "mac-arm"],
    ] {
        let (code, out) = run(argv);
        assert!(code == 1 && out.contains("本机是临时控制端"), "{argv:?}：{out}");
    }
    assert_eq!(config(), temp);
    assert!(node().contains("controller = false"));
}
