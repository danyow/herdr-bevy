//! hc（herdr-core）CLI 的薄封装。

#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

pub const L_AGENT: &str = "hf.agent";
pub const L_ARGS: &str = "hf.args";
pub const L_CWD: &str = "hf.cwd";
pub const L_SESSION: &str = "hf.session";
pub const L_ROOT: &str = "hf.root";
pub const L_CMD: &str = "hf.cmd";
pub const L_KEEP: &str = "hf.keep";
pub const L_RESTORED: &str = "hf.restored";
pub const L_RELAY: &str = "hf.relay";

/// PATH 之外查找工具的目录。
pub fn tool_dirs() -> Vec<PathBuf> {
    let home = crate::paths::home();
    vec![home.join(".local/bin"), home.join(".cargo/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into(), "/opt/local/bin".into(), "/usr/bin".into()]
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| crate::util::is_executable(p))
}

/// 先查 PATH，再查 tool_dirs()。
pub fn find_tool(name: &str) -> Option<PathBuf> {
    which(name).or_else(|| tool_dirs().into_iter().map(|d| d.join(name)).find(|p| crate::util::is_executable(p)))
}

/// 运行命令并收集输出，超时则结束进程；命令不存在或超时返回 None。
pub fn run(argv: &[String], timeout: Duration, input: Option<&str>) -> Option<std::process::Output> {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    run_command(command, timeout, input)
}

/// 同 run，但先去掉以 drop_prefix 开头的环境变量，再设置 extra。
pub fn run_env(argv: &[String], timeout: Duration, input: Option<&str>, drop_prefix: &str, extra: &[(&str, String)]) -> Option<std::process::Output> {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    if !drop_prefix.is_empty() {
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with(drop_prefix) {
                command.env_remove(key);
            }
        }
    }
    for (key, value) in extra {
        command.env(key, value);
    }
    run_command(command, timeout, input)
}

pub fn run_command(mut command: Command, timeout: Duration, input: Option<&str>) -> Option<std::process::Output> {
    use std::io::Write;
    let child = command
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                crate::util::debug(&format!("命令不存在：{}", command.get_program().to_string_lossy()));
            }
            return None;
        }
    };
    if let Some(text) = input {
        let mut stdin = child.stdin.take()?;
        let data = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let id = child.id();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result.ok(),
        Err(_) => {
            unsafe {
                libc::kill(id as i32, libc::SIGKILL);
            }
            None
        }
    }
}

pub fn call(args: &[&str], timeout: Duration) -> Result<Value, String> {
    let hc = find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let mut argv = vec![hc.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv.push("--json".into());
    let output = run(&argv, timeout, None).ok_or_else(|| format!("hc {} 执行失败或超时", args[0]))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(if output.stderr.is_empty() { &output.stdout } else { &output.stderr }).trim().to_string();
        return Err(format!("hc {}: {err}", args.iter().take(2).copied().collect::<Vec<_>>().join(" ")));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

pub fn get(terminal: &str) -> Option<Value> {
    call(&["get", terminal], Duration::from_secs(20)).ok().filter(|v| v.is_object())
}

/// 设置 label；值为空字符串表示删除。
pub fn label(terminal: &str, labels: &[(&str, String)]) -> Result<(), String> {
    if labels.is_empty() {
        return Ok(());
    }
    let pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut args = vec!["label", terminal];
    args.extend(pairs.iter().map(String::as_str));
    call(&args, Duration::from_secs(20)).map(|_| ())
}

/// 当前进程真正所在的 hc 终端：HC_TERMINAL_ID 的根进程是本进程的祖先，且中间没有 Herdr 服务进程。
pub fn current_terminal() -> Option<String> {
    let terminal = std::env::var("HC_TERMINAL_ID").ok().filter(|t| !t.is_empty())?;
    let root = get(&terminal)?.get("pid").and_then(Value::as_i64)?;
    for (pid, name) in process_chain() {
        if pid == root {
            return Some(terminal);
        }
        if name == "herdr" || name == "herdr-server" {
            return None;
        }
    }
    None
}

/// 从当前进程向上的 (pid, 进程名) 链。
pub fn process_chain() -> Vec<(i64, String)> {
    let mut chain = Vec::new();
    let mut pid = std::process::id() as i64;
    while pid > 1 && chain.len() < 64 {
        let (ppid, name) = parent(pid);
        chain.push((pid, name));
        match ppid {
            Some(p) => pid = p,
            None => break,
        }
    }
    chain
}

fn parent(pid: i64) -> (Option<i64>, String) {
    if let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let (Some(open), Some(close)) = (text.find('('), text.rfind(')')) else { return (None, String::new()) };
        let name = text[open + 1..close].to_string();
        let ppid = text[close + 2..].split_whitespace().nth(1).and_then(|p| p.parse().ok());
        return (ppid, name);
    }
    let output = Command::new("ps").args(["-o", "ppid=,comm=", "-p", &pid.to_string()]).stderr(Stdio::null()).output();
    let Ok(output) = output else { return (None, String::new()) };
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let (ppid, name) = text.split_once(' ').unwrap_or((&text, ""));
    let name = std::path::Path::new(name.trim()).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (ppid.trim().parse().ok(), name)
}
