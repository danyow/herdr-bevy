//! 约定：备用机（`hb ssh standby`、`hb standby`、`hb internal standby-gate`）。
//!
//! 桩 `ssh` 记下参数：参数里有 `sh -c` 开头的设备端脚本时在本机执行，充当备用机；登录其他机器时打印一行后等待回车。

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::harness::{Sandbox, hf_bin, write_exec};
use crate::ptyscreen::Pty;

fn world() -> Sandbox {
    let b = Sandbox::new();
    let fleet = b.read("config/fleet/fleet.toml").unwrap();
    b.write("config/fleet/fleet.toml", &fleet.replace("host = \"mac-arm\"", "host = \"192.0.2.30\"").replace("roles = [\"workstation\"]", "roles = [\"agent-sub\"]"));
    std::fs::create_dir_all(b.home.join(".local/bin")).unwrap();
    symlink(hf_bin(), b.home.join(".local/bin/hb")).unwrap();
    write_exec(
        &b.bin.join("ssh"),
        "#!/bin/sh\necho \"$*\" >> \"$HOME/ssh.log\"\nfor last; do :; done\ncase \"$last\" in\n  *standby-device*) exec sh -c \"$last\";;\n  *TMOUT*) echo \"已到 $*\"; read x; exit 0;;\nesac\nexit 255\n",
    );
    write_exec(&b.bin.join("logger"), "#!/bin/sh\necho \"$*\" >> \"$HOME/logger.log\"\n");
    b
}

/// 按 RFC 6238 算动态码；`ahead` 为往后几步。
fn code(secret: &str, ahead: u64) -> String {
    let (mut key, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for c in secret.bytes() {
        let value = if c.is_ascii_uppercase() { c - b'A' } else { c - b'2' + 26 };
        bits = (bits << 5) | u32::from(value);
        held += 5;
        if held >= 8 {
            held -= 8;
            key.push((bits >> held) as u8);
        }
    }
    let step = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() / 30 + ahead;
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key), &step.to_be_bytes());
    let mac = tag.as_ref();
    let at = usize::from(mac[19] & 15);
    format!("{:06}", (u32::from_be_bytes(mac[at..at + 4].try_into().unwrap()) & 0x7fff_ffff) % 1_000_000)
}

fn pty(b: &Sandbox, args: &[&str]) -> Pty {
    let bin = hf_bin();
    let mut argv = vec![bin.as_str()];
    argv.extend(args);
    Pty::spawn(&argv, &b.env, &b.home)
}

#[test]
fn bind_enter_choose_and_disable() {
    if !Path::new("/etc/ssh/ssh_host_ed25519_key.pub").is_file() || !crate::ssh::which("ssh-keygen") {
        eprintln!("跳过：本机没有 sshd 主机公钥或 ssh-keygen");
        return;
    }
    let b = world();
    b.write("home/.ssh/authorized_keys", "ssh-ed25519 AAAAOLD 手写的一行\n");

    // 绑定手机。
    let mut p = pty(&b, &["ssh", "standby", "mac-arm", "--setup"]);
    let screen = p.wait("6 位码");
    let secret: String = screen.split("手工输入密钥：").nth(1).unwrap().chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    assert_eq!(secret.len(), 32, "{screen}");
    p.send(format!("{}\r", code(&secret, 0)), 0.2);
    p.wait("运行 hb standby");
    assert_eq!(p.exited(10.0), Some(0));

    let keys = b.read("home/.ssh/authorized_keys").unwrap();
    assert!(keys.starts_with("ssh-ed25519 AAAAOLD 手写的一行\n"), "{keys}");
    let line = keys.lines().nth(1).unwrap();
    assert!(line.starts_with("from=\"192.0.2.30\",restrict,pty,command=\""), "{line}");
    assert!(line.contains(" internal standby-gate mac-arm\" ssh-ed25519 ") && line.ends_with(" hb-standby:mac-arm"), "{line}");
    let saved = b.config.join("standby/mac-arm.json");
    assert_eq!(std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);
    let device: serde_json::Value = serde_json::from_str(&b.read("config/standby.json").unwrap()).unwrap();
    assert_eq!(device["ctl-linux"]["host_key"].as_str().unwrap().split(' ').next(), Some("ssh-ed25519"));

    // 再执行一次：沿用绑定，不多出一行。
    let again = b.hf(&["ssh", "standby", "mac-arm", "--setup"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert!(again.stdout.contains("沿用已绑定的手机验证器"), "{}", again.stdout);
    assert_eq!(b.read("home/.ssh/authorized_keys").unwrap(), keys);
    assert!(b.hf(&["ssh", "status"]).stdout.contains("备用机 mac · 已启用 · 只能从 192.0.2.30 登录"));

    // 输码后选机器；绑定用掉了当前的码，用下一个。
    let mut p = pty(&b, &["internal", "standby-gate", "mac-arm"]);
    p.wait("手机动态码");
    p.send("000000\r", 0.2);
    p.wait("动态码不对或已经用过");
    let good = code(&secret, 1);
    p.send(format!("{good}\r"), 0.2);
    let list = p.wait("选择要登录的机器");
    assert!(!list.contains(&good), "动态码不显示在屏幕上：{list}");
    assert!(list.contains("cmd-node") && list.contains("vps-a") && list.contains("控制端 ctl 的命令行") && list.contains("hb 看板"), "{list}");
    p.key("enter");
    p.wait("已到 -t mac-arm.hf");
    p.send("\r", 0.2);
    p.wait("已从 mac 退出");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
    let log = b.read("home/logger.log").unwrap();
    assert!(log.contains("拒绝 mac-arm") && log.contains("通过 mac-arm") && log.contains("mac-arm 打开 mac") && !log.contains(&good), "{log}");

    // 设备换了地址，应用配置后入口随之更新；从舰队移除后撤掉入口。
    let fleet = b.read("config/fleet/fleet.toml").unwrap();
    b.write("config/fleet/fleet.toml", &fleet.replace("192.0.2.30", "192.0.2.31"));
    b.hf(&["config", "apply"]);
    assert!(b.read("home/.ssh/authorized_keys").unwrap().contains("from=\"192.0.2.31\",restrict,pty,"));

    let off = b.hf(&["ssh", "standby", "mac-arm", "--off"]);
    assert_eq!(off.code, 0, "{}{}", off.stdout, off.stderr);
    assert!(!b.read("home/.ssh/authorized_keys").unwrap().contains("hb-standby"));
    assert!(!saved.exists());
    assert_eq!(b.read("config/standby.json").unwrap().trim(), "{}");
    let gate = b.hf(&["internal", "standby-gate", "mac-arm"]);
    assert_eq!((gate.code, gate.stdout.as_str()), (1, "这台备用机没有启用\n"));
}

#[test]
fn only_a_long_term_controller_can_manage() {
    let b = world();
    b.write("config/node.toml", "name = \"ctl-linux\"\ncontroller = false\n");
    for option in ["--setup", "--off"] {
        let out = b.hf(&["ssh", "standby", "mac-arm", option]);
        assert_eq!(out.code, 1);
        assert!(out.stderr.contains("只能由长期控制端执行"), "{}", out.stderr);
    }
    assert_eq!(b.read("home/ssh.log"), None);
}

#[test]
fn gate_needs_an_entry_a_terminal_and_a_safe_name() {
    let b = world();
    let run = |name: &str| b.hf(&["internal", "standby-gate", name]);
    assert_eq!(run("mac-arm").stdout, "这台备用机没有启用\n");
    assert_eq!(run("../node").stdout, "设备名无效：../node\n");
    b.write("config/standby/mac-arm.json", "{\"secret\": \"GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ\", \"last\": 0, \"fails\": 0, \"until\": 0}");
    assert_eq!(run("mac-arm").stdout, "需要终端：在备用机上运行 hb standby\n");
}

#[test]
fn device_connects_with_its_own_key_only() {
    let b = world();
    assert!(b.hf(&["standby"]).stderr.contains("本机还不是备用机"));
    b.write("config/standby.json", "{\"ctl-linux\": {\"user\": \"alice\", \"host_key\": \"ssh-ed25519 AAAA\"}}");
    let mut p = pty(&b, &["standby"]);
    p.wait("连不上控制端 ctl：");
    assert_eq!(p.exited(10.0), Some(1));
    let log = b.read("home/ssh.log").unwrap();
    assert!(log.starts_with("-F /dev/null -tt -i ") && log.contains("/.ssh/hb_standby -p 22 ") && log.trim_end().ends_with("-- alice@192.0.2.10"), "{log}");
    for option in ["IdentitiesOnly=yes", "IdentityAgent=none", "StrictHostKeyChecking=yes", "ForwardAgent=no", "ClearAllForwardings=yes"] {
        assert!(log.contains(option), "{log}");
    }
}
