//! 组网页签：本机到各设备的 Tailscale 与 EasyTier 路径、端口和延迟。
//!
//! 只读取本机的 tailscale 与 easytier-cli，不连接其他设备，也不读取任何密钥。
//! 本机排第一行，容器缩进在宿主机下；没有自己组网节点的容器标明经宿主机访问。
//! 只在页签可见时测量（切到本页时结果超过 60 秒就重测，之后每 60 秒一次），表格拖选期间不刷新。

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use regex::Regex;
use serde_json::{Map, Value};

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::ui::{self, put};
use crate::config::{self, Fleet};
use crate::pyos::py_str;

pub const KEYS: &str = "↑↓ 选择  s 重新测量  y 复制行  Esc 返回";
const INTERVAL: f64 = 60.0;
const ET_CLI: &str = "/opt/hf-easytier/easytier-cli";
const MAC_TAILSCALE: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
const PING_TIMEOUT: u64 = 3;

// ---- 机器与容器的归属（本机视角）----

/// 归属、容器集合与看板标题。
pub struct Topo {
    pub local: String,
    pub parents: crate::topology::Parents,
    pub containers: HashSet<String>,
    titles: Vec<(String, String)>,
}

impl Topo {
    pub fn new(fleet: &Fleet, local: &str) -> Topo {
        let resolve = |name: &str| -> String {
            if name.is_empty() || name == local {
                return local.to_string();
            }
            fleet
                .host(name)
                .or_else(|| fleet.node_by_hc(name))
                .or_else(|| fleet.host_by_name(name))
                .map(|h| h.name.clone())
                .unwrap_or_else(|| name.to_string())
        };
        let mut containers = HashSet::new();
        for host in fleet.hosts() {
            let parent = host.raw.get("parent");
            if matches!(parent, Some(Value::String(p)) if !p.is_empty()) {
                containers.insert(host.name.clone());
            }
            if parent.is_some_and(config::truthy)
                || host.raw.get("container").is_some_and(config::truthy)
                || host.tags.iter().any(|t| t == "container")
            {
                containers.insert(host.name.clone());
            }
        }
        // 循环配置剪掉之前的归属也算容器。
        for (name, _) in &fleet.container_hosts {
            containers.insert(resolve(name));
        }
        let parents: crate::topology::Parents =
            crate::topology::parents(fleet).into_iter().map(|(k, v)| (if k.is_empty() { local.to_string() } else { k }, if v.is_empty() { local.to_string() } else { v })).collect();
        let titles = fleet.hosts().map(|h| (h.name.clone(), if h.alias.is_empty() { h.hc_name.clone() } else { h.alias.clone() })).collect();
        Topo { local: local.to_string(), parents, containers, titles }
    }

    pub fn parent(&self, name: &str) -> Option<&str> {
        self.parents.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// 宿主机和容器的可见名称：别名优先，本机标“（本机）”，容器标“（容器）”。
    pub fn title(&self, name: &str) -> String {
        let mut title = self.titles.iter().find(|(k, _)| k == name).map(|(_, t)| t.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| name.to_string());
        if name == self.local && title != "本机" {
            title.push_str("（本机）");
        }
        if self.containers.contains(name) {
            title.push_str("（容器）");
            if self.parent(name).is_none() {
                title.push_str("  宿主机未知");
            }
        }
        title
    }

    /// 列出需要的节点和祖先，父节点总在前。
    pub fn ordered(&self, names: &[String]) -> Vec<(String, Option<String>)> {
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        for name in names {
            let mut path = Vec::new();
            let mut current = Some(name.clone());
            while let Some(c) = current {
                if out.iter().any(|(k, _)| *k == c) || path.contains(&c) {
                    break;
                }
                current = self.parent(&c).map(str::to_string);
                path.push(c);
            }
            for ancestor in path.into_iter().rev() {
                let parent = self.parent(&ancestor).map(str::to_string);
                out.push((ancestor, parent));
            }
        }
        out
    }
}

/// node_alias：有别名用别名，否则用登记名。
pub fn node_alias(fleet: &Fleet, name: &str) -> String {
    fleet.host(name).map(|h| h.alias.clone()).filter(|a| !a.is_empty()).unwrap_or_else(|| name.to_string())
}

// ---- 采集 ----

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub name: String,
    pub tailscale: String,
    pub tailscale_ms: Option<f64>,
    pub easytier: String,
    pub easytier_ms: Option<f64>,
    pub details: Vec<String>,
}

impl Link {
    fn new(name: &str) -> Link {
        Link { name: name.into(), tailscale: "—".into(), tailscale_ms: None, easytier: "—".into(), easytier_ms: None, details: vec![] }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub at: f64,
    pub tailscale_local: String,
    pub easytier_local: String,
    /// 有序（保持插入顺序）。
    pub links: Vec<Link>,
}

impl Snapshot {
    fn link(&mut self, name: &str) -> &mut Link {
        if let Some(i) = self.links.iter().position(|l| l.name == name) {
            return &mut self.links[i];
        }
        self.links.push(Link::new(name));
        self.links.last_mut().unwrap()
    }
    fn has(&self, name: &str) -> bool {
        self.links.iter().any(|l| l.name == name)
    }
    pub fn get(&self, name: &str) -> Option<&Link> {
        self.links.iter().find(|l| l.name == name)
    }
}

fn run_json(argv: &[String], timeout: u64) -> Option<Value> {
    let out = crate::hc::run(argv, Duration::from_secs(timeout), None)?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).ok()
}

fn port(addr: &str) -> String {
    addr.rsplit_once(':').map(|(_, p)| p).unwrap_or(addr).to_string()
}

fn host_of(addr: &str) -> String {
    addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_string()
}

/// 公网地址；198.18.0.0/15 是 Clash TUN 的保留段，不算公网。
fn public(host: &str) -> bool {
    match crate::pyip::ip_global(host) {
        Some(true) => !crate::pyip::parse_v4(host).is_some_and(|v| v & 0xfffe_0000 == 0xc612_0000),
        _ => false,
    }
}

fn tailscale_bin() -> String {
    if let Some(p) = crate::hc::which("tailscale") {
        return p.to_string_lossy().into_owned();
    }
    if Path::new(MAC_TAILSCALE).exists() { MAC_TAILSCALE.into() } else { String::new() }
}

fn pong() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"via (?:DERP\((?P<derp>[^)]+)\)|(?P<addr>\S+?)) in (?P<ms>[\d.]+)\s*ms").unwrap())
}

/// 解析 `tailscale ping` 的输出：(路径, 毫秒, 原始输出)；DERP 路径记为 DERP(区域)。
pub fn parse_ping(stdout: &str) -> (String, Option<f64>, String) {
    let text = stdout.trim().to_string();
    if let Some(m) = pong().captures(&text) {
        if let Ok(ms) = m["ms"].parse::<f64>() {
            let path = match m.name("derp") {
                Some(d) => format!("DERP({})", d.as_str()),
                None => m["addr"].to_string(),
            };
            return (path, Some(ms), text);
        }
    }
    let raw = if text.is_empty() { "超时".to_string() } else { text };
    (String::new(), None, raw)
}

fn ping(binary: &str, address: &str) -> (String, Option<f64>, String) {
    let argv: Vec<String> =
        [binary, "ping", "-c", "1", "--timeout", &format!("{PING_TIMEOUT}s"), address].iter().map(|s| s.to_string()).collect();
    let out = crate::hc::run(&argv, Duration::from_secs(PING_TIMEOUT + 5), None);
    parse_ping(&out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default())
}

/// Tailscale MagicDNS 短名 → 舰队设备名；登记了 tailscale 连接方式时以其主机名为准。
pub fn fleet_tailnet_names(fleet: &Fleet) -> Vec<(String, String)> {
    let mut names: Vec<(String, String)> = Vec::new();
    let set = |names: &mut Vec<(String, String)>, k: String, v: String, overwrite: bool| match names.iter_mut().find(|(a, _)| *a == k) {
        Some(e) => {
            if overwrite {
                e.1 = v
            }
        }
        None => names.push((k, v)),
    };
    for node in &fleet.nodes {
        set(&mut names, node.name.clone(), node.name.clone(), false);
        if let Some(Value::Array(routes)) = node.raw.get("routes") {
            for route in routes {
                let Some(route) = route.as_object() else { continue };
                if route.get("type").and_then(Value::as_str) != Some("tailscale") {
                    continue;
                }
                let host = route.get("host").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
                let digits = host.replace('.', "");
                let numeric = !digits.is_empty() && digits.chars().all(|c| c.is_numeric());
                if !host.is_empty() && !numeric {
                    set(&mut names, host.split('.').next().unwrap_or("").to_string(), node.name.clone(), true);
                }
            }
        }
    }
    names
}

fn text(value: Option<&Value>) -> String {
    value.filter(|v| config::truthy(v)).map(py_str).unwrap_or_default()
}

fn py_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            match t.to_ascii_lowercase().as_str() {
                "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                "nan" | "+nan" | "-nan" => Some(f64::NAN),
                _ => t.parse().ok(),
            }
        }
        _ => None,
    }
}

/// 填入 EasyTier 部分（输入是 easytier-cli 的三份 JSON），返回对端的虚拟地址。
pub fn apply_easytier(snapshot: &mut Snapshot, fleet: &Fleet, local: &str, node: Option<Value>, summary: Option<Value>, verbose: Option<Value>) -> HashSet<String> {
    let Some(Value::Object(node)) = node else {
        snapshot.easytier_local = "easytier-core 未响应".into();
        return HashSet::new();
    };
    let mut listeners: Vec<String> = Vec::new();
    if let Some(Value::Array(items)) = node.get("listeners") {
        for url in items.iter().filter_map(Value::as_str) {
            if url.contains("://") && !url.starts_with("ring:") {
                let p = port(url);
                if !listeners.contains(&p) {
                    listeners.push(p);
                }
            }
        }
    }
    listeners.sort();
    let empty = Map::new();
    let stun = node.get("stun_info").and_then(Value::as_object).unwrap_or(&empty);
    let public_ip: Vec<String> = match stun.get("public_ip") {
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        _ => vec![],
    };
    let mut parts = vec![
        format!("监听 {}", if listeners.is_empty() { "—".to_string() } else { listeners.join("、") }),
        format!("虚拟地址 {}", { let t = text(node.get("ipv4_addr")); if t.is_empty() { "—".into() } else { t } }),
    ];
    if !public_ip.is_empty() {
        parts.push(format!("公网 {}", public_ip.join(", ")));
    }
    snapshot.easytier_local = parts.join("  ");
    let list = |v: Option<Value>| match v {
        Some(Value::Array(a)) => a,
        _ => vec![],
    };
    let summary = list(summary);
    let verbose = list(verbose);
    let mut conns: Vec<(String, Vec<Value>)> = Vec::new();
    for item in verbose.iter().filter_map(Value::as_object) {
        let host = item.get("route").and_then(Value::as_object).map(|r| text(r.get("hostname"))).unwrap_or_default();
        let list = item.get("peer").and_then(Value::as_object).and_then(|p| p.get("conns")).and_then(Value::as_array).cloned().unwrap_or_default();
        match conns.iter_mut().find(|(k, _)| *k == host) {
            Some(e) => e.1 = list,
            None => conns.push((host, list)),
        }
    }
    let mut addresses = HashSet::new();
    for peer in summary.iter().filter_map(Value::as_object) {
        let hostname = text(peer.get("hostname"));
        if peer.get("cost").and_then(Value::as_str) == Some("Local") || fleet.node(&hostname).is_none() || hostname == local {
            continue;
        }
        let ipv4 = text(peer.get("ipv4"));
        if !ipv4.is_empty() {
            addresses.insert(ipv4.clone());
        }
        let link = snapshot.link(&hostname);
        link.easytier_ms = py_float(peer.get("lat_ms"));
        let tunnel = text(peer.get("tunnel_proto"));
        let cost = text(peer.get("cost"));
        link.easytier = [cost, tunnel].into_iter().filter(|x| !x.is_empty() && x != "-").collect::<Vec<_>>().join(" ");
        let or_dash = |v: Option<&Value>| v.map(py_str).unwrap_or_else(|| "—".into());
        link.details.push(format!(
            "EasyTier  {}  丢包 {}  NAT {}  虚拟地址 {}",
            link.easytier,
            or_dash(peer.get("loss_rate")),
            or_dash(peer.get("nat_type")),
            if ipv4.is_empty() { "—".to_string() } else { ipv4.clone() }
        ));
        for conn in conns.iter().find(|(k, _)| *k == hostname).map(|(_, v)| v.as_slice()).unwrap_or(&[]) {
            let tunnel = conn.get("tunnel").filter(|v| config::truthy(v)).and_then(Value::as_object).unwrap_or(&empty);
            let url = |key: &str| {
                let u = tunnel.get(key).filter(|v| config::truthy(v)).and_then(Value::as_object).map(|a| text(a.get("url"))).unwrap_or_default();
                u.rsplit("://").next().unwrap_or("").to_string()
            };
            let latency = conn.get("stats").filter(|v| config::truthy(v)).and_then(|s| s.get("latency_us")).filter(|v| config::truthy(v)).and_then(Value::as_f64);
            let ms = latency.map(|l| format!("{:.1}ms", l / 1000.0)).unwrap_or_else(|| "—".into());
            let loss = conn.get("loss_rate").and_then(Value::as_f64).unwrap_or(0.0);
            let kind = tunnel.get("tunnel_type").map(py_str).unwrap_or_else(|| "?".into());
            link.details.push(format!("  {kind}  本机 {} → {}  {ms}  丢包 {:.0}%", url("local_addr"), url("remote_addr"), loss * 100.0));
        }
    }
    addresses
}

fn easytier(snapshot: &mut Snapshot, fleet: &Fleet, local: &str) -> HashSet<String> {
    if !Path::new(ET_CLI).exists() {
        snapshot.easytier_local = "本机未部署".into();
        return HashSet::new();
    }
    let base = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = [ET_CLI, "-p", crate::easytier::RPC, "-o", "json"].iter().map(|s| s.to_string()).collect();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let node = run_json(&base(&["node"]), 10);
    if !matches!(node, Some(Value::Object(_))) {
        snapshot.easytier_local = "easytier-core 未响应".into();
        return HashSet::new();
    }
    let summary = run_json(&base(&["peer"]), 10);
    let verbose = run_json(&base(&["-v", "peer"]), 10);
    apply_easytier(snapshot, fleet, local, node, summary, verbose)
}

/// 填入 Tailscale 部分；ping 由调用方给出（便于测试）。
pub fn apply_tailscale(
    snapshot: &mut Snapshot, fleet: &Fleet, local: &str, et_addresses: &HashSet<String>, installed: bool, status: Option<Value>,
    ping: &(dyn Fn(&str) -> (String, Option<f64>, String) + Sync),
) {
    let Some(Value::Object(status)) = status else {
        snapshot.tailscale_local = if installed { "本机未运行" } else { "本机未安装" }.into();
        return;
    };
    let empty = Map::new();
    let me = status.get("Self").filter(|v| config::truthy(v)).and_then(Value::as_object).unwrap_or(&empty);
    let addrs: Vec<String> = match me.get("Addrs") {
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        _ => vec![],
    };
    let mut ports: Vec<(String, usize)> = Vec::new();
    for a in addrs.iter().filter(|a| !public(&host_of(a))) {
        let p = port(a);
        match ports.iter_mut().find(|(k, _)| *k == p) {
            Some(e) => e.1 += 1,
            None => ports.push((p, 1)),
        }
    }
    let top = ports.iter().fold(None::<&(String, usize)>, |best, e| match best {
        Some(b) if b.1 >= e.1 => Some(b),
        _ => Some(e),
    });
    let pubs: Vec<&String> = addrs.iter().filter(|a| public(&host_of(a))).collect();
    let mut parts = vec![format!("监听 UDP {}", top.map(|(p, _)| p.as_str()).unwrap_or("—"))];
    if !pubs.is_empty() {
        parts.push(format!("公网映射 {}", pubs.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、")));
    }
    let relay = text(me.get("Relay"));
    if !relay.is_empty() {
        parts.push(format!("就近 DERP {relay}"));
    }
    snapshot.tailscale_local = parts.join("  ");
    let names = fleet_tailnet_names(fleet);
    let mut peers: Vec<(String, Map<String, Value>)> = Vec::new();
    if let Some(Value::Object(all)) = status.get("Peer").filter(|v| config::truthy(v)) {
        for peer in all.values().filter_map(Value::as_object) {
            let dns = text(peer.get("DNSName"));
            let short = dns.split('.').next().unwrap_or("");
            let Some(name) = names.iter().find(|(k, _)| k == short).map(|(_, v)| v.clone()) else { continue };
            if name.is_empty() || name == local {
                continue;
            }
            let online = peer.get("Online").is_some_and(config::truthy);
            match peers.iter_mut().find(|(k, _)| *k == name) {
                Some(e) => {
                    if online {
                        e.1 = peer.clone();
                    }
                }
                None => peers.push((name, peer.clone())),
            }
        }
    }
    let ip_of = |peer: &Map<String, Value>| peer.get("TailscaleIPs").and_then(Value::as_array).and_then(|a| a.first()).map(py_str).unwrap_or_default();
    let is_online = |peer: &Map<String, Value>| peer.get("Online").is_some_and(config::truthy) && peer.get("TailscaleIPs").is_some_and(config::truthy);
    let online: Vec<(String, String)> = peers.iter().filter(|(_, p)| is_online(p)).map(|(n, p)| (n.clone(), ip_of(p))).collect();
    let mut pings: Vec<(String, (String, Option<f64>, String))> = Vec::new();
    for chunk in online.chunks(8) {
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk.iter().map(|(n, ip)| (n.clone(), s.spawn(move || ping(ip)))).collect();
            for (n, h) in handles {
                pings.push((n, h.join().unwrap_or_default()));
            }
        });
    }
    for (name, peer) in &peers {
        let link = snapshot.link(name);
        let Some((_, (path, ms, raw))) = pings.iter().find(|(n, _)| n == name) else {
            link.tailscale = "离线".into();
            link.details.insert(0, "Tailscale  离线".into());
            continue;
        };
        if path.is_empty() {
            let cur = text(peer.get("CurAddr"));
            let relay = text(peer.get("Relay"));
            let current = if !cur.is_empty() { cur } else if !relay.is_empty() { format!("DERP({relay})") } else { String::new() };
            link.tailscale = if current.is_empty() { "未响应".into() } else { format!("{current} 未响应") };
            link.details.insert(0, format!("Tailscale  {}  {raw}", link.tailscale));
            continue;
        }
        let derp = path.starts_with("DERP");
        let via_et = !derp && et_addresses.contains(&host_of(path));
        link.tailscale = if derp { path.clone() } else { format!("直连 {path}{}", if via_et { " 经 EasyTier" } else { "" }) };
        link.tailscale_ms = *ms;
        let ms = ms.unwrap_or(0.0);
        link.details.insert(0, format!("Tailscale  {}  {}ms  {}", link.tailscale, crate::pyformat::format_g(ms), ip_of(peer)));
    }
}

/// 容器多数借宿主机的网络出入，不单独入网；列出来并指向宿主机那一行。
fn containers(snapshot: &mut Snapshot, fleet: &Fleet, topo: &Topo) {
    let local = &topo.local;
    for node in &fleet.nodes {
        let name = &node.name;
        if name == local || snapshot.has(name) || !topo.containers.contains(name) {
            continue;
        }
        let link = match topo.parent(name) {
            None => Link {
                name: name.clone(),
                tailscale: "宿主机未知".into(),
                tailscale_ms: None,
                easytier: "宿主机未知".into(),
                easytier_ms: None,
                details: vec!["容器没有自己的 Tailscale 或 EasyTier 节点，舰队配置里也没有登记宿主机".into()],
            },
            Some(parent) => {
                let where_ = if parent == local {
                    "本机".to_string()
                } else {
                    fleet.host(parent).map(|h| h.display_name().to_string()).unwrap_or_else(|| parent.to_string())
                };
                Link {
                    name: name.clone(),
                    tailscale: "经宿主机".into(),
                    tailscale_ms: None,
                    easytier: "经宿主机".into(),
                    easytier_ms: None,
                    details: vec![format!("容器没有自己的 Tailscale 或 EasyTier 节点，经宿主机 {where_} 访问，延迟看宿主机那一行")],
                }
            }
        };
        snapshot.links.push(link);
    }
}

fn local_row(snapshot: &mut Snapshot, local: &str) {
    let or_dash = |s: &str| if s.is_empty() { "—".to_string() } else { s.to_string() };
    let link = Link {
        name: local.into(),
        tailscale: "本机".into(),
        tailscale_ms: None,
        easytier: "本机".into(),
        easytier_ms: None,
        details: vec![format!("Tailscale  {}", or_dash(&snapshot.tailscale_local)), format!("EasyTier   {}", or_dash(&snapshot.easytier_local))],
    };
    match snapshot.links.iter_mut().find(|l| l.name == local) {
        Some(l) => *l = link,
        None => snapshot.links.push(link),
    }
}

/// mesh.collect
pub fn collect(fleet: &Fleet, local: &str) -> Snapshot {
    let mut snapshot = Snapshot { at: crate::pyos::now(), ..Default::default() };
    let et = easytier(&mut snapshot, fleet, local);
    let binary = tailscale_bin();
    let status = if binary.is_empty() { None } else { run_json(&[binary.clone(), "status".into(), "--json".into()], 10) };
    apply_tailscale(&mut snapshot, fleet, local, &et, !binary.is_empty(), status, &|ip| ping(&binary, ip));
    let topo = Topo::new(fleet, local);
    containers(&mut snapshot, fleet, &topo);
    local_row(&mut snapshot, local);
    snapshot
}

// ---- 页面 ----

struct Row {
    name: String,
    prefix: String,
    title: String,
}

struct Measured {
    snapshot: Option<Snapshot>,
    rows: Vec<Row>,
    aliases: Vec<(String, String)>,
    error: String,
}

fn measure() -> Measured {
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => return Measured { snapshot: None, rows: vec![], aliases: vec![], error: e },
    };
    let local = config::load_node().name;
    let snapshot = collect(&fleet, &local);
    let topo = Topo::new(&fleet, &local);
    let names: Vec<String> = snapshot.links.iter().map(|l| l.name.clone()).collect();
    // 排序键 (不是本机, 是容器, 标题小写)：先排出名次，再交给 tree_rows。
    let mut ranked: Vec<(bool, bool, String, String)> =
        names.iter().map(|n| (*n != local, topo.containers.contains(n), topo.title(n).to_lowercase(), n.clone())).collect();
    ranked.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let rank = |n: &str| ranked.iter().position(|r| r.3 == n).unwrap_or(usize::MAX);
    let order = crate::topology::tree_rows(&names, &topo.parents, rank);
    let rows = order.iter().map(|(n, p)| Row { name: n.clone(), prefix: p.clone(), title: topo.title(n) }).collect();
    let aliases = order.iter().map(|(n, _)| (n.clone(), node_alias(&fleet, n))).collect();
    Measured { snapshot: Some(snapshot), rows, aliases, error: String::new() }
}

fn ms_cell(value: Option<f64>) -> ui::Cell {
    match value {
        None => ui::styled("—", ui::dim()),
        Some(v) => {
            let color = if v < 50.0 { Color::Green } else if v < 200.0 { Color::Yellow } else { Color::Red };
            ui::styled(format!("{v:.0}ms"), ui::fg(color))
        }
    }
}

fn path_cell(text: &str) -> ui::Cell {
    let style = if text.starts_with("DERP") || text.starts_with("relay") {
        ui::fg(Color::Yellow)
    } else if matches!(text, "—" | "离线" | "经宿主机" | "本机") {
        ui::dim()
    } else {
        Style::default()
    };
    ui::styled(text, style)
}

pub struct MeshPage {
    snapshot: Option<Snapshot>,
    rows: Vec<Row>,
    aliases: Vec<(String, String)>,
    busy: bool,
    error: String,
    job: Option<Bg<Measured>>,
    table: ui::Table,
    detail: ui::TextBox,
}

pub fn page() -> Box<dyn Page> {
    let mut table = ui::Table::new(ui::columns(&[("设备", 28), ("Tailscale 路径", 38), ("延迟", 7), ("EasyTier 路径", 16), ("延迟", 7)]));
    table.fixed = 1;
    table.zebra = true;
    Box::new(MeshPage { snapshot: None, rows: vec![], aliases: vec![], busy: false, error: String::new(), job: None, table, detail: Default::default() })
}

impl MeshPage {
    fn measure(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.job = Some(app::spawn(measure));
    }

    fn status(&self) -> String {
        let mut text = if !self.error.is_empty() {
            format!("测量失败：{}", self.error)
        } else if let Some(s) = &self.snapshot {
            format!("本机视角 · {} 秒前测量 · 页签可见时每 {INTERVAL} 秒一次", (crate::pyos::now() - s.at) as i64)
        } else {
            "还没有测量结果".to_string()
        };
        if self.busy {
            text.push_str("  正在测量…");
        }
        text
    }

    fn render(&mut self) {
        let Some(snapshot) = &self.snapshot else { return };
        let rows = self
            .rows
            .iter()
            .filter_map(|r| {
                let link = snapshot.get(&r.name)?;
                Some(vec![
                    ui::cell(format!("{}{}", r.prefix, r.title)),
                    path_cell(&link.tailscale),
                    ms_cell(link.tailscale_ms),
                    path_cell(&link.easytier),
                    ms_cell(link.easytier_ms),
                ])
            })
            .collect();
        self.table.set_rows(rows);
        self.show_detail();
    }

    /// （复制用的一行, 详情）
    fn row_text(&self, index: usize) -> (String, String) {
        let (Some(snapshot), Some(row)) = (&self.snapshot, self.rows.get(index)) else { return Default::default() };
        let Some(link) = snapshot.get(&row.name) else { return Default::default() };
        let ms = |v: Option<f64>| v.map(|v| format!("{v:.0}ms")).unwrap_or_else(|| "—".into());
        let line = format!("{}  Tailscale {} {}  EasyTier {} {}", row.title, link.tailscale, ms(link.tailscale_ms), link.easytier, ms(link.easytier_ms));
        let alias = self.aliases.iter().find(|(n, _)| *n == row.name).map(|(_, a)| a.as_str()).unwrap_or(&row.name);
        let heading = if alias == row.name { row.title.clone() } else { format!("{}（{}）", row.title, row.name) };
        let mut lines = vec![heading];
        lines.extend(link.details.iter().cloned());
        (line, lines.join("\n"))
    }

    fn show_detail(&mut self) {
        let text = self.row_text(self.table.cursor).1;
        self.detail.set(text);
    }
}

impl Layer for MeshPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 6 {
            return;
        }
        let w = inner.width as usize;
        let mut y = inner.y;
        let mut lines: Vec<(String, Style)> = ui::wrap(KEYS, w).into_iter().map(|l| (l, ui::dim())).collect();
        if let Some(s) = &self.snapshot {
            let local = format!("本机 Tailscale  {}\n本机 EasyTier   {}", s.tailscale_local, s.easytier_local);
            lines.extend(ui::wrap(&local, w).into_iter().map(|l| (l, Style::default())));
        }
        lines.extend(ui::wrap(&self.status(), w).into_iter().map(|l| (l, ui::dim())));
        for (line, style) in lines {
            put(buf, inner.x, y, &line, style, w);
            y += 1;
        }
        let detail_h = 7u16;
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(detail_h);
        self.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        let dy = y + table_h;
        ui::rule(buf, inner.x, dy, inner.width);
        self.detail.draw(buf, Rect { x: inner.x, y: dy + 1, width: inner.width, height: detail_h - 1 }, Style::default());
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.table.key(k) {
            self.show_detail();
            return true;
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Char('s') => self.measure(),
            KeyCode::Char('y') => {
                let (line, detail) = self.row_text(self.table.cursor);
                if !line.is_empty() {
                    cx.copy(format!("{line}\n{detail}"));
                }
            }
            // 回车不执行操作。
            KeyCode::Enter => {}
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        if let Some(i) = self.table.row_at(x, y) {
            self.table.move_to(i);
            self.show_detail();
        }
    }

    fn wheel(&mut self, down: bool) {
        self.table.wheel(down);
        self.show_detail();
    }

    fn tick(&mut self, _cx: &mut Cx) {
        let Some(done) = self.job.as_ref().and_then(Bg::poll) else { return };
        self.job = None;
        self.busy = false;
        self.error = done.error;
        if let Some(s) = done.snapshot {
            self.snapshot = Some(s);
            self.rows = done.rows;
            self.aliases = done.aliases;
            self.render();
        }
    }
}

impl Page for MeshPage {
    fn focus(&mut self, _cx: &mut Cx) {
        if self.snapshot.as_ref().is_none_or(|s| crate::pyos::now() - s.at > INTERVAL) {
            self.measure();
        }
    }
    /// 看板定时刷新：页签可见时每 60 秒重新测量一次，其余时候只更新“多久前”的文字（绘制时计算）。
    fn refresh(&mut self, _cx: &mut Cx) {
        if self.snapshot.as_ref().is_some_and(|s| crate::pyos::now() - s.at >= INTERVAL) {
            self.measure();
        }
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fleet() -> Fleet {
        let text = r#"
[nodes.ctl-linux]
user = "a"
[nodes.mac-arm]
user = "a"
[[nodes.mac-arm.routes]]
name = "ts"
type = "tailscale"
host = "macbook.tail.ts.net"
[nodes.box]
parent = "ctl-linux"
[nodes.orphan]
container = "x"
[nodes.vps]
user = "a"
[ssh_hosts.vps-a]
user = "root"
[node_aliases]
ctl-linux = "ctl"
mac-arm = "mac"
"#;
        config::parse_fleet(config::parse_text(text).unwrap(), false).unwrap()
    }

    #[test]
    fn ping_output() {
        assert_eq!(parse_ping("pong from a (100.64.0.2) via 192.0.2.30:41641 in 12ms\n").0, "192.0.2.30:41641");
        let (p, ms, _) = parse_ping("pong from a via DERP(tok) in 230.5ms");
        assert_eq!((p.as_str(), ms), ("DERP(tok)", Some(230.5)));
        assert_eq!(parse_ping(""), (String::new(), None, "超时".into()));
        assert_eq!(parse_ping("timeout").2, "timeout");
    }

    #[test]
    fn public_addresses() {
        assert!(public("8.8.8.8"));
        assert!(!public("198.18.0.1"));
        assert!(!public("198.19.255.1"));
        assert!(public("198.20.0.1"));
        assert!(!public("192.168.1.5"));
        assert!(!public("mac-arm"));
    }

    /// EasyTier、Tailscale、容器与本机四种数据的解析结果。
    #[test]
    fn collect_parts() {
        let fleet = fleet();
        let mut s = Snapshot::default();
        let node = json!({"ipv4_addr": "10.144.0.1/24", "stun_info": {"public_ip": ["203.0.113.1", "2001:db8::1"]},
            "listeners": ["ring://x", "udp://0.0.0.0:11010", "tcp://[::]:11010", "tcp://0.0.0.0:11011"]});
        let summary = json!([
            {"hostname": "ctl-linux", "cost": "Local", "ipv4": "10.144.0.1"},
            {"hostname": "vps", "cost": "p2p", "ipv4": "10.144.0.9", "lat_ms": "12.5", "loss_rate": "0.0%", "tunnel_proto": "tcp,udp", "nat_type": "Unknown"},
            {"hostname": "mac-arm", "cost": "relay(2)", "ipv4": "", "lat_ms": "-", "tunnel_proto": "-"},
            {"hostname": "stranger", "cost": "p2p"}
        ]);
        let verbose = json!([{"route": {"hostname": "vps"}, "peer": {"conns": [
            {"tunnel": {"tunnel_type": "udp", "local_addr": {"url": "udp://198.18.0.1:3"}, "remote_addr": {"url": "udp://1.2.3.4:11010"}},
             "stats": {"latency_us": 12345}, "loss_rate": 0.125},
            {"tunnel": {}, "stats": {}}]}}]);
        let et = apply_easytier(&mut s, &fleet, "ctl-linux", Some(node), Some(summary), Some(verbose));
        assert_eq!(s.easytier_local, "监听 11010、11011  虚拟地址 10.144.0.1/24  公网 203.0.113.1, 2001:db8::1");
        assert_eq!(et, HashSet::from(["10.144.0.9".to_string()]));
        let vps = s.get("vps").unwrap();
        assert_eq!((vps.easytier.as_str(), vps.easytier_ms), ("p2p tcp,udp", Some(12.5)));
        assert_eq!(vps.details, vec![
            "EasyTier  p2p tcp,udp  丢包 0.0%  NAT Unknown  虚拟地址 10.144.0.9".to_string(),
            "  udp  本机 198.18.0.1:3 → 1.2.3.4:11010  12.3ms  丢包 12%".to_string(),
            "  ?  本机  →   —  丢包 0%".to_string(),
        ]);
        let mac = s.get("mac-arm").unwrap();
        assert_eq!((mac.easytier.as_str(), mac.easytier_ms), ("relay(2)", None));
        assert_eq!(mac.details, vec!["EasyTier  relay(2)  丢包 —  NAT —  虚拟地址 —".to_string()]);
        let status = json!({"Self": {"Addrs": ["192.168.1.5:41641", "8.8.4.4:5555", "10.0.0.2:41641", "10.0.0.3:1"], "Relay": "tok"},
            "Peer": {
                "a": {"DNSName": "macbook.tail.ts.net.", "Online": true, "TailscaleIPs": ["100.64.0.2"]},
                "b": {"DNSName": "vps.x.", "Online": true, "TailscaleIPs": ["10.144.0.9"]},
                "c": {"DNSName": "box.x.", "Online": false, "TailscaleIPs": ["100.64.0.4"]},
                "d": {"DNSName": "orphan.x.", "Online": true, "TailscaleIPs": ["100.64.0.5"], "CurAddr": "", "Relay": "sin"},
                "e": {"DNSName": "ctl-linux.x.", "Online": true, "TailscaleIPs": ["100.64.0.1"]}}});
        let ping = |ip: &str| match ip {
            "100.64.0.2" => parse_ping("pong via DERP(tok) in 230ms"),
            "10.144.0.9" => parse_ping("pong via 10.144.0.9:41641 in 4.5ms"),
            _ => parse_ping(""),
        };
        apply_tailscale(&mut s, &fleet, "ctl-linux", &et, true, Some(status), &ping);
        assert_eq!(s.tailscale_local, "监听 UDP 41641  公网映射 8.8.4.4:5555  就近 DERP tok");
        let vps = s.get("vps").unwrap();
        assert_eq!(vps.tailscale, "直连 10.144.0.9:41641 经 EasyTier");
        assert_eq!(vps.details[0], "Tailscale  直连 10.144.0.9:41641 经 EasyTier  4.5ms  10.144.0.9");
        assert_eq!(s.get("mac-arm").unwrap().details[0], "Tailscale  DERP(tok)  230ms  100.64.0.2");
        assert_eq!(s.get("box").unwrap().tailscale, "离线");
        assert_eq!(s.get("orphan").unwrap().details, vec!["Tailscale  DERP(sin) 未响应  超时".to_string()]);
        assert!(s.get("ctl-linux").is_none());
        let topo = Topo::new(&fleet, "ctl-linux");
        assert_eq!(topo.title("box"), "box（容器）");
        assert_eq!(topo.title("orphan"), "orphan（容器）  宿主机未知");
        assert_eq!(topo.title("ctl-linux"), "ctl（本机）");
        let mut s = Snapshot::default();
        apply_tailscale(&mut s, &fleet, "ctl-linux", &HashSet::new(), false, None, &ping);
        assert_eq!(s.tailscale_local, "本机未安装");
        containers(&mut s, &fleet, &topo);
        local_row(&mut s, "ctl-linux");
        let names: Vec<&str> = s.links.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["box", "orphan", "ctl-linux"]);
        assert_eq!(s.links[0].details[0], "容器没有自己的 Tailscale 或 EasyTier 节点，经宿主机 本机 访问，延迟看宿主机那一行");
        assert_eq!(s.links[2].details, vec!["Tailscale  本机未安装".to_string(), "EasyTier   —".to_string()]);
    }
}
