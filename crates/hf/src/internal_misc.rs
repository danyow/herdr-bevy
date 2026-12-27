//! 零散的设备端内部子命令。
//!
//! - `port-check <地址> <端口> <超时秒>`：在时限内建立 TCP 连接，连上退出 0，否则 1。
//! - `relay-tcp <端口>`：把标准输入输出与 127.0.0.1:端口 双向转发（hb forward 远端没有 nc 时的中继）。
//! - `hc-addresses`：从标准输入读 `hc ls --json`，逐行输出 terminals[].address（卸载工作区挂载时用）。
//! - `merge-block <文件>`：用标准输入的公钥块替换文件里 hb 管理的区块。
//! - `herdr-sessions <herdr> <会话列表 JSON 文件>`：列出会话并取运行中会话的快照。
//! - `node-exec --node <设备> [--timeout <秒>]`：扩展用。在节点上以登录用户执行标准输入里的 sh 脚本，输出与退出码原样返回。
//! - `herdr-start <herdr> <会话名>`：启动 Herdr 会话的服务端，已运行时幂等。

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn arg(args: &[String], i: usize) -> Option<&str> {
    args.get(i).map(String::as_str)
}

/// 连接 host:port：依次尝试解析出的每个地址。
pub fn connect(host: &str, port: u16, timeout: Duration) -> Option<TcpStream> {
    let addrs = (host, port).to_socket_addrs().ok()?;
    addrs.into_iter().find_map(|a| TcpStream::connect_timeout(&a, timeout).ok())
}

pub fn port_check(args: &[String]) -> i32 {
    let (Some(host), Some(port)) = (arg(args, 0), arg(args, 1).and_then(|p| p.parse::<u16>().ok())) else {
        eprintln!("用法：hb internal port-check <地址> <端口> [超时秒]");
        return 2;
    };
    let secs = arg(args, 2).and_then(|t| t.parse::<f64>().ok()).filter(|t| *t > 0.0).unwrap_or(5.0);
    i32::from(connect(host, port, Duration::from_secs_f64(secs)).is_none())
}

/// 脚本作为一个命令行参数传递，超过这个长度时系统会拒绝。
const MAX_SCRIPT: usize = 96 << 10;

/// 选路、SSH 授权都在核心里，扩展不必自己实现。核心自己失败（设备离线、超时）时退出 255 并说明原因。
pub fn node_exec(args: &[String]) -> i32 {
    let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| arg(args, i + 1));
    let timeout = option("--timeout").map_or(Some(60), |t| t.parse::<u64>().ok()).filter(|t| (1..=3600).contains(t));
    let (Some(node), Some(timeout)) = (option("--node"), timeout) else {
        eprintln!("用法：hb internal node-exec --node <设备> [--timeout <秒>]（脚本从标准输入读取）");
        return 2;
    };
    let mut script = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut script) {
        eprintln!("无法读取脚本：{e}");
        return 2;
    }
    if script.len() > MAX_SCRIPT {
        eprintln!("脚本超过 {} KB", MAX_SCRIPT >> 10);
        return 2;
    }
    match run_on(node, &script, timeout) {
        Ok(out) => {
            use std::os::unix::process::ExitStatusExt;
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stderr().write_all(&out.stderr);
            out.status.code().unwrap_or_else(|| 128 + out.status.signal().unwrap_or(0))
        }
        Err(e) => {
            eprintln!("{e}");
            255
        }
    }
}

fn run_on(node: &str, script: &str, timeout: u64) -> Result<Output, String> {
    let fleet = crate::config::load_fleet()?;
    let local = crate::config::load_node().name;
    let argv = if node == local {
        vec!["sh".to_string(), "-c".into(), script.into()]
    } else {
        let host = fleet.host(node).ok_or_else(|| format!("舰队配置里没有设备 {node}"))?;
        if fleet.node(&host.name).is_some() && crate::roles::machine_state(host.hc()) == "connected" {
            if let Some(why) = crate::roles::offline_reason(&fleet, host.hc()) {
                return Err(why);
            }
            return crate::roles::hc_exec(host.hc(), script, timeout);
        }
        crate::devcall::remote_argv(&fleet, &host.name, script)?
    };
    crate::hc::run(&argv, Duration::from_secs(timeout), None).ok_or_else(|| format!("{node}：无法执行或超时（{timeout} 秒）"))
}

pub fn pipe_tcp(args: &[String]) -> i32 {
    let Some(port) = arg(args, 0).and_then(|p| p.parse::<u16>().ok()) else {
        eprintln!("用法：hb internal relay-tcp <端口>");
        return 2;
    };
    let sock = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("连不上 127.0.0.1:{port}：{e}");
            return 1;
        }
    };
    let mut up = match sock.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    // 上行：标准输入读完后半关闭写方向；进程随下行结束而退出。
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 65536];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if up.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = up.shutdown(Shutdown::Write);
    });
    let mut down = sock;
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 65536];
    loop {
        match down.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stdout.write_all(&buf[..n]).and_then(|_| stdout.flush()).is_err() {
                    break;
                }
            }
        }
    }
    0
}

/// `hc ls --json` 输出里各终端的地址。
pub fn addresses(text: &str) -> Result<Vec<String>, String> {
    let data: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let terminals = data.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default();
    terminals
        .iter()
        .map(|t| match t.get("address") {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(v) => Ok(v.to_string()),
            None => Err("终端缺少 address".to_string()),
        })
        .collect()
}

pub fn hc_addresses(_args: &[String]) -> i32 {
    let mut text = String::new();
    if std::io::stdin().read_to_string(&mut text).is_err() {
        return 1;
    }
    match addresses(&text) {
        Ok(list) => {
            for a in list {
                println!("{a}");
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// 去掉旧区块（可能有多个）、补齐末尾换行后追加新区块。
pub fn merged(old: &str, block: &str, begin: &str, end: &str) -> String {
    let re = regex::Regex::new(&format!("(?s){}.*?{}\n?", regex::escape(begin), regex::escape(end))).expect("区块正则");
    let mut new = re.replace_all(old, "").into_owned();
    if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    new + block
}

pub fn merge_block(args: &[String]) -> i32 {
    let Some(path) = arg(args, 0) else {
        eprintln!("用法：hb internal merge-block <文件>");
        return 2;
    };
    match merge_file(std::path::Path::new(path), crate::fleet_ops::BEGIN, crate::fleet_ops::END) {
        Ok(true) => println!("已更新 {path}"),
        Ok(false) => println!("无需更新 {path}"),
        Err(e) => {
            eprintln!("{path}：{e}");
            return 1;
        }
    }
    0
}

pub fn merge_file(p: &std::path::Path, begin: &str, end: &str) -> Result<bool, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::metadata(p).ok();
    let old = match &meta {
        Some(_) => std::fs::read_to_string(p).map_err(|e| e.to_string())?,
        None => String::new(),
    };
    let mut block = String::new();
    std::io::stdin().read_to_string(&mut block).map_err(|e| e.to_string())?;
    let new = merged(&old, &block, begin, end);
    if new == old {
        return Ok(false);
    }
    if let Some(m) = &meta {
        // 备份保留内容、权限与修改时间。
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let bak = format!("{}.hf-{secs}.bak", p.display());
        std::fs::copy(p, &bak).map_err(|e| e.to_string())?;
        if let Ok(t) = m.modified() {
            if let Ok(f) = std::fs::File::options().write(true).open(&bak) {
                let _ = f.set_modified(t);
            }
        }
    }
    std::fs::write(p, &new).map_err(|e| e.to_string())?;
    if let Some(m) = &meta {
        std::os::unix::fs::chown(p, Some(m.uid()), Some(m.gid())).map_err(|e| e.to_string())?;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m.mode() & 0o777)).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// 在时限内执行命令并取得输出；超时时结束子进程并返回 None。
fn run_timeout(mut cmd: Command, timeout: Duration) -> Option<Output> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let mut err = child.stderr.take()?;
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(Output { status, stdout: t_out.join().unwrap_or_default(), stderr: t_err.join().unwrap_or_default() })
}

fn realpath(p: &str) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.into())
}

pub fn herdr_sessions(args: &[String]) -> i32 {
    let (Some(exe), Some(path)) = (arg(args, 0), arg(args, 1)) else {
        eprintln!("用法：hb internal herdr-sessions <herdr> <会话列表 JSON 文件>");
        return 2;
    };
    let data: Value = match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{path}：{e}");
            return 1;
        }
    };
    let sessions = data.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default();
    let socket_of = |s: &Value| s.get("socket_path").and_then(Value::as_str).unwrap_or("").to_string();
    let paths: Vec<String> = sessions.iter().map(socket_of).collect();
    // 默认 socket 链接到另一个会话（Whip 扫码配对）时是同一个服务端，按未运行处理。
    let alias = |p: &str| {
        !p.is_empty()
            && std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
            && paths.iter().any(|o| o != p && realpath(o) == realpath(p))
    };
    let mut out = Vec::new();
    for s in &sessions {
        let socket = socket_of(s);
        let name = s.get("name").cloned().unwrap_or(Value::Null);
        let mut running = s.get("running").is_some_and(crate::config::truthy);
        if running && alias(&socket) {
            running = false;
        }
        let mut snapshot = Value::Null;
        if running {
            let mut cmd = Command::new(exe);
            cmd.args(["api", "snapshot"]).env("HERDR_SOCKET_PATH", &socket);
            if let Some(o) = run_timeout(cmd, Duration::from_secs(10)) {
                if let Ok(d) = serde_json::from_slice::<Value>(&o.stdout) {
                    let d = d.get("result").cloned().unwrap_or(d);
                    snapshot = d.get("snapshot").cloned().unwrap_or(d);
                }
            }
        }
        out.push(json!({"name": name, "running": running, "socket": socket, "snapshot": snapshot}));
    }
    println!("{}", Value::Array(out));
    0
}

pub fn herdr_start(args: &[String]) -> i32 {
    let (Some(exe), Some(name)) = (arg(args, 0), arg(args, 1)) else {
        eprintln!("用法：hb internal herdr-start <herdr> <会话名>");
        return 2;
    };
    // 经 hc exec 执行：带着 HC_SCOPE 启动的 server 会在 exec 返回后被一起结束。
    let env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| !k.starts_with("HERDR_") && !k.starts_with("HC_")).collect();
    let is_running = || {
        let mut cmd = Command::new(exe);
        cmd.args(["session", "list", "--json"]).env_clear().envs(env.iter().cloned());
        let Some(o) = run_timeout(cmd, Duration::from_secs(10)) else { return false };
        if !o.status.success() {
            return false;
        }
        let Ok(data) = serde_json::from_slice::<Value>(&o.stdout) else { return false };
        data.get("sessions").and_then(Value::as_array).is_some_and(|list| {
            list.iter().any(|s| s.get("name").and_then(Value::as_str) == Some(name) && s.get("running").is_some_and(crate::config::truthy))
        })
    };
    if is_running() {
        println!("already_running");
        return 0;
    }
    let mut cmd = Command::new(exe);
    cmd.arg("server").env_clear().envs(env.iter().cloned()).env("HERDR_SESSION", name);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    crate::session_write::detach(&mut cmd);
    if let Err(e) = cmd.spawn() {
        eprintln!("{exe}：{e}");
        return 1;
    }
    for _ in 0..50 {
        if is_running() {
            println!("started");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("Herdr 会话 {name} 启动超时");
    4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_replaces_blocks() {
        let (b, e) = ("# >>> B >>>", "# <<< E <<<");
        let old = format!("a\n{b}\nk1\n{e}\nz");
        assert_eq!(merged(&old, &format!("{b}\nk2\n{e}\n"), b, e), format!("a\nz\n{b}\nk2\n{e}\n"));
        assert_eq!(merged("", "x\n", b, e), "x\n");
        let same = format!("a\n{b}\nk\n{e}\n");
        assert_eq!(merged(&same, &format!("{b}\nk\n{e}\n"), b, e), same);
        assert_eq!(merged(&format!("{b}\n1\n{e}\n{b}\n2\n{e}\n"), "", b, e), "");
    }

    #[test]
    fn hc_addresses_parse() {
        assert_eq!(addresses(r#"{"terminals":[{"address":"m:1"},{"address":"m:2"}]}"#).unwrap(), vec!["m:1", "m:2"]);
        assert_eq!(addresses("{}").unwrap(), Vec::<String>::new());
        assert!(addresses("x").is_err());
    }

    #[test]
    fn port_check_local() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port().to_string();
        assert_eq!(port_check(&["127.0.0.1".into(), port.clone(), "2".into()]), 0);
        drop(l);
        // 关闭后的随机端口可能马上被并行的测试占用；用没有服务监听的 1 号端口测“连不上”。
        assert_eq!(port_check(&["127.0.0.1".into(), "1".into(), "2".into()]), 1);
        assert_eq!(port_check(&[]), 2);
    }
}
