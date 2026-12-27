//! 约定：由本程序执行的顶层解析、`hb ssh` 两级解析与 Whip 配对。
//!
//! - 顶层 argparse（`-h/--help`、`--version`、`-v/--verbose` 的各种写法、短选项拼接、`--`、invalid choice、无法识别的参数）、
//!   不同宽度下的帮助换行，以及 `hb ssh`、`hb ssh external` 这一层的帮助与报错：比较退出码与归一化后的输出，
//!   期望值在 golden/snapshots/zero_forward.json，并断言不写 forward.jsonl；
//! - 只核对本次构建的 hb：`hb ssh receive` 遇到 BOM、截断的 JSON 时直接报错，`credential-set` 的标准输入不是 UTF-8 时报错；
//!   Whip 配对的目标机会话（`hb ssh whip-host`）写入的临时授权条目、forced command 的转发与会话结束后的清理。
//!
//! 用例在 cases/zero_forward.json。

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, SubTests, argparse_neutral, hf_bin, run_command, run_command_raw, testing_rust};

fn cases() -> Value {
    let path = crate::harness::data_dir().join("cases/zero_forward.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

/// 运行一次（标准输入为空），返回 [退出码, stdout, stderr]（已归一化），并断言没有写 forward.jsonl。
fn compare(snap: &mut Snapshots, title: &str, argv: &[String], columns: &str) {
    let b = Sandbox::new();
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = b.run(&args, Some(""), &[("COLUMNS", columns)]);
    assert!(!b.state.join("forward.jsonl").exists(), "{title}：不应转交给其他程序");
    snap.check(title, json!([out.code, b.normalize(&out.stdout), argparse_neutral(&b.normalize(&out.stderr))]));
}

#[test]
fn zero_forward_top_level() {
    let data = cases();
    let mut snap = Snapshots::open("zero_forward");
    for argv in data["top"].as_array().unwrap() {
        let argv = strings(argv);
        compare(&mut snap, &format!("顶层 {}", serde_json::to_string(&argv).unwrap()), &argv, "80");
    }
    for columns in ["40", "60", "100", "200"] {
        compare(&mut snap, &format!("帮助换行 COLUMNS={columns}"), &["--help".to_string()], columns);
    }
    for argv in data["ssh"].as_array().unwrap() {
        let argv = strings(argv);
        compare(&mut snap, &format!("ssh {}", serde_json::to_string(&argv).unwrap()), &argv, "80");
    }
    snap.finish();
}

// ---- 只核对本次构建的 hb ----

#[test]
fn zero_forward_receive_rejects_unusual_input() {
    if !testing_rust() {
        return;
    }
    let mut t = SubTests::default();
    for (stdin, expected) in [("\u{feff}{}", "Unexpected UTF-8 BOM"), ("{\"policy\": {\"devices\": {", "line 1 column")] {
        t.run(stdin, || {
            let b = Sandbox::new();
            let out = b.run(&["ssh", "receive", "check"], Some(stdin), &[]);
            assert_eq!(out.code, 1);
            let error = out.json()["error"].as_str().unwrap().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!b.state.join("forward.jsonl").exists());
        });
    }
    t.finish();
}

#[test]
fn zero_forward_credential_set_rejects_non_utf8() {
    if !testing_rust() {
        return;
    }
    let b = Sandbox::new();
    let mut c = b.command(&hf_bin(), &["ssh", "credential-set", "fw"], &[]);
    let out = run_command_raw(&mut c, Some(b"\xff\xfe"), Duration::from_secs(30));
    assert_eq!(out.code, 1);
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "hb ssh：标准输入不是 UTF-8 文本\n");
    assert!(!b.state.join("forward.jsonl").exists());
}

fn has_host_keys() -> bool {
    ["ssh_host_ed25519_key.pub", "ssh_host_ecdsa_key.pub", "ssh_host_rsa_key.pub"].iter().any(|n| Path::new("/etc/ssh").join(n).exists())
}

/// 运行中的 whip-host 会话；离开作用域时结束进程。
struct Host {
    child: Child,
    lines: BufReader<std::process::ChildStdout>,
}

impl Host {
    fn start(b: &Sandbox, ttl: &str) -> Self {
        let mut c = b.command(&hf_bin(), &["ssh", "whip-host", "--ttl", ttl], &[]);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = c.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap());
        Self { child, lines }
    }

    fn event(&mut self) -> Value {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("不是 JSON（{e}）：{line:?}"))
    }

    /// 等进程退出（最多 30 秒），返回退出码。
    fn wait(&mut self) -> i32 {
        for _ in 0..3000 {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s.code().unwrap_or(-1);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("whip-host 30 秒内没有退出");
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn zero_forward_whip_host_session() {
    if !testing_rust() {
        return;
    }
    if !has_host_keys() {
        eprintln!("跳过：需要本机 sshd 主机公钥");
        return;
    }
    let b = Sandbox::new();
    let mut host = Host::start(&b, "60");
    let ready = host.event();
    assert_eq!(ready["event"], "ready");
    assert_eq!(ready["seed"].as_str().unwrap().len(), 64, "seed 应为 32 字节的十六进制");
    assert!(ready["seed"].as_str().unwrap().chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(ready["ttl"], 60);
    let keys = std::fs::read_to_string(b.home.join(".ssh/authorized_keys")).unwrap();
    assert_eq!(keys.lines().count(), 1);
    let line = keys.lines().next().unwrap().to_string();
    assert!(line.starts_with("restrict,command=\"/usr/bin/env HB_WHIP_EXCHANGE=1 "), "{line}");
    assert!(line.contains(" ssh whip-host "), "{line}");
    assert!(line.contains(" hf-whip-pair:"), "{line}");
    let sock = line.split('"').nth(1).unwrap().rsplit(' ').next().unwrap().to_string();
    // forced command：把 Whip 的请求转给会话，等运维端回复。
    let mut c = b.command(&hf_bin(), &["ssh", "whip-host", &sock], &[("HB_WHIP_EXCHANGE", "1")]);
    let worker = std::thread::spawn(move || {
        run_command(&mut c, Some("{\"device_name\": \"手机\\u0007\", \"public_key\": \" ssh-ed25519 AAAA \"}\n"), Duration::from_secs(30))
    });
    let request = host.event();
    assert_eq!(request, json!({"event": "request", "device_name": "手机", "public_key": "ssh-ed25519 AAAA"}));
    let stdin = host.child.stdin.as_mut().unwrap();
    stdin.write_all(b"{\"reply\": {\"approved\": true, \"fingerprint\": \"SHA256:x\"}, \"done\": true}\n").unwrap();
    stdin.flush().unwrap();
    let reply = worker.join().unwrap();
    assert_eq!(reply.code, 0);
    assert_eq!(reply.json(), json!({"approved": true, "fingerprint": "SHA256:x"}));
    assert_eq!(host.event(), json!({"event": "done"}));
    assert_eq!(host.wait(), 0);
    assert_eq!(std::fs::read_to_string(b.home.join(".ssh/authorized_keys")).unwrap(), "");
}

#[test]
fn zero_forward_whip_exchange_without_session() {
    if !testing_rust() {
        return;
    }
    let b = Sandbox::new();
    let missing = b.home.join("nothing/s").display().to_string();
    let out = b.run(&["ssh", "whip-host", &missing], Some("{}"), &[("HB_WHIP_EXCHANGE", "1")]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stderr, "pairing session is no longer running on this host\n");
}

/// 上次被强行结束的会话留下的条目，在下次开启会话时删掉。
#[test]
fn zero_forward_stale_python_entries_are_cleaned() {
    if !testing_rust() {
        return;
    }
    if !has_host_keys() {
        eprintln!("跳过：需要本机 sshd 主机公钥");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let b = Sandbox::new();
    let ssh_dir = b.home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stale =
        "restrict,command=\"/usr/bin/python3 -m hf.whip_pair exchange /nonexistent/hf-whip-x/s\" ssh-ed25519 AAAA hf-whip-pair:0011\n";
    let keys = ssh_dir.join("authorized_keys");
    std::fs::write(&keys, format!("ssh-ed25519 KEEP me\n{stale}")).unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut host = Host::start(&b, "30");
    assert_eq!(host.event()["event"], "ready");
    let text = std::fs::read_to_string(&keys).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "ssh-ed25519 KEEP me");
    assert_eq!(lines.len(), 2);
    assert!(!lines[1].contains("hf.whip_pair"));
    drop(host.child.stdin.take()); // 运维端取消：撤下临时授权并退出
    assert_eq!(host.wait(), 0);
    assert_eq!(std::fs::read_to_string(&keys).unwrap(), "ssh-ed25519 KEEP me\n");
}
