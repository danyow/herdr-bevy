//! `hb daemon [run|ensure|restart]`。
//!
//! ensure 与 restart 在本机原生执行：systemd 用户服务、launchd，以及没有 systemd 时由 hb 自己
//! 拉起、结束守护进程（容器与非控制端的仅桥接守护进程）。
//! run（守护进程主循环）在 daemon_loop.rs；控制端的定时任务与消费线程在 daemon_ticks.rs、daemon_ctl.rs。

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::args::{Arg, Exit, Parser};
use crate::{apply, config, fleet_sync, hc, paths, skill, util};

const SERVICE: &str = "herdr-bevy";
const LAUNCHD_LABEL: &str = "dev.herdr.bevy";
/// 工作区容器入口在守护进程退出后 sleep 10 秒再拉起。
const SUPERVISED_WAIT: f64 = 15.0;

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb daemon",
        description: "",
        args: vec![Arg::positional("action", "").choices(&["run", "ensure", "restart"]).optional()],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let action = m.value("action").unwrap_or("run").to_string();
    if action == "run" {
        // 约定测试：只运行控制端的一项定时任务（见 daemon_ticks::run_tick）。
        if let Some(name) = std::env::var("HB_DAEMON_TICK").ok().filter(|v| !v.is_empty()) {
            return crate::daemon_ticks::run_tick(&name);
        }
        return crate::daemon_loop::serve();
    }
    let node = config::load_node();
    let result = if action == "restart" { restart_service(node.controller) } else { ensure_service(node.controller) };
    match result {
        Ok(text) => {
            println!("{text}");
            if action == "ensure" {
                // 升级 hb 后刷新已安装的 skill 副本，只更新不新增。
                skill::refresh_quietly();
            }
            0
        }
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

fn no_service() -> bool {
    std::env::var_os("HB_NO_SERVICE").is_some_and(|v| !v.is_empty())
}

/// 命令不存在或超时返回 None；超时记一条警告。
fn run(argv: &[&str], timeout: u64) -> Option<std::process::Output> {
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let r = hc::run(&owned, Duration::from_secs(timeout), None);
    if r.is_none() && hc::which(argv[0]).is_some() {
        util::log("WARNING", &format!("命令超时（{timeout}s）：{}", argv.join(" ")));
    }
    r
}

fn succeeded(r: &Option<std::process::Output>) -> bool {
    r.as_ref().is_some_and(|o| o.status.success())
}

/// 取标准错误，空时取标准输出（去掉首尾空白）；r 为 None 时是“超时”。
fn detail(r: &Option<std::process::Output>) -> String {
    match r {
        Some(o) if !o.stderr.is_empty() => String::from_utf8_lossy(&o.stderr).trim().to_string(),
        Some(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        None => "超时".into(),
    }
}

fn join(head: String, notes: Vec<String>) -> String {
    std::iter::once(head).chain(notes).collect::<Vec<_>>().join("；")
}

fn launchd_plist() -> PathBuf {
    paths::home().join("Library/LaunchAgents/dev.herdr.bevy.plist")
}

/// 容器里常见没有 systemd，此时由 hb 自己管理守护进程。
fn has_systemd() -> bool {
    hc::which("systemctl").is_some() && Path::new("/run/systemd/system").is_dir()
}

/// macOS 没有 /proc，查进程要改用 ps 和信号 0。
fn has_proc() -> bool {
    Path::new("/proc/self").exists()
}

fn getuid() -> u32 {
    unsafe { libc::getuid() }
}

use crate::fleet_ops::daemon_pids;

fn process_alive(pid: i32) -> bool {
    if has_proc() {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// 读取父进程号；读不到时返回 0。
fn parent_pid(pid: i32) -> i64 {
    if has_proc() {
        // comm 可能含空格和括号，取最后一个右括号之后的字段：state ppid ...
        return std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1).map(str::to_string)))
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
    }
    let r = run(&["ps", "-o", "ppid=", "-p", &pid.to_string()], 10);
    let text = r.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    if text.is_empty() { 0 } else { text.parse().unwrap_or(0) }
}

/// 守护进程的父进程还在且不是 init：由容器入口脚本等监管程序拉起，退出后它会重新拉起。
fn supervised(pids: &[i32]) -> bool {
    pids.iter().map(|pid| parent_pid(*pid)).any(|parent| parent > 1 && process_alive(parent as i32))
}

/// 脱离当前会话和 hc 作用域启动守护进程；重复启动由 daemon.lock 拦截。
fn spawn_daemon() -> Result<std::process::Child, String> {
    let binary = hc::which("hb").unwrap_or_else(|| paths::home().join(".local/bin/hb"));
    let state = paths::state_dir();
    std::fs::create_dir_all(&state).map_err(|e| util::os_error(&e, Some(&state)))?;
    let out_path = state.join("daemon.out");
    let output = std::fs::OpenOptions::new().append(true).create(true).open(&out_path).map_err(|e| util::os_error(&e, Some(&out_path)))?;
    let stderr = output.try_clone().map_err(|e| util::os_error(&e, None))?;
    let mut command = Command::new(&binary);
    command.arg("daemon").stdin(Stdio::null()).stdout(Stdio::from(output)).stderr(Stdio::from(stderr));
    // 守护进程不属于发起命令的终端；不丢掉 hc 作用域，经 hc exec 重启后会被一起结束。
    command.env_remove("HC_SCOPE").env_remove("HC_TERMINAL_ID");
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map_err(|e| util::os_error(&e, Some(&binary)))
}

/// 发送信号并等待进程退出，返回仍在运行的进程。
fn signal_and_wait(pids: Vec<i32>, signum: i32, wait: f64) -> Vec<i32> {
    let mut pids = pids;
    for pid in &pids {
        unsafe {
            libc::kill(*pid, signum);
        }
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait);
    while !pids.is_empty() && Instant::now() < deadline {
        pids.retain(|pid| process_alive(*pid));
        if !pids.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    pids
}

fn new_daemons(old: &[i32]) -> bool {
    daemon_pids().iter().any(|pid| !old.contains(pid))
}

/// 结束旧守护进程；监管服务会先拉起新进程，超时没有才由 hb 启动。
fn restart_without_systemd() -> Result<bool, String> {
    let (wait, mut supervisor_wait, settle, kill_wait) = (10.0, 8.0, 5.0, 5.0);
    let pids = daemon_pids();
    let old = pids.clone();
    if !pids.is_empty() && supervised(&pids) {
        // 抢在监管程序之前自己拉起，它稍后再拉起的进程会被 daemon.lock 拦下并每 10 秒重试、刷屏日志。
        supervisor_wait = f64::max(supervisor_wait, SUPERVISED_WAIT);
    }
    let mut pids = signal_and_wait(pids, libc::SIGTERM, wait);
    if !pids.is_empty() {
        let list: Vec<String> = pids.iter().map(i32::to_string).collect();
        util::log("WARNING", &format!("守护进程 {} 在 {wait:.0} 秒内没有退出，强制结束", list.join(",")));
        pids = signal_and_wait(pids, libc::SIGKILL, kill_wait);
    }
    if !pids.is_empty() {
        return Ok(false);
    }
    let deadline = Instant::now() + Duration::from_secs_f64(if old.is_empty() { 0.0 } else { supervisor_wait });
    while Instant::now() < deadline {
        if new_daemons(&old) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if new_daemons(&old) {
        return Ok(true);
    }
    // daemon.lock 仍被占用时新进程会自行退出，确认它留下来才算重启成功。
    let mut child = spawn_daemon()?;
    let deadline = Instant::now() + Duration::from_secs_f64(settle);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => return Ok(true),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(util::os_error(&e, None)),
        }
    }
    // 已退出：可能是别处抢先拉起了新进程。
    Ok(new_daemons(&old))
}

/// 非控制端是否需要仅桥接的守护进程：装了 Herdr 且窗格已经进入 hc。
fn bridge_wanted() -> bool {
    if apply::herdr_bin().is_none() {
        return false;
    }
    let script = apply::pane_shell_script().to_string_lossy().into_owned();
    std::fs::read_to_string(apply::herdr_config_path()).is_ok_and(|text| text.contains(&script))
}

/// 非控制端不安装系统服务，由 hb 自己拉起仅桥接的守护进程；重复启动由 daemon.lock 拦截。
fn ensure_bridge() -> Result<String, String> {
    if !bridge_wanted() {
        return Ok("本机不是控制端，也没有进入 hc 的 Herdr 窗格".into());
    }
    if daemon_pids().is_empty() {
        spawn_daemon()?;
        return Ok("已启动桥接守护进程".into());
    }
    Ok("桥接守护进程已在运行".into())
}

/// 控制端的服务没在运行时拉起来；非控制端拉起仅桥接的守护进程。
fn ensure_service(controller: bool) -> Result<String, String> {
    if !controller {
        return ensure_bridge();
    }
    // 插件注册可能仍指向已经不存在的目录；启动时核对并修正一次。
    let notes = fleet_sync::ensure_plugin_registration(false)?;
    if no_service() {
        return Ok(join("HB_NO_SERVICE：跳过服务启动".into(), notes));
    }
    if cfg!(target_os = "macos") {
        run(&["launchctl", "start", LAUNCHD_LABEL], 10);
    } else if !has_systemd() {
        if daemon_pids().is_empty() {
            spawn_daemon()?;
        }
    } else {
        run(&["systemctl", "--user", "start", &format!("{SERVICE}.service")], 20);
    }
    Ok(join("服务已确认".into(), notes))
}

/// 升级完成后重启守护进程，让新模块和后台通知线程立即生效。
fn restart_service(controller: bool) -> Result<String, String> {
    if !controller {
        // 工作区容器等由入口脚本托管的守护进程不需要桥接，但升级后同样要换成新代码。
        if !bridge_wanted() && daemon_pids().is_empty() {
            return ensure_bridge();
        }
        return Ok(if restart_without_systemd()? {
            "桥接守护进程已重启".into()
        } else {
            "桥接守护进程重启失败：旧进程没有退出，或新进程没有启动".into()
        });
    }
    let notes = fleet_sync::ensure_plugin_registration(false)?;
    if no_service() {
        return Ok(join("HB_NO_SERVICE：跳过服务重启".into(), notes));
    }
    let r;
    if cfg!(target_os = "macos") {
        let plist = launchd_plist();
        let target = format!("gui/{}/{LAUNCHD_LABEL}", getuid());
        let mut kick = run(&["launchctl", "kickstart", "-k", &target], 20);
        if !succeeded(&kick) && plist.exists() {
            let p = plist.to_string_lossy().into_owned();
            run(&["launchctl", "unload", &p], 10);
            kick = run(&["launchctl", "load", "-w", &p], 10);
        }
        r = kick;
    } else if !has_systemd() {
        let ok = restart_without_systemd()?;
        let head = if ok { "服务已重启" } else { "服务重启失败：旧进程没有退出，或新进程没有启动" };
        return Ok(join(head.into(), notes));
    } else {
        r = run(&["systemctl", "--user", "restart", &format!("{SERVICE}.service")], 30);
    }
    let head = if succeeded(&r) { "服务已重启".to_string() } else { format!("服务重启失败：{}", detail(&r)) };
    Ok(join(head, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined() {
        assert_eq!(join("服务已确认".into(), vec![]), "服务已确认");
        assert_eq!(join("服务已确认".into(), vec!["a".into(), "b".into()]), "服务已确认；a；b");
    }
}
