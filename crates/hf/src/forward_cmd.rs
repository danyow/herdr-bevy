//! `hb forward <服务>` 常驻转发进程，以及 `hb open` 打开其他节点上的服务。
//!
//! 自动选路：确保生命周期服务已启动、tailnet 直连、复用或新建常驻 `hb forward`（forwards.json 格式不变）；
//! `hb forward` 按节点当前线路建立 `ssh -N -L` 转发，线路或服务变化时重建，命令类线路逐连接中继。
//! 显式线路（--via、--route、--entry、--egress）：为该线路建立独立 SSH 转发，等 LocalCommand 的就绪信号；
//! 受管跳板按线路签名分配记录键并关闭旧策略下的转发。
//! 有 SSH 授权策略时按策略核对线路（含桌面使用方的服务端口放行）、登记 SSH 会话与进程标识，
//! 替换策略启用前的旧转发；本机是桌面使用方（desktop-client）时改用受限专用密钥。
//! 远程桌面（kind = "rdp"）经 rdp.rs 解锁、核对证书、存凭据并生成 Remmina 连接文件（macOS 改用 FreeRDP）。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::routes::{self, Route, State};
use crate::services::{self, Service};
use crate::{pyjson, rdp, ssh_access, util};
use sha2::{Digest, Sha256};

/// 配置能正常读出、服务却持续缺失这么久，视为服务已删除或节点已改名，结束常驻转发。
const FORWARD_GONE_GRACE: f64 = 120.0;
/// 常驻转发核对配置与选路的间隔。
const RELOAD_INTERVAL: Duration = Duration::from_secs(15);
/// SSH 仍连着时，自动选路要连续这么久都选另一条线路才切换：一次探测超时就会改变选路，
/// 立即重建会断开还能用的连接。线路真的断了由 SSH 保活发现（约 45 秒）。
const SWITCH_SETTLE: f64 = 180.0;
/// 刚断开或没连上的线路，这段时间内有其他线路时先不选它。
const ROUTE_AVOID: f64 = 120.0;
/// 自动选路的转发等待连通的时间；到时仍未连通则留在后台重连。
const FORWARD_WAIT: Duration = Duration::from_secs(30);

fn log(level: &str, message: &str) {
    util::log(level, message);
}

/// 在时限内能否连上 host:port。
pub fn port_open(port: i64, host: &str, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port as u16).to_socket_addrs() else { return false };
    addrs.into_iter().any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

fn alive(pid: i64) -> bool {
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

fn killpg(pid: u32) {
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGTERM);
    }
}

// ---- hb forward ----

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb forward", description: "", args: vec![Arg::positional("service", "")] };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let key = m.value("service").unwrap_or("").to_string();
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let svc = match services::find(&fleet, &key) {
        Ok(s) => s,
        Err(e) => {
            // 没有这个服务。
            eprintln!("hb: KeyError: {}", crate::pyos::py_repr(&json!(e)));
            return 1;
        }
    };
    match run_forward(&key, fleet, svc) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

/// 读取最新配置；读取失败或服务暂时缺失时沿用当前配置。
fn reload(key: &str, fleet: &Fleet, svc: &Service, gone: &mut Option<f64>) -> (Fleet, Service) {
    let latest = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            log("WARNING", &format!("{key}：无法刷新舰队配置，沿用当前配置：{e}"));
            return (fleet.clone(), svc.clone());
        }
    };
    match services::find(&latest, key) {
        Ok(found) => {
            *gone = None;
            (latest, found)
        }
        Err(e) => {
            if gone.is_none() {
                *gone = Some(util::now());
            }
            log("WARNING", &format!("{key}：最新配置中没有这个服务，暂时沿用当前配置：{}", crate::pyos::py_repr(&json!(e))));
            (fleet.clone(), svc.clone())
        }
    }
}

fn is_gone(gone: &Option<f64>) -> bool {
    gone.is_some_and(|since| util::now() - since >= FORWARD_GONE_GRACE)
}

fn identity(route: &Route) -> (String, String, String, i64, String, String, String) {
    (route.name.clone(), route.kind.clone(), route.host.clone(), route.port, route.user.clone(), route.proxy.clone(), route.jump.clone())
}

/// 命令式中继不能使用终端专用密钥，只保留能承载 SSH 转发的入口。
fn service_routes(fleet: &Fleet, node: &config::Node, svc: &Service) -> Vec<Route> {
    let mut all = routes::routes_here(fleet, node);
    if svc.kind == "terminal" && crate::desktop_access::restricted(fleet, svc) {
        all.retain(|r| routes::TCP_TYPES.contains(&r.kind.as_str()));
    }
    all
}

/// 常驻转发当前可用的线路与选路记录。
fn route_choices(fleet: &Fleet, svc: &Service) -> Option<(Vec<Route>, Value)> {
    let node = fleet.host(&svc.node)?;
    let all = service_routes(fleet, node, svc);
    if all.is_empty() {
        return None;
    }
    // 全部被拒时保持原列表，由重建时的选路报出原因。
    let policy = ssh_access::runtime().ok().flatten();
    let list = routes::usable_service(fleet, node, all.clone(), policy.as_ref(), Some(svc.port)).unwrap_or(all);
    Some((list, State::load().entry(&node.name)))
}

/// 用户钉住、且仍然可用的线路名。
fn pinned_route<'a>(list: &[Route], entry: &'a Value) -> Option<&'a str> {
    entry.get("pinned").and_then(Value::as_str).filter(|p| list.iter().any(|r| r.name == *p))
}

/// 为常驻转发选线路：没有钉住时先避开刚失败的线路，全都刚失败过就轮到最早失败的那条。
fn choose_route(list: &[Route], entry: &Value, failed: &BTreeMap<String, f64>, now: f64) -> Option<Route> {
    if list.is_empty() {
        return None;
    }
    let avoided = |r: &Route| failed.get(&r.name).is_some_and(|at| now - at < ROUTE_AVOID);
    let rest: Vec<Route> = list.iter().filter(|r| !avoided(r)).cloned().collect();
    let pool: &[Route] = if pinned_route(list, entry).is_some() {
        list
    } else if rest.is_empty() {
        return list.iter().min_by(|a, b| failed[&a.name].total_cmp(&failed[&b.name])).cloned();
    } else {
        &rest
    };
    let name = routes::choose_at(pool, entry, now);
    pool.iter().find(|r| r.name == name).cloned()
}

/// 运行中的线路已被删除、改动或拒绝，或用户钉住了另一条：立即切换，不等选路稳定。
fn must_switch(current: &Route, list: &[Route], entry: &Value) -> bool {
    !list.iter().any(|r| identity(r) == identity(current)) || pinned_route(list, entry).is_some_and(|p| p != current.name)
}

/// 自动选路连续 `SWITCH_SETTLE` 秒都想换线路时返回 true；中途选回当前线路就重新计时。
fn settled(since: &mut Option<f64>, wants_other: bool, now: f64) -> bool {
    if !wants_other {
        *since = None;
        return false;
    }
    now - *since.get_or_insert(now) >= SWITCH_SETTLE
}

fn run_forward(key: &str, mut fleet: Fleet, mut svc: Service) -> Result<i32, String> {
    let mut backoff = 1u64;
    let mut gone: Option<f64> = None;
    let mut failed: BTreeMap<String, f64> = BTreeMap::new();
    loop {
        // 常驻进程每次重连都用最新配置，否则新增线路后仍会重试旧地址。
        (fleet, svc) = reload(key, &fleet, &svc, &mut gone);
        if is_gone(&gone) {
            log("INFO", &format!("{key}：服务已不在舰队配置中，结束转发"));
            return Ok(0);
        }
        crate::desktop_access::require_terminal(&fleet, &svc)?;
        let node = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?.clone();
        let policy = ssh_access::runtime()?;
        let all = service_routes(&fleet, &node, &svc);
        let usable = routes::usable_service(&fleet, &node, all, policy.as_ref(), Some(svc.port))?;
        let route = choose_route(&usable, &State::load().entry(&node.name), &failed, util::now())
            .ok_or_else(|| format!("{} 没有可用于网页终端授权的 SSH 线路", svc.display_key()))?;
        let nodes = ssh_access::check_connection_full(&fleet, &node.name, Some(&route), policy.as_ref(), None, false, Some(svc.port))?;
        let group = unsafe { libc::getpgrp() == libc::getpid() };
        crate::connect::remember_pid(&nodes, std::process::id(), group)?;
        let started = util::now();
        if rdp::on_macos(&fleet, &svc) {
            // Mac 换网络后地址会变，每次重连都重新查询。
            match rdp::prepare(&fleet, &svc, Some(&route), policy.as_ref()) {
                Ok(prepared) => svc.target = prepared.target,
                Err(e) => {
                    log("WARNING", &format!("{key}：{e}，稍后重试"));
                    failed.insert(route.name.clone(), util::now());
                    backoff = (backoff * 2).min(30);
                    std::thread::sleep(Duration::from_secs(backoff));
                    continue;
                }
            }
        }
        log("INFO", &format!("转发 {key} → 127.0.0.1:{} 经 {}", svc.local_port, route.name));
        if routes::TCP_TYPES.contains(&route.kind.as_str()) {
            let argv = ssh_forward_argv(&fleet, &svc, &route, svc.local_port, policy.as_ref())?;
            let mut child = Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).spawn().map_err(|e| util::os_error(&e, None))?;
            if let Err(e) = crate::connect::remember_pid(&nodes, child.id(), false) {
                terminate(&mut child);
                return Err(e);
            }
            let mut other_since: Option<f64> = None;
            let mut switching = false;
            let mut next_check = Instant::now() + RELOAD_INTERVAL;
            while child.try_wait().ok().flatten().is_none() {
                // 每秒看一次 SSH 是否还在，断开后尽快重连；配置与选路仍按原间隔核对。
                std::thread::sleep(Duration::from_secs(1));
                if Instant::now() < next_check {
                    continue;
                }
                next_check = Instant::now() + RELOAD_INTERVAL;
                let (latest, latest_svc) = reload(key, &fleet, &svc, &mut gone);
                if is_gone(&gone) {
                    log("INFO", &format!("{key}：服务已不在舰队配置中，结束转发"));
                    terminate(&mut child);
                    return Ok(0);
                }
                if let Err(err) = crate::desktop_access::require_terminal(&latest, &latest_svc) {
                    terminate(&mut child);
                    return Err(err);
                }
                let ports_changed = latest_svc.port != svc.port || latest_svc.local_port != svc.local_port;
                let route_changed = match route_choices(&latest, &latest_svc) {
                    None => true,
                    Some((list, entry)) => {
                        let now = util::now();
                        let wants_other = choose_route(&list, &entry, &failed, now).is_some_and(|r| identity(&r) != identity(&route));
                        must_switch(&route, &list, &entry) || settled(&mut other_since, wants_other, now)
                    }
                };
                if ports_changed || route_changed {
                    log("INFO", &format!("{key}：选路变化，重建转发"));
                    switching = true;
                    terminate(&mut child);
                }
            }
            if !switching {
                failed.insert(route.name.clone(), util::now());
                log("WARNING", &format!("{key}：经 {} 的 SSH 连接已断开，准备重连", route.name));
            }
        } else {
            serve_forward(&fleet, &svc, &route)?;
        }
        backoff = if util::now() - started > 60.0 { 1 } else { (backoff * 2).min(30) };
        std::thread::sleep(Duration::from_secs(backoff));
    }
}

/// 先发 SIGTERM，最多等 10 秒。
fn terminate(child: &mut Child) {
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 远端中继：把一个 TCP 连接接到 stdin/stdout（优先 nc，没有就用 `hb internal relay-tcp`）。
fn remote_forward(target: &str, port: i64) -> String {
    if target != services::LOOPBACK {
        // 只有 macOS 的远程桌面会用到，系统自带 nc。
        return format!("exec nc {target} {port}");
    }
    // 保持一行（经线路作为远程命令下发）；节点上的 hb 常在 ~/.local/bin，非交互 PATH 里未必有。
    format!(
        "if command -v nc >/dev/null 2>&1; then exec nc 127.0.0.1 {port}; fi; \
         h=\"$HOME/.local/bin/hb\"; [ -x \"$h\" ] || h=hb; exec \"$h\" internal relay-tcp {port}"
    )
}

/// 逐连接中继：每个本地连接执行一次“经该路由在节点上连到服务端口”的命令。
fn serve_forward(fleet: &Fleet, svc: &Service, route: &Route) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", svc.local_port as u16)).map_err(|e| util::os_error(&e, None))?;
    let shared = Arc::new((fleet.clone(), svc.clone(), route.clone(), remote_forward(&svc.target, svc.port)));
    loop {
        let (conn, _) = listener.accept().map_err(|e| util::os_error(&e, None))?;
        let shared = shared.clone();
        std::thread::spawn(move || forward_one(conn, &shared.0, &shared.1, &shared.2, &shared.3));
    }
}

fn forward_one(mut conn: TcpStream, fleet: &Fleet, svc: &Service, route: &Route, line: &str) {
    let Some(node) = fleet.host(&svc.node) else { return };
    let mut deps = BTreeSet::new();
    let Ok(policy) = ssh_access::runtime() else { return };
    let Ok(argv) = routes::route_argv(fleet, node, route, line, &State::load(), policy.as_ref(), &mut deps, &BTreeSet::new()) else { return };
    let Ok(mut child) = Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return;
    };
    let record = match crate::connect::remember_pid(&deps, child.id(), false) {
        Ok(record) => record,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
    };
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    if let (Ok(mut reader), Some(mut input)) = (conn.try_clone(), stdin.take()) {
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || input.write_all(&buf[..n]).is_err() || input.flush().is_err() {
                    break;
                }
            }
        });
    }
    if let Some(out) = stdout.as_mut() {
        let mut buf = vec![0u8; 65536];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 || conn.write_all(&buf[..n]).is_err() {
                break;
            }
        }
    }
    let _ = conn.shutdown(std::net::Shutdown::Both);
    let _ = child.kill();
    let _ = child.wait();
    if let Some(path) = record {
        let _ = std::fs::remove_file(path);
    }
}

// ---- hb open：远端服务 ----

/// 服务已暴露到 tailnet 且本机能直接连上时，返回直连地址。
fn tailnet_url(fleet: &Fleet, svc: &Service) -> Option<String> {
    if !svc.tailnet {
        return None;
    }
    let node = fleet.host(&svc.node)?;
    routes::routes_for(fleet, node)
        .into_iter()
        .filter(|r| r.kind == "tailscale" && !r.host.is_empty())
        .find(|r| port_open(svc.port, &r.host, Duration::from_secs(2)))
        .map(|r| format!("http://{}:{}{}", r.host, svc.port, svc.path))
}

/// hb 自身的运行日志和 ssh 的提示信息，不是连接失败的原因。
fn is_notice(line: &str) -> bool {
    let mut words = line.split_whitespace().skip(2);
    let logged = line.starts_with(|c: char| c.is_ascii_digit()) && matches!(words.next(), Some("INFO" | "WARNING")) && matches!(words.next(), Some("hb:" | "hf:"));
    logged || line.starts_with("** ") || line.starts_with("Warning: Permanently added")
}

/// 优先展示跳板出站报错，保留可确认的 SSH 失败阶段。
pub fn failure_detail(stderr: &str) -> String {
    let printable = |c: char| !(c.is_control() || matches!(c as u32, 0xad | 0x2028 | 0x2029) || (c.is_whitespace() && c != ' '));
    let lines: Vec<String> = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.chars().filter(|c| printable(*c)).collect::<String>().trim().to_string())
        .collect();
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    if let Some(line) = lines.iter().find(|l| l.starts_with("hb jump-relay: ")) {
        return cut(&line["hb jump-relay: ".len()..], 240);
    }
    for line in &lines {
        if line.contains("channel 0: open failed:") {
            return format!("第二跳拨号失败（{}）", cut(line, 180));
        }
        if line.contains("Permission denied (") || line.contains("Host key verification failed") || line.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
            return format!("SSH 认证或主机指纹校验失败（{}）", cut(line, 180));
        }
    }
    lines.iter().find(|l| !is_notice(l)).map(|l| cut(l, 200)).unwrap_or_default()
}

fn int_field(record: &Map<String, Value>, key: &str) -> i64 {
    match record.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

fn float_field(record: &Map<String, Value>, key: &str) -> f64 {
    match record.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => *b as i64 as f64,
        _ => 0.0,
    }
}

/// 记录里的进程标识；没有或为假值时为 None。
fn stamp_of(record: &Map<String, Value>) -> Option<String> {
    record.get("stamp").filter(|s| config::truthy(s)).map(crate::pyos::py_str)
}

/// 普通打开与显式线路的跳板名统一为节点原名。
fn jump_name(fleet: &Fleet, name: &str) -> String {
    fleet.host_by_name(name).map(|h| h.name.clone()).unwrap_or_else(|| name.to_string())
}

const SSH_READY: &str = "hf-ssh-ready";

/// 强制新建 SSH 连接并在端口就绪后发出信号；直达地址时屏蔽继承的代理和跳板。
fn explicit_ssh_options(route: &Route) -> Vec<String> {
    let mut out: Vec<String> = ["-S", "none", "-o", "PermitLocalCommand=yes", "-o"].map(str::to_string).to_vec();
    out.push(format!("LocalCommand=echo {SSH_READY}"));
    if routes::TCP_TYPES.contains(&route.kind.as_str()) && route.proxy.is_empty() && route.jump.is_empty() {
        out.extend(["-o", "ProxyCommand=none", "-o", "ProxyJump=none"].map(str::to_string));
    }
    out
}

/// 只在本机回环监听的 SSH 转发；桌面使用方改用受限专用密钥。
fn ssh_forward_argv(fleet: &Fleet, svc: &Service, route: &Route, port: i64, policy: Option<&ssh_access::Policy>) -> Result<Vec<String>, String> {
    let node = fleet.host(&svc.node);
    let identity = crate::desktop_access::terminal_identity(fleet, svc);
    if identity.is_some() && !routes::TCP_TYPES.contains(&route.kind.as_str()) {
        return Err(format!("{} 没有可用于网页终端授权的 SSH 线路", svc.display_key()));
    }
    let mut argv = routes::ssh_base_full(route, node, Some(fleet), policy, "", None, false, Some(svc.port), identity.as_deref())?;
    let extra = ["-N".to_string(), "-o".into(), "ExitOnForwardFailure=yes".into(), "-L".into(), format!("127.0.0.1:{port}:{}:{}", svc.target, svc.port)];
    argv.splice(1..1, extra);
    if svc.kind != "terminal" && crate::desktop_access::restricted(fleet, svc) {
        argv.splice(1..1, crate::desktop_access::ssh_options(svc));
    }
    Ok(argv)
}

/// 按转发记录键固定 RDP 的显式线路端口。
fn stable_port(key: &str) -> i64 {
    29000 + (services::crc32(key.as_bytes()) % 3000) as i64
}

fn bind_local(port: u16) -> std::io::Result<socket2::Socket> {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    sock.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())?;
    Ok(sock)
}

/// 优先用指定端口，被占用时取系统分配的空闲端口；给普通打开保留其配置的端口。
fn explicit_port(fleet: &Fleet, preferred: Option<i64>) -> Result<i64, String> {
    let reserved: BTreeSet<i64> = services::services(fleet).iter().map(|s| s.local_port).collect();
    if let Some(port) = preferred.filter(|p| !reserved.contains(p)) {
        if bind_local(port as u16).is_ok() {
            return Ok(port);
        }
    }
    let mut held = Vec::new();
    loop {
        let sock = bind_local(0).map_err(|e| util::os_error(&e, None))?;
        let port = sock.local_addr().ok().and_then(|a| a.as_socket()).map(|a| a.port() as i64).unwrap_or(0);
        held.push(sock);
        if !reserved.contains(&port) {
            return Ok(port);
        }
    }
}

/// ps -ww -p PID -o args=
fn process_args(pid: i64) -> String {
    if pid <= 1 {
        return String::new();
    }
    let argv = ["ps".to_string(), "-ww".into(), "-p".into(), pid.to_string(), "-o".into(), "args=".into()];
    match crate::hc::run(&argv, Duration::from_secs(2), None) {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    }
}

/// 进程已运行的秒数（ps 的 etime）。
fn process_age(pid: i64) -> Option<f64> {
    if pid <= 1 {
        return None;
    }
    let argv = ["ps".to_string(), "-p".into(), pid.to_string(), "-o".into(), "etime=".into()];
    let text = match crate::hc::run(&argv, Duration::from_secs(2), None) {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        return None;
    }
    let (days, clock) = match text.rsplit_once('-') {
        Some((d, c)) => (d, c),
        None => ("", text.as_str()),
    };
    let mut seconds: i64 = 0;
    for part in clock.split(':') {
        seconds = seconds * 60 + part.trim().parse::<i64>().ok()?;
    }
    let days = if days.is_empty() { 0 } else { days.trim().parse::<i64>().ok()? };
    Some((seconds + days * 86400) as f64)
}

/// 旧记录的启动时间写在转发就绪之后，与进程实际启动时间最多相差就绪等待时间。
const LEGACY_START_SLACK: f64 = 300.0;

/// 没有进程标识的旧记录是否仍对应 hb 为该服务启动的转发：命令行和启动时间都要吻合。
fn legacy_forward(saved: &Map<String, Value>, svc: &Service, explicit: bool) -> bool {
    let pid = int_field(saved, "pid");
    let args = process_args(pid);
    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let matched = if !explicit {
        tokens.len() >= 2 && tokens[tokens.len() - 2] == "forward" && tokens[tokens.len() - 1] == svc.key()
    } else {
        let spec = format!("127.0.0.1:{}:{}:{}", int_field(saved, "port"), svc.target, svc.port);
        tokens.contains(&spec.as_str())
    };
    if !matched {
        return false;
    }
    let started = float_field(saved, "started");
    let Some(age) = process_age(pid) else { return false };
    if started <= 0.0 {
        return false;
    }
    ((util::now() - age) - started).abs() <= LEGACY_START_SLACK
}

/// 等旧转发退出并释放端口。
fn wait_released(pid: i64, port: i64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !alive(pid) && !port_open(port, "127.0.0.1", Duration::from_secs(1)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// 能停止同一条转发的命令。
fn stop_hint(svc: &Service, sel: &Selection) -> String {
    let mut parts = vec!["hb open".to_string(), svc.key()];
    for (flag, value) in [("--via", &sel.via), ("--route", &sel.local_route), ("--entry", &sel.entry), ("--egress", &sel.egress)] {
        if let Some(v) = value {
            parts.push(flag.into());
            parts.push(v.clone());
        }
    }
    parts.push("--stop".into());
    parts.join(" ")
}

/// 关闭同一服务、同一跳板选择下按旧策略建立的转发。
fn stop_superseded(data: &mut Map<String, Value>, prefix: &str, current: &str) -> bool {
    let stale: Vec<String> = data.keys().filter(|k| k.starts_with(prefix) && *k != current).cloned().collect();
    for key in &stale {
        let record = data.shift_remove(key).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let pid = int_field(&record, "pid");
        if let Some(stamp) = stamp_of(&record) {
            if crate::connect::process_stamp(pid as u32) == stamp {
                killpg(pid as u32);
            }
        }
    }
    !stale.is_empty()
}

/// 一次打开选择的线路。
pub struct Selection {
    pub via: Option<String>,
    pub local_route: Option<String>,
    pub entry: Option<String>,
    pub egress: Option<String>,
}

impl Selection {
    fn explicit(&self) -> bool {
        self.via.is_some() || self.local_route.is_some() || self.entry.is_some() || self.egress.is_some()
    }
}

const LOCAL_ROUTE_LABELS: [(&str, &str); 4] = [("direct", "本机直连"), ("clash", "经本机 Clash"), ("tailscale", "经 Tailscale"), ("parent", "经宿主机")];

fn local_label(name: &str) -> String {
    crate::connections::local_route_label(name).unwrap_or_else(|| name.to_string())
}

/// 看板测速用：直接给出跳板参数，不经 Selection 结构。
pub(crate) fn service_jump_path(fleet: &Fleet, svc: &Service, via: &str, entry: Option<String>, egress: Option<String>, policy: Option<&ssh_access::Policy>) -> Result<Route, String> {
    jump_path(fleet, svc, via, &Selection { via: None, local_route: None, entry, egress }, policy)
}

/// 校验该服务的跳板，再解析本次的两段连接。
fn jump_path(fleet: &Fleet, svc: &Service, via: &str, sel: &Selection, policy: Option<&ssh_access::Policy>) -> Result<Route, String> {
    let via = jump_name(fleet, via);
    let node = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
    if !crate::connections::jump_routes(fleet, node, &config::load_node().name).contains(&via) {
        return Err(format!("{} 无法经 {via} 打开，请核对跳板策略与两端的 SSH 路由", svc.key()));
    }
    let selection = crate::sshconfig::Selection { via: Some(via), local_route: None, entry: sel.entry.clone(), egress: sel.egress.clone() };
    crate::connect::jump_path(fleet, node, &selection, policy)
}

fn local_route(fleet: &Fleet, svc: &Service, name: &str) -> Option<Route> {
    let node = fleet.host(&svc.node)?;
    crate::connections::selectable_routes(fleet, node, false, &State::load()).into_iter().find(|(n, _)| n == name).map(|(_, r)| r)
}

/// 等待 SSH 完成目标认证并发出本地就绪信号。
fn wait_ssh_ready(child: &mut Child, timeout: Duration) -> bool {
    use std::os::unix::io::AsRawFd;
    let Some(stdout) = child.stdout.take() else { return false };
    let mut fds = libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut fds, 1, timeout.as_millis() as i32) } > 0;
    if !ready {
        return false;
    }
    let mut line = Vec::new();
    let mut reader = std::io::BufReader::new(stdout);
    let _ = std::io::BufRead::read_until(&mut reader, b'\n', &mut line);
    String::from_utf8_lossy(&line).trim() == SSH_READY && child.try_wait().ok().flatten().is_none()
}

fn wait_forward(child: &mut Child, port: i64, explicit: bool) -> bool {
    if explicit {
        // 显式转发在 SSH 绑定端口后才发送信号，避免把无关进程的端口认作成功。
        return wait_ssh_ready(child, Duration::from_secs(25)) && port_open(port, "127.0.0.1", Duration::from_secs(1));
    }
    wait_port(port, || child.try_wait().ok().flatten().is_none())
}

/// 在 `FORWARD_WAIT` 内等本地端口连通；转发进程退出时提前返回 false。
fn wait_port(port: i64, mut running: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + FORWARD_WAIT;
    while Instant::now() < deadline && running() {
        if port_open(port, "127.0.0.1", Duration::from_secs(1)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// 转发日志从 `offset` 起的失败原因，写成接在说明后面的一段。
fn log_hint(path: &std::path::Path, offset: u64) -> String {
    let mut text = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let _ = file.seek(SeekFrom::Start(offset));
        let _ = file.take(8192).read_to_end(&mut text);
    }
    let detail = failure_detail(&String::from_utf8_lossy(&text));
    if detail.is_empty() { "，等待结束时仍未连通，SSH 没有输出错误".to_string() } else { format!("，{detail}") }
}

/// 认证或主机指纹不对时重连也不会成功，反复尝试还可能触发对端封禁。
fn permanent_failure(hint: &str) -> bool {
    hint.contains("SSH 认证或主机指纹校验失败")
}

/// 常驻转发还在重连时给用户的说明。
fn reconnecting(svc: &Service, sel: &Selection, hint: &str, log_path: &std::path::Path) -> String {
    format!(
        "转发还没有连通{hint}；已留在后台继续重连，连通后可直接访问 http://127.0.0.1:{}{}，停止用 {}，见 {}",
        svc.local_port,
        svc.path,
        stop_hint(svc, sel),
        log_path.display()
    )
}

/// 复用常驻转发时补登本次线路经过的节点，隔离其中任一节点时都能找到它；没有新增时返回 false。
fn add_nodes(record: &mut Map<String, Value>, nodes: &BTreeSet<String>) -> bool {
    let mut all: BTreeSet<String> = record.get("nodes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    if nodes.is_subset(&all) {
        return false;
    }
    all.extend(nodes.iter().cloned());
    record.insert("nodes".into(), json!(all));
    true
}

/// 复用同一服务、同一线路的运行中转发，否则新建。
fn ensure_forward(fleet: &Fleet, svc: &Service, sel: &Selection) -> Result<String, String> {
    let via = sel.via.as_deref().map(|v| jump_name(fleet, v));
    let mut key = services::forward_key(&svc.key(), via.as_deref(), sel.local_route.as_deref(), sel.entry.as_deref(), sel.egress.as_deref())?;
    let mut route: Option<Route> = None;
    let mut superseded = String::new();
    if let Some(via) = &via {
        let plan = jump_path(fleet, svc, via, sel, ssh_access::runtime()?.as_ref())?;
        if !plan.proxy_argv.is_empty() {
            // 策略变更后分配新端口，同一选择下旧策略的转发随即关闭。
            let endpoint = json!([plan.host, plan.port, plan.user, plan.proxy_argv, svc.port]);
            let signature: String = Sha256::digest(pyjson::dumps_ascii_sorted(&endpoint).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            superseded = format!("{key}!{}!{}!", services::quote(sel.entry.as_deref().unwrap_or("")), services::quote(sel.egress.as_deref().unwrap_or("")));
            key = superseded.clone() + &signature;
        }
        route = Some(plan);
    } else if let Some(name) = &sel.local_route {
        route = Some(local_route(fleet, svc, name).ok_or_else(|| {
            format!("{} 的「{}」不可用，请核对目标 SSH 地址和本机网络配置", svc.key(), local_label(name))
        })?);
    }
    let mut nodes: BTreeSet<String> = BTreeSet::new();
    let policy = ssh_access::runtime()?;
    if let Some(policy) = &policy {
        let target = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
        let selected = match &route {
            Some(r) => r.clone(),
            None => routes::pick_service(fleet, target, &State::load(), Some(policy), Some(svc.port))?,
        };
        nodes = ssh_access::check_connection_full(fleet, &svc.node, Some(&selected), Some(policy), None, false, Some(svc.port))?;
    }
    let path = services::forwards_file();
    let log_path = path.with_file_name("forward.log");
    let _lock = util::lock_exclusive(&path.with_extension("lock"), false).map_err(|e| util::os_error(&e, None))?;
    let mut data: Map<String, Value> =
        std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let write = |data: &Map<String, Value>| -> Result<(), String> {
        util::atomic_write(&path, pyjson::dumps(&Value::Object(data.clone())).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
    };
    if !superseded.is_empty() && stop_superseded(&mut data, &superseded, &key) {
        write(&data)?;
    }
    let mut saved = data.get(&key).and_then(Value::as_object).filter(|m| !m.is_empty()).cloned();
    if let Some(record) = &saved {
        if let Some(stamp) = stamp_of(record) {
            if crate::connect::process_stamp(int_field(record, "pid") as u32) != stamp {
                saved = None;
            }
        }
    }
    // 目标机换了地址：旧转发还连着 SSH，但终点已经失效，结束后重建。
    let moved = |r: &Map<String, Value>| r.get("target").and_then(Value::as_str).unwrap_or(services::LOOPBACK) != svc.target;
    if let Some(record) = saved.as_ref().filter(|r| moved(r) && alive(int_field(r, "pid"))) {
        let (pid, port) = (int_field(record, "pid"), int_field(record, "port"));
        killpg(pid as u32);
        if !wait_released(pid, port) {
            return Err(format!("旧转发（PID {pid}）没有按时退出，端口 {port} 仍被占用"));
        }
        saved = None;
    }
    if let Some(mut record) = saved.filter(|r| alive(int_field(r, "pid"))) {
        let pid = int_field(&record, "pid");
        let saved_port = int_field(&record, "port");
        let legacy = !nodes.is_empty() && stamp_of(&record).is_none();
        let listening = port_open(saved_port, "127.0.0.1", Duration::from_secs(1));
        if route.is_none() && !legacy && saved_port == svc.local_port {
            // 自动选路的常驻转发自己按策略核对线路并重连：线路换了照样复用，断线时等它连上，
            // 不结束它，否则线路恢复后没有进程继续重连。
            let offset = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
            let ours = listening || legacy_forward(&record, svc, false);
            if listening || (ours && wait_port(saved_port, || alive(pid))) {
                if add_nodes(&mut record, &nodes) {
                    data.insert(key.clone(), Value::Object(record));
                    write(&data)?;
                }
                return Ok(format!("http://127.0.0.1:{saved_port}{}", svc.path));
            }
            if ours && alive(pid) {
                let hint = log_hint(&log_path, offset);
                if !permanent_failure(&hint) {
                    return Err(reconnecting(svc, sel, &hint, &log_path));
                }
            }
        } else if listening && route.is_some() && !add_nodes(&mut record.clone(), &nodes) {
            return Ok(format!("http://127.0.0.1:{saved_port}{}", svc.path));
        }
        if legacy {
            // SSH 策略启用前的转发没有进程标识和节点记录：确认仍是本服务的 hb 转发后替换，否则不碰它。
            if !legacy_forward(&record, svc, route.is_some()) {
                return Err(format!(
                    "{} 有一个 SSH 策略启用前建立的转发（PID {}），无法确认它仍是 hb 的转发；确认后运行 {} 再打开",
                    svc.key(),
                    crate::pyos::py_str(record.get("pid").unwrap_or(&Value::Null)),
                    stop_hint(svc, sel)
                ));
            }
            log("INFO", &format!("替换 SSH 策略启用前的转发 {key}（PID {}）", crate::pyos::py_str(record.get("pid").unwrap_or(&Value::Null))));
        }
        killpg(pid as u32);
        if legacy && !wait_released(pid, saved_port) {
            return Err(format!("旧转发（PID {}）没有按时退出，端口 {saved_port} 仍被占用", crate::pyos::py_str(record.get("pid").unwrap_or(&Value::Null))));
        }
    }
    let (port, argv) = match &route {
        None => {
            let port = svc.local_port;
            if port_open(port, "127.0.0.1", Duration::from_secs(1)) {
                return Err(format!("本地端口 {port} 已被占用"));
            }
            (port, vec![routes::hf_bin(), "forward".into(), svc.key()])
        }
        Some(route) => {
            let port = explicit_port(fleet, (svc.kind == "rdp").then(|| stable_port(&key)))?;
            let mut argv = ssh_forward_argv(fleet, svc, route, port, policy.as_ref())?;
            argv.splice(1..1, explicit_ssh_options(route));
            (port, argv)
        }
    };
    let mut log_file =
        std::fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| util::os_error(&e, Some(&log_path)))?;
    let offset = log_file.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(if route.is_some() { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::from(log_file));
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| util::os_error(&e, None))?;
    // 成功时返回的说明表示：还没连通，但进程已登记并留在后台重连。
    let result = (|| -> Result<Option<String>, String> {
        if !nodes.is_empty() {
            crate::connect::remember_pid(&nodes, child.id(), true)?;
        }
        let mut pending = None;
        if !wait_forward(&mut child, port, route.is_some()) {
            let hint = log_hint(&log_path, offset);
            if route.is_some() || permanent_failure(&hint) || child.try_wait().ok().flatten().is_some() {
                return Err(format!("转发没有建立起来{hint}，见 {}", log_path.display()));
            }
            pending = Some(reconnecting(svc, sel, &hint, &log_path));
        }
        let mut record = Map::new();
        record.insert("pid".into(), json!(child.id()));
        record.insert("port".into(), json!(port));
        record.insert("started".into(), json!(util::now()));
        if svc.target != services::LOOPBACK {
            record.insert("target".into(), json!(svc.target));
        }
        if !nodes.is_empty() {
            record.insert("nodes".into(), json!(nodes.iter().collect::<Vec<_>>()));
        }
        if !nodes.is_empty() || route.as_ref().is_some_and(|r| !r.proxy_argv.is_empty()) {
            let stamp = crate::connect::process_stamp(child.id());
            if !stamp.is_empty() {
                record.insert("stamp".into(), json!(stamp));
            }
        }
        data.insert(key.clone(), Value::Object(record));
        write(&data)?;
        Ok(pending)
    })();
    match result {
        Ok(None) => {}
        Ok(Some(message)) => return Err(message),
        Err(e) => {
            killpg(child.id());
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
            return Err(e);
        }
    }
    Ok(format!("http://127.0.0.1:{port}{}", svc.path))
}

/// 已运行则返回，停止或异常则尝试启动。
fn ensure_started(fleet: &Fleet, svc: &Service) -> Result<(), String> {
    if services::status(fleet, svc, 20)?.running() {
        return Ok(());
    }
    services::start(fleet, svc).map(|_| ())
}

/// 远程桌面的准备与转发走同一条显式线路，自动选路时用节点当前线路。
fn prepare_rdp(fleet: &Fleet, svc: &Service, sel: &Selection) -> Result<rdp::Prepared, String> {
    let policy = ssh_access::runtime()?;
    let route = if let Some(via) = &sel.via {
        Some(jump_path(fleet, svc, via, sel, policy.as_ref())?)
    } else if let Some(name) = &sel.local_route {
        Some(local_route(fleet, svc, name).ok_or_else(|| format!("{} 的「{}」不可用", svc.key(), local_label(name)))?)
    } else {
        None
    };
    rdp::prepare(fleet, svc, route.as_ref(), policy.as_ref())
}

/// urlsplit(url).port
fn url_port(url: &str) -> i64 {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    netloc.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(0)
}

/// 核对并记下证书、把凭据存进钥匙环后，让 Remmina 连接本机回环转发。
/// macOS 没有 Remmina：改用 FreeRDP，证书指纹和凭据都在启动参数里交给它，见 [`open_rdp_freerdp`]。
fn open_rdp(fleet: &Fleet, svc: &Service, url: &str, launch: bool, mut prepared: rdp::Prepared) -> Result<String, String> {
    let port = url_port(url);
    rdp::pin(port, &mut prepared)?;
    if rdp::uses_freerdp() {
        return open_rdp_freerdp(fleet, svc, port, launch, prepared);
    }
    let node = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
    let reason = match &prepared.credential {
        None => Some("目标机没有返回凭据".to_string()),
        Some(c) => rdp::store_password(&rdp::profile_path(svc), &c.password),
    };
    let credential_user = if reason.is_none() { prepared.credential.as_ref().map(|c| c.user.as_str()) } else { None };
    let path = rdp::write_profile(svc, port, &format!("{} {}", node.display_name(), svc.label), &node.user, credential_user)?;
    let note = match &reason {
        Some(r) if prepared.tunnel_certificate && prepared.credential.is_some() => {
            format!("；未能自动填入占位凭据（{r}），Remmina 询问时任意填写即可")
        }
        _ if prepared.tunnel_certificate && prepared.credential.is_none() => "；请在 Remmina 中输入目标 Mac 上为 Remotr 配置的账号和密码".into(),
        None => String::new(),
        Some(r) => format!(
            "；未能自动填入 RDP 凭据（{r}），Remmina 询问时填 {} 上 `{}` 显示的用户名和密码，不是登录密码",
            node.display_name(),
            rdp::scope_hint(&prepared.scope)
        ),
    };
    let address = format!("127.0.0.1:{port}");
    if !launch {
        return Ok(format!("{address}  连接文件 {}{note}", path.display()));
    }
    rdp::launch(&path)?;
    Ok(format!("{address}  {}启动 Remmina{note}", if svc.unlock { "已解锁并" } else { "已" }))
}

/// macOS：用 FreeRDP 连接本机回环转发。证书指纹由 FreeRDP 按目标机登记的 SHA-256 核对，不符就拒绝连接；
/// 用户名和密码只经标准输入交给客户端，不进命令行、连接文件和日志。
fn open_rdp_freerdp(fleet: &Fleet, svc: &Service, port: i64, launch: bool, prepared: rdp::Prepared) -> Result<String, String> {
    let node = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
    let user = prepared.credential.as_ref().map(|c| c.user.as_str()).unwrap_or(&node.user);
    let args = rdp::freerdp_args(port, &format!("{} {}", node.display_name(), svc.label), user, &prepared.fingerprints);
    let pin_note = if prepared.fingerprints.is_empty() { "；目标机没有登记证书指纹，首次连接时请在 FreeRDP 里核对证书" } else { "" };
    let cred_note = match &prepared.credential {
        None if prepared.tunnel_certificate => "；请在 FreeRDP 中输入目标 Mac 上为 Remotr 配置的账号和密码".into(),
        Some(_) => String::new(),
        None => format!(
            "；目标机没有返回凭据，FreeRDP 询问时填 {} 上 `{}` 显示的用户名和密码，不是登录密码",
            node.display_name(),
            rdp::scope_hint(&prepared.scope)
        ),
    };
    let address = format!("127.0.0.1:{port}");
    if !launch {
        return Ok(format!("{address}  未启动 FreeRDP{pin_note}{cred_note}"));
    }
    let client = rdp::freerdp_client().ok_or(rdp::FREERDP_INSTALL_HINT)?;
    let input = rdp::freerdp_input(&args, prepared.credential.as_ref().map(|c| c.password.as_str()))?;
    rdp::launch_freerdp(&client, &input)?;
    Ok(format!("{address}  {}启动 FreeRDP{pin_note}{cred_note}", if svc.unlock { "已解锁并" } else { "已" }))
}

/// 打开其他节点上的服务（或显式指定线路打开本机服务）。返回要打印的一行。
pub fn open_service(fleet: &Fleet, svc: &Service, browser: bool, sel: &Selection, open_url: fn(&str) -> &'static str) -> Result<String, String> {
    let policy = ssh_access::runtime()?;
    ssh_access::check_connection_full(fleet, &svc.node, None, policy.as_ref(), None, false, Some(svc.port))?;
    // 受限密钥不能执行命令，容器状态由管理端维护。
    let managed = services::managed_desktop(fleet, svc);
    if !managed.lifecycle.is_empty() && !crate::desktop_access::restricted(fleet, svc) {
        // 打开前确保已登记的容器处于运行状态；常驻服务也能从人工停止中恢复。
        ensure_started(fleet, &managed)?;
    }
    let prepared = if svc.kind == "rdp" { Some(prepare_rdp(fleet, svc, sel)?) } else { None };
    // 显式线路统一经过各自的本机回环转发。
    // Mac 的证书来自经过核对的 SSH 转发，不能用直连地址替代。
    let tunnel = prepared.as_ref().is_some_and(|p| p.tunnel_certificate);
    let url = if sel.explicit() || tunnel { None } else { tailnet_url(fleet, svc) };
    let url = match url {
        Some(url) => url,
        None => {
            let mut svc = svc.clone();
            if let Some(p) = &prepared {
                svc.target = p.target.clone();
            }
            ensure_forward(fleet, &svc, sel)?
        }
    };
    let jump = sel.via.as_deref().and_then(|v| fleet.host_by_name(v));
    let mut label = match jump {
        Some(j) => format!("经 {}", j.display_name()),
        None => sel.local_route.as_deref().map(|r| LOCAL_ROUTE_LABELS.iter().find(|(k, _)| *k == r).map(|(_, v)| v.to_string()).unwrap_or_default()).unwrap_or_default(),
    };
    if let Some(jump) = jump {
        let jp = jump.jump.clone().unwrap_or_default();
        if sel.entry.is_some() || sel.egress.is_some() || !jp.relay_user.is_empty() || !jp.targets.is_empty() || (jp.entry.as_str(), jp.egress.as_str()) != ("auto", "system") {
            let target = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
            let jp = jump.jump.as_ref().ok_or_else(|| format!("跳板 {} 的策略无效", jump.display_name()))?;
            let (inbound, outbound) = jp.select(&target.name, sel.entry.as_deref(), sel.egress.as_deref());
            let find = |table: &[(&str, &str)], k: &str| table.iter().find(|(x, _)| *x == k).map(|(_, v)| v.to_string());
            let (Some(a), Some(b)) = (find(&crate::jumps::ENTRY_LABELS, &inbound), find(&crate::jumps::EGRESS_LABELS, &outbound)) else {
                return Err("首跳或出站方式无效".into());
            };
            label += &format!(" · 首跳 {a} · 出站 {b}");
        }
    }
    let route_label = if label.is_empty() { String::new() } else { format!("（{label}）") };
    if let Some(prepared) = prepared {
        // 命令行和看板共用同一条状态消息，两个客户端都保留虚拟屏提示。
        let note = prepared.display_note;
        return Ok(format!("{}{route_label}：{}{note}", svc.label, open_rdp(fleet, svc, &url, browser, prepared)?));
    }
    let note = if browser { open_url(&url) } else { "" };
    Ok(format!("{}{route_label}：{url}  {note}", svc.label).trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{ROUTE_AVOID, SWITCH_SETTLE, choose_route, failure_detail, must_switch, settled};
    use crate::routes::Route;

    const NOW: f64 = 2_000_000.0;

    fn route(name: &str, priority: i64) -> Route {
        let mut r = Route::new(name, "ssh");
        r.host = name.into();
        r.priority = priority;
        r
    }

    #[test]
    fn 刚失败的线路先让给其他线路() {
        let list = [route("wireguard", 10), route("via-vb", 0)];
        let entry = json!({"current": "wireguard", "pinned": null, "history": {"wireguard": [1.0], "via-vb": [1.0]}});
        let pick = |failed: &[(&str, f64)], entry: &serde_json::Value| {
            let failed: BTreeMap<String, f64> = failed.iter().map(|(n, at)| (n.to_string(), *at)).collect();
            choose_route(&list, entry, &failed, NOW).unwrap().name
        };
        assert_eq!(pick(&[], &entry), "wireguard");
        assert_eq!(pick(&[("wireguard", NOW - 1.0)], &entry), "via-vb");
        assert_eq!(pick(&[("wireguard", NOW - ROUTE_AVOID)], &entry), "wireguard");
        // 都刚失败过：轮到最早失败的。
        assert_eq!(pick(&[("wireguard", NOW - 9.0), ("via-vb", NOW - 1.0)], &entry), "wireguard");
        assert_eq!(pick(&[("wireguard", NOW - 1.0), ("via-vb", NOW - 9.0)], &entry), "via-vb");
        // 钉住的线路即使刚失败也不换。
        let pinned = json!({"current": "wireguard", "pinned": "wireguard", "history": {}});
        assert_eq!(pick(&[("wireguard", NOW - 1.0)], &pinned), "wireguard");
        assert!(choose_route(&[], &entry, &BTreeMap::new(), NOW).is_none());
    }

    #[test]
    fn 一次探测失败不断开运行中的转发() {
        let list = [route("wireguard", 10), route("via-vb", 0)];
        let entry = json!({"current": "wireguard", "pinned": null, "history": {"wireguard": [1.0, null], "via-vb": [1.0]}});
        // 选路确实会改选 via-vb，但当前线路仍登记可用，不强制切换。
        assert_eq!(choose_route(&list, &entry, &BTreeMap::new(), NOW).unwrap().name, "via-vb");
        assert!(!must_switch(&list[0], &list, &entry));
        let mut since = None;
        assert!(!settled(&mut since, true, NOW));
        assert!(!settled(&mut since, true, NOW + SWITCH_SETTLE - 1.0));
        assert!(!settled(&mut since, false, NOW + SWITCH_SETTLE));
        assert!(!settled(&mut since, true, NOW + SWITCH_SETTLE + 1.0));
        assert!(settled(&mut since, true, NOW + 2.0 * SWITCH_SETTLE + 1.0));
    }

    #[test]
    fn 钉住或线路变动时立即切换() {
        let list = [route("wireguard", 10), route("via-vb", 0)];
        assert!(must_switch(&list[0], &list, &json!({"pinned": "via-vb"})));
        assert!(!must_switch(&list[0], &list, &json!({"pinned": "wireguard"})));
        assert!(must_switch(&list[0], &list[1..], &json!({"pinned": null})));
        let mut moved = list.clone();
        moved[0].port = 2222;
        assert!(must_switch(&list[0], &moved, &json!({"pinned": null})));
    }

    const STARTED: &str = "2026-01-02 03:04:05,678 INFO hb: 转发 vps-east/web → 127.0.0.1:20000 经 wireguard\n";

    #[test]
    fn 启动日志不当作失败原因() {
        let error = "ssh: connect to host 10.0.0.7 port 2222: Connection timed out";
        assert_eq!(failure_detail(&format!("{STARTED}{error}\n")), error);
        assert_eq!(failure_detail(STARTED), "");
    }

    #[test]
    fn 跳过_ssh_提示信息() {
        let error = "Timeout, server 192.0.2.1 not responding.";
        let notices = "Warning: Permanently added '192.0.2.1' (ED25519) to the list of known hosts.\n** WARNING: connection is not using a post-quantum key exchange algorithm.\n";
        assert_eq!(failure_detail(&format!("{STARTED}{notices}{error}\n")), error);
    }

    #[test]
    fn 保留已识别的认证错误() {
        let detail = failure_detail(&format!("{STARTED}bob@192.0.2.1: Permission denied (publickey).\n"));
        assert!(detail.starts_with("SSH 认证或主机指纹校验失败"), "{detail}");
    }
}
