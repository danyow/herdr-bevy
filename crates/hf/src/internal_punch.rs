//! `hb internal punch-guard <run|probe|status|install|uninstall> [--json]`：tailscaled 端口守护。
//!
//! 有些 NAT 会让 tailscaled 的固定 UDP 端口在用一段时间后收不到回包，对端只能走 DERP 中转；
//! 出口有多条线路并按源端口分配时，端口选错也只能中转。在设备上以 root 由 systemd 定时器执行：
//!
//! - 关键对端都能直连时什么都不做；
//! - 连续多次只能中转时，用 STUN 向自建 derper 探测候选端口，挑出有回包（且映射出口符合要求）的端口，
//!   改 /etc/default/tailscaled 并重启；
//! - 重启后用 tailscale ping 验证，未能直连就恢复原端口；连续失败时冷却时间逐次翻倍。
//!
//! Tailscale 可能套在 EasyTier 里，这时 ping 总显示 `via <虚拟地址>`，要再查 EasyTier 自己是直连还是中转：
//! 中转且延迟超过 relay_ms 才算故障（经同一局域网的成员转发只有十几毫秒，不必处理）。
//! 本机 EasyTier 的 STUN 失效会让 NAT 类型停在 Unknown，断线后无法重新打洞；这时换用有回包的 STUN，不换端口。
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
const EASYTIER_CLI: &str = "/opt/hf-easytier/easytier-cli";
const EASYTIER_UNIT: &str = "/etc/systemd/system/hf-easytier.service";
const EASYTIER_SERVICE: &str = "hf-easytier.service";
/// 登记的 STUN 失效时依次试用的公共服务。写 IP，避免 Clash 的 fake-ip。
const STUN_FALLBACK: [&str; 4] = ["162.159.207.0:3478", "77.72.169.213:3478", "77.72.169.210:3478", "74.125.250.129:19302"];
/// EasyTier 至少收到两台 STUN 的回包才能判断 NAT 类型。
const STUN_NEED: usize = 2;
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

// ---- EasyTier ----

/// 本机 EasyTier 的对端列表（含本机）；没装或没运行时为空。
fn easytier_peers() -> Vec<Value> {
    if !Path::new(EASYTIER_CLI).exists() {
        return vec![];
    }
    let out = agent::run(&[EASYTIER_CLI, "-p", "127.0.0.1:15888", "-o", "json", "peer"], 10);
    match out.filter(|o| o.code == 0).and_then(|o| serde_json::from_str(&o.stdout).ok()) {
        Some(Value::Array(peers)) => peers,
        _ => vec![],
    }
}

fn text<'a>(peer: &'a Value, key: &str) -> &'a str {
    peer[key].as_str().unwrap_or("")
}

fn nat_unknown(peer: &Value) -> bool {
    text(peer, "nat_type") == "Unknown"
}

fn local_nat_unknown(peers: &[Value]) -> bool {
    peers.iter().any(|p| text(p, "cost") == "Local" && nat_unknown(p))
}

/// tailscale 输出的延迟（`340ms`、`2.667s`）换成毫秒。
fn millis(latency: &str) -> Option<f64> {
    match latency.strip_suffix("ms") {
        Some(n) => n.parse().ok(),
        None => latency.strip_suffix('s')?.parse::<f64>().ok().map(|n| n * 1000.0),
    }
}

/// 直连路径落在 EasyTier 里，而 EasyTier 在中转且延迟超过上限时，返回那个 EasyTier 对端。
fn slow_relay<'a>(detail: &str, peers: &'a [Value], limit: f64) -> Option<&'a Value> {
    let (addr, latency) = detail.split_once(' ')?;
    let (ip, _) = addr.rsplit_once(':')?;
    let peer = peers.iter().find(|p| text(p, "ipv4") == ip && text(p, "cost").starts_with("relay"))?;
    millis(latency).is_some_and(|ms| ms > limit).then_some(peer)
}

/// 单元 ExecStart 里登记的 STUN 服务器。
fn unit_stun(unit: &str) -> Vec<String> {
    let line = unit.lines().find(|l| l.starts_with("ExecStart=")).unwrap_or("");
    line.split_whitespace().skip_while(|w| *w != "--stun-servers").skip(1).take_while(|w| !w.starts_with('-')).map(String::from).collect()
}

/// 换掉 ExecStart 里的 STUN 服务器，其他内容不动。
fn with_stun(unit: &str, old: &[String], new: &[String]) -> String {
    unit.replacen(&format!("--stun-servers {}", old.join(" ")), &format!("--stun-servers {}", new.join(" ")), 1)
}

/// 并行探测，按原顺序返回有回包的服务器。
fn answering(servers: &[String]) -> Vec<String> {
    let probe = |server: &String| {
        let (host, port) = server.rsplit_once(':')?;
        stun_probe(0, host, port.parse().ok()?).map(|_| server.clone())
    };
    std::thread::scope(|scope| {
        let tasks: Vec<_> = servers.iter().map(|s| scope.spawn(move || probe(s))).collect();
        tasks.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
    })
}

fn restart_easytier() -> R<()> {
    agent::systemctl_ok(&["daemon-reload"])?;
    agent::systemctl_ok(&["restart", EASYTIER_SERVICE])
}

/// 换 STUN 并重启 EasyTier，等 NAT 类型测出来；测不出就恢复原单元。
fn replace_stun(unit: &str, old: &[String], new: &[String]) -> R<bool> {
    agent::atomic_write(EASYTIER_UNIT, &with_stun(unit, old, new), 0o644)?;
    if restart_easytier().is_ok() {
        let deadline = Instant::now() + Duration::from_secs(VERIFY_SECONDS);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(3));
            let peers = easytier_peers();
            if peers.iter().any(|p| text(p, "cost") == "Local") && !local_nat_unknown(&peers) {
                return Ok(true);
            }
        }
    }
    agent::atomic_write(EASYTIER_UNIT, unit, 0o644)?;
    restart_easytier()?;
    Ok(false)
}

/// 本机 NAT 类型未知时检查 STUN 并修复。返回 None 表示 STUN 没有问题，继续按端口失效处理。
fn repair_stun(cfg: &Value, state: &mut Map<String, Value>, now: f64) -> R<Option<String>> {
    if !Path::new(EASYTIER_UNIT).exists() {
        return Ok(None);
    }
    let unit = agent::read(EASYTIER_UNIT)?;
    let old = unit_stun(&unit);
    let mut good = answering(&old);
    if old.is_empty() || good.len() >= STUN_NEED {
        return Ok(None);
    }
    let cause = format!("EasyTier 的 STUN 失效（{} 台中 {} 台有回包）", old.len(), good.len());
    state.insert("diagnosis".into(), json!(cause));
    let left = cooling(state, "stun", cfg, now);
    if left > 0 {
        return Ok(Some(format!("{cause}，冷却中，{left} 秒后再试")));
    }
    let spare: Vec<String> = STUN_FALLBACK.iter().map(|s| s.to_string()).filter(|s| !old.contains(s)).collect();
    good.extend(answering(&spare));
    good.truncate(3);
    if good.len() < STUN_NEED {
        return Ok(Some(format!("{cause}，备用 STUN 也没有回包，不做改动")));
    }
    let ok = replace_stun(&unit, &old, &good)?;
    let detail = if ok { "NAT 类型已恢复；请把新地址登记到 easytier.stun，否则下次部署会换回" } else { "换 STUN 后仍测不出 NAT 类型，已恢复原配置" };
    let servers = good.join("、");
    record(state, json!({"kind": "stun", "time": strftime_local("%Y%m%d%H%M%S", now), "at": now, "from": "EasyTier STUN", "to": servers, "ok": ok, "detail": detail}));
    if ok {
        state.insert("fails".into(), json!(0));
    }
    Ok(Some(format!("{cause}，换用 {servers}：{detail}")))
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

/// 探测一个对端：(是否正常, 说明, 是否因对端的 EasyTier 测不出 NAT 而中转)。
fn inspect(target: &str, count: u64, limit: f64) -> (bool, String, bool) {
    let (direct, detail) = ping_direct(target, count);
    if !direct {
        return (false, format!("中转（{detail}）"), false);
    }
    match slow_relay(&detail, &easytier_peers(), limit) {
        Some(peer) => (false, format!("中转（EasyTier {} {detail}）", text(peer, "cost")), nat_unknown(peer)),
        None => (true, format!("直连 {detail}"), false),
    }
}

fn relay_limit(cfg: &Value) -> f64 {
    cfg["relay_ms"].as_f64().unwrap_or(100.0)
}

/// 历史记录，最新的在前。
fn record(state: &mut Map<String, Value>, entry: Value) {
    let mut history = vec![entry];
    if let Some(Value::Array(old)) = state.get("history") {
        history.extend(old.iter().cloned());
    }
    history.truncate(HISTORY);
    state.insert("history".into(), Value::Array(history));
}

/// 同类操作还要冷却多少秒。连续失败 n 次后冷却时间为 cooldown × 2^n（n 最大为 5），避免反复重启。
fn cooling(state: &Map<String, Value>, kind: &str, cfg: &Value, now: f64) -> i64 {
    let history = state.get("history").and_then(Value::as_array);
    let same: Vec<&Value> = history.into_iter().flatten().filter(|e| e["kind"].as_str().unwrap_or("port") == kind).collect();
    let last = match kind {
        "port" => state.get("last_switch").and_then(Value::as_f64),
        _ => same.first().and_then(|e| e["at"].as_f64()),
    };
    let Some(last) = last else { return 0 };
    let failed = same.iter().take_while(|e| !truthy(&e["ok"])).count().min(5) as u32;
    let wait = cfg["cooldown"].as_i64().unwrap_or(1800).saturating_mul(1 << failed);
    (wait - (now - last) as i64).max(0)
}

/// 返回只能中转的在线对端（附是否因对端 EasyTier 所致），以及每个对端的探测说明。
#[allow(clippy::type_complexity)]
fn relayed(cfg: &Value) -> R<(Vec<(String, bool)>, Map<String, Value>)> {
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
        let (good, note, remote) = inspect(&py_str(&info["ip"]), 6, relay_limit(cfg));
        notes.insert(name.clone(), json!(note));
        if !good {
            bad.push((name, remote));
        }
    }
    Ok((bad, notes))
}

/// 改端口并重启；对端仍不能直连就恢复原配置。
fn switch(port: i64, old_text: &str, peers: &[String], stamp: &str, limit: f64) -> R<(bool, String)> {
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
                let (good, note, _) = inspect(&py_str(&info["ip"]), 3, limit);
                if good {
                    return Ok((true, format!("{name} {note}")));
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

/// 执行一次检查，返回结论；state 原地更新。
fn check_once(cfg: &Value, state: &mut Map<String, Value>, now: f64) -> R<String> {
    let (bad, notes) = relayed(cfg)?;
    state.insert("last_check".into(), json!(now));
    state.insert("peers".into(), Value::Object(notes));
    state.remove("diagnosis");
    if bad.is_empty() {
        state.insert("fails".into(), json!(0));
        return Ok("关键对端均可直连或离线，不做改动".into());
    }
    let fails = int(state.get("fails"), 0)? + 1;
    state.insert("fails".into(), json!(fails));
    let need = cfg["fails"].as_i64().unwrap_or(2);
    let remote = bad.iter().all(|(_, remote)| *remote);
    let bad: Vec<String> = bad.into_iter().map(|(name, _)| name).collect();
    let names = bad.join("、");
    if fails < need {
        return Ok(format!("{names} 只能中转（第 {fails}/{need} 次），继续观察"));
    }
    if local_nat_unknown(&easytier_peers()) {
        if let Some(message) = repair_stun(cfg, state, now)? {
            return Ok(format!("{names} 只能中转：{message}"));
        }
    }
    if remote {
        let cause = format!("{names} 的 EasyTier 测不出 NAT 类型，多半是那一侧的 STUN 失效，需要在那一侧处理");
        state.insert("diagnosis".into(), json!(cause));
        return Ok(format!("只能中转：{cause}"));
    }
    if cfg["switch_port"] == json!(false) {
        return Ok(format!("{names} 只能中转，本机未启用换端口"));
    }
    let left = cooling(state, "port", cfg, now);
    if left > 0 {
        return Ok(format!("{names} 只能中转，冷却中，{left} 秒后再换端口"));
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
    let (ok, detail) = switch(to, &text, &bad, &stamp, relay_limit(cfg))?;
    state.insert("last_switch".into(), json!(now));
    state.insert("fails".into(), json!(0));
    record(state, json!({"time": stamp, "from": old, "to": to, "mapped": chosen["mapped"], "ok": ok, "detail": detail}));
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
    fn easytier_relay() {
        let peers = [
            json!({"ipv4": "10.9.0.2", "cost": "Local", "nat_type": "Unknown"}),
            json!({"ipv4": "10.9.0.1", "cost": "relay(2)", "nat_type": "Unknown"}),
            json!({"ipv4": "10.9.0.3", "cost": "p2p", "nat_type": "PortRestricted"}),
        ];
        assert!(local_nat_unknown(&peers) && !local_nat_unknown(&peers[1..]));
        // 高延迟中转是故障；低延迟中转、EasyTier 直连、EasyTier 之外的直连都不是。
        assert!(slow_relay("10.9.0.1:30988 340ms", &peers, 100.0).is_some_and(nat_unknown));
        assert!(slow_relay("10.9.0.1:30988 2.667s", &peers, 100.0).is_some());
        assert!(slow_relay("10.9.0.1:30988 12ms", &peers, 100.0).is_none());
        assert!(slow_relay("10.9.0.3:30988 340ms", &peers, 100.0).is_none());
        assert!(slow_relay("198.51.100.1:30988 340ms", &peers, 100.0).is_none());
        assert!(slow_relay("10.9.0.1:30988 340ms", &[], 100.0).is_none());
    }

    #[test]
    fn stun_unit() {
        let unit = "[Service]\nExecStart=/opt/x --latency-first --stun-servers 1.1.1.1:1 2.2.2.2:2 --disable-p2p true\nRestart=always\n";
        let old = unit_stun(unit);
        assert_eq!(old, ["1.1.1.1:1", "2.2.2.2:2"]);
        let changed = with_stun(unit, &old, &["3.3.3.3:3".into(), "4.4.4.4:4".into()]);
        assert_eq!(changed, unit.replace("1.1.1.1:1 2.2.2.2:2", "3.3.3.3:3 4.4.4.4:4"));
        assert_eq!(unit_stun("ExecStart=/opt/x --stun-servers 1.1.1.1:1\n"), ["1.1.1.1:1"]);
        assert!(unit_stun("ExecStart=/opt/x\n").is_empty());
    }

    #[test]
    fn cooldown_backoff() {
        let cfg = json!({"cooldown": 600});
        let mut state = Map::new();
        assert_eq!(cooling(&state, "port", &cfg, 1000.0), 0);
        state.insert("last_switch".into(), json!(1000.0));
        assert_eq!(cooling(&state, "port", &cfg, 1100.0), 500);
        for _ in 0..2 {
            record(&mut state, json!({"ok": false}));
        }
        assert_eq!(cooling(&state, "port", &cfg, 1100.0), 2300);
        // 两类操作分开计算
        assert_eq!(cooling(&state, "stun", &cfg, 1100.0), 0);
        record(&mut state, json!({"kind": "stun", "at": 1000.0, "ok": true}));
        assert_eq!(cooling(&state, "stun", &cfg, 1100.0), 500);
        assert_eq!(cooling(&state, "port", &cfg, 1100.0), 2300);
        for _ in 0..30 {
            record(&mut state, json!({"ok": false}));
        }
        assert_eq!(cooling(&state, "port", &cfg, 1000.0), 600 * 32);
        assert_eq!(state["history"].as_array().unwrap().len(), HISTORY);
    }

    #[test]
    fn config_and_unit() {
        assert_eq!(parse_config(&json!(null)).unwrap_err().0, "端口守护配置必须是 JSON 对象");
        assert_eq!(parse_config(&json!({"peers": []})).unwrap_err().0, "peers 须为非空的设备名列表");
        let cfg = parse_config(&json!({"peers": ["a"], "stun": [{"host": "1.2.3.4", "port": 3478}]})).unwrap();
        assert_eq!(cfg["fails"], 2);
        assert_eq!(cfg["random"], 8);
        assert_eq!((&cfg["relay_ms"], &cfg["switch_port"]), (&json!(100), &json!(true)));
        let unit = service_source("/root/.local/bin/hb");
        assert!(unit.contains("ExecStart=/root/.local/bin/hb internal punch-guard run\n"));
        assert!(unit.contains("After=tailscaled.service"));
    }
}
