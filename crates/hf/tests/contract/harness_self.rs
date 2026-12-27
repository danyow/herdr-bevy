//! 约定测试框架自身的约束。

use std::sync::OnceLock;

use regex::Regex;

use crate::harness::{AGENT_COMMANDS, STUBS, system_path};

/// 框架抄了一份 agent 命令名单；hb 新增 agent 时要同步，否则宿主装的会漏进沙盒。
#[test]
fn agent_commands_match_hf() {
    static RE: OnceLock<Regex> = OnceLock::new();
    let source = include_str!("../../src/agents.rs");
    let re = RE.get_or_init(|| Regex::new(r#"\ba\(\s*"[^"]*",\s*"([^"]*)""#).unwrap());
    let mut commands: Vec<&str> = re.captures_iter(source).flat_map(|c| c.get(1).unwrap().as_str().split_whitespace()).collect();
    commands.sort();
    commands.dedup();
    let mut ours: Vec<&str> = AGENT_COMMANDS.to_vec();
    ours.sort();
    assert_eq!(ours, commands);
}

#[test]
fn sandbox_path_hides_host_agents() {
    for folder in system_path().split(':') {
        for command in AGENT_COMMANDS.iter().filter(|c| !STUBS.contains(c)) {
            assert!(std::fs::symlink_metadata(format!("{folder}/{command}")).is_err(), "{folder}/{command}");
        }
    }
}

#[test]
fn filtered_system_path_is_removed_after_process_exit() {
    // 单独启动测试进程并强制建立过滤目录，验证正常退出时不会留下临时目录。
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "harness_self::sandbox_path_hides_host_agents"])
        .env("HB_CONTRACT_FORCE_SYS_FILTER", "1")
        .spawn().unwrap();
    let dir = std::env::temp_dir().join(format!("hf-contract-sys-{}", child.id()));
    assert!(child.wait().unwrap().success(), "过滤目录子测试失败");
    assert!(!dir.exists(), "测试退出后仍有临时目录：{}", dir.display());
}

#[test]
fn time_neutral_is_relative_to_today() {
    use crate::harness::time_neutral;
    let today = std::process::Command::new("date").args(["-u", "+%Y-%m-%d"]).output().unwrap();
    let today = String::from_utf8_lossy(&today.stdout).trim().to_string();
    assert_eq!(time_neutral(&format!("到期 {today}")), "到期 <今天>");
    assert_eq!(time_neutral("已停止 2541 天，剩余约 -20713 天，348天前"), "已停止 <N> 天，剩余约 <N> 天，348天前");
    assert_eq!(time_neutral("提交于 2001-01-01"), "提交于 2001-01-01");
}

/// 桩脚本还被别处以可写方式占着时执行会失败，set_mode 要等到它放开。
#[cfg(target_os = "linux")]
#[test]
fn set_mode_waits_for_writers() {
    let b = crate::harness::Sandbox::new();
    let path = b.root.join("stub");
    std::fs::write(&path, "#!/bin/sh\necho ok\n").unwrap();
    let writer = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    let held = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(writer);
    });
    crate::harness::set_mode(&path, 0o755);
    let out = std::process::Command::new(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    held.join().unwrap();
}
