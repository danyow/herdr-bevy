//! 约定：fleet-config 配置格式、本机身份文件和状态文件。
//!
//! - 读：夹具 fleet.toml 覆盖常用段落，json_outputs 已验证能被正确解析；
//! - 写：依次执行会改配置的命令，最终 fleet.toml 必须与金样 golden/config 逐字节一致（注释、顺序、格式都保留），
//!   提交说明一致；node.toml、routes.json 等状态文件内容一致（golden/state）；
//! - 兼容：预先放入旧格式状态文件，命令必须能读懂。

use std::fs;
use std::process::Command;

use serde_json::{Value, json};

use crate::harness::{Sandbox, SubTests, golden_json, golden_text, scrub};

const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "contract"),
    ("GIT_AUTHOR_EMAIL", "contract@example.invalid"),
    ("GIT_COMMITTER_NAME", "contract"),
    ("GIT_COMMITTER_EMAIL", "contract@example.invalid"),
    ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"),
    ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
];

const STEPS: &[&[&str]] = &[
    &["config", "set", "nodes.mac-arm.yolo", "false"],
    &["config", "set", "defaults.extra_args", "[\"--x\"]"],
    &["config", "set", "nodes.vps-a.agents.codex.restore", "false"],
    &["config", "unset", "defaults.hc_wrap"],
    &["set", "box-mnt", "restore", "off"],
    &["set", "all", "hc_wrap", "inherit"],
    &["fleet", "rename", "mac-arm", "mac-2"],
];

fn git_init(b: &Sandbox) {
    let repo = b.config.join("fleet");
    for argv in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-qm", "夹具"]] {
        let out =
            Command::new("git").args(argv).current_dir(&repo).env_clear().envs(&b.env).envs(GIT_ENV.iter().copied()).output().unwrap();
        assert!(out.status.success(), "git {argv:?}：{}", String::from_utf8_lossy(&out.stderr));
    }
}

fn fleet_path(b: &Sandbox) -> std::path::PathBuf {
    b.config.join("fleet/fleet.toml")
}

/// SSH 宿主机的网页桌面识别独立端口，同端口或非数字的配置不生成入口。
#[test]
fn ssh_desktop_terminal_port() {
    let fleet = "[node_aliases]\nprivate = \"lab\"\n\n[ssh_hosts.private]\nuser = \"root\"\nplatform = \"linux\"\nform = \"vps\"\n\
roles = [\"desktop-tools\"]\n\n[ssh_hosts.private.services.dashboard]\nport = 8300\nterminal_port = 3002\n";
    let b = Sandbox::new();
    let path = fleet_path(&b);
    fs::write(&path, fleet).unwrap();
    let provider = b.hf(&["role", "show", "lab", "--json"]);
    assert_eq!(provider.code, 0, "{}", provider.stderr);
    assert_eq!(provider.stderr, "");
    assert!(provider.json()["effective"].as_array().unwrap().contains(&json!("desktop-tools")));
    let opened = b.hf(&["open", "--json"]);
    assert_eq!(opened.code, 0, "{}", opened.stderr);
    assert_eq!(opened.stderr, "");
    let items: Vec<(String, Value)> =
        opened.json().as_array().unwrap().iter().map(|r| (r["service"].as_str().unwrap().to_string(), r["port"].clone())).collect();
    let mut items = items;
    items.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(items, vec![("lab/dashboard".into(), json!(8300)), ("lab/dashboard-terminal".into(), json!(3002))]);
    let mut t = SubTests::default();
    for port in ["8300", "\"3002\""] {
        t.run(port, || {
            fs::write(&path, fleet.replace("terminal_port = 3002", &format!("terminal_port = {port}"))).unwrap();
            let opened = b.hf(&["open", "--json"]);
            assert_eq!(opened.code, 0, "{}", opened.stderr);
            assert!(opened.stderr.contains("terminal_port 只适用于网页服务"), "{}", opened.stderr);
            let data = opened.json();
            let services: Vec<&str> = data.as_array().unwrap().iter().map(|r| r["service"].as_str().unwrap()).collect();
            assert_eq!(services, ["lab/dashboard"]);
        });
    }
    t.finish();
}

#[test]
fn mutations_preserve_format() {
    let b = Sandbox::new();
    git_init(&b);
    let mut transcript = vec![];
    for argv in STEPS {
        let out = b.run(argv, None, GIT_ENV);
        let lines: Vec<String> = b.normalize(&out.stdout).lines().map(String::from).collect();
        transcript.push(json!({"argv": argv, "exit": out.code, "stdout": lines}));
    }
    let transcript = Value::Array(transcript);
    assert_eq!(transcript, golden_json("config/transcript.json", &transcript));
    let text = fs::read_to_string(fleet_path(&b)).unwrap();
    assert_eq!(text, golden_text("config/fleet.after.toml", &text));
    let log = Command::new("git").args(["log", "--format=%s"]).current_dir(b.config.join("fleet")).output().unwrap();
    assert!(log.status.success());
    let log = String::from_utf8(log.stdout).unwrap();
    assert_eq!(log, golden_text("config/git-log.txt", &log));
}

#[test]
fn config_show_is_verbatim() {
    let b = Sandbox::new();
    let out = b.hf(&["config", "show"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, fs::read_to_string(fleet_path(&b)).unwrap() + "\n");
}

/// config apply 生成、由 shell、ssh 和 Herdr 读取的文件。
const GENERATED: &[&str] = &[
    "config/shell.sh",
    "config/bin/hf-pane-shell",
    "home/.ssh/hf_config",
    "home/.ssh/config",
    "home/.bashrc",
    "home/.profile",
    "home/.config/herdr/config.toml",
];

#[test]
fn apply_outputs() {
    let b = Sandbox::new();
    let out = b.hf(&["config", "apply"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let files: serde_json::Map<String, Value> =
        GENERATED.iter().map(|rel| (rel.to_string(), b.read(rel).map(|t| Value::String(b.normalize(&t))).unwrap_or(Value::Null))).collect();
    let files = Value::Object(files);
    assert_eq!(files, golden_json("config/apply-files.json", &files));
}

#[test]
fn node_identity_file() {
    let b = Sandbox::new();
    let out = b.run(&["node", "--name", "other"], None, &[("HB_NODE", "")]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(fs::read_to_string(b.config.join("node.toml")).unwrap(), "name = \"other\"\ncontroller = true\n");
}

fn pinned(b: &Sandbox, node: &str) -> Value {
    let listed = b.hf(&["route", "ls", "--json"]).json();
    listed.as_array().unwrap().iter().rev().find(|r| r["node"] == node).map(|r| r["pinned"].clone()).unwrap()
}

#[test]
fn route_pin_state() {
    let b = Sandbox::new();
    let out = b.hf(&["route", "pin", "mac-arm", "ssh"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let state = scrub(&serde_json::from_str(&fs::read_to_string(b.state.join("routes.json")).unwrap()).unwrap());
    assert_eq!(state, golden_json("state/routes.pinned.json", &state));
    assert_eq!(pinned(&b, "mac-arm"), json!("ssh"));
    let out = b.hf(&["route", "unpin", "mac-arm"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(pinned(&b, "mac-arm"), Value::Null);
}

/// 守护进程写入的线路历史：预置后 route ls 必须按它选路。
#[test]
fn reads_seeded_route_history() {
    let b = Sandbox::new();
    let seeded = json!({"vps-a": {"current": "direct", "pinned": null, "checked": 1767225600.0,
        "history": {"direct": [null, null, null, null, null], "wg": [20.1, 21.0, 19.5]}}});
    fs::write(b.state.join("routes.json"), seeded.to_string()).unwrap();
    let listed = b.hf(&["route", "ls", "--json"]).json();
    let row = listed.as_array().unwrap().iter().find(|r| r["node"] == "vps-a").unwrap();
    let snapshot = json!({"current": row["current"], "routes": row["routes"]});
    assert_eq!(snapshot, golden_json("state/routes.seeded.result.json", &snapshot));
}
