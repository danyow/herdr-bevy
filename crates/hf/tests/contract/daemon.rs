//! 约定：守护进程的启动、单实例锁、状态文件和退出。
//!
//! 在沙盒里运行 `hb daemon`（hc、herdr 都是失败的桩），检查：
//! - 写出 monitor.json、applied.json，结构与金样 golden/daemon/lifecycle.json 一致；
//! - daemon.lock 保证单实例：第二个实例不会并行运行；
//! - 收到 SIGTERM 后以 0 退出；
//! - `hb daemon ensure` 在 HB_NO_SERVICE 下的输出（金样 golden/daemon/ensure.json）。

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::harness::{Sandbox, golden_json, hf_bin, scrub, shape, shape_matches};

const FILES: &[&str] = &["monitor.json", "applied.json"];

/// 离开作用域时结束并回收守护进程。
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn lifecycle_and_state() {
    let b = Sandbox::new();
    let child = b.command(&hf_bin(), &["daemon"], &[]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let mut proc = Guard(child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && !FILES.iter().all(|n| b.state.join(n).exists()) {
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_secs(1));
    let second = b.run_bin(&hf_bin(), &["daemon"], None, &[], Duration::from_secs(20));
    assert!(proc.0.try_wait().unwrap().is_none(), "第一个实例不应退出");
    unsafe { libc::kill(proc.0.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(s) = proc.0.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "收到 SIGTERM 后 20 秒内没有退出");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    assert!(b.state.join("daemon.lock").exists());
    let mut states = Map::new();
    for name in FILES {
        let text = std::fs::read_to_string(b.state.join(name)).unwrap();
        states.insert(name.to_string(), shape(&scrub(&serde_json::from_str(&text).unwrap())));
    }
    let actual = json!({"second_instance_exit": second.code, "files": Value::Object(states)});
    let expected = golden_json("daemon/lifecycle.json", &actual);
    assert_eq!(actual["second_instance_exit"], expected["second_instance_exit"]);
    assert!(shape_matches(&expected["files"], &actual["files"]), "{}\n{}", expected["files"], actual["files"]);
}

#[test]
fn ensure_without_service() {
    let b = Sandbox::new();
    let out = b.hf(&["daemon", "ensure"]);
    let lines: Vec<String> = b.normalize(&out.stdout).lines().map(str::to_string).collect();
    let actual = json!({"exit": out.code, "stdout": lines});
    assert_eq!(actual, golden_json("daemon/ensure.json", &actual));
}
