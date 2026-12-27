//! `hb launch [--in-hc] [--relay-site 站点] <入口> [参数...]`：agent 启动器。
//! shell.sh 中每个入口函数都调用它。带站点标识时由接管这个 agent 的扩展给出 Key，只经子进程环境传递，本进程等待 CLI 退出后清理恢复标签。

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::agents::Agent;
use crate::config::{self, truthy};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{hc, pyjson};

fn matches_flag(arg: &str, flag: &str) -> bool {
    flag.starts_with('-') && (arg == flag || arg.starts_with(&format!("{flag}=")))
}

fn mode_chosen(agent: &Agent, args: &[String]) -> bool {
    let flags: Vec<&String> = agent.mode_flags.iter().chain(agent.yolo_args.iter()).collect();
    for arg in args {
        if arg == "--" {
            break;
        }
        if flags.iter().any(|f| matches_flag(arg, f)) {
            return true;
        }
    }
    false
}

fn has_flag(args: &[String], flags: &[&str]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if flags.iter().any(|f| arg == f || arg.starts_with(&format!("{f}="))) {
            return true;
        }
    }
    false
}

fn build_args(agent: &Agent, args: &[String], yolo: bool, extra: &[String]) -> Vec<String> {
    let mut prefix: Vec<String> = Vec::new();
    for a in agent.default_args.iter().chain(extra.iter()) {
        if !has_flag(args, &[a.as_str()]) && !prefix.contains(a) {
            prefix.push(a.clone());
        }
    }
    if yolo && !agent.yolo_args.is_empty() && !mode_chosen(agent, args) {
        prefix.extend(agent.yolo_args.iter().cloned());
    }
    prefix.extend(args.iter().cloned());
    prefix
}

fn repo_profile_args(agent: &Agent, args: Vec<String>, cwd: &Path) -> Vec<String> {
    if !agent.repo_profile || has_flag(&args, &["-p", "--profile"]) {
        return args;
    }
    let root = Command::new("git").args(["rev-parse", "--show-toplevel"]).current_dir(cwd).output().ok().filter(|o| o.status.success());
    let root = root.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    if root.is_empty() {
        return args;
    }
    let profile = Path::new(&root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let home = std::env::var("CODEX_HOME").ok().filter(|h| !h.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".codex"));
    if home.join(format!("{profile}.config.toml")).is_file() {
        let mut out = vec!["-p".to_string(), profile];
        out.extend(args);
        return out;
    }
    args
}

fn persisted_args(agent: &Agent, args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        let name = arg.split('=').next().unwrap_or("");
        let Some((_, arity)) = agent.persist_flags.iter().find(|(k, _)| k == name) else {
            i += 1;
            continue;
        };
        if arg.contains('=') || *arity == 0 {
            out.push(arg.clone());
            i += 1;
        } else {
            let end = (i + 1 + *arity as usize).min(args.len());
            out.extend(args[i..end].iter().cloned());
            i += 1 + *arity as usize;
        }
    }
    out
}

fn session_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

/// 若启动参数已显式指定要恢复的会话 ID，提取并保留，避免 resume 未重发 SessionStart 时丢失 hf.session。
fn explicit_session(agent: &Agent, args: &[String]) -> String {
    if agent.resume.len() < 2 || agent.resume[1] != "{id}" {
        return String::new();
    }
    let head = agent.resume[0].as_str();
    let (flags, subcmd): (Vec<&str>, &str) = if head.starts_with('-') {
        if agent.name == "agy" { (vec![head, "--conversation", "-r"], "") } else { (vec![head], "") }
    } else {
        (vec![], head)
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        for flag in &flags {
            if arg == flag && i + 1 < args.len() {
                let cand = &args[i + 1];
                return if session_ok(cand) { cand.clone() } else { String::new() };
            }
            if let Some(cand) = arg.strip_prefix(&format!("{flag}=")) {
                return if session_ok(cand) { cand.to_string() } else { String::new() };
            }
        }
        if !subcmd.is_empty() && arg == subcmd && i + 1 < args.len() {
            let cand = &args[i + 1];
            if !cand.starts_with('-') && session_ok(cand) {
                return cand.clone();
            }
        }
        i += 1;
    }
    String::new()
}

fn record_launch(terminal: &str, agent: &Agent, args: &[String], cwd: &Path, site: &str) {
    let root = hc::get(terminal).and_then(|i| i.get("pid").cloned()).map(|p| match p {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s,
        _ => String::new(),
    });
    let persisted = Value::Array(persisted_args(agent, args).into_iter().map(Value::String).collect());
    let labels = [
        (hc::L_AGENT, agent.name.clone()),
        (hc::L_ARGS, pyjson::dumps(&persisted)),
        (hc::L_CWD, cwd.to_string_lossy().into_owned()),
        (hc::L_SESSION, explicit_session(agent, args)),
        (hc::L_ROOT, root.unwrap_or_default()),
        (hc::L_RELAY, site.to_string()),
    ];
    if let Err(e) = hc::label(terminal, &labels) {
        // 记录失败只影响自动恢复，不能阻止 agent 启动。
        eprintln!("hb: 无法记录会话信息：{e}");
    }
}

/// 不在 hc 中时，把 agent 放进 hc 持久终端再 attach；hc 不可用时返回 None 直接启动。
fn wrap_in_hc(entry: &str, args: &[String], site: &str) -> Option<i32> {
    let exe = hc::find_tool("hc")?;
    let mut argv: Vec<String> = vec!["env".into()];
    for key in ["PATH", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "HB_NO_YOLO", "HERDR_NO_YOLO"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                argv.push(format!("{key}={v}"));
            }
        }
    }
    argv.extend([crate::routes::hf_bin(), "launch".into(), "--in-hc".into()]);
    if !site.is_empty() {
        argv.extend(["--relay-site".into(), site.to_string()]);
    }
    argv.push(entry.into());
    argv.extend(args.iter().cloned());
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    // 窗格外临时包装不加 --keep，避免重启后在后台复活为无人接管的空 bash。
    let mut run: Vec<String> = vec![exe.to_string_lossy().into_owned(), "run".into(), "--bg".into(), "--json".into(), "--no-parent".into(), "--cwd".into(), cwd, "--".into()];
    run.extend(argv);
    let address = match hc::run(&run, Duration::from_secs(30), None) {
        Some(o) if o.status.success() => serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v.get("address").and_then(Value::as_str).map(str::to_string)),
        Some(o) => {
            eprintln!("hb: 无法放进 hc，直接启动：hc run 失败：{}", String::from_utf8_lossy(&o.stderr).trim());
            return None;
        }
        None => {
            eprintln!("hb: 无法放进 hc，直接启动：hc run 失败：超时");
            return None;
        }
    };
    let address = address?;
    let err = Command::new(&exe).args(["attach", &address]).exec();
    eprintln!("hb: {err}");
    Some(1)
}

/// 启动 agent；site 非空时注入扩展给出的 Key 并作为子进程运行。错误文字由调用方加前缀。
pub fn launch(entry: &str, args: Vec<String>, in_hc: bool, site: &str, fleet: Option<config::Fleet>) -> Result<i32, String> {
    let fleet = match fleet {
        Some(f) => f,
        None => config::load_fleet()?,
    };
    let node = config::load_node().name;
    let agent = fleet.agent(entry).ok_or_else(|| format!("'未知 agent：{entry}'"))?.clone();
    let Some(exe) = agent.commands.iter().find_map(|c| hc::which(c)) else {
        eprintln!("hb: 未找到 {} 的可执行文件（尝试过：{}）", agent.name, agent.commands.join(" "));
        return Ok(127);
    };
    let terminal = hc::current_terminal();
    if terminal.is_none() && !in_hc && truthy(&fleet.setting("hc_wrap", Some(&node), Some(&agent.name))) {
        if let Some(code) = wrap_in_hc(entry, &args, site) {
            return Ok(code);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let args = repo_profile_args(&agent, args, &cwd);
    let no_yolo = ["HB_NO_YOLO", "HERDR_NO_YOLO"].iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    let yolo = truthy(&fleet.setting("yolo", Some(&node), Some(&agent.name))) && !no_yolo;
    let extra: Vec<String> = match fleet.setting("extra_args", Some(&node), Some(&agent.name)) {
        Value::Array(items) => items.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
        Value::String(s) => s.chars().map(|c| c.to_string()).collect(),
        _ => vec![],
    };
    let mut final_args = build_args(&agent, &args, yolo, &extra);
    let mut env: Vec<(String, Option<String>)> = Vec::new();
    if !site.is_empty() {
        fleet.node(&node).ok_or_else(|| format!("'{node}'"))?;
        let found = crate::ext::launch_env(&agent.name, &node, site, &final_args, false)?;
        (final_args, env) = (found.args, found.env);
        for (name, to) in found.forwards {
            env.retain(|(k, _)| *k != name);
            env.push((name, Some(forward(to)?)));
        }
        for line in found.notes {
            eprintln!("{line}");
        }
    }
    if let Some(t) = &terminal {
        record_launch(t, &agent, &args, &cwd, site);
    }
    if !site.is_empty() {
        return run_child(terminal.as_deref(), &exe, &final_args, &env);
    }
    let err = Command::new(&exe).arg0(&exe).args(&final_args).exec();
    Err(err.to_string())
}

/// 本进程运行期间把一个本机端口转到固定地址，返回本机的 HTTP 地址；不读取经过的内容。
fn forward(to: std::net::SocketAddr) -> Result<String, String> {
    use std::net::{Shutdown, TcpListener, TcpStream};
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut client) = incoming else { break };
            std::thread::spawn(move || {
                let Ok(mut server) = TcpStream::connect_timeout(&to, Duration::from_secs(10)) else { return };
                let (Ok(mut reader), Ok(mut writer)) = (client.try_clone(), server.try_clone()) else { return };
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut reader, &mut writer);
                    let _ = writer.shutdown(Shutdown::Write);
                });
                let _ = std::io::copy(&mut server, &mut client);
                let _ = client.shutdown(Shutdown::Both);
            });
        }
    });
    Ok(format!("http://{local}"))
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// waitpid；被 SIGINT 打断时返回 None。
fn wait_child(pid: libc::pid_t, nohang: bool) -> Option<i32> {
    let mut status = 0;
    let r = unsafe { libc::waitpid(pid, &mut status, if nohang { libc::WNOHANG } else { 0 }) };
    if r != pid {
        return None;
    }
    Some(if libc::WIFSIGNALED(status) { -libc::WTERMSIG(status) } else { libc::WEXITSTATUS(status) })
}

fn wait_for(pid: libc::pid_t, seconds: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        if wait_child(pid, true).is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// 直接管理带 Key 的 CLI 子进程，只有本进程正常观察到退出才清理恢复标签。
fn run_child(terminal: Option<&str>, exe: &Path, args: &[String], env: &[(String, Option<String>)]) -> Result<i32, String> {
    let mut command = Command::new(exe);
    command.arg0(exe).args(args);
    for (key, value) in env {
        match value {
            Some(v) => command.env(key, v),
            None => command.env_remove(key),
        };
    }
    // Ctrl-C 通常已送到同一前台进程组里的 CLI；本进程只记下来，等它退出。
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_sigint as *const () as usize;
    unsafe { libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) };
    let child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(t) = terminal {
                let _ = hc::label(t, &[(hc::L_RELAY, String::new())]);
            }
            return Err(crate::util::os_error(&e, Some(exe)));
        }
    };
    let pid = child.id() as libc::pid_t;
    let code = loop {
        if let Some(code) = wait_child(pid, false) {
            break code;
        }
        if INTERRUPTED.load(Ordering::SeqCst) {
            // 短暂等待后兜底终止。
            if !wait_for(pid, 2) {
                unsafe { libc::kill(pid, libc::SIGTERM) };
                if !wait_for(pid, 2) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    wait_child(pid, false);
                }
            }
            break 130;
        }
    };
    if let Some(t) = terminal {
        // Claude 的 SessionEnd 可能先清一次；这里兜底清除会话和站点标识。
        if let Err(e) = hc::label(t, &[(hc::L_SESSION, String::new()), (hc::L_RELAY, String::new())]) {
            eprintln!("hb: 无法清理会话信息：{e}");
        }
    }
    Ok(code)
}

pub fn main(args: &[OsString]) -> i32 {
    let mut rest: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut in_hc = false;
    let mut site = String::new();
    loop {
        match rest.first().map(String::as_str) {
            Some("--in-hc") => {
                in_hc = true;
                rest.remove(0);
            }
            Some("--relay-site") => {
                if rest.len() < 2 {
                    eprintln!("hb launch：--relay-site 缺少站点名");
                    return 2;
                }
                site = rest[1].clone();
                rest.drain(..2);
            }
            _ => break,
        }
    }
    if rest.is_empty() {
        eprintln!("用法：hb launch <agent> [参数...]");
        return 2;
    }
    let entry = rest.remove(0);
    // 由扩展调用时，核心给扩展加的变量不带进长期会话。
    crate::ext::clean_env();
    match launch(&entry, rest, in_hc, &site, None) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb launch：{e}");
            1
        }
    }
}
