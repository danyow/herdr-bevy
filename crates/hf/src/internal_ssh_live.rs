//! `hb internal ssh-live`：在接收端查询 logind 列出 SSH 登录会话，
//! 或按预览中的会话身份执行断开。
//!
//! - 无参数：标准输出一行 JSON 数组（每个会话 id、account、remote、source_port、fingerprint、since、state、purpose、expect）。
//! - `<会话号> <预览标识>`：核对身份后 `sudo -n loginctl terminate-session`，成功时打印“已断开 SSH 会话 N”。
//! - 出错时在标准错误写一行说明并退出 1。

use std::collections::BTreeSet;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{pyjson, util};

pub fn main(args: &[String]) -> i32 {
    match run_main(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// 执行命令取标准输出；required 时非零退出码报错。命令不存在等系统错误原样报出。
fn run(argv: &[&str], required: bool) -> Result<String, String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| util::os_error(&e, Some(std::path::Path::new(argv[0]))))?;
    if required && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { format!("{} 执行失败", argv[0]) } else { err });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn now() -> f64 {
    util::now()
}

fn list_sessions() -> Result<Vec<Value>, String> {
    let text = run(&["loginctl", "list-sessions", "--json=short"], true)?;
    let value: Value = serde_json::from_str(&text).map_err(|e| pyjson::loads_error(&text, &e))?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

/// 会话号的文本：logind 输出可能是字符串或数字。
fn session_id(item: &Value) -> String {
    match &item["session"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 会话身份标识：`<签发时间>.<sha256([boot, sid, leader, 单调时间, uid, 远端, 签发时间] 的 JSON)>`。
fn token(identity: &Value, issued: i64) -> String {
    let digest: String = Sha256::digest(pyjson::dumps_ascii_sorted(identity).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("{issued}.{digest}")
}

/// 从 journal 中找出该会话的公钥登录记录：(来源端口, 指纹)。
fn accepted(journal: &str) -> Option<(String, String)> {
    let re = regex::Regex::new(r"(?m)^Accepted publickey for \S+ from (\S+) port (\d+) ssh2: \S+ (SHA256:\S+)").unwrap();
    re.captures(journal).map(|c| (c[2].to_string(), c[3].to_string()))
}

/// ss -Hntp 的一行：两端都是回环地址且属于会话进程时，视为端口转发。
fn forward(line: &str, pids: &[String]) -> Option<String> {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 5 || !pids.iter().any(|pid| line.contains(&format!("pid={pid},"))) {
        return None;
    }
    let host = |c: &str| c.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or_else(|| c.to_string());
    let local = |c: &str| matches!(host(c).as_str(), "127.0.0.1" | "[::1]");
    (local(cols[2]) && local(cols[3])).then(|| format!("转发至 {}", cols[3]))
}

/// docker exec -i -u <账户> <容器> …：取容器名。
fn docker_container(cmdline: &[u8]) -> Option<String> {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    if args.len() > 5 && args[1..4] == [b"exec".as_slice(), b"-i", b"-u"] {
        let name = String::from_utf8_lossy(args[5]).into_owned();
        if regex::Regex::new(r"^[\w.-]+$").unwrap().is_match(&name) {
            return Some(name);
        }
    }
    None
}

fn field<'a>(fields: &'a std::collections::HashMap<String, String>, key: &str) -> Result<&'a str, String> {
    fields.get(key).map(String::as_str).ok_or_else(|| format!("loginctl 缺少字段 {key}"))
}

fn read_sessions(issued: Option<i64>) -> Result<Vec<Value>, String> {
    let issued = issued.unwrap_or_else(|| now() as i64);
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|e| util::os_error(&e, Some(std::path::Path::new("/proc/sys/kernel/random/boot_id"))))?
        .trim()
        .to_string();
    let sessions = list_sessions()?;
    // 会话进程归属的 TCP 套接字用于辨认只转发、不执行命令的 SSH。
    let mut sockets = run(&["sudo", "-n", "ss", "-Hntp", "state", "established"], false)?;
    if sockets.is_empty() {
        sockets = run(&["ss", "-Hntp", "state", "established"], false)?;
    }
    let sid_re = regex::Regex::new(r"^[a-z]?[0-9]+$").unwrap();
    let mut rows = Vec::new();
    for item in &sessions {
        let sid = session_id(item);
        if item["class"] != "user" || !sid_re.is_match(&sid) {
            continue;
        }
        let output = run(
            &["loginctl", "show-session", &sid, "-p", "Service", "-p", "Remote", "-p", "RemoteHost", "-p", "TimestampMonotonic",
              "-p", "Timestamp", "-p", "Leader", "-p", "State", "-p", "Scope"],
            false,
        )?;
        let fields: std::collections::HashMap<String, String> =
            output.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        if fields.get("Service").map(String::as_str) != Some("sshd") || fields.get("Remote").map(String::as_str) != Some("yes") {
            continue;
        }
        let leader = field(&fields, "Leader")?;
        let identity = json!([boot, sid, leader, field(&fields, "TimestampMonotonic")?, item["uid"], field(&fields, "RemoteHost")?, issued]);
        let expect = token(&identity, issued);
        let journal = run(&["journalctl", "-b", "--no-pager", "-o", "cat", &format!("_PID={leader}"), "_UID=0"], false)?;
        let found = accepted(&journal);
        let mut descriptions = BTreeSet::new();
        let group = run(&["systemctl", "show", field(&fields, "Scope")?, "-p", "ControlGroup", "--value"], false)?.trim().to_string();
        let mut pids: Vec<String> = Vec::new();
        if !group.is_empty() {
            let procs = std::path::Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/')).join("cgroup.procs");
            if let Ok(text) = std::fs::read_to_string(procs) {
                pids = text.split_whitespace().map(str::to_string).collect();
            }
        }
        for pid in &pids {
            let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else { continue };
            match comm.trim() {
                "herdr-core" => {
                    descriptions.insert("Herdr".to_string());
                }
                "docker" => {
                    if let Some(name) = std::fs::read(format!("/proc/{pid}/cmdline")).ok().and_then(|c| docker_container(&c)) {
                        descriptions.insert(format!("容器 {name}"));
                    }
                }
                _ => {}
            }
        }
        for line in sockets.lines() {
            if let Some(d) = forward(line, &pids) {
                descriptions.insert(d);
            }
        }
        let (port, fingerprint) = found.unwrap_or_default();
        let purpose = if descriptions.is_empty() { "SSH（用途未确认）".to_string() } else { descriptions.into_iter().collect::<Vec<_>>().join("、") };
        rows.push(json!({
            "id": sid, "account": item["user"], "remote": field(&fields, "RemoteHost")?, "source_port": port, "fingerprint": fingerprint,
            "since": field(&fields, "Timestamp")?, "state": field(&fields, "State")?, "purpose": purpose, "expect": expect,
        }));
    }
    Ok(rows)
}

/// 预览标识的格式与有效期（300 秒）核对，返回签发时间。
fn check_expect(expected: &str, now: f64) -> Result<i64, String> {
    if !regex::Regex::new(r"^[0-9]{1,12}\.[0-9a-f]{64}$").unwrap().is_match(expected) {
        return Err("预览标识无效，请重新预览".into());
    }
    let issued: i64 = expected.split('.').next().unwrap().parse().unwrap();
    let age = now - issued as f64;
    if !(0.0..=300.0).contains(&age) {
        return Err("预览已过期，请重新预览".into());
    }
    Ok(issued)
}

fn run_main(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        println!("{}", pyjson::dumps(&Value::Array(read_sessions(None)?)));
        return Ok(());
    }
    let [sid, expected] = args else {
        return Err(format!("需要 2 个参数（会话号与预览标识），收到 {} 个", args.len()));
    };
    let issued = check_expect(expected, now())?;
    let row = read_sessions(Some(issued))?.into_iter().find(|r| r["id"] == sid.as_str());
    if row.as_ref().is_none_or(|r| r["expect"] != expected.as_str()) {
        return Err("会话已结束或身份有变化，请重新预览".into());
    }
    let own = run(&["loginctl", "show-session", "self", "-p", "Id", "--value"], false)?.trim().to_string();
    if own == *sid {
        return Err("该会话正在承载本次运维连接".into());
    }
    run(&["sudo", "-n", "loginctl", "terminate-session", sid], true)?;
    for _ in 0..30 {
        if list_sessions()?.iter().all(|item| session_id(item) != *sid) {
            println!("已断开 SSH 会话 {sid}");
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("会话 {sid} 仍在关闭，请刷新核对"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_matches_python() {
        // 对 `["b", "3", "100", "5", 1000, "10.0.0.1", 1700000000]`（逗号后带空格）求 SHA-256。
        let identity = json!(["b", "3", "100", "5", 1000, "10.0.0.1", 1700000000]);
        assert_eq!(pyjson::dumps_ascii_sorted(&identity), r#"["b", "3", "100", "5", 1000, "10.0.0.1", 1700000000]"#);
        assert_eq!(token(&identity, 1700000000), "1700000000.f75d1426b92f42f52b356f6a6773c7b578ee832307cdfbc08869d43dd8b3b078");
    }

    #[test]
    fn parse_journal_and_sockets() {
        let j = "x\nAccepted publickey for u from 10.0.0.2 port 5555 ssh2: ED25519 SHA256:abc\n";
        assert_eq!(accepted(j), Some(("5555".into(), "SHA256:abc".into())));
        assert_eq!(accepted("Accepted password for u"), None);
        let pids = vec!["42".to_string()];
        let line = "0 0 127.0.0.1:40000 127.0.0.1:8080 users:((\"sshd\",pid=42,fd=9))";
        assert_eq!(forward(line, &pids).as_deref(), Some("转发至 127.0.0.1:8080"));
        assert_eq!(forward("0 0 10.0.0.1:1 127.0.0.1:2 users:((\"sshd\",pid=42,fd=9))", &pids), None);
        assert_eq!(forward(line, &["4".to_string()]), None);
        assert_eq!(forward("0 0 [::1]:1 [::1]:22 users:((\"sshd\",pid=42,fd=9))", &pids).as_deref(), Some("转发至 [::1]:22"));
    }

    #[test]
    fn docker_and_expect() {
        assert_eq!(docker_container(b"docker\0exec\0-i\0-u\0me\0box-1\0sh\0"), Some("box-1".into()));
        assert_eq!(docker_container(b"docker\0exec\0-i\0-u\0me\0a b\0"), None);
        assert_eq!(docker_container(b"docker\0ps\0"), None);
        let e = format!("1000.{}", "a".repeat(64));
        assert_eq!(check_expect(&e, 1100.0), Ok(1000));
        assert_eq!(check_expect(&e, 1301.0), Err("预览已过期，请重新预览".into()));
        assert_eq!(check_expect(&e, 999.0), Err("预览已过期，请重新预览".into()));
        assert_eq!(check_expect("x", 0.0), Err("预览标识无效，请重新预览".into()));
    }
}
