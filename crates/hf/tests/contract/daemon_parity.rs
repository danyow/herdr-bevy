//! 约定：hb daemon ensure / restart。
//!
//! ensure 与 restart 会按 /proc 查找并结束本用户的 `hb daemon` 进程，所以每个场景都在 bwrap 新建的 PID 命名空间里运行
//! （只看得到场景自己的进程），宿主上真实的守护进程不受影响；同时用 tmpfs 盖住 /run，按场景决定 /run/systemd/system
//! 是否存在（有无 systemd）。没有可用的 bwrap 时跳过。
//!
//! 沙盒里的 hb 是假的守护进程（sh）：记下启动（及是否带 hc 作用域）和收到的 SIGTERM，可设成不理 SIGTERM 或立即退出；
//! supervisor 模拟容器入口，守护进程退出后再拉起。systemctl 记下参数，可设成失败。
//! 用例与这些桩在 cases/daemon_parity.json；比较 stdout、stderr（抹平日志时间）、退出码、
//! home 下的记录和 daemon.out，期望值在 golden/snapshots/daemon.json。

use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::daemon_fakes::{bwrap, file_pairs, load};
use crate::harness::{Sandbox, Snapshots, argparse_neutral, hf_bin, run_command};

/// 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
fn traceback_line(stderr: &str) -> String {
    if !stderr.starts_with("Traceback") {
        return stderr.to_string();
    }
    let last = stderr.trim().lines().last().unwrap_or_default();
    format!("hb: {}\n", last.split_once(": ").map_or("", |(_, b)| b))
}

fn log_time(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} ").unwrap()).replace_all(text, "<时间> ").into_owned()
}

fn run(bwrap: &str, b: &Sandbox, run_sh: &str, case: &Value) -> Value {
    let script = b.write("run.sh", run_sh);
    let mut argv: Vec<String> =
        ["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--tmpfs", "/run", "--die-with-parent"].map(String::from).to_vec();
    if case["systemd"].as_bool().unwrap() {
        argv.extend(["--dir".into(), "/run/systemd/system".into()]);
    }
    argv.extend(["/bin/sh".into(), script.display().to_string(), hf_bin()]);
    argv.extend(case["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()));
    let mut c = Command::new(bwrap);
    c.args(&argv).env_clear().envs(&b.env).env("BOX_BIN", b.bin.display().to_string()).current_dir(&b.home);
    for (k, v) in case["env"].as_object().unwrap() {
        c.env(k, v.as_str().unwrap());
    }
    let out = run_command(&mut c, None, Duration::from_secs(120));
    let mut files: Vec<(String, String)> =
        b.files("home", false).into_iter().filter(|(rel, _)| !rel.ends_with("/SKILL.md") && rel != "SKILL.md").collect();
    if let Some(text) = b.read("state/daemon.out") {
        files.push(("state/daemon.out".into(), b.normalize(&text)));
    }
    files.sort();
    let stderr = log_time(&traceback_line(&b.normalize(&out.stderr)));
    json!([out.code, b.normalize(&out.stdout), argparse_neutral(&stderr), files])
}

#[test]
fn daemon_parity() {
    let Some(bwrap) = bwrap() else {
        eprintln!("跳过：需要可用的 bwrap（隔离 PID 命名空间，避免碰到宿主上的守护进程）");
        return;
    };
    let data = load("daemon_parity");
    let run_sh = data["scripts"]["run"].as_str().unwrap();
    let mut snap = Snapshots::open("daemon");
    for case in data["cases"].as_array().unwrap() {
        let b = Sandbox::new();
        for (rel, content) in file_pairs(case) {
            match content {
                None => {
                    let _ = std::fs::remove_file(b.root.join(&rel));
                }
                Some(text) => {
                    b.write(&rel, &text.replace("{root}", &b.root_str()));
                }
            }
        }
        snap.check(case["title"].as_str().unwrap(), run(bwrap, &b, run_sh, case));
    }
    snap.finish();
}
