//! `hb internal punch-guard <run|probe|status|install|uninstall> [--json]`：tailscaled 端口守护。
//!
//! 有些 NAT 会让 tailscaled 的固定 UDP 端口在用一段时间后收不到回包，对端只能走 DERP 中转；
//! 出口有多条线路并按源端口分配时，端口选错也只能中转。在设备上以 root 由 systemd 定时器执行：
//!
//! - 关键对端都能直连时什么都不做；
//! - 连续多次只能中转时，用 STUN 向自建 derper 探测候选端口，挑出有回包（且映射出口符合要求）的端口，
//!   改 /etc/default/tailscaled 并重启；
//! - 重启后用 tailscale ping 验证，未能直连就恢复原端口。
//!
//! 定时器的 ExecStart 指向设备上 hb 的绝对路径（`<hb> internal punch-guard run`）。
//! 早期安装把脚本落盘在 /usr/local/lib/hf/punch_guard.py，这样的设备 status 回执带 `legacy: true`，
//! install 改写单元并删除脚本，回执带 `migrated: true`。

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::truthy;
use crate::internal_agent::{self as agent, AgentError};
use crate::pyjson;
use crate::pyos::{py_str, strftime_local};

pub const NAME: &str = "punch-guard";
const CONFIG_PATH: &str = "/etc/hf-punch-guard.json";
const STATE_PATH: &str = "/var/lib/hf-punch-guard/state.json";
const DEFAULTS_PATH: &str = "/etc/default/tailscaled";
const SERVICE_PATH: &str = "/etc/systemd/system/hf-punch-guard.service";
const TIMER_PATH: &str = "/etc/systemd/system/hf-punch-guard.timer";
const TIMER_NAME: &str = "hf-punch-guard.timer";
/// Clash 的 TUN 只放行带这个标记的流量直连，探测必须绕开代理才能看到真实映射。
const FWMARK: u32 = 0x80000;
const MAGIC: u32 = 0x2112A442;
const HISTORY: usize = 20;
const VERIFY_SECONDS: u64 = 60;

fn service_source(hf: &str) -> String {
    format!(
        "[Unit]\nDescription=HB tailscaled 端口守护（检查一次）\nAfter=tailscaled.service network-online.target\nWants=network-online.target\n\n\
         [Service]\nType=oneshot\nExecStart={} internal {NAME} run\n",
        agent::exec_path(hf)
    )
}

const TIMER_SOURCE: &str = "[Unit]
Description=定时检查 tailscaled 端口能否打洞

[Timer]
OnBootSec=3min
OnUnitActiveSec=5min
RandomizedDelaySec=30s

[Install]
WantedBy=timers.target
";

type R<T> = Result<T, AgentError>;

fn err(text: impl Into<String>) -> AgentError {
    AgentError(text.into())
}

/// 校验配置并补全默认值（与控制端 punch::parse_config 同一实现）。
fn parse_config(raw: &Value) -> R<Value> {
    let Value::Object(map) = raw else { return Err(err("端口守护配置必须是 JSON 对象")) };
    crate::punch::parse_config(map).map_err(|e| err(e.text()))
}

fn read_json(path: &str) -> R<Value> {
    let text = agent::read(path)?;
    serde_json::from_str(&text).map_err(|e| err(pyjson::loads_error(&text, &e)))
}

fn save_state(state: &Map<String, Value>) -> R<()> {
    agent::atomic_write(STATE_PATH, &pyjson::dumps_indent(&Value::Object(state.clone()), 1), 0o644)
}

// ---- /etc/default/tailscaled ----

fn port_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?m)^PORT=["']?(\d+)["']?[ \t]*$"#).unwrap())
}

pub fn current_port(text: &str) -> Option<i64> {
    port_re().captures(text).and_then(|c| c[1].parse().ok())
}

/// 改写 PORT 行；没有这一行就追加。
pub fn with_port(text: &str, port: i64) -> String {
    let line = format!("PORT=\"{port}\"");
    if port_re().is_match(text) {
        return port_re().replacen(text, 1, regex::NoExpand(&line)).into_owned();
    }
    format!("{}\n{line}\n", text.trim_end_matches('\n'))
}

// ---- STUN ----

/// Binding Request，带 SOFTWARE=tailnode 与 FINGERPRINT；derper 不回应缺这两项的请求。
pub fn stun_request(txid: &[u8; 12]) -> Vec<u8> {
    let software = b"tailnode";
    let mut attrs = Vec::new();
    attrs.extend_from_slice(&0x8022u16.to_be_bytes());
    attrs.extend_from_slice(&(software.len() as u16).to_be_bytes());
    attrs.extend_from_slice(software);
    let mut out = Vec::new();
    out.extend_from_slice(&0x0001u16.to_be_bytes());
    out.extend_from_slice(&((attrs.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.extend_from_slice(txid);
    out.extend_from_slice(&attrs);
    let mut crc = flate2::Crc::new();
    crc.update(&out);
    let fingerprint = crc.sum() ^ 0x5354554E;
    out.extend_from_slice(&0x8028u16.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&fingerprint.to_be_bytes());
    out
}

/// 从 Binding Success Response 取 XOR-MAPPED-ADDRESS（兼容 MAPPED-ADDRESS）。
pub fn parse_stun_response(data: &[u8], txid: &[u8; 12]) -> Option<(String, u16)> {
    if data.len() < 20 {
        return None;
    }
    let be16 = |b: &[u8]| u16::from_be_bytes([b[0], b[1]]);
    let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let (kind, length, magic) = (be16(&data[0..2]), be16(&data[2..4]) as usize, be32(&data[4..8]));
    if kind != 0x0101 || magic != MAGIC || &data[8..20] != txid {
        return None;
    }
    let (mut pos, end) = (20usize, data.len().min(20 + length));
    let mut mapped = None;
    while pos + 4 <= end {
        let (attr, size) = (be16(&data[pos..]), be16(&data[pos + 2..]) as usize);
        let value = &data[(pos + 4).min(data.len())..(pos + 4 + size).min(data.len())];
        if (attr == 0x0020 || attr == 0x8020) && value.len() >= 8 && value[1] == 0x01 {
            let port = be16(&value[2..4]) ^ (MAGIC >> 16) as u16;
            let ip = Ipv4Addr::from(be32(&value[4..8]) ^ MAGIC);
            return Some((ip.to_string(), port));
        }
        if attr == 0x0001 && value.len() >= 8 && value[1] == 0x01 && mapped.is_none() {
            mapped = Some((Ipv4Addr::new(value[4], value[5], value[6], value[7]).to_string(), be16(&value[2..4])));
        }
        pos += 4 + size + (4 - size % 4) % 4;
    }
    mapped
}

fn urandom(buf: &mut [u8]) {
    crate::util::fill_random(buf);
}

fn bind_udp(src_port: u16, mark: u32) -> Option<UdpSocket> {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).ok()?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if mark != 0 {
        // 没有权限时不打标记，照常探测。
        let _ = sock.set_mark(mark);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = mark;
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, src_port).into()).ok()?;
    Some(sock.into())
}

/// 从本机 src_port 向 STUN 服务器发请求，返回公网映射；端口被占用或无回包返回 None。
fn stun_probe(src_port: u16, server: &str, port: u16) -> Option<(String, u16)> {
    let timeout = Duration::from_millis(1500);
    let sock = bind_udp(src_port, FWMARK)?;
    let target: Ipv4Addr = server.parse().ok()?;
    for _ in 0..2 {
        let mut txid = [0u8; 12];
        urandom(&mut txid);
        if sock.send_to(&stun_request(&txid), SocketAddrV4::new(target, port)).is_err() {
            continue;
        }
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 2048];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
                break;
            }
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Some(mapped) = parse_stun_response(&buf[..n], &txid) {
                        return Some(mapped);
                    }
                }
                Err(_) => break,
            }
        }
    }
    None
}

/// 依次问各台 STUN 服务器，第一个有回包的结果即为该端口的映射。
fn probe_port(cfg: &Value, port: i64) -> Value {
    for server in cfg["stun"].as_array().into_iter().flatten() {
        let host = server["host"].as_str().unwrap_or("");
        let sport = server["port"].as_u64().unwrap_or(0) as u16;
        if let Some((ip, mport)) = stun_probe(port as u16, host, sport) {
            let egress = cfg["egress"].as_array().cloned().unwrap_or_default();
            let ok = egress.is_empty() || egress.iter().any(|e| e.as_str() == Some(ip.as_str()));
            return json!({"port": port, "mapped": format!("{ip}:{mport}"), "ip": ip, "ok": ok});
        }
    }
    json!({"port": port, "mapped": "", "ip": "", "ok": false})
}

/// 先试登记的端口，再补若干随机高端口；跳过当前端口（它被 tailscaled 占用）。
pub fn candidates(cfg: &Value, exclude: Option<i64>, mut rand: impl FnMut() -> u64) -> Vec<i64> {
    let mut ports: Vec<i64> = Vec::new();
    for p in cfg["ports"].as_array().into_iter().flatten().filter_map(Value::as_i64) {
        if !ports.contains(&p) && Some(p) != exclude {
            ports.push(p);
        }
    }
    let target = ports.len() + cfg["random"].as_u64().unwrap_or(0) as usize;
    while ports.len() < target {
        let port = 20000 + (rand() % 41000) as i64;
        if Some(port) != exclude && !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    urandom(&mut b);
    u64::from_le_bytes(b)
}

// ---- tailscale ----

/// 按 MagicDNS 第一段找到关键对端，返回 {设备名: (online, ip)}。
pub fn peer_targets(status: &Value, names: &[String]) -> Map<String, Value> {
    let mut found = Map::new();
    if let Some(Value::Object(peers)) = status.get("Peer") {
        for peer in peers.values() {
            let dns = peer.get("DNSName").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let label = dns.split('.').next().unwrap_or("").to_string();
            if names.contains(&label) {
                let ip = match peer.get("TailscaleIPs") {
                    Some(Value::Array(ips)) if !ips.is_empty() => ips[0].clone(),
                    _ => json!(label),
                };
                found.insert(label, json!({"online": peer.get("Online").is_some_and(truthy), "ip": ip}));
            }
        }
    }
    found
}

/// 从 tailscale ping 的输出判断是否直连：直连 pong 时有 `via <ip:port> in <延迟>`。
pub fn parse_ping(text: &str) -> (bool, String) {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"via (\S+:\d+) in (\S+)").unwrap());
    for line in crate::devcall::splitlines(text) {
        if let Some(m) = re.captures(line) {
            if !line.contains("DERP") {
                return (true, format!("{} {}", &m[1], &m[2]));
            }
        }
    }
    let stripped = crate::devcall::strip(text);
    let last = crate::devcall::splitlines(stripped).last().map(|s| s.to_string());
    (false, last.filter(|_| !stripped.is_empty()).unwrap_or_else(|| "无输出".into()))
}

/// tailscale ping 会主动打洞；拿到直连 pong 时输出 via <ip:port>。
fn ping_direct(target: &str, count: u64) -> (bool, String) {
    let n = count.to_string();
    let result = agent::run(&["tailscale", "ping", "-c", &n, "--timeout", "3s", target], count * 4 + 10);
    let text = result.map(|r| r.stdout + &r.stderr).unwrap_or_default();
    parse_ping(&text)
}

fn tailscale_status() -> R<Value> {
    match agent::run(&["tailscale", "status", "--json"], 15) {
        Some(r) if r.code == 0 => serde_json::from_str(&r.stdout).map_err(|e| err(pyjson::loads_error(&r.stdout, &e))),
        _ => Err(err("读取 tailscale status 失败")),
    }
}

fn restart_tailscaled() -> R<()> {
    match agent::run(&["systemctl", "restart", "tailscaled"], 60) {
        Some(r) if r.code == 0 => Ok(()),
        _ => Err(err("重启 tailscaled 失败")),
    }
}

fn wait_up() {
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        if let Some(r) = agent::run(&["tailscale", "status", "--json"], 10) {
            if r.code == 0 && serde_json::from_str::<Value>(&r.stdout).is_ok_and(|v| v.get("BackendState").and_then(Value::as_str) == Some("Running")) {
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ---- 主流程 ----

fn peer_names(cfg: &Value) -> Vec<String> {
    cfg["peers"].as_array().into_iter().flatten().map(py_str).collect()
}

/// 返回只能中转的在线对端，以及每个对端的探测说明。
fn relayed(cfg: &Value) -> R<(Vec<String>, Map<String, Value>)> {
    let names = peer_names(cfg);
    let targets = peer_targets(&tailscale_status()?, &names);
    let (mut bad, mut notes) = (Vec::new(), Map::new());
    for name in names {
        let Some(info) = targets.get(&name) else {
            notes.insert(name, json!("不在 tailnet 中"));
            continue;
        };
        if !truthy(&info["online"]) {
            notes.insert(name, json!("离线"));
            continue;
        }
        let (direct, detail) = ping_direct(&py_str(&info["ip"]), 6);
        notes.insert(name.clone(), json!(if direct { format!("直连 {detail}") } else { format!("中转（{detail}）") }));
        if !direct {
            bad.push(name);
        }
    }
    Ok((bad, notes))
}

/// 改端口并重启；对端仍不能直连就恢复原配置。
fn switch(port: i64, old_text: &str, peers: &[String], stamp: &str) -> R<(bool, String)> {
    let backup = format!("{DEFAULTS_PATH}.bak-hf-guard-{stamp}");
    agent::atomic_write(&backup, old_text, 0o644)?;
    agent::atomic_write(DEFAULTS_PATH, &with_port(old_text, port), 0o644)?;
    restart_tailscaled()?;
    wait_up();
    // 刚重启时对端列表和端点还没同步，ping 会立即失败，所以在一段时间内反复验证。
    let deadline = Instant::now() + Duration::from_secs(VERIFY_SECONDS);
    loop {
        let targets = peer_targets(&tailscale_status()?, peers);
        for name in peers {
            if let Some(info) = targets.get(name).filter(|i| truthy(&i["online"])) {
                let (direct, detail) = ping_direct(&py_str(&info["ip"]), 3);
                if direct {
                    return Ok((true, format!("{name} 直连 {detail}")));
                }
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    agent::atomic_write(DEFAULTS_PATH, old_text, 0o644)?;
    restart_tailscaled()?;
    wait_up();
    Ok((false, "换端口后仍不能直连，已恢复原端口".into()))
}

fn int(value: Option<&Value>, default: i64) -> R<i64> {
    match value {
        None => Ok(default),
        Some(v) => crate::devcall::py_int(v).map_err(|e| err(e.text())),
    }
}

fn float(value: Option<&Value>) -> R<f64> {
    match value {
        None => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(v @ Value::String(s)) => s.trim().parse().map_err(|_| err(format!("could not convert string to float: {}", crate::pyos::py_repr(v)))),
        Some(other) => Err(err(format!("float() argument must be a string or a real number, not '{}'", crate::devcall::py_type(other)))),
    }
}

/// 执行一次检查，返回结论；state 原地更新。
fn check_once(cfg: &Value, state: &mut Map<String, Value>, now: f64) -> R<String> {
    let (bad, notes) = relayed(cfg)?;
    state.insert("last_check".into(), json!(now));
    state.insert("peers".into(), Value::Object(notes));
    if bad.is_empty() {
        state.insert("fails".into(), json!(0));
        return Ok("关键对端均可直连或离线，不做改动".into());
    }
    let fails = int(state.get("fails"), 0)? + 1;
    state.insert("fails".into(), json!(fails));
    let need = cfg["fails"].as_i64().unwrap_or(2);
    let names = bad.join("、");
    if fails < need {
        return Ok(format!("{names} 只能中转（第 {fails}/{need} 次），继续观察"));
    }
    let since = now - float(state.get("last_switch"))?;
    if since < cfg["cooldown"].as_i64().unwrap_or(1800) as f64 {
        return Ok(format!("{names} 只能中转，但距上次切换仅 {} 秒，冷却中", since as i64));
    }
    let text = agent::read(DEFAULTS_PATH)?;
    let old = current_port(&text);
    let mut results = Vec::new();
    let mut chosen = None;
    for port in candidates(cfg, old, random_u64) {
        let result = probe_port(cfg, port);
        results.push(result.clone());
        if truthy(&result["ok"]) {
            chosen = Some(result);
            break;
        }
    }
    state.insert("last_probe".into(), Value::Array(results.clone()));
    let Some(chosen) = chosen else {
        return Ok(format!("{names} 只能中转，候选端口都没有可用的 STUN 回包（试了 {} 个）", results.len()));
    };
    let stamp = strftime_local("%Y%m%d%H%M%S", now);
    let to = chosen["port"].as_i64().unwrap_or(0);
    let (ok, detail) = switch(to, &text, &bad, &stamp)?;
    state.insert("last_switch".into(), json!(now));
    state.insert("fails".into(), json!(0));
    let entry = json!({"time": stamp, "from": old, "to": to, "mapped": chosen["mapped"], "ok": ok, "detail": detail});
    let mut history = vec![entry];
    if let Some(Value::Array(old_history)) = state.get("history") {
        history.extend(old_history.iter().cloned());
    }
    history.truncate(HISTORY);
    state.insert("history".into(), Value::Array(history));
    let old_text = old.map(|p| p.to_string()).unwrap_or_else(|| "None".into());
    Ok(if ok {
        format!("端口 {old_text} → {to}（映射 {}）：{detail}", py_str(&chosen["mapped"]))
    } else {
        format!("尝试端口 {to} 失败：{detail}")
    })
}

// ---- 安装 ----

fn install(cfg_raw: &Value) -> R<Value> {
    let cfg = parse_config(cfg_raw)?;
    agent::atomic_write(CONFIG_PATH, &pyjson::dumps_indent(&cfg, 1), 0o644)?;
    agent::atomic_write(SERVICE_PATH, &service_source(&agent::self_path()), 0o644)?;
    agent::atomic_write(TIMER_PATH, TIMER_SOURCE, 0o644)?;
    for args in [vec!["daemon-reload"], vec!["enable", "--now", TIMER_NAME]] {
        agent::systemctl_ok(&args)?;
    }
    Ok(json!({"config": cfg}))
}

fn uninstall() -> R<Value> {
    agent::systemctl(&["disable", "--now", TIMER_NAME]);
    for path in [TIMER_PATH, SERVICE_PATH, CONFIG_PATH] {
        let _ = std::fs::remove_file(path);
    }
    agent::systemctl(&["daemon-reload"]);
    Ok(json!({}))
}

fn default_port() -> R<Option<i64>> {
    Ok(if Path::new(DEFAULTS_PATH).exists() { current_port(&agent::read(DEFAULTS_PATH)?) } else { None })
}

fn status() -> R<Value> {
    let cfg = if Path::new(CONFIG_PATH).exists() { Some(read_json(CONFIG_PATH)?) } else { None };
    let timer = agent::systemctl(&["is-active", TIMER_NAME]);
    Ok(json!({
        "installed": cfg.is_some(),
        "timer": timer.map(|o| crate::devcall::strip(&o.stdout).to_string()).unwrap_or_else(|| "unknown".into()),
        "port": default_port()?,
        "config": cfg,
        "state": agent::load_json(STATE_PATH),
    }))
}

fn act(action: &str, task: &Map<String, Value>, _as_json: bool) -> R<Value> {
    match action {
        "install" => install(task.get("config").unwrap_or(&Value::Null)),
        "uninstall" => uninstall(),
        "status" => status(),
        "probe" => {
            let raw = match task.get("config") {
                Some(v) if truthy(v) => v.clone(),
                _ => read_json(CONFIG_PATH)?,
            };
            let cfg = parse_config(&raw)?;
            let old = default_port()?;
            let probes: Vec<Value> = candidates(&cfg, old, random_u64).into_iter().map(|p| probe_port(&cfg, p)).collect();
            Ok(json!({"port": old, "probes": probes}))
        }
        _ => {
            let cfg = parse_config(&read_json(CONFIG_PATH)?)?;
            let mut state = agent::load_json(STATE_PATH);
            let message = check_once(&cfg, &mut state, crate::util::now())?;
            save_state(&state)?;
            agent::log(&message);
            Ok(json!({"message": message}))
        }
    }
}

pub fn main(args: &[String]) -> i32 {
    agent::main("punch_guard", &["run", "probe", "status", "install", "uninstall"], args, act)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_lines() {
        assert_eq!(current_port("A=1\nPORT=\"41641\"\nFLAGS=\"\"\n"), Some(41641));
        assert_eq!(current_port("PORT='5' \n"), Some(5));
        assert_eq!(current_port("PORT=$X\n"), None);
        assert_eq!(with_port("A=1\nPORT=41641\nB=2\n", 41700), "A=1\nPORT=\"41700\"\nB=2\n");
        assert_eq!(with_port("A=1\n\n", 5), "A=1\nPORT=\"5\"\n");
        assert_eq!(with_port("", 5), "\nPORT=\"5\"\n");
    }

    #[test]
    fn stun_roundtrip() {
        let txid = [7u8; 12];
        let req = stun_request(&txid);
        // 头 20 字节 + SOFTWARE 12 字节 + FINGERPRINT 8 字节
        assert_eq!(req.len(), 40);
        assert_eq!(&req[0..4], &[0x00, 0x01, 0x00, 20]);
        // 标准校验值：crc32(b"123456789") == 0xCBF43926
        let mut c = flate2::Crc::new();
        c.update(b"123456789");
        assert_eq!(c.sum(), 0xCBF43926);
        // XOR-MAPPED-ADDRESS 203.0.113.5:41641
        let port = 41641u16 ^ (MAGIC >> 16) as u16;
        let ip = u32::from(Ipv4Addr::new(203, 0, 113, 5)) ^ MAGIC;
        let mut resp = vec![0x01, 0x01, 0, 12];
        resp.extend_from_slice(&MAGIC.to_be_bytes());
        resp.extend_from_slice(&txid);
        resp.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
        resp.extend_from_slice(&port.to_be_bytes());
        resp.extend_from_slice(&ip.to_be_bytes());
        assert_eq!(parse_stun_response(&resp, &txid), Some(("203.0.113.5".into(), 41641)));
        assert_eq!(parse_stun_response(&resp, &[0u8; 12]), None);
        // 只有 MAPPED-ADDRESS
        let mut plain = vec![0x01, 0x01, 0, 12];
        plain.extend_from_slice(&MAGIC.to_be_bytes());
        plain.extend_from_slice(&txid);
        plain.extend_from_slice(&[0x00, 0x01, 0, 8, 0, 1, 0x1F, 0x90, 10, 0, 0, 1]);
        assert_eq!(parse_stun_response(&plain, &txid), Some(("10.0.0.1".into(), 8080)));
        assert_eq!(parse_stun_response(&[0; 10], &txid), None);
    }

    #[test]
    fn candidate_ports() {
        let cfg = json!({"ports": [41641, 41700, 41700], "random": 2});
        let mut seq = [0u64, 0, 1].into_iter();
        assert_eq!(candidates(&cfg, Some(41641), || seq.next().unwrap()), vec![41700, 20000, 20001]);
    }

    #[test]
    fn ping_and_peers() {
        assert_eq!(parse_ping("pong from a (100.1.1.1) via DERP(nyc) in 80ms\npong from a (100.1.1.1) via 1.2.3.4:41641 in 5ms\n"), (true, "1.2.3.4:41641 5ms".into()));
        assert_eq!(parse_ping("pong via DERP(x) in 9ms\ndirect connection not established\n"), (false, "direct connection not established".into()));
        assert_eq!(parse_ping(""), (false, "无输出".into()));
        let status = json!({"Peer": {"k1": {"DNSName": "mac-arm.tail.ts.net.", "Online": true, "TailscaleIPs": ["100.1.1.1"]},
                                     "k2": {"DNSName": "vps.tail.ts.net.", "Online": false}}});
        let found = peer_targets(&status, &["mac-arm".into(), "vps".into(), "x".into()]);
        assert_eq!(Value::Object(found), json!({"mac-arm": {"online": true, "ip": "100.1.1.1"}, "vps": {"online": false, "ip": "vps"}}));
    }

    #[test]
    fn config_and_unit() {
        assert_eq!(parse_config(&json!(null)).unwrap_err().0, "端口守护配置必须是 JSON 对象");
        assert_eq!(parse_config(&json!({"peers": []})).unwrap_err().0, "peers 须为非空的设备名列表");
        let cfg = parse_config(&json!({"peers": ["a"], "stun": [{"host": "1.2.3.4", "port": 3478}]})).unwrap();
        assert_eq!(cfg["fails"], 2);
        assert_eq!(cfg["random"], 8);
        let unit = service_source("/root/.local/bin/hb");
        assert!(unit.contains("ExecStart=/root/.local/bin/hb internal punch-guard run\n"));
        assert!(unit.contains("After=tailscaled.service"));
    }
}
