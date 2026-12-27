//! 约定：跨机远程调用。
//!
//! 控制端在远端执行 hb 子命令，靠 stdin/stdout 交换数据。新旧版本混跑期间任一方向的组合都必须能互通，
//! 所以这里固定的是“线上格式”：参数形态、每行 JSON 的字段、结束标记、退出码和协议版本号。
//! JSON 只比较语义，不比较空格；但必须一行一条。金样在 golden/remote。
//!
//! 不能离线触发的通道（hc exec 包装、whip-host、ssh receive apply 的签名链路）不在这里覆盖。

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::harness::{Sandbox, SubTests, golden_json, golden_text};

const LATENCY_SCHEMA: i64 = 1;
const LATENCY_PROTOCOL: i64 = 2;
const LATENCY_AUTH_SCHEMA: i64 = 1;
const JUMP_VERSION: i64 = 1;

fn json_lines(text: &str) -> Vec<Value> {
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}：{l}"))).collect()
}

fn last_json(text: &str) -> Value {
    serde_json::from_str(text.trim().lines().last().unwrap_or_default()).unwrap_or_else(|e| panic!("{e}：{text}"))
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn types(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

/// provision 探测和 role check 取 `hb --version` 输出的最后一段作为版本号。
#[test]
fn version_last_token() {
    let b = Sandbox::new();
    let out = b.hf(&["--version"]);
    assert_eq!(out.code, 0);
    let lines: Vec<&str> = out.stdout.trim().lines().collect();
    assert_eq!(lines.len(), 1, "{}", out.stdout);
    let last = lines[0].split_whitespace().last().unwrap();
    assert!(Regex::new(r"^\d+\.\d+\.\d+$").unwrap().is_match(last), "{last}");
}

// ---- latency-worker ----

fn request(over: Value) -> String {
    let mut body = json!({"schema": LATENCY_SCHEMA, "protocol": LATENCY_PROTOCOL, "fleet": {}, "paths": [], "detailed": false});
    for (k, v) in over.as_object().unwrap() {
        body[k] = v.clone();
    }
    body.to_string() + "\n"
}

#[test]
fn latency_check_handshake() {
    let b = Sandbox::new();
    let out = b.hf(&["latency-worker", "--source", "ctl-linux", "--check"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout.trim().lines().count(), 1);
    assert_eq!(out.json(), json!({"schema": LATENCY_SCHEMA, "protocol": LATENCY_PROTOCOL}));
}

#[test]
fn latency_empty_run() {
    let b = Sandbox::new();
    let out = b.run(&["latency-worker", "--source", "ctl-linux"], Some(&request(json!({}))), &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        json_lines(&out.stdout),
        vec![
            json!({"type": "ready", "schema": LATENCY_SCHEMA, "protocol": LATENCY_PROTOCOL, "source": "ctl-linux"}),
            json!({"type": "done", "source": "ctl-linux"}),
        ]
    );
}

#[test]
fn latency_protocol_mismatch() {
    let b = Sandbox::new();
    let out = b.run(&["latency-worker", "--source", "ctl-linux"], Some(&request(json!({"protocol": LATENCY_PROTOCOL + 1}))), &[]);
    assert_eq!(out.code, 1);
    let events = json_lines(&out.stdout);
    assert_eq!(types(&events), ["error"]);
    assert_eq!(keys(&events[0]), ["error", "source", "type"]);
}

#[test]
fn latency_bad_input() {
    let b = Sandbox::new();
    let mut t = SubTests::default();
    for stdin in ["", "not json\n"] {
        t.run(&format!("{stdin:?}"), || {
            let out = b.run(&["latency-worker", "--source", "ctl-linux"], Some(stdin), &[]);
            assert_eq!(out.code, 1);
            assert_eq!(types(&json_lines(&out.stdout)), ["error"]);
        });
    }
    t.finish();
}

/// 没有探测私钥时每条路径都给出 failed 结果，结果字段是约定。
#[test]
fn latency_failed_path_result() {
    let b = Sandbox::new();
    let fleet = json!({"nodes": {"ctl-linux": {}, "mac-arm": {"routes": [{"name": "ssh", "type": "ssh", "host": "mac-arm"}]}}});
    let mut spec = json!({"source": "ctl-linux", "target": "mac-arm", "jump": "", "first_hop": "", "second_hop": "",
                          "local_route": "ssh", "available": true, "reason": ""});
    let key: Vec<&str> =
        ["source", "target", "jump", "first_hop", "second_hop", "local_route"].iter().map(|k| spec[*k].as_str().unwrap()).collect();
    let digest: String = Sha256::digest(key.join("|").as_bytes()).iter().map(|x| format!("{x:02x}")).collect();
    spec["id"] = json!(format!("latency-{}", &digest[..24]));
    let out = b.run(&["latency-worker", "--source", "ctl-linux"], Some(&request(json!({"fleet": fleet, "paths": [spec]}))), &[]);
    let events = json_lines(&out.stdout);
    let tail: String = out.stderr.chars().rev().take(500).collect::<Vec<_>>().into_iter().rev().collect();
    assert_eq!(types(&events), ["ready", "result", "done"], "{tail}");
    let fields = json!(keys(&events[1]["result"]));
    assert_eq!(fields, golden_json("remote/latency-result-fields.json", &fields));
    assert_eq!(events[1]["result"]["path_id"], spec["id"]);
    assert_eq!(events[1]["result"]["status"], "failed");
}

// ---- latency-target：协议 1 的旧接收端仍以 `hb latency-target` 作为 forced command ----

#[test]
fn latency_target_echo_bandwidth_exit() {
    let b = Sandbox::new();
    let stdin = "hf-latency-cold-ab12\nhf-latency-warm-1\n__hf_latency_bandwidth__\nhf-latency-sample-1\n__hf_latency_exit__\nignored\n";
    let out = b.run(&["latency-target"], Some(stdin), &[]);
    assert_eq!(out.code, 0);
    let head = "hf-latency-cold-ab12\nhf-latency-warm-1\n";
    assert!(out.stdout.starts_with(head), "{:?}", &out.stdout[..out.stdout.len().min(100)]);
    let zeros = &out.stdout[head.len()..];
    let n = 256 * 1024;
    assert!(zeros.len() >= n && zeros.as_bytes()[..n].iter().all(|&c| c == 0), "缺少 256 KiB 的零字节");
    assert_eq!(&zeros[n..], "\n__hf_latency_bandwidth_done__\nhf-latency-sample-1\n");
}

#[test]
fn latency_target_refuses_original_command() {
    let b = Sandbox::new();
    let out = b.run(&["latency-target"], Some("x\n"), &[("SSH_ORIGINAL_COMMAND", "evil")]);
    assert_eq!(out.code, 2);
    assert_eq!(out.stdout, "");
}

// ---- latency-auth ----

#[test]
fn latency_auth_source_keys_idempotent_and_remove() {
    let b = Sandbox::new();
    let first = b.hf(&["latency-auth", "source-keys"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    let k = last_json(&first.stdout);
    assert_eq!(keys(&k), ["jump_key", "target_key"]);
    let re = Regex::new(r"^ssh-ed25519 [A-Za-z0-9+/=]+$").unwrap();
    for v in k.as_object().unwrap().values() {
        assert!(re.is_match(v.as_str().unwrap()), "{v}");
    }
    assert!(b.home.join(".ssh/hf-latency/target").exists());
    assert!(b.home.join(".ssh/hf-latency/jump").exists());
    assert_eq!(last_json(&b.hf(&["latency-auth", "source-keys"]).stdout), k);
    assert_eq!(last_json(&b.hf(&["latency-auth", "source-remove"]).stdout), json!({"removed": true}));
}

/// 固定的测试公钥（32 字节全为同一字节），授权区块因此可以逐字比较。
fn test_key(byte: u8) -> String {
    let mut blob = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20".to_vec();
    blob.extend([byte; 32]);
    format!("ssh-ed25519 {}", base64::engine::general_purpose::STANDARD.encode(blob))
}

#[test]
fn latency_auth_apply_block() {
    let request = json!({"schema": LATENCY_AUTH_SCHEMA,
        "target_keys": [{"source": "ctl-linux", "key": test_key(0x11)}],
        "jump_keys": [{"source": "ctl-linux", "key": test_key(0x22), "permits": ["mac-arm:22", "192.0.2.10:2322"]}]});
    let b = Sandbox::new();
    let ssh = b.home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(ssh.join("authorized_keys"), "ssh-ed25519 AAAAexisting user@host\n").unwrap();
    let out = b.run(&["latency-auth", "apply"], Some(&(request.to_string() + "\n")), &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let reply = last_json(&out.stdout);
    assert_eq!(keys(&reply), ["lines", "path"]);
    let text = fs::read_to_string(ssh.join("authorized_keys")).unwrap();
    assert_eq!(text, golden_text("remote/latency-authorized_keys.txt", &text));
    assert_eq!(b.normalize(reply["path"].as_str().unwrap()), "<SANDBOX>/home/.ssh/authorized_keys");
    let mut bad = request.clone();
    bad["schema"] = json!(99);
    let out = b.run(&["latency-auth", "apply"], Some(&(bad.to_string() + "\n")), &[]);
    assert_eq!(out.code, 1);
    assert_eq!(fs::read_to_string(ssh.join("authorized_keys")).unwrap(), text);
}

// ---- via：hc 登记的连接命令 `<hb> via <节点> <命令行>`，参数用空格拼成一行 shell ----

#[test]
fn via_command_route() {
    let b = Sandbox::new();
    let out = b.hf(&["via", "cmd-node", "echo", "hello", "&&", "echo", "$((1+2))"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "hello\n3\n");
}

// ---- proxy-connect：ssh ProxyCommand，经 HTTP CONNECT 代理转发原始字节 ----

/// 限时等一个连接（被测程序没连上来时线程也会结束）。
fn accept(listener: &TcpListener) -> Option<TcpStream> {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if let Ok((conn, _)) = listener.accept() {
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            return Some(conn);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 65536];
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 || to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[test]
fn proxy_http_connect() {
    let echo = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_addr = echo.local_addr().unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    // 两个服务各只接受一次连接；等待与读取都有时限，被测程序异常时线程也会结束。
    let echo_t = std::thread::spawn(move || {
        let Some(mut conn) = accept(&echo) else { return };
        let mut buf = [0u8; 65536];
        while let Ok(n) = conn.read(&mut buf) {
            if n == 0 {
                break;
            }
            let _ = conn.write_all(&buf[..n].to_ascii_uppercase());
        }
    });
    let s = seen.clone();
    let proxy_t = std::thread::spawn(move || {
        let Some(mut conn) = accept(&proxy) else { return };
        let mut head = vec![];
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if conn.read(&mut byte).unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        s.lock().unwrap().push(text.split("\r\n").next().unwrap().to_string());
        let upstream = TcpStream::connect(echo_addr).unwrap();
        upstream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
        let (u2, c2) = (upstream.try_clone().unwrap(), conn.try_clone().unwrap());
        let back = std::thread::spawn(move || pump(u2, c2));
        pump(conn, upstream);
        let _ = back.join();
    });
    let b = Sandbox::new();
    let port = echo_addr.port().to_string();
    let out = b.run(&["proxy-connect", &format!("http://127.0.0.1:{proxy_port}"), "127.0.0.1", &port], Some("ping\n"), &[]);
    let _ = proxy_t.join();
    let _ = echo_t.join();
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "PING\n");
    assert_eq!(*seen.lock().unwrap(), [format!("CONNECT 127.0.0.1:{port} HTTP/1.1")]);
}

#[test]
fn proxy_unreachable() {
    let port = crate::harness::closed_port();
    let b = Sandbox::new();
    let out = b.run(&["proxy-connect", &format!("http://127.0.0.1:{port}"), "127.0.0.1", "22"], Some(""), &[]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("hb proxy-connect"), "{}", out.stderr);
}

// ---- jump-relay：跳板账户的 ForceCommand，解析 SSH_ORIGINAL_COMMAND ----

const JUMP_CONFIG: &str = "[targets.mac-arm.direct]\nhost = \"127.0.0.1\"\nport = 1\n";

#[test]
fn jump_server_capabilities() {
    let b = Sandbox::new();
    let config = b.write("jump-relay.toml", JUMP_CONFIG).display().to_string();
    let out = b.run(&["jump-relay", "--config", &config], None, &[("SSH_ORIGINAL_COMMAND", "capabilities mac-arm")]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let data = out.json();
    assert_eq!(data["version"], json!(JUMP_VERSION));
    assert_eq!(data, golden_json("remote/jump-relay-capabilities.json", &data));
}

#[test]
fn jump_server_check_and_errors() {
    let b = Sandbox::new();
    let config = b.write("jump-relay.toml", JUMP_CONFIG).display().to_string();
    let check = b.hf(&["jump-relay", "--config", &config, "--check"]);
    assert_eq!(check.code, 0, "{}", check.stderr);
    let mut t = SubTests::default();
    for command in ["capabilities other-host", "rm -rf /", "connect mac-arm direct 10.0.0.1 22"] {
        t.run(command, || {
            let out = b.run(&["jump-relay", "--config", &config], None, &[("SSH_ORIGINAL_COMMAND", command)]);
            assert_eq!(out.code, 1);
            assert!(out.stderr.starts_with("hb jump-relay: "), "{}", out.stderr);
        });
    }
    t.finish();
}

// ---- ssh receive ----

#[test]
fn ssh_receive_garbage_is_json_error() {
    let b = Sandbox::new();
    let mut t = SubTests::default();
    for mode in ["check", "read", "apply"] {
        t.run(mode, || {
            let out = b.run(&["ssh", "receive", mode, "--node", "ctl-linux"], Some(""), &[]);
            assert_eq!(out.code, 1);
            let lines: Vec<&str> = out.stdout.trim().lines().collect();
            assert_eq!(lines.len(), 1, "{}", out.stdout);
            assert_eq!(keys(&serde_json::from_str(lines[0]).unwrap()), ["error"]);
        });
    }
    t.finish();
}

// ---- config receive：应急分发，stdin 为 base64 git bundle，HB_RECEIVE_HEAD 指定期望版本 ----

#[test]
fn config_receive_bundle() {
    let src = Sandbox::new();
    let dst = Sandbox::with("", "ctl-linux");
    let repo = src.config.join("fleet");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env_clear()
            .envs(&src.env)
            .envs([("GIT_AUTHOR_NAME", "c"), ("GIT_AUTHOR_EMAIL", "c@e"), ("GIT_COMMITTER_NAME", "c"), ("GIT_COMMITTER_EMAIL", "c@e")])
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "x"]);
    let head = git(&["rev-parse", "HEAD"]).trim().to_string();
    let bundle = src.root.join("b.bundle");
    git(&["bundle", "create", &bundle.display().to_string(), "HEAD", "main"]);
    let payload = base64::engine::general_purpose::STANDARD.encode(fs::read(&bundle).unwrap());
    let wrong = dst.run(&["config", "receive"], Some(&payload), &[("HB_RECEIVE_HEAD", &"0".repeat(40))]);
    assert_eq!(wrong.code, 1);
    let out = dst.run(&["config", "receive"], Some(&payload), &[("HB_RECEIVE_HEAD", &head)]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let applied: Value = serde_json::from_str(&fs::read_to_string(dst.state.join("applied.json")).unwrap()).unwrap();
    assert_eq!(applied["head"], json!(head));
    assert_eq!(fs::read_to_string(dst.config.join("fleet/fleet.toml")).unwrap(), fs::read_to_string(repo.join("fleet.toml")).unwrap());
}

// ---- hook ----

#[test]
fn hook_session_start() {
    let b = Sandbox::new();
    let event = json!({"hook_event_name": "SessionStart", "session_id": "sess-1", "cwd": "/srv/work/proj", "source": "startup"});
    for stdin in [event.to_string(), "not json".to_string()] {
        let out = b.run(&["hook", "codex"], Some(&stdin), &[]);
        assert_eq!(out.code, 0);
    }
    let lines = json_lines(&fs::read_to_string(b.state.join("sessions.jsonl")).unwrap());
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["session"], "sess-1");
    let fields = json!(keys(&lines[0]));
    assert_eq!(fields, golden_json("remote/sessions-jsonl-fields.json", &fields));
}

// ---- restore：shell.sh 会 eval 这条命令的输出，不在 hc 终端里时必须什么都不做 ----

#[test]
fn restore_outside_hc_is_noop() {
    let b = Sandbox::new();
    let out = b.hf(&["restore", "--auto"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout.trim(), "");
}
