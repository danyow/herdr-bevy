//! 约定：节点从发布仓库安装 hb。
//!
//! `hb fleet provision/upgrade <机器>/reinstall/add`、`hb latency prepare` 远端缺 hb、`hb role init` 的 provision 步骤
//! 让节点下载 `hf-<平台>` 与 `SHA256SUMS`、校验后执行 `hb upgrade`。这些用例只针对本次构建的 hb，
//! 用桩记录发往节点的脚本、下载与命令序列。
//!
//! - 发布仓库：沙盒里的 `release/` 目录，经 `HB_RELEASE_BASE=file://…` 指过去；资产 `hf-<平台>` 是假 hb，
//!   执行 `upgrade` 时把自己（或 `good-hf`）装到节点的 `~/.local/bin/hb`，其余子命令只记账。
//! - hc 桩：`exec --on <机器>` 以 `remote/<机器>` 为 HOME 在本机执行，记下机器与脚本；curl 桩记账后调用真正的 curl。
//! - `fleet add` 写入 fleet.toml 的格式记在快照 golden/snapshots/install_binary.json。
//! - 看板机器页的升级与添加机器。
//!
//! 桩与表驱动数据在 cases/install_binary.json。

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::fleet::{GIT_ENV, git, konst, load, put, strings};
use crate::harness::{Output, Sandbox, Snapshots, SubTests, argparse_neutral, hf_bin, testing_rust};
use crate::ptyscreen::Pty;

fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| load("install_binary"))
}

fn c(name: &str) -> String {
    konst(data(), name)
}

/// 只针对本次构建的 hb：用 HB_BIN 换成别的程序时跳过。
fn rust_only(name: &str) -> bool {
    if !testing_rust() {
        eprintln!("跳过 {name}：只针对 hb 自身");
        return false;
    }
    true
}

fn have(tool: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {tool}")]).output().is_ok_and(|o| o.status.success())
}

fn target() -> String {
    if cfg!(target_os = "macos") {
        return format!("{}-apple-darwin", std::env::consts::ARCH);
    }
    match std::env::consts::ARCH {
        "x86_64" | "amd64" => "x86_64-unknown-linux-musl".into(),
        "aarch64" | "arm64" => "aarch64-unknown-linux-musl".into(),
        other => other.into(),
    }
}

/// 沙盒里的发布仓库：latest/download/VERSION 指向的 download/v9.9.9 下有 hf-<平台>、SHA256SUMS。
fn release(b: &Sandbox, bad_sum: bool) {
    let t = target();
    let rel = format!("release/download/v9.9.9/hf-{t}");
    put(b, &rel, &c("RELEASE_HF"), true);
    let mut digest: String = Sha256::digest(fs::read(b.root.join(&rel)).unwrap()).iter().map(|x| format!("{x:02x}")).collect();
    if bad_sum {
        digest = "0".repeat(64);
    }
    put(b, "release/download/v9.9.9/SHA256SUMS", &format!("{digest}  hf-{t}\n{}  hf-other\n", "1".repeat(64)), false);
    crate::harness::sign_sums(&b.root.join("release/download/v9.9.9"));
    put(b, "release/latest/download/VERSION", "9.9.9\n", false);
}

fn world(b: &Sandbox, machines: Option<Value>) {
    put(b, "bin/hc", &c("HC"), true);
    put(b, "bin/curl", &c("CURL"), true);
    put(b, "bin/uv", &c("UV"), true);
    let machines = machines.unwrap_or_else(|| json!([{"name": "newbox", "state": "connected"}, {"name": "mac-arm", "state": "connected"}]));
    put(b, "machines.json", &json!({"machines": machines}).to_string(), false);
    release(b, false);
    init_repo(b);
}

fn init_repo(b: &Sandbox) {
    let repo = b.config.join("fleet");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "初始"]);
}

fn release_base(b: &Sandbox) -> String {
    format!("file://{}/release", b.root_str())
}

/// 运行被测程序（带固定 git 身份与沙盒发布仓库），输出已归一化。
fn run(b: &Sandbox, argv: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
    let base = release_base(b);
    let mut full: Vec<(&str, &str)> = GIT_ENV.to_vec();
    full.push(("HB_RELEASE_BASE", &base));
    full.push(("HB_RELEASE_KEY", crate::harness::release_key()));
    full.extend_from_slice(env);
    let out = b.run_bin(&hf_bin(), argv, Some(stdin), &full, Duration::from_secs(300));
    Output { code: out.code, stdout: b.normalize(&out.stdout), stderr: b.normalize(&out.stderr) }
}

fn read(b: &Sandbox, rel: &str) -> String {
    let p = b.root.join(rel);
    if p.is_file() { String::from_utf8_lossy(&fs::read(p).unwrap()).into_owned() } else { String::new() }
}

fn lines(b: &Sandbox, rel: &str) -> Vec<String> {
    read(b, rel).lines().map(String::from).collect()
}

fn has_line(text: &str, want: &str) -> bool {
    text.lines().any(|l| l == want)
}

/// 转发日志记下的命令路径。
fn forwarded(b: &Sandbox) -> Vec<String> {
    lines(b, "state/forward.jsonl")
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["cmd"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// 节点上 hb 收到的命令（去掉机器信息探测在安装前读版本的 --version）。
fn calls(b: &Sandbox, machine: &str) -> Vec<String> {
    let out = lines(b, &format!("remote/{machine}/hf-calls.log"));
    let first = out.iter().position(|c| c.starts_with("upgrade")).unwrap_or(out.len());
    let mut result: Vec<String> = out[..first].iter().filter(|c| *c != "--version").cloned().collect();
    // 安装之后的第二次机器信息探测也会读版本：只保留第一次。
    let mut seen = false;
    for c in &out[first..] {
        if c == "--version" {
            if seen {
                continue;
            }
            seen = true;
        }
        result.push(c.clone());
    }
    result
}

fn vs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

const INSTALL_STEP: &str = "安装或更新 hb 到";
const INSTALL_TAIL: &str = "（从发布仓库下载，验签并校验 SHA256 后执行 hb upgrade）";

/// 全新节点：下载并校验后由下载的 hb 执行 hb upgrade，再设置节点名、登记、首次接入配置。
#[test]
fn provision_fresh_node() {
    if !rust_only("provision_fresh_node") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    let r = run(&b, &["fleet", "provision", "newbox", "--tag", "lab"], "", &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let out = &r.stdout;
    let t = target();
    for expected in [
        format!("▶ {INSTALL_STEP} newbox{INSTALL_TAIL}"),
        format!("  下载 hf-{t} 与 SHA256SUMS（file://<SANDBOX>/release/latest/download）"),
        "  签名与 SHA256 校验通过，由下载的 hb 执行 hb upgrade".into(),
        "  hb 未安装 → 9.9.9".into(),
        "  hb 9.9.9".into(),
        format!("✔ {INSTALL_STEP} newbox{INSTALL_TAIL}"),
        "▶ 设置节点名 newbox".into(),
        "✔ 设置节点名 newbox".into(),
        "▶ 登记节点并分发配置".into(),
        "  已登记 newbox".into(),
        "✔ 配置已到达".into(),
        "全部完成".into(),
    ] {
        assert!(has_line(out, &expected), "缺少 {expected:?}：\n{out}");
    }
    assert!(Regex::new(r"  首次接入：已应用 [0-9a-f]{8}").unwrap().is_match(out), "{out}");
    assert!(!out.contains("wheel"), "{out}");
    assert!(!out.contains("uv"), "{out}");
    // 节点上的命令序列：下载的二进制执行 upgrade，之后由装好的 hb 确认版本、写登录环境、拉起守护进程。
    assert_eq!(
        calls(&b, "newbox"),
        vs(&["upgrade 9.9.9", "--version", "shell-path", "daemon ensure", "node --name newbox", "config receive"])
    );
    let downloads: Vec<String> =
        lines(&b, "curl.log").iter().map(|l| l.split_whitespace().last().unwrap_or_default().to_string()).collect();
    let root = b.root_str();
    assert_eq!(
        downloads,
        [
            format!("file://{root}/release/latest/download/VERSION"),
            format!("file://{root}/release/download/v9.9.9/hf-{t}"),
            format!("file://{root}/release/download/v9.9.9/SHA256SUMS"),
            format!("file://{root}/release/download/v9.9.9/SHA256SUMS.sig"),
        ]
    );
    assert!(!lines(&b, "uv.log").iter().any(|l| l.starts_with("uv tool")));
    // 发往节点的脚本：自己下载二进制，不经标准输入传安装包，也不调用 uv。
    let scripts = read(&b, "hc-scripts.log");
    assert!(!scripts.contains("base64"));
    assert!(!Regex::new(r#"hf_ver uv|"uv":"%s""#).unwrap().replace_all(&scripts, "").contains("uv"));
    assert!(scripts.contains("sha256sum -c want"));
    // 经标准输入传给节点的只有首次接入的配置 bundle（config receive）。
    let inputs = lines(&b, "hc.log")
        .iter()
        .filter(|l| l.contains("exec newbox"))
        .filter(|l| l.split_whitespace().last() == Some("input=yes"))
        .count();
    assert_eq!(inputs, 1);
    assert!(b.root.join("remote/newbox/.local/bin/hb").is_file());
    let fleet = read(&b, "config/fleet/fleet.toml");
    assert!(fleet.contains("[nodes.newbox]\nuser = "), "{fleet}");
    let platform = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    assert!(fleet.contains(&format!("platform = \"{platform}\"\ntags = [\"lab\"]\n")), "{fleet}");
    let log = Command::new("git").arg("-C").arg(b.config.join("fleet")).args(["log", "--format=%s"]).output().unwrap();
    assert!(String::from_utf8_lossy(&log.stdout).contains("接入节点 newbox"));
}

/// 校验和不符：不执行下载的文件，不登记节点，provision 停止。
#[test]
fn provision_bad_checksum() {
    if !rust_only("provision_bad_checksum") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    release(&b, true);
    let before = read(&b, "config/fleet/fleet.toml");
    let r = run(&b, &["fleet", "provision", "newbox"], "", &[]);
    assert_eq!(r.code, 1);
    assert!(has_line(&r.stdout, &format!("  hf-{} 与 SHA256SUMS 不符，已放弃安装", target())), "{}", r.stdout);
    assert!(has_line(&r.stdout, &format!("✘ {INSTALL_STEP} newbox{INSTALL_TAIL}（退出码 1）")), "{}", r.stdout);
    assert_eq!(r.stdout.lines().last(), Some("已停止：上一步失败"));
    assert_eq!(read(&b, "remote/newbox/hf-calls.log"), "");
    assert!(!b.root.join("remote/newbox/.local/bin/hb").exists());
    assert_eq!(read(&b, "config/fleet/fleet.toml"), before);
}

/// 发布仓库没有本平台的文件：下载失败即停止。
#[test]
fn provision_missing_release() {
    if !rust_only("provision_missing_release") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    fs::remove_file(b.root.join(format!("release/download/v9.9.9/hf-{}", target()))).unwrap();
    let r = run(&b, &["fleet", "provision", "newbox"], "", &[]);
    assert_eq!(r.code, 1);
    assert!(has_line(&r.stdout, &format!("  下载 hf-{} 或 SHA256SUMS 失败，已放弃安装", target())), "{}", r.stdout);
    assert_eq!(read(&b, "remote/newbox/hf-calls.log"), "");
}

/// 已装 hb 的节点：直接由它执行 hb upgrade，不再下载；已登记的机器沿用登记名。
#[test]
fn provision_rust_node() {
    if !rust_only("provision_rust_node") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    put(&b, "remote/mac-arm/.local/bin/hb", &c("RUST_NODE_HF"), true);
    put(&b, "remote/mac-arm/.config/hb/fleet/.git/HEAD", "ref: refs/heads/main\n", false);
    let r = run(&b, &["fleet", "provision", "mac-arm"], "", &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(has_line(&r.stdout, "  节点已有 hb，由它从发布仓库升级"), "{}", r.stdout);
    assert!(has_line(&r.stdout, "  已在舰队中：mac-arm"), "{}", r.stdout);
    assert_eq!(read(&b, "curl.log"), "");
    assert_eq!(
        calls(&b, "mac-arm"),
        vs(&["upgrade --probe", "upgrade", "--version", "shell-path", "daemon ensure", "node --name mac-arm"])
    );
}

/// fleet upgrade <机器>：没有 hb upgrade 可用的节点下载 hb 并执行 hb upgrade，然后应用配置。
#[test]
fn upgrade_python_node() {
    if !rust_only("upgrade_python_node") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    put(&b, "remote/mac-arm/.local/bin/hb", &c("PY_NODE_HF"), true);
    let r = run(&b, &["fleet", "upgrade", "mac-arm"], "", &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let steps: Vec<&str> = r.stdout.lines().filter(|l| l.starts_with(['▶', '✔', '✘'])).collect();
    assert_eq!(
        steps,
        [
            format!("▶ {INSTALL_STEP} mac-arm{INSTALL_TAIL}").as_str(),
            format!("✔ {INSTALL_STEP} mac-arm{INSTALL_TAIL}").as_str(),
            "▶ 应用配置",
            "✔ 应用配置"
        ]
    );
    assert_eq!(calls(&b, "mac-arm"), vs(&["upgrade --probe", "upgrade 9.9.9", "--version", "shell-path", "daemon ensure", "config apply"]));
    assert!(!lines(&b, "uv.log").iter().any(|l| l.starts_with("uv tool")));
}

/// fleet upgrade（全部节点）：本机与在线节点都用同一段安装脚本。
#[test]
fn fleet_upgrade_all() {
    if !rust_only("fleet_upgrade_all") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    put(&b, "remote/mac-arm/.local/bin/hb", &c("RUST_NODE_HF"), true);
    let r = run(&b, &["fleet", "upgrade"], "", &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.starts_with("本机: "), "{}", r.stdout);
    assert!(r.stdout.contains("mac-arm: 节点已有 hb，由它从发布仓库升级"), "{}", r.stdout);
    assert_eq!(calls(&b, "mac-arm"), vs(&["upgrade --probe", "upgrade", "--version", "shell-path", "daemon ensure"]));
    assert_eq!(lines(&b, "uv.log"), Vec::<String>::new());
}

#[test]
fn upgrade_offline() {
    if !rust_only("upgrade_offline") {
        return;
    }
    let b = Sandbox::new();
    world(&b, Some(json!([{"name": "mac-arm", "state": "disconnected"}])));
    let r = run(&b, &["fleet", "upgrade", "mac-arm"], "", &[]);
    assert_eq!(r.code, 1);
    assert_eq!(r.stdout, "✘ 无法访问 mac-arm：离线（hc 状态：disconnected）\n");
}

/// role init 的 provision 步骤（本机：跳过安装）。
#[test]
fn role_init_provision() {
    if !rust_only("role_init_provision") {
        return;
    }
    let b = Sandbox::new();
    world(&b, None);
    let r = run(&b, &["role", "init", "ctl-linux", "--apply"], "", &[]);
    assert!(!r.stdout.contains("打包"), "{}", r.stdout);
    assert!(has_line(&r.stdout, "本机的 hb 由 hb upgrade 管理，跳过"), "{}", r.stdout);
    assert!(has_line(&r.stdout, "本机已在舰队中"), "{}", r.stdout);
    assert!(!forwarded(&b).iter().any(|c| c == "role init"));
}

// ---- fleet add：fleet.toml 的写法记在快照里；之后读主机密钥失败 ----

#[test]
fn add() {
    let mut snap = Snapshots::open("install_binary");
    for case in data()["add_cases"].as_array().unwrap() {
        let b = Sandbox::new();
        let path = b.config.join("fleet/fleet.toml");
        if let Some(extra) = case["fleet"].as_str() {
            fs::write(&path, extra).unwrap();
        }
        let argv = strings(&case["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = b.run(&argv, None, &[]);
        let record =
            json!([out.code, b.normalize(&out.stdout), argparse_neutral(&b.normalize(&out.stderr)), fs::read_to_string(&path).unwrap()]);
        snap.check(&format!("fleet add {}", case["title"].as_str().unwrap()), record);
    }
    snap.finish();
}

// ---- fleet reinstall：核对指纹后重新接入（假 ssh 交出主机公钥并能登录）----

/// 生成主机密钥对（真正的 ssh-keygen），hostkey.pub 只留类型与公钥正文。
fn host_key(b: &Sandbox) {
    let key = b.root.join("hostkey");
    let out = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"]).arg(&key).output().unwrap();
    assert!(out.status.success(), "ssh-keygen：{}", String::from_utf8_lossy(&out.stderr));
    let pub_text = fs::read_to_string(b.root.join("hostkey.pub")).unwrap();
    let parts: Vec<&str> = pub_text.split_whitespace().collect();
    fs::write(b.root.join("hostkey.pub"), format!("{} {}", parts[0], parts[1])).unwrap();
}

fn reinstall_box() -> Option<Sandbox> {
    if !have("ssh-keygen") {
        eprintln!("跳过：需要 ssh-keygen");
        return None;
    }
    let b = Sandbox::new();
    world(&b, Some(json!([{"name": "newvps", "state": "connected"}])));
    put(&b, "bin/ssh", &c("SSH"), true);
    host_key(&b);
    Some(b)
}

#[test]
fn add_and_reinstall() {
    if !rust_only("add_and_reinstall") {
        return;
    }
    let Some(b) = reinstall_box() else { return };
    let r = run(&b, &["fleet", "add", "newvps", "--host", "203.0.113.5"], "yes\n", &[]);
    let all = format!("{}{}", r.stdout, r.stderr);
    assert!(has_line(&r.stdout, "newvps 的主机密钥指纹（请对照服务商控制台或 `ssh-keygen -lf /etc/ssh/ssh_host_*.pub` 核对）："), "{all}");
    assert!(r.stdout.lines().any(|l| l.starts_with("  SHA256:") && l.ends_with("(ED25519)")), "{all}");
    for expected in [
        "▶ 移除旧的 hc 连接 newvps".to_string(),
        "▶ 测试控制端能否登录".into(),
        "✔ 可以登录".into(),
        format!("▶ {INSTALL_STEP} newvps{INSTALL_TAIL}"),
        "  已在舰队中：newvps".into(),
        "✔ 配置已到达".into(),
        "全部完成".into(),
    ] {
        assert!(has_line(&r.stdout, &expected), "缺少 {expected:?}：\n{all}");
    }
    let fleet = read(&b, "config/fleet/fleet.toml");
    assert!(fleet.contains("[nodes.newvps]\nuser = \"root\"\ntags = []\nroutes = [\n"), "{fleet}");
    assert!(fleet.contains("host_keys = [\"ssh-ed25519 "), "{fleet}");
    assert!(lines(&b, "hc.log").iter().any(|l| l == "hc machine rm newvps"));
    assert_eq!(lines(&b, "remote/newvps/hf-calls.log")[..4], vs(&["upgrade 9.9.9", "--version", "shell-path", "daemon ensure"]));
}

#[test]
fn reinstall_cancel() {
    if !rust_only("reinstall_cancel") {
        return;
    }
    let Some(b) = reinstall_box() else { return };
    let fleet = read(&b, "config/fleet/fleet.toml")
        + "\n[nodes.newvps]\nuser = \"root\"\n\n[[nodes.newvps.routes]]\nname = \"direct\"\ntype = \"ssh\"\nhost = \"203.0.113.5\"\n";
    put(&b, "config/fleet/fleet.toml", &fleet, false);
    let r = run(&b, &["fleet", "reinstall", "newvps"], "no\n", &[]);
    assert_eq!(r.code, 1);
    assert_eq!(r.stdout.lines().last(), Some("指纹一致吗？输入 yes 确认：已取消"));
    assert_eq!(read(&b, "config/fleet/fleet.toml"), fleet);
    assert_eq!(read(&b, "remote/newvps/hf-calls.log"), "");
}

// ---- hb latency prepare：远端缺 hb 时在流程中安装 ----

/// 假 ssh（sh 脚本）：目标地址的主机名即设备名；off 拒绝连接，其余在 remote/<设备> 作为家目录
/// 执行命令行，记下设备、命令行与标准输入（latency-auth apply 的请求）。
const PREP_SSH: &str = r#"#!/bin/sh
host=; line=
for a in "$@"; do host=$line; line=$a; done
host=${host##*@}
input=$(mktemp "$FAKE_ROOT/ssh-stdin.XXXXXX")
if [ -t 0 ]; then : > "$input"; else cat > "$input"; fi
printf '%s %s <<%s\n' "$host" "$line" "$(cat "$input")" >> "$HOME/ssh-calls"
if [ "$host" = off ]; then
  rm -f "$input"
  echo "ssh: connect to host $host port 22: Connection refused" >&2
  exit 255
fi
home=$FAKE_ROOT/remote/$host
mkdir -p "$home"
env -i HOME="$home" PATH="$PATH" LANG=C.UTF-8 LC_ALL=C.UTF-8 TZ=UTC HB_NODE="$host" sh -c "$line" < "$input"
rc=$?
rm -f "$input"
exit $rc
"#;

#[test]
fn prepare_missing_hf() {
    if !rust_only("prepare_missing_hf") {
        return;
    }
    let b = Sandbox::new();
    let prep = &data()["prep"];
    put(&b, "config/fleet/fleet.toml", prep["fleet"].as_str().unwrap(), false);
    put(&b, "bin/ssh", PREP_SSH, true);
    // 远端的 hb 用被测程序自身，由它执行延迟协议。
    for (rel, content) in prep["remote_files"].as_object().unwrap() {
        put(&b, rel, &content.as_str().unwrap().replace("{ref}", &hf_bin()), rel.starts_with("bin/") || rel.contains("/.local/bin/"));
    }
    put(&b, "remote/src-a/.local/bin/hb", "#!/bin/sh\nexit 1\n", true);
    put(&b, "bin/curl", &c("CURL"), true);
    release(&b, false);
    // 装好后的 hb 交给被测程序执行延迟协议（守护进程与登录环境不在测试里改动）。
    put(&b, "good-hf", &format!("#!/bin/sh\ncase \"$1\" in daemon|shell-path) exit 0;; esac\nexec {} \"$@\"\n", hf_bin()), true);
    let root = b.root_str();
    let r = run(&b, &["latency", "prepare", "--source", "src-a"], "", &[("FAKE_ROOT", &root)]);
    let all = format!("{}{}", r.stdout, r.stderr);
    // off 离线、maint 维护中，所以退出码为 1；源设备在安装后就绪。
    assert_eq!(r.code, 1, "{all}");
    assert!(r.stdout.lines().last().unwrap_or_default().starts_with("源设备 1/1 就绪"), "{all}");
    assert!(has_line(&r.stdout, &format!("src-a：安装 hb{INSTALL_TAIL}")), "{all}");
    // normalize 把被测程序自身的版本号换成了 <VERSION>。
    let installed = Regex::new(r"^src-a：已安装 hb (\d+\.\d+\.\d+|<VERSION>)$").unwrap();
    assert!(r.stdout.lines().any(|l| installed.is_match(l)), "{all}");
    assert!(has_line(&r.stdout, "a：公钥已就绪"), "{all}");
    assert!(!forwarded(&b).iter().any(|c| c == "latency prepare"));
    let ssh_calls = read(&b, "home/ssh-calls");
    assert!(ssh_calls.contains("sha256sum -c want"));
    assert!(!ssh_calls.contains("uv tool install"));
    // 节点上的 hb upgrade 只带版本号。
    assert_eq!(lines(&b, "remote/src-a/hf-calls.log"), vs(&["upgrade 9.9.9"]));
}

// ---- hb upgrade：不需要 uv 或 Python ----

/// 发布仓库里放被测程序自身（latest 与 v<版本> 两处）。返回 HB_RELEASE_BASE。
fn self_release(b: &Sandbox, binary: &Path, version: &str) -> String {
    let base = b.root.join("release");
    let bytes = fs::read(binary).unwrap();
    let digest: String = Sha256::digest(&bytes).iter().map(|x| format!("{x:02x}")).collect();
    let t = target();
    for d in [base.join("latest/download"), base.join(format!("download/v{version}"))] {
        fs::create_dir_all(&d).unwrap();
        fs::copy(binary, d.join(format!("hf-{t}"))).unwrap();
        fs::write(d.join("SHA256SUMS"), format!("{digest}  hf-{t}\n")).unwrap();
        crate::harness::sign_sums(&d);
        fs::write(d.join("VERSION"), format!("{version}\n")).unwrap();
    }
    format!("file://{}", base.display())
}

fn binary_version(binary: &Path) -> String {
    let out = Command::new(binary).arg("--version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().last().unwrap().to_string()
}

#[test]
fn fresh_without_uv() {
    if !rust_only("fresh_without_uv") {
        return;
    }
    let binary = std::path::PathBuf::from(hf_bin());
    let version = binary_version(&binary);
    let b = Sandbox::new();
    put(&b, "bin/curl", &c("CURL"), true);
    fs::remove_file(b.bin.join("uv")).unwrap();
    let base = self_release(&b, &binary, &version);
    let env = [("HB_RELEASE_BASE", base.as_str()), ("HB_RELEASE_KEY", crate::harness::release_key()), ("HB_PY", "")];
    let r = b.run_bin(
        &hf_bin(),
        &["upgrade", "--no-restart"],
        None,
        &env,
        Duration::from_secs(120),
    );
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(has_line(&r.stdout, &format!("hb 未安装 → {version}")), "{}", r.stdout);
    assert!(!r.stdout.contains("Python 版"), "{}", r.stdout);
    assert!(b.home.join(".local/bin/hb").is_file());
}

/// 已有 hb 是无法执行 hb upgrade 的脚本，本机也没有 uv：直接换成下载的二进制。
#[test]
fn existing_without_hf_py() {
    if !rust_only("existing_without_hf_py") {
        return;
    }
    let binary = std::path::PathBuf::from(hf_bin());
    let version = binary_version(&binary);
    let b = Sandbox::new();
    put(&b, "bin/curl", &c("CURL"), true);
    fs::remove_file(b.bin.join("uv")).unwrap();
    put(&b, "home/.local/bin/hb", &c("PY_NODE_HF"), true);
    let base = self_release(&b, &binary, &version);
    let env = [("HB_RELEASE_BASE", base.as_str()), ("HB_RELEASE_KEY", crate::harness::release_key()), ("HB_PY", "")];
    let r = b.run_bin(&hf_bin(), &["upgrade", &version, "--no-restart"], None, &env, Duration::from_secs(120));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(fs::read(b.home.join(".local/bin/hb")).unwrap() == fs::read(&binary).unwrap(), "安装的 hb 与被测程序不同");
    assert_eq!(fs::read_to_string(b.home.join(".local/bin/hb.prev")).unwrap(), c("PY_NODE_HF"));
}

// ---- 看板机器页 ----

/// 机器页签的桩：记账的 hc、剪贴板工具、终端事件与 mac-arm 的机器信息。
fn machines_box() -> Sandbox {
    let board = &data()["board"];
    let b = Sandbox::new();
    put(&b, "bin/hc", board["MACHINES_HC"].as_str().unwrap(), true);
    put(&b, "bin/wl-copy", board["FAKE_WL_COPY"].as_str().unwrap(), true);
    put(&b, "state/events.json", &(board["MACHINES_EVENTS"].to_string() + "\n"), false);
    put(&b, "state/inv-mac-arm.json", &(board["MACHINES_INV"].to_string() + "\n"), false);
    b
}

/// 打开 `hb board --tab machines`，等树画好。
fn open_machines(b: &Sandbox, env: &[(&str, &str)]) -> Pty {
    let mut full = b.env.clone();
    full.insert("TERM".into(), "xterm-256color".into());
    full.insert("COLORTERM".into(), "truecolor".into());
    full.insert("HB_BOARD_RS".into(), "1".into());
    for (k, v) in env {
        full.insert(k.to_string(), v.to_string());
    }
    let bin = hf_bin();
    let p = Pty::spawn(&[&bin, "board", "--tab", "machines"], &full, &b.home);
    p.wait_timeout("vps  SSH  跳板", 30.0);
    p.wait_timeout("🟢 mac  跳板  1 个终端", 30.0);
    p.settle();
    std::thread::sleep(Duration::from_secs(1));
    p
}

/// 等 ops.log 满足条件，返回其内容（超时返回当时的内容）。
fn wait_ops(b: &Sandbox, timeout: u64, done: impl Fn(&str) -> bool) -> String {
    let ops = b.state.join("ops.log");
    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        let text = fs::read_to_string(&ops).unwrap_or_default();
        if done(&text) || Instant::now() > deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 看板机器页按 u 升级 mac-arm：确认页 Enter 执行，日志写入 ops.log，节点从发布仓库安装 hb。
#[test]
fn board_upgrade_remote() {
    if !rust_only("board_upgrade_remote") {
        return;
    }
    let b = machines_box();
    put(&b, "bin/hc", &c("BOARD_HC"), true);
    put(&b, "bin/curl", &c("CURL"), true);
    put(&b, "remote/mac-arm/.local/bin/hb", &c("PY_NODE_HF"), true);
    release(&b, false);
    let base = release_base(&b);
    let mut p = open_machines(&b, &[("HB_RELEASE_BASE", &base), ("HB_RELEASE_KEY", crate::harness::release_key())]);
    p.key("down");
    p.wait("跳板：默认（首跳 自动选路 · 出站 系统路由）");
    for _ in 0..4 {
        p.key("down");
    }
    p.wait("Darwin arm64  用户 alice");
    p.key("u");
    p.wait("升级 mac-arm");
    p.key("enter");
    let want = format!("✔ {INSTALL_STEP} mac-arm{INSTALL_TAIL}");
    let text = wait_ops(&b, 60, |t| t.contains("应用配置") && t.contains(&want));
    assert!(text.contains(&format!(" {want}\n")), "{text}");
    assert!(text.contains(&format!(" ▶ {INSTALL_STEP} mac-arm")), "{text}");
    assert!(text.contains("   签名与 SHA256 校验通过，由下载的 hb 执行 hb upgrade\n"), "{text}");
    assert!(!text.contains("wheel"), "{text}");
    // 日志先写“应用配置”再执行命令，机器繁忙时节点上的记录会晚一点出现。
    let deadline = Instant::now() + Duration::from_secs(30);
    while !lines(&b, "remote/mac-arm/hf-calls.log").iter().any(|l| l == "config apply") {
        assert!(Instant::now() < deadline, "节点没有收到 config apply");
        std::thread::sleep(Duration::from_millis(100));
    }
    // 看板的操作由本程序的子命令执行。
    assert_eq!(forwarded(&b), Vec::<String>::new());
    p.key("escape");
}

/// 看板按 A 添加机器（写入 fleet.toml），设置页预选“重装后重新接入”，应用后指纹确认转成看板确认，再由节点安装 hb。
#[test]
fn board_add_and_reconnect() {
    if !rust_only("board_add_and_reconnect") {
        return;
    }
    if !have("ssh-keygen") {
        eprintln!("跳过 board_add_and_reconnect：需要 ssh-keygen");
        return;
    }
    let b = machines_box();
    let hc = c("BOARD_HC").replace(
        r#"{"name": "stray", "state": "connected"}"#,
        r#"{"name": "stray", "state": "connected"}, {"name": "newvps", "state": "connected"}"#,
    );
    put(&b, "bin/hc", &hc, true);
    put(&b, "bin/curl", &c("CURL"), true);
    put(&b, "bin/ssh", &c("SSH"), true);
    release(&b, false);
    host_key(&b);
    init_repo(&b);
    let base = release_base(&b);
    let mut env: Vec<(&str, &str)> = GIT_ENV.to_vec();
    env.push(("HB_RELEASE_BASE", &base));
    env.push(("HB_RELEASE_KEY", crate::harness::release_key()));
    let mut p = open_machines(&b, &env);
    p.key("A");
    p.wait("添加新机器");
    p.send("newvps", 0.3);
    p.key("enter");
    p.send("203.0.113.5", 0.3);
    for _ in 0..4 {
        p.key("enter");
    }
    p.wait_timeout("核对主机指纹 → 连接", 20.0);
    let fleet = read(&b, "config/fleet/fleet.toml");
    assert!(
        fleet.contains(
            "[nodes.newvps]\nuser = \"root\"\ntags = []\nroutes = [\n    {name = \"direct\", type = \"ssh\", host = \"203.0.113.5\", port = 22},\n]\n"
        ),
        "{fleet}"
    );
    p.key("a");
    let text = p.wait_timeout("核对 newvps 的新主机指纹", 30.0);
    assert!(text.contains("指纹 SHA256:"), "{text}");
    p.key("enter");
    let log = wait_ops(&b, 120, |t| t.contains("可以关闭") || t.contains("已停止"));
    let mut t = SubTests::default();
    for want in [
        "[newvps] ▶ 移除旧的 hc 连接 newvps".to_string(),
        "[newvps] ✔ 可以登录".into(),
        format!("[newvps] ✔ {INSTALL_STEP} newvps{INSTALL_TAIL}"),
        "[newvps] ✔ 配置已到达".into(),
        "[newvps] 全部完成".into(),
    ] {
        t.run(&want.clone(), || assert!(log.contains(&want), "缺少 {want:?}：\n{log}"));
    }
    t.finish();
    assert!(read(&b, "config/fleet/fleet.toml").contains("host_keys = [\"ssh-ed25519 "));
    assert_eq!(calls(&b, "newvps")[..4], vs(&["upgrade 9.9.9", "--version", "shell-path", "daemon ensure"]));
}
