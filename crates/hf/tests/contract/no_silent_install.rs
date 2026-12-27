//! 约定：查看不安装程序；下载的内容与登记的哈希不符时不安装。
//!
//! 发布来源一旦失守，任何自动安装都会把它变成远程执行。读取远端状态时发现没有 hb，只能报告。

use crate::harness::{Sandbox, write_exec};

/// 记录 curl 被调用过，并写出一个内容不对的文件。
fn fake_curl(b: &Sandbox) {
    let script = "#!/bin/sh\necho \"$*\" >> \"$HOME/curl.log\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && echo tampered > \"$2\"; shift; done\nexit 0\n";
    write_exec(&b.bin.join("curl"), script);
}

#[test]
fn reading_traffic_never_installs() {
    let b = Sandbox::new();
    fake_curl(&b);
    let mut fleet = b.read("config/fleet/fleet.toml").unwrap();
    fleet.push_str("\n[role_params.cmd-node.traffic]\nreset_day = 1\n");
    b.write("config/fleet/fleet.toml", &fleet);
    let out = b.hf(&["traffic", "--refresh"]);
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(text.contains("设备上没有 hb 或版本过旧，请先安装或升级"), "{text}");
    assert_eq!(b.read("home/curl.log"), None, "读取时不应下载");
    assert!(!b.home.join(".local/bin/hb").exists());
}

#[test]
fn age_with_wrong_hash_is_refused() {
    let b = Sandbox::new();
    fake_curl(&b);
    let out = b.hf(&["secret", "init"]);
    // 本机的系统目录里装有 age 时不会下载，这个用例没有意义。
    let Some(log) = b.read("home/curl.log") else { return };
    assert!(log.contains("FiloSottile/age"), "{log}");
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("age 的 SHA-256 与登记的不符，没有安装"), "{}", out.stderr);
    assert!(!b.home.join(".local/bin/age").exists());
}
