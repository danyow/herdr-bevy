// `herdr_call` 移植自 herdr-bridge 的 herdr_client.py（https://github.com/awu5425/herdr-bridge），用 Rust 改写。
// MIT，Copyright (c) 2026 awu5425。许可证全文见仓库根目录的 LICENSE.herdr-bridge。

//! `hb pane-shell`：Herdr 窗格的默认 shell。
//!
//! 每个 Herdr 窗格对应一个 hc 持久终端：已有带 hf.pane.<本机>.<会话>=<窗格> label 的 live 终端时 attach 回去；
//! HB_ATTACH 指定终端时 attach 并打上同样的 label；否则在 hc 中新建运行用户 shell 的 keep 终端再 attach。
//! 任何一步失败都退回普通 shell，保证窗格始终可用。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{config, hc, paths};

const L_PANE: &str = "hf.pane";

fn user_shell() -> String {
    let shell = ["HB_REAL_SHELL", "SHELL"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_else(|| "/bin/sh".into());
    if Path::new(&shell).exists() { shell } else { "/bin/sh".into() }
}

fn fallback(reason: &str) -> ! {
    eprintln!("hb: {reason}，使用普通 shell");
    let shell = user_shell();
    let mut command = Command::new(&shell);
    if std::env::var_os("HB_LOGIN_SHELL").is_some_and(|v| !v.is_empty()) {
        command.arg("-l");
    }
    let err = command.exec();
    eprintln!("hb: 无法启动 {shell}：{err}");
    std::process::exit(127);
}

/// …/sessions/<名>/herdr.sock → <名>；默认会话位于 ~/.config/herdr/herdr.sock。
pub fn session_name_from_socket(path: &str) -> String {
    let p = Path::new(path);
    match (p.parent(), p.parent().and_then(Path::parent)) {
        (Some(dir), Some(up)) if up.file_name().is_some_and(|n| n == "sessions") => dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        _ => "default".into(),
    }
}

/// Herdr socket 的一次请求。
pub fn herdr_call(socket: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket).map_err(|e| crate::util::os_error(&e, None))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let id: String = format!("{:012x}", std::process::id() as u64 ^ (crate::work::now_nanos() & 0xffff_ffff_ffff));
    let request = json!({"id": id, "method": method, "params": params}).to_string() + "\n";
    stream.write_all(request.as_bytes()).map_err(|e| crate::util::os_error(&e, None))?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).map_err(|e| crate::util::os_error(&e, None))?;
    if line.is_empty() {
        return Err(format!("eof: Herdr 在响应 {method} 前关闭了连接"));
    }
    let payload: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    if let Some(err) = payload.get("error") {
        return Err(format!("{}: {}", err.get("code").map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).unwrap_or("unknown".into()), err.get("message").and_then(Value::as_str).unwrap_or("")));
    }
    Ok(payload.get("result").cloned().unwrap_or(json!({})))
}

fn pane_context(socket: Option<&str>, pane: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    let Some(socket) = socket.filter(|s| !s.is_empty()) else { return out };
    let Ok(result) = herdr_call(socket, "session.snapshot", json!({}), Duration::from_secs(3)) else { return out };
    let snap = result.get("snapshot").cloned().unwrap_or(result);
    let Some(info) = snap.get("panes").and_then(Value::as_array).and_then(|p| p.iter().find(|p| p.get("pane_id").and_then(Value::as_str) == Some(pane))) else { return out };
    let text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(v) if config::truthy(v) => v.to_string(),
        _ => String::new(),
    };
    let ws = snap.get("workspaces").and_then(Value::as_array).and_then(|w| w.iter().find(|w| w.get("workspace_id") == info.get("workspace_id"))).cloned().unwrap_or(json!({}));
    out.insert("workspace_id".into(), json!(text(info.get("workspace_id"))));
    out.insert("tab_id".into(), json!(text(info.get("tab_id"))));
    out.insert("workspace_label".into(), json!(text(ws.get("label"))));
    out
}

fn ctx_get<'a>(ctx: &'a serde_json::Map<String, Value>, key: &str) -> &'a str {
    ctx.get(key).and_then(Value::as_str).unwrap_or("")
}

fn target_machine(label: &str) -> Option<String> {
    if label.is_empty() {
        return None;
    }
    let data = hc::call(&["machine", "ls"], Duration::from_secs(20)).ok()?;
    let list = data.get("machines").and_then(Value::as_array).cloned().or_else(|| data.as_array().cloned()).unwrap_or_default();
    list.iter().any(|m| m.get("state").and_then(Value::as_str) == Some("connected") && m.get("name").and_then(Value::as_str) == Some(label)).then(|| label.to_string())
}

pub(crate) fn digest(parts: &[&str]) -> String {
    let hex: String = Sha256::digest(parts.join("\0").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    hex[..30].to_string()
}

fn app_ids(node: &str, session: &str, ctx: &serde_json::Map<String, Value>) -> Vec<(String, String)> {
    let (ws, tab) = (ctx_get(ctx, "workspace_id"), ctx_get(ctx, "tab_id"));
    if ws.is_empty() || tab.is_empty() {
        return vec![];
    }
    crate::mirror::labels(node, session, ws, tab)
}

fn app_link(fleet: Option<&config::Fleet>) -> bool {
    fleet.and_then(|f| f.raw.get("app")).and_then(|a| a.get("link")).is_none_or(config::truthy)
}

fn daemon_running() -> bool {
    use std::os::unix::io::AsRawFd;
    let path = paths::state_dir().join("daemon.lock");
    let _ = std::fs::create_dir_all(paths::state_dir());
    let Ok(file) = std::fs::OpenOptions::new().append(true).create(true).open(&path) else { return false };
    let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if got {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    !got
}

/// 非控制端没有系统服务：开窗格时确认仅桥接的守护进程在运行。
fn ensure_bridge_daemon() {
    if daemon_running() {
        return;
    }
    let binary = hc::which("hb").unwrap_or_else(|| paths::home().join(".local/bin/hb"));
    let _ = std::fs::create_dir_all(paths::state_dir());
    let output = std::fs::OpenOptions::new().append(true).create(true).open(paths::state_dir().join("daemon.out"));
    let Ok(output) = output else { return };
    let mut command = Command::new(binary);
    command.arg("daemon").stdin(Stdio::null()).stdout(output.try_clone().map(Stdio::from).unwrap_or(Stdio::null())).stderr(Stdio::from(output));
    command.env_remove("HC_SCOPE").env_remove("HC_TERMINAL_ID");
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    if let Err(e) = command.spawn() {
        eprintln!("hb: 无法启动桥接守护进程：{e}");
    }
}

fn find_bound(node: &str, session: &str, pane: &str) -> Result<Option<String>, String> {
    let data = hc::call(&["ls", "--label", &format!("{L_PANE}.{node}.{session}={pane}")], Duration::from_secs(20))?;
    Ok(data.get("terminals").and_then(Value::as_array).and_then(|ts| {
        ts.iter().find(|t| t.get("state").and_then(Value::as_str) == Some("live")).and_then(|t| t.get("address").and_then(Value::as_str).map(str::to_string))
    }))
}

pub fn run_bg(argv: &[String], cwd: Option<&str>, on: Option<&str>, labels: &[(String, String)]) -> Result<String, String> {
    let exe = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let mut args: Vec<String> = vec![exe.to_string_lossy().into_owned(), "run".into(), "--bg".into(), "--json".into(), "--no-parent".into(), "--keep".into()];
    if let Some(cwd) = cwd {
        args.extend(["--cwd".into(), cwd.into()]);
    }
    if let Some(on) = on {
        args.extend(["--on".into(), on.into()]);
    }
    for (k, v) in labels {
        args.extend(["--label".into(), format!("{k}={v}")]);
    }
    if !argv.is_empty() {
        args.push("--".into());
        args.extend(argv.iter().cloned());
    }
    let output = hc::run(&args, Duration::from_secs(30), None);
    match output {
        Some(o) if o.status.success() => serde_json::from_slice::<Value>(&o.stdout)
            .ok()
            .and_then(|v| v.get("address").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| "hc run 返回格式无效".into()),
        Some(o) => Err(format!("hc run 失败：{}", String::from_utf8_lossy(&o.stderr).trim())),
        None => Err("hc run 失败：超时".into()),
    }
}

fn core_pid() -> Option<i64> {
    hc::call(&["server", "status"], Duration::from_secs(5)).ok().and_then(|v| v.get("pid").and_then(Value::as_i64))
}

static SIGNALLED: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signum: i32) {
    SIGNALLED.store(signum, Ordering::SeqCst);
}

fn path_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/_.-~".contains(b) {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn cwd_from_event(line: &str, target: &str) -> Option<std::path::PathBuf> {
    let event: Value = serde_json::from_str(line).ok()?;
    let params = event.get("params").cloned().unwrap_or(json!({}));
    let cwd = if params.get("type").and_then(Value::as_str) == Some("foreground") && params.get("terminal").and_then(Value::as_str) == Some(target) {
        params.get("data").and_then(|d| d.get("cwd")).cloned()
    } else {
        let terminals = event.get("terminals").or_else(|| params.get("terminals")).and_then(Value::as_array).cloned().unwrap_or_default();
        terminals.iter().find(|t| t.get("address").and_then(Value::as_str) == Some(target)).and_then(|t| {
            t.get("foreground").and_then(|f| f.get("cwd")).filter(|c| config::truthy(c)).or_else(|| t.get("cwd")).cloned()
        })
    };
    let path = std::path::PathBuf::from(cwd?.as_str()?);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

/// 同步桥接进程目录，让 Herdr 创建窗格时跟随真实终端。
fn follow_cwd(exe: String, target: String, stop: Arc<AtomicBool>) {
    let mut last: Option<std::path::PathBuf> = None;
    while !stop.load(Ordering::SeqCst) {
        let child = Command::new(&exe).args(["events", "--terminal", &target, "--json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        if let Ok(mut child) = child {
            let stdout = child.stdout.take().unwrap();
            let pid = child.id() as i32;
            let watcher_stop = stop.clone();
            // 窗格结束时由 watcher 结束 events 进程，阻塞的读取随之返回。
            let watcher = std::thread::spawn(move || {
                while !watcher_stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(250));
                }
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            });
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Some(cwd) = cwd_from_event(&line, &target) else { continue };
                if last.as_ref() == Some(&cwd) || std::env::set_current_dir(&cwd).is_err() {
                    continue;
                }
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(format!("\x1b]7;{}\x07", path_uri(&cwd)).as_bytes());
                let _ = out.flush();
                last = Some(cwd);
            }
            let _ = child.kill();
            let _ = child.wait();
            if stop.load(Ordering::SeqCst) {
                let _ = watcher.join();
                return;
            }
            drop(watcher);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn attach_loop(exe: &str, target: &str) -> i32 {
    let local = !target.contains('/');
    unsafe {
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP] {
            libc::signal(sig, libc::SIG_IGN);
        }
        if local {
            for sig in [libc::SIGHUP, libc::SIGTERM] {
                libc::signal(sig, on_signal as *const () as libc::sighandler_t);
            }
        }
    }
    loop {
        let core = core_pid();
        let mut command = Command::new(exe);
        command.args(["attach", target]);
        unsafe {
            command.pre_exec(|| {
                for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGHUP, libc::SIGTERM] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let Ok(mut attached) = command.spawn() else { return 1 };
        let stop = Arc::new(AtomicBool::new(false));
        let follower = local.then(|| {
            let (exe, target, stop) = (exe.to_string(), target.to_string(), stop.clone());
            std::thread::spawn(move || follow_cwd(exe, target, stop))
        });
        loop {
            let signum = SIGNALLED.load(Ordering::SeqCst);
            if signum != 0 {
                stop.store(true, Ordering::SeqCst);
                let _ = attached.kill();
                let _ = attached.wait();
                return 128 + signum;
            }
            match attached.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        stop.store(true, Ordering::SeqCst);
        if let Some(f) = follower {
            let _ = f.join();
        }
        let info = hc::get(target);
        let state = |i: &Value| i.get("state").and_then(Value::as_str).map(str::to_string);
        if let Some(i) = &info {
            if state(i).as_deref() == Some("live") && core_pid() == core {
                return 0; // 用户 detach
            }
            if state(i).as_deref() != Some("live") && i.get("reason").and_then(Value::as_str) != Some("server_stop") {
                return 0; // 终端已结束
            }
        }
        if local && info.is_none() && core.is_some() && core_pid() == core {
            return 0; // 已被 hc rm
        }
        eprint!("\r\nhb: hc 连接中断，等待 {target} 恢复…（Ctrl+\\ 不可用，关闭窗格即可放弃）\n");
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut recovered = false;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(1));
            if hc::get(target).is_some_and(|i| state(&i).as_deref() == Some("live")) {
                recovered = true;
                break;
            }
        }
        if !recovered {
            return 0;
        }
    }
}

pub fn main() -> i32 {
    // Herdr 直接启动本程序，窗格就是边界：继承来的 HC_* 属于启动 Herdr 的那个终端。
    for var in ["HC_TERMINAL_ID", "HC_TERMINAL_SOCKET", "HC_SCOPE"] {
        unsafe { std::env::remove_var(var) };
    }
    if std::env::var_os("HB_BRIDGE_DISABLE").is_some_and(|v| !v.is_empty()) {
        fallback("已禁用桥接");
    }
    let Some(pane) = std::env::var("HERDR_PANE_ID").ok().filter(|p| !p.is_empty()) else { fallback("不在 Herdr 窗格中") };
    let socket = std::env::var("HERDR_SOCKET_PATH").ok().filter(|s| !s.is_empty());
    let session = match &socket {
        Some(s) => session_name_from_socket(s),
        None => std::env::var("HERDR_SESSION").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "default".into()),
    };
    let local = config::load_node();
    let node = local.name.clone();
    if !local.controller {
        ensure_bridge_daemon();
    }
    let Some(exe) = hc::find_tool("hc") else { fallback("找不到 hc，请先安装 herdr-core") };
    let exe = exe.to_string_lossy().into_owned();
    let attach = std::env::var("HB_ATTACH").unwrap_or_default();
    unsafe { std::env::remove_var("HB_ATTACH") };
    let key = format!("{L_PANE}.{node}.{session}");
    let result = (|| -> Result<String, String> {
        let bound = if attach.is_empty() { find_bound(&node, &session, &pane)? } else { Some(attach.clone()) };
        let fleet = config::load_fleet().ok();
        if let Some(target) = bound {
            let mut labels: Vec<(&str, String)> = vec![(key.as_str(), pane.clone())];
            let mut extra = Vec::new();
            if !attach.is_empty() && app_link(fleet.as_ref()) {
                let has_space = hc::get(&target).and_then(|i| i.get("labels").and_then(|l| l.get("herdr.space")).cloned()).is_some_and(|v| config::truthy(&v));
                if !has_space {
                    extra = app_ids(&node, &session, &pane_context(socket.as_deref(), &pane));
                }
            }
            labels.extend(extra.iter().map(|(k, v)| (k.as_str(), v.clone())));
            hc::label(&target, &labels)?;
            return Ok(target);
        }
        let ctx = pane_context(socket.as_deref(), &pane);
        let machine = target_machine(ctx_get(&ctx, "workspace_label"));
        let mut labels = vec![(key.clone(), pane.clone())];
        if app_link(fleet.as_ref()) {
            labels.extend(app_ids(&node, &session, &ctx));
        }
        let argv = if machine.is_some() { vec![] } else { vec![user_shell()] };
        let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        run_bg(&argv, if machine.is_some() { None } else { Some(&cwd) }, machine.as_deref(), &labels)
    })();
    match result {
        Ok(target) => attach_loop(&exe, &target),
        Err(e) => fallback(&e),
    }
}
