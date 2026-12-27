//! 线路探测。
//!
//! 供命令行、守护进程与看板复用：
//! - [`probe`]：到 sshd 的一次 SSH 标识往返（毫秒），并确认满 MSS 的大包能送达；不可达返回 None。
//! - [`probe_node`]：探测节点全部可探测路由，写入 routes.json 的历史并更新当前选择。
//! - [`probe_route`]：经一条线路做同连接测速（冷启动、交互 RTT、抖动、重传、下行吞吐）。
//! - [`selected_route`]：解析一次线路选择（含自动选路）。

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{Fleet, Node};
use crate::routes::{self, Route, State};
use crate::speedtest::{self, SpeedResult};
use crate::ssh_access::{self, Policy};
use crate::sshconfig::Selection;

pub const PROBE_TIMEOUT: f64 = 8.0;
pub const MEASURE_TIMEOUT: f64 = 12.0;
const PROBE_IDENT: &[u8] = b"SSH-2.0-hf-probe\r\n";
// 补到超过一个满 MSS 的 TCP 段：路径 MTU 偏小（隧道 MTU 黑洞）时这个段被悄悄丢掉，密钥交换卡死。
const PROBE_KEXINIT_SIZE: usize = 1800;
const PROBE_ALGORITHMS: [&str; 5] = [
    "curve25519-sha256,curve25519-sha256@libssh.org,ecdh-sha2-nistp256,diffie-hellman-group14-sha256",
    "ssh-ed25519,ecdsa-sha2-nistp256,rsa-sha2-512,rsa-sha2-256",
    "chacha20-poly1305@openssh.com,aes128-gcm@openssh.com,aes256-gcm@openssh.com,aes128-ctr,aes256-ctr",
    "hmac-sha2-256-etm@openssh.com,hmac-sha2-256,hmac-sha2-512",
    "none",
];

fn urandom(size: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; size];
    crate::util::fill_random(&mut bytes);
    bytes
}

fn ssh_string(value: &[u8]) -> Vec<u8> {
    let mut out = (value.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(value);
    out
}

/// 未加密的 SSH 二进制包：长度、填充长度、负载、填充；总长按 8 字节对齐，填充至少 4 字节。
fn ssh_packet(payload: &[u8]) -> Vec<u8> {
    let mut padding = 8 - (5 + payload.len()) % 8;
    if padding < 4 {
        padding += 8;
    }
    let mut out = ((1 + payload.len() + padding) as u32).to_be_bytes().to_vec();
    out.push(padding as u8);
    out.extend_from_slice(payload);
    out.extend(urandom(padding));
    out
}

/// 合法的 KEXINIT，在密钥交换算法列表末尾补上不会被选中的占位名，凑到 size 字节以上。
fn probe_kexinit(size: usize) -> Vec<u8> {
    let [kex, hostkey, cipher, mac, compression] = PROBE_ALGORITHMS;
    let fixed: usize = [kex, hostkey, cipher, cipher, mac, mac, compression, compression].iter().map(|x| x.len()).sum();
    let mut fillers: Vec<String> = Vec::new();
    while 60 + fixed + fillers.iter().map(|f| f.len() + 1).sum::<usize>() < size {
        fillers.push(format!("hf-probe-pad-{:03}@herdr-bevy", fillers.len()));
    }
    let first = std::iter::once(kex.to_string()).chain(fillers).collect::<Vec<_>>().join(",");
    let lists = [first.as_str(), hostkey, cipher, cipher, mac, mac, compression, compression, "", ""];
    let mut payload = vec![20u8];
    payload.extend(urandom(16));
    for item in lists {
        payload.extend(ssh_string(item.as_bytes()));
    }
    payload.extend([0u8; 5]);
    ssh_packet(&payload)
}

/// SSH_MSG_DISCONNECT（11 = 应用主动断开），sshd 只记一条普通的断开日志。
fn probe_disconnect() -> Vec<u8> {
    let mut payload = vec![1u8];
    payload.extend(11u32.to_be_bytes());
    payload.extend(ssh_string(b"hb route probe"));
    payload.extend(ssh_string(b""));
    ssh_packet(&payload)
}

/// 探测用的双向字节通道：直连套接字或经跳板的 `ssh -W`。
trait Channel {
    fn recv(&mut self, size: usize) -> io::Result<Vec<u8>>;
    fn send(&mut self, data: &[u8]) -> io::Result<()>;
}

impl Channel for TcpStream {
    fn recv(&mut self, size: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; size];
        let n = self.read(&mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data)
    }
}

struct JumpChannel {
    child: Child,
    deadline: Instant,
}

impl Channel for JumpChannel {
    fn recv(&mut self, size: usize) -> io::Result<Vec<u8>> {
        let out = self.child.stdout.as_mut().ok_or_else(|| io::Error::other("探测超时"))?;
        let left = self.deadline.saturating_duration_since(Instant::now());
        let mut pfd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if left.is_zero() || unsafe { libc::poll(&mut pfd, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32) } <= 0 {
            return Err(io::Error::other("探测超时"));
        }
        let mut buf = vec![0u8; size];
        let n = out.read(&mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    fn send(&mut self, data: &[u8]) -> io::Result<()> {
        let stdin = self.child.stdin.as_mut().ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        stdin.write_all(data)?;
        stdin.flush()
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// 返回（往返毫秒, 是否已发出客户端标识）；不是 SSH 服务时往返为 None。读横幅出错时向上传递。
fn ident_exchange(ch: &mut dyn Channel, start: Instant) -> io::Result<(Option<f64>, bool)> {
    let mut buf: Vec<u8> = Vec::new();
    while !buf.contains(&b'\n') {
        let chunk = ch.recv(256)?;
        if chunk.is_empty() || buf.len() > 1024 {
            return Ok((None, false));
        }
        buf.extend(chunk);
    }
    if !buf.starts_with(b"SSH-") {
        return Ok((None, false));
    }
    let banner = elapsed_ms(start);
    if buf.iter().position(|b| *b == b'\n').unwrap() + 1 < buf.len() {
        return Ok((Some(banner), false));
    }
    let sent = Instant::now();
    match ch.send(PROBE_IDENT).and_then(|_| ch.recv(1)) {
        Ok(data) if !data.is_empty() => Ok((Some(elapsed_ms(sent)), true)),
        _ => Ok((Some(banner), true)),
    }
}

/// 发出大 KEXINIT 和 DISCONNECT，等服务端关闭连接；大包被路径丢掉时只能等到超时。
fn delivers_large_packet(ch: &mut dyn Channel) -> bool {
    let mut data = probe_kexinit(PROBE_KEXINIT_SIZE);
    data.extend(probe_disconnect());
    if ch.send(&data).is_err() {
        return false;
    }
    loop {
        match ch.recv(4096) {
            Ok(chunk) if chunk.is_empty() => return true,
            Ok(_) => continue,
            // 服务端关闭时我们还有未读数据，内核会回 RST。
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return true,
            Err(_) => return false,
        }
    }
}

/// 标识往返作为延迟；只有大包也能送达时才算这条线路可用。
fn handshake_rtt(ch: &mut dyn Channel, start: Instant) -> Option<f64> {
    let (rtt, sent) = ident_exchange(ch, start).ok()?;
    let rtt = rtt?;
    if !sent && ch.send(PROBE_IDENT).is_err() {
        return None;
    }
    delivers_large_packet(ch).then_some(rtt)
}

fn jump_argv(route: &Route, timeout: f64) -> Vec<String> {
    let hops: Vec<&str> = route.jump.split(',').filter(|h| !h.is_empty()).collect();
    let mut argv: Vec<String> =
        ["ssh", "-o", "BatchMode=yes", "-o"].map(str::to_string).to_vec();
    argv.push(format!("ConnectTimeout={}", (timeout as i64).max(1)));
    argv.extend(["-o", "ClearAllForwardings=yes"].map(str::to_string));
    if hops.len() > 1 {
        argv.extend(["-J".to_string(), hops[..hops.len() - 1].join(",")]);
    }
    argv.extend(["-W".to_string(), format!("{}:{}", route.host, route.port), hops.last().copied().unwrap_or("").to_string()]);
    argv
}

/// 经 ssh -W 穿过跳板探测；跳板不可达或没有转发授权时返回 None。
fn probe_via_jump(route: &Route, timeout: f64) -> Option<f64> {
    let argv = jump_argv(route, timeout);
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = command.spawn().ok()?;
    // 跳板握手要几个往返，整体给两倍超时；计时只取穿过跳板后的那次往返。
    let mut channel = JumpChannel { child, deadline: Instant::now() + Duration::from_secs_f64(timeout * 2.0) };
    let result = handshake_rtt(&mut channel, Instant::now());
    let _ = channel.child.kill();
    let _ = channel.child.wait();
    result
}

/// 测到 sshd 的一次端到端往返（毫秒）；不可达返回 None。jump/command/parent 类型不直接探测。
pub fn probe(route: &Route, timeout: f64) -> Option<f64> {
    if !routes::TCP_TYPES.contains(&route.kind.as_str()) || route.host.is_empty() {
        return None;
    }
    if !route.jump.is_empty() {
        return probe_via_jump(route, timeout);
    }
    let start = Instant::now();
    let port = u16::try_from(route.port).ok()?;
    let mut sock = crate::net::connect(&route.host, port, &route.proxy, Duration::from_secs_f64(timeout)).ok()?;
    sock.set_read_timeout(Some(Duration::from_secs_f64(timeout))).ok()?;
    sock.set_write_timeout(Some(Duration::from_secs_f64(timeout))).ok()?;
    handshake_rtt(&mut sock, start)
}

/// 一次完整测速能用于选路的部分：交互样本全部超时的结果不可信，不记录。
pub fn quality_of_result(result: &SpeedResult) -> Option<routes::Quality> {
    (!result.samples_ms.is_empty()).then(|| routes::Quality { cold_ms: result.cold_start_ms, down_kbps: result.throughput_kbps })
}

/// 探测节点的所有可探测路由并更新选择；返回（旧选择, 新选择）。
pub fn probe_node(fleet: &Fleet, node: &Node, state: &mut State) -> (Value, String) {
    let list = routes::routes_here(fleet, node);
    for r in &list {
        if routes::TCP_TYPES.contains(&r.kind.as_str()) {
            let ms = probe(r, PROBE_TIMEOUT);
            state.record(&node.name, &r.name, ms);
        } else if r.kind == "parent" {
            // 经宿主机的延迟 = 宿主机当前所选路的延迟（宿主机需先探测）。
            let parent = state.node(&r.host).clone();
            let current = parent.get("current").filter(|v| crate::config::truthy(v)).and_then(Value::as_str).unwrap_or("").to_string();
            let last = parent.get("history").and_then(|h| h.get(&current)).and_then(Value::as_array).and_then(|h| h.last()).and_then(Value::as_f64);
            state.record(&node.name, &r.name, last);
        }
    }
    let entry = state.entry(&node.name);
    let old = entry.get("current").cloned().unwrap_or(Value::Null);
    let new = routes::choose(&list, &entry);
    let slot = state.node(&node.name);
    slot["current"] = json!(new);
    slot["checked"] = json!(crate::util::now());
    (old, new)
}

/// 按需探测用的单条超时（秒）：比守护进程的轮询短，调用方在等。
pub const ON_DEMAND_TIMEOUT: f64 = 5.0;
/// 第一条线路测通后，再等其余线路的时间（秒）。不通的线路要等满超时，不能让调用方陪着等。
pub const ON_DEMAND_GRACE: f64 = 1.0;

type Prober = std::sync::Arc<dyn Fn(&Route, f64) -> Option<f64> + Send + Sync>;

/// 并行探测一组线路，返回（线路名, 往返毫秒），顺序与 `routes` 一致。
/// 第一条测通后只再等 `grace` 秒，最多等 `timeout + 1` 秒；到时还没返回的线路不在结果里（没测到不等于不通）。
fn probe_all(routes: &[Route], timeout: f64, grace: f64, prober: Prober) -> Vec<(String, Option<f64>)> {
    let targets: Vec<Route> = routes.iter().filter(|r| routes::TCP_TYPES.contains(&r.kind.as_str()) && !r.host.is_empty()).cloned().collect();
    let (tx, rx) = std::sync::mpsc::channel();
    for route in targets.iter().cloned() {
        let (tx, prober) = (tx.clone(), prober.clone());
        std::thread::spawn(move || {
            let ms = prober(&route, timeout);
            let _ = tx.send((route.name, ms));
        });
    }
    drop(tx);
    let mut deadline = Instant::now() + Duration::from_secs_f64(timeout + 1.0);
    let mut done: Vec<(String, Option<f64>)> = Vec::new();
    while done.len() < targets.len() {
        let Ok((name, ms)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else { break };
        if ms.is_some() {
            deadline = deadline.min(Instant::now() + Duration::from_secs_f64(grace));
        }
        done.push((name, ms));
    }
    targets.iter().filter_map(|r| done.iter().find(|(n, _)| *n == r.name).cloned()).collect()
}

/// 把探测结果记入节点条目并更新当前选择与探测时间；返回（旧选择, 新选择）。
/// 经宿主机的线路沿用宿主机当前所选路的延迟，宿主机还没有记录时不记（不把没测过当成不通）。
fn apply_results(state: &mut State, node: &str, routes: &[Route], results: &[(String, Option<f64>)], now: f64) -> (Value, String) {
    for (name, ms) in results {
        state.record(node, name, *ms);
    }
    for r in routes.iter().filter(|r| r.kind == "parent") {
        let parent = state.node(&r.host).clone();
        let current = parent.get("current").filter(|v| crate::config::truthy(v)).and_then(Value::as_str).unwrap_or("").to_string();
        let last = parent.get("history").and_then(|h| h.get(&current)).and_then(Value::as_array).and_then(|h| h.last()).and_then(Value::as_f64);
        if last.is_some() {
            state.record(node, &r.name, last);
        }
    }
    let entry = state.entry(node);
    let old = entry.get("current").cloned().unwrap_or(Value::Null);
    let new = routes::choose_at(routes, &entry, now);
    let slot = state.node(node);
    slot["current"] = json!(new);
    slot["checked"] = json!(now);
    (old, new)
}

/// 自动选路前的按需探测：非控制端没有守护探测，选路时记录缺失或过期就测一次。
/// 同一节点的探测用文件锁串行，等到锁时先复查，别的进程刚测过就直接用它的结果。
/// 只写自己这个节点的条目，写回前重新读取状态，不覆盖别处刚做的改动（包括用户钉住的线路）。
/// 读写状态失败时返回 None，选路沿用现有记录。
pub fn probe_on_demand(_fleet: &Fleet, node: &Node, routes: &[Route]) -> Option<State> {
    probe_on_demand_with(node, routes, std::sync::Arc::new(|r: &Route, timeout| probe(r, timeout)))
}

fn probe_on_demand_with(node: &Node, routes: &[Route], prober: Prober) -> Option<State> {
    let safe: String = node.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
    let _lock = crate::util::lock_exclusive(&State::path().with_file_name(format!("routes-probe-{safe}.lock")), false).ok()?;
    let state = State::load();
    if !routes::needs_probe(routes, &state.entry(&node.name), crate::util::now()) {
        return Some(state);
    }
    let results = probe_all(routes, ON_DEMAND_TIMEOUT, ON_DEMAND_GRACE, prober);
    let mut latest = State::load();
    apply_results(&mut latest, &node.name, routes, &results, crate::util::now());
    latest.save().ok()?;
    Some(latest)
}

/// 解析本次线路；自动模式沿用目标当前的 HB 选路。
pub fn selected_route(fleet: &Fleet, target: &Node, selection: &Selection) -> Result<Route, String> {
    if selection.via.is_some() {
        return crate::connect::selected_route(fleet, target, selection, ssh_access::runtime()?.as_ref());
    }
    if selection.local_route.is_some() {
        return crate::connect::selected_route(fleet, target, selection, None);
    }
    let policy = ssh_access::runtime()?;
    routes::tcp_route(fleet, target, &State::load(), policy.as_ref())?
        .ok_or_else(|| format!("{} 没有可建立 SSH 连接的线路", target.display_name()))
}

/// 容器线路的 SSH 段数：宿主机一段、容器一段，经跳板再加一段。
pub fn container_hops(route: &Route) -> usize {
    if route.transit.is_empty() { 2 } else { 3 }
}

/// 交互测速强制新建 SSH，且不启动本地或远端转发。
fn measure_ssh_options(route: &Route) -> Vec<String> {
    let mut options: Vec<String> = ["-S", "none", "-o", "ClearAllForwardings=yes", "-o", "Compression=no"].map(str::to_string).to_vec();
    if routes::TCP_TYPES.contains(&route.kind.as_str()) && route.proxy.is_empty() && route.jump.is_empty() {
        options.extend(["-o", "ProxyCommand=none", "-o", "ProxyJump=none"].map(str::to_string));
    }
    options
}

fn policy() -> Result<Option<Policy>, String> {
    ssh_access::runtime()
}

/// 分配终端、允许交互认证（看板机器页 v 选线路后打开 SSH）。
pub fn ssh_argv_interactive(fleet: &Fleet, target: &Node, selection: &Selection) -> Result<Vec<String>, String> {
    let mut argv = ssh_argv(fleet, target, selection)?;
    if let Some(i) = argv.iter().position(|a| a == "-T") {
        argv[i] = "-t".into();
    }
    if let Some(i) = argv.iter().position(|a| a == "BatchMode=yes") {
        argv[i] = "BatchMode=no".into();
    }
    Ok(argv)
}

/// 到目标 sshd 的非交互 OpenSSH 命令。
fn ssh_argv(fleet: &Fleet, target: &Node, selection: &Selection) -> Result<Vec<String>, String> {
    let route = selected_route(fleet, target, selection)?;
    if route.kind != "parent" {
        return routes::ssh_base(&route, Some(target), Some(fleet), policy()?.as_ref(), "", None);
    }
    // parent 路由的实际拨号由 `hb connect` 完成；SSH 必须连接稳定的容器别名。
    let mut argv: Vec<String> = Vec::new();
    let env: Vec<String> = [("HB_CONNECT_VIA", &selection.via), ("HB_CONNECT_ROUTE", &selection.local_route), ("HB_CONNECT_ENTRY", &selection.entry), ("HB_CONNECT_EGRESS", &selection.egress)]
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}")))
        .collect();
    if !env.is_empty() {
        argv.push("env".into());
        argv.extend(env);
    }
    argv.push("ssh".into());
    argv.extend(routes::with_connect_timeout(&routes::SSH_OPTS.map(str::to_string), container_hops(&route)));
    argv.push(format!("{}.hf", target.name));
    Ok(argv)
}

/// 测量冷启动、稳定交互 RTT、抖动、重传和下行吞吐。
pub fn probe_route(
    fleet: &Fleet,
    target: &Node,
    route: &Route,
    timeout: f64,
    sample_count: usize,
    bandwidth: bool,
    on_error: &mut dyn FnMut(String),
) -> Option<SpeedResult> {
    let built = (|| -> Result<(Vec<String>, f64), String> {
        if route.kind == "parent" {
            // parent 路由必须经容器别名完成认证，不能把宿主机误当成测速目标。
            let selection = if route.transit.is_empty() {
                Selection { local_route: Some("parent".into()), ..Default::default() }
            } else {
                Selection { via: Some(route.transit.clone()), ..Default::default() }
            };
            let mut argv = ssh_argv(fleet, target, &selection)?;
            let index = argv.iter().position(|a| a == "ssh").unwrap_or(0);
            argv.splice(index + 1..index + 1, measure_ssh_options(route));
            // timeout 是单段冷启动上限，进容器要依次完成宿主机、（跳板、）容器几段握手。
            Ok((argv, timeout * container_hops(route) as f64))
        } else {
            let mut argv = routes::ssh_base(route, Some(target), Some(fleet), policy()?.as_ref(), "", None)?;
            argv.splice(1..1, measure_ssh_options(route));
            let doubled = !route.jump.is_empty() || !route.proxy_argv.is_empty();
            Ok((argv, if doubled { timeout * 2.0 } else { timeout }))
        }
    })();
    match built {
        Ok((argv, cold_timeout)) => speedtest::measure(&argv, speedtest::Options { cold_timeout, sample_count, bandwidth, ..Default::default() }, on_error),
        Err(e) => {
            on_error(e);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(name: &str, host: &str) -> Route {
        Route { host: host.into(), ..Route::new(name, "ssh") }
    }

    /// Tailscale 掉线时 MagicDNS 名解析不了，按需探测后应改选可达的 EasyTier 线路，而不是配置里的第一条。
    #[test]
    fn on_demand_results_move_selection_off_the_dead_first_route() {
        let routes = vec![route("ssh", "ctl-linux"), route("easytier", "10.144.0.1")];
        let prober: Prober = std::sync::Arc::new(|r: &Route, _timeout: f64| (r.host == "10.144.0.1").then_some(2.0));
        let results = probe_all(&routes, 1.0, 0.5, prober);
        assert_eq!(results, vec![("ssh".to_string(), None), ("easytier".to_string(), Some(2.0))]);
        let mut state = State { data: Default::default(), quality: Default::default() };
        assert_eq!(routes::choose_at(&routes, &state.entry("ctl-linux"), 1.0e6), "ssh");
        let now = 1.0e6;
        let (old, new) = apply_results(&mut state, "ctl-linux", &routes, &results, now);
        assert_eq!((old, new.as_str()), (Value::Null, "easytier"));
        let entry = state.entry("ctl-linux");
        assert_eq!(entry["current"], "easytier");
        assert_eq!(entry["checked"], now);
        // 记录刚写下，立刻再选不用重测；超过有效期才重测。
        assert!(!routes::needs_probe(&routes, &entry, now + 10.0));
        assert!(routes::needs_probe(&routes, &entry, now + routes::PROBE_TTL + 1.0));
    }

    /// 不通的线路要等满超时：第一条测通后只再等一小会儿，没返回的线路不记录（没测到不等于不通）。
    #[test]
    fn on_demand_does_not_wait_for_slow_routes_after_one_succeeds() {
        let routes = vec![route("slow", "10.0.0.9"), route("fast", "10.0.0.1"), route("dead", "10.0.0.8")];
        let prober: Prober = std::sync::Arc::new(|r: &Route, _timeout: f64| match r.name.as_str() {
            "fast" => Some(2.0),
            "dead" => None,
            _ => {
                std::thread::sleep(Duration::from_secs(4));
                Some(1.0)
            }
        });
        let start = Instant::now();
        let results = probe_all(&routes, 5.0, 0.3, prober);
        assert!(start.elapsed() < Duration::from_secs(2), "等了 {:?}", start.elapsed());
        assert_eq!(results, vec![("fast".to_string(), Some(2.0)), ("dead".to_string(), None)]);
    }

    #[test]
    fn on_demand_keeps_the_pinned_choice_and_records_every_route() {
        let routes = vec![route("a", "10.0.0.1"), route("b", "10.0.0.2")];
        let mut state = State { data: Default::default(), quality: Default::default() };
        state.node("n")["pinned"] = json!("a");
        let results = vec![("a".to_string(), None), ("b".to_string(), Some(3.0))];
        apply_results(&mut state, "n", &routes, &results, 1.0e6);
        let entry = state.entry("n");
        assert_eq!(entry["pinned"], "a");
        assert_eq!(routes::history_of(&entry, "a"), vec![None]);
        assert_eq!(routes::history_of(&entry, "b"), vec![Some(3.0)]);
    }

    #[test]
    fn parent_routes_without_parent_data_are_not_marked_dead() {
        let routes = vec![route("ssh", "10.0.0.1"), Route { host: "host".into(), ..Route::new("via-host", "parent") }];
        let mut state = State { data: Default::default(), quality: Default::default() };
        apply_results(&mut state, "child", &routes, &[("ssh".to_string(), Some(4.0))], 1.0e6);
        assert!(routes::history_of(&state.entry("child"), "via-host").is_empty());
    }
}
