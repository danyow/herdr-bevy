//! 约定：hb fleet、join、promote、demote 的输出与文件。
//!
//! 除了默认的失败桩，还用会记账的 hc、herdr、tailscale 桩模拟一个舰队：
//! `hc machine ls` 读沙盒里的 machines.json，`hc exec --on <机器>` 以 remote/<机器> 为 HOME 在本机执行脚本，
//! 其余 hc、herdr 调用的参数逐行记入 hc.log 一并比较，以此核对远端命令序列。
//! 用例与桩在 cases/fleet.json；比较 stdout、stderr、退出码和沙盒内的文件，
//! 提交哈希、时间戳和随机生成的部署密钥不参与比较。期望值在 golden/snapshots/fleet.json
//! 。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Output, Sandbox, Snapshots, argparse_neutral, data_dir, fixture_dir, hf_bin};

/// 提交作者与时间固定，配置仓库的提交哈希因此稳定。
pub const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@x"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@x"),
    ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

/// 读取 cases/<名>.json（用例与桩常量）。
pub fn load(name: &str) -> Value {
    let path = data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// 本组用例共用的数据（cases/fleet.json）。
pub fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| load("fleet"))
}

/// 远端 hb 桩加上 `hb internal …`：交给被测 hb 执行。
/// 桩的内容会进快照，不写被测 hb 的绝对路径：向上找沙盒的 bin/.hf-under-test（见 [`link_hf`]）。
pub fn with_internal(stub: &str) -> String {
    let line = "\"internal \"*) d=$(cd \"$(dirname \"$0\")\" && pwd); while [ \"$d\" != / ] && [ ! -e \"$d/bin/.hf-under-test\" ]; do d=$(dirname \"$d\"); done; exec \"$d/bin/.hf-under-test\" \"$@\";;\n";
    stub.replacen("case \"$1 $2\" in\n", &format!("case \"$1 $2\" in\n{line}"), 1)
}

/// 沙盒 bin/.hf-under-test 指向被测 hb，供 [`with_internal`] 的桩调用。
pub fn link_hf(b: &Sandbox) {
    let link = b.root.join("bin/.hf-under-test");
    let _ = fs::remove_file(&link);
    std::os::unix::fs::symlink(crate::harness::hf_bin(), link).unwrap();
}

pub fn konst(data: &Value, name: &str) -> String {
    data["consts"][name].as_str().unwrap_or_else(|| panic!("缺少常量 {name}")).to_string()
}

/// 虚构舰队的 fleet.toml 原文。
pub fn fixture_text() -> String {
    fs::read_to_string(fixture_dir().join("config/fleet/fleet.toml")).unwrap()
}

/// 写入沙盒内文件（相对 root），按需设为可执行。
pub fn put(b: &Sandbox, rel: &str, text: &str, exec: bool) {
    let path = b.root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    crate::harness::set_mode(&path, if exec { 0o755 } else { 0o644 });
}

/// 在 `dir` 里运行 git（继承测试进程环境，另加固定作者与时间），失败时 panic。
pub fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).envs(GIT_ENV.iter().copied()).output().unwrap();
    assert!(out.status.success(), "git {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
}

pub fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// 记账桩 + hc 机器列表 + tailscale 设备 + Herdr 入口；mac-arm 远端装有 hb 与 Herdr。
pub fn fleet_world(b: &Sandbox) {
    b.gnu_sed();
    let d = data();
    put(b, "bin/hc", &konst(d, "HC"), true);
    put(b, "bin/herdr", &konst(d, "HERDR"), true);
    put(b, "bin/tailscale", &konst(d, "TAILSCALE"), true);
    put(b, "bin/ssh", &konst(d, "SSH"), true);
    put(b, "machines.json", &json!({"machines": d["json"]["MACHINES"]}).to_string(), false);
    put(b, "tailscale.json", &d["json"]["PEERS"].to_string(), false);
    put(b, "herdr-machines.json", &d["json"]["HERDR_PROFILES"].to_string(), false);
    put(
        b,
        "state/herdr-clients/win1/herdr.json",
        &json!([{"id": "c1", "label": "mac-arm", "target": "mac-arm.hf", "session": "default", "enabled": true}]).to_string(),
        false,
    );
    fs::create_dir_all(b.root.join("state/herdr-clients/broken")).unwrap();
    put(b, "state/herdr-nodes.json", &json!(["box-mnt", "gone"]).to_string(), false);
    put(b, "remote/mac-arm/.local/bin/hb", &konst(d, "REMOTE_HF"), true);
    put(b, "remote/mac-arm/.local/bin/herdr", &konst(d, "REMOTE_HERDR"), true);
    put(b, "remote/mac-arm/.config/hb/node.toml", "name = \"mac-arm\"\ncontroller = false\n", false);
    let text = fixture_text().replace(
        "roles = [\"workstation\"]\n",
        "roles = [\"workstation\"]\nherdr_sessions = [\"dev\", \"work\", \"default\", \"bad name\"]\n",
    );
    put(b, "config/fleet/fleet.toml", &(text + &konst(d, "EXTRA_NODES")), false);
}

/// 配置仓库建成 git 仓库并提交一次。
pub fn git_repo(b: &Sandbox) {
    let repo = b.config.join("fleet");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "初始"]);
}

/// 本机节点身份文件不带 controller（被控端）。
pub fn ctl_node_toml(b: &Sandbox) {
    put(b, "config/node.toml", "name = \"ctl-linux\"\n", false);
}

fn setup(b: &Sandbox, name: &str) {
    let d = data();
    match name {
        "fleet_world" => fleet_world(b),
        "git_repo" => git_repo(b),
        "ctl_node_toml" => ctl_node_toml(b),
        "no_herdr" => fs::remove_file(b.bin.join("herdr")).unwrap(),
        "no_control" => put(
            b,
            "config/fleet/fleet.toml",
            &fixture_text().replace(
                "roles = [\"controller\", \"workstation\", \"docker-host\"]\n",
                "roles = [\"controller\", \"workstation\", \"docker-host\"]\ncan_control = false\n",
            ),
            false,
        ),
        "rename_fleet" => put(b, "config/fleet/fleet.toml", &konst(d, "RENAME_FLEET"), false),
        "local_hf" => put(b, "home/.local/bin/hb", &konst(d, "REMOTE_HF"), true),
        _ => panic!("未知的准备步骤 {name}"),
    }
}

fn sh_out(cmd: &str) -> String {
    Command::new("sh").args(["-c", cmd]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

/// 本机的用户名、系统、架构、git 版本与主机名：机器信息探测与 ssh-keygen 的注释会带出它们。
/// git 按 hf_find 的顺序找，取到的才是探测脚本用的那个。
/// 快照要跨机器稳定，这些都换成占位符。
pub fn host_neutral(text: &str) -> String {
    static HOST: OnceLock<Vec<(String, String)>> = OnceLock::new();
    let pairs = HOST.get_or_init(|| {
        let mut pairs = vec![];
        for (key, cmd, mark) in
            [("user", "id -un", "<USER>"), ("os", "uname -s", "<OS>"), ("arch", "uname -m", "<ARCH>"), ("git", "PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:$PATH git --version", "<GIT>")]
        {
            let value = sh_out(cmd);
            if !value.is_empty() {
                pairs.push((format!("\"{key}\": \"{value}\""), format!("\"{key}\": \"{mark}\"")));
            }
        }
        let host = sh_out("hostname 2>/dev/null || uname -n");
        if !host.is_empty() {
            let comment = format!("hb@{host}");
            let hex: String = comment.bytes().map(|x| format!("{x:02x}")).collect();
            pairs.push((hex, "<HEX:hb@HOST>".into()));
            pairs.push((comment, "hb@<HOST>".into()));
        }
        pairs
    });
    let mut text = text.to_string();
    for (from, to) in pairs {
        text = text.replace(from.as_str(), to);
    }
    text
}

/// 抹掉提交哈希与时间戳，以及本机特有的值（见 [`host_neutral`]）。
pub fn scrub(text: &str) -> String {
    let text = host_neutral(text);
    static SHA: OnceLock<Regex> = OnceLock::new();
    static TS: OnceLock<Regex> = OnceLock::new();
    let text = SHA.get_or_init(|| Regex::new(r"\b[0-9a-f]{40}\b").unwrap()).replace_all(&text, "<SHA>");
    static AGO: OnceLock<Regex> = OnceLock::new();
    let text = TS.get_or_init(|| Regex::new(r#"(": )1[0-9]{9}(\.[0-9]+)?"#).unwrap()).replace_all(&text, "${1}<TS>");
    // 用例里的固定旧时间戳到现在的小时数随运行时刻增长（四位数以上即为固定的陈旧数据）。
    AGO.get_or_init(|| Regex::new(r"\b[0-9]{4,} 小时前").unwrap()).replace_all(&text, "<N> 小时前").into_owned()
}

/// 沙盒内全部文件（不含 bin/、.git 目录与转发日志）：相对路径 → 归一化后的内容；部署私钥只记 `<KEY>`。
pub fn snapshot(b: &Sandbox) -> BTreeMap<String, String> {
    static KEY: OnceLock<Regex> = OnceLock::new();
    let key = KEY.get_or_init(|| Regex::new(r"^home/\.ssh/hf-(config|github|source)-deploy").unwrap());
    let mut out = BTreeMap::new();
    let mut stack = vec![b.root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            // 不进入指向目录的符号链接。
            if meta.is_dir() {
                if e.file_name() != ".git" && rel != "bin" {
                    stack.push(p);
                }
                continue;
            }
            if !fs::metadata(&p).is_ok_and(|m| m.is_file()) || e.file_name() == "forward.jsonl" || bare_repo_internal(&rel) {
                continue;
            }
            let text = if key.is_match(&rel) {
                "<KEY>".to_string()
            } else {
                scrub(&b.normalize(&String::from_utf8_lossy(&fs::read(&p).unwrap_or_default())))
            };
            out.insert(rel, text);
        }
    }
    out
}

/// 测试自己建的裸仓库（如 origin.git）里随 git 版本和 zlib 变化的文件：钩子样例、对象、config 等。
/// git 按 hf_find 的顺序找，取到的才是探测脚本用的那个。
/// 快照要跨机器稳定，只保留 HEAD 与引用。
fn bare_repo_internal(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let Some(i) = parts[..parts.len() - 1].iter().position(|p| p.ends_with(".git") && *p != ".git") else { return false };
    let rest = &parts[i + 1..];
    !(rest == ["HEAD"] || rest == ["packed-refs"] || rest[0] == "refs")
}

/// 运行一次被测程序，返回 (退出码, stdout, stderr)，已归一化并抹掉哈希与时间戳。
pub fn run(b: &Sandbox, argv: &[String], env: &Value, stdin: Option<&str>) -> (i32, String, String) {
    let env: Vec<(String, String)> =
        env.as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()).unwrap_or_default();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
    let Output { code, stdout, stderr } = b.run_bin(&hf_bin(), &argv_ref, stdin, &env_ref, Duration::from_secs(120));
    (code, scrub(&b.normalize(&stdout)), scrub(&argparse_neutral(&b.normalize(&stderr))))
}

pub fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

/// 机器状态缓存 5 秒：机器慢时一次运行会跨过缓存期，多读几次 `hc machine ls`。
/// 去掉比快照多出来的这一行；其他差异原样保留。
fn drop_expired_reads(actual: &str, expected: &str) -> String {
    let mut want = expected.split_inclusive('\n').peekable();
    let mut out = String::new();
    for line in actual.split_inclusive('\n') {
        if want.peek() == Some(&line) {
            want.next();
        } else if line == "hc machine ls --json\n" {
            continue;
        }
        out.push_str(line);
    }
    out
}

/// 运行超过缓存期时，按快照去掉 hc.log 里多出来的机器列表读取。更新快照时不去掉，否则会照着旧快照漏记。
pub fn drop_slow_reads(snap: &Snapshots, title: &str, begun: std::time::Instant, files: &mut Value) {
    if std::env::var_os("HB_CONTRACT_UPDATE").is_none()
        && begun.elapsed().as_secs() >= 5
        && let Some(want) = snap.expected(title).and_then(|e| e[3]["hc.log"].as_str())
        && let Some(got) = files["hc.log"].as_str()
    {
        files["hc.log"] = json!(drop_expired_reads(got, want));
    }
}

#[test]
fn fleet() {
    assert!(have_git(), "需要 git");
    let mut snap = Snapshots::open("fleet");
    for case in data()["cases"].as_array().unwrap() {
        let b = Sandbox::new();
        for name in strings(&case["setup"]) {
            setup(&b, &name);
        }
        let title = case["title"].as_str().unwrap();
        let begun = std::time::Instant::now();
        let (code, stdout, stderr) = run(&b, &strings(&case["argv"]), &case["env"], None);
        let mut files = json!(snapshot(&b));
        drop_slow_reads(&snap, title, begun, &mut files);
        snap.check(title, json!([code, stdout, stderr, files]));
    }
    snap.finish();
}
