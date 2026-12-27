//! 连接方式（路由）与选路。
//! 线路探测在 route_probe.rs。

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::config::{Fleet, Node};
use crate::ssh_access::{self, Policy};
use crate::{config, paths, util};

pub const SSH_OPTS: [&str; 11] = [
    "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10", "-o",
    "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3",
];
pub const TCP_TYPES: [&str; 2] = ["ssh", "tailscale"];
const CONNECT_TIMEOUT_PER_HOP: usize = 10;
const HISTORY: usize = 5;
const FAILS_TO_DROP: usize = 3;
const SWITCH_RATIO: f64 = 0.8;
const SWITCH_MIN_MS: f64 = 20.0;
/// 质量数据（冷启动、下行吞吐）的有效期；过期后只按延迟比较。
pub const QUALITY_TTL: f64 = 7.0 * 86400.0;
/// 后台重测质量数据的最短间隔（成功或失败都按它退避）。
pub const QUALITY_RETRY: f64 = 6.0 * 3600.0;
/// 下行吞吐低于同优先级里最快线路的这个比例，视为慢线路，有其他线路时不选它。
const SLOW_RATIO: f64 = 0.5;
/// 冷启动每多 1 秒折合的延迟毫秒数：每条新连接都要付一次冷启动，交互敲键只付 RTT。
const COLD_MS_PER_SECOND: f64 = 50.0;
/// 探测记录的有效期（秒）。控制端的守护进程每 60 秒测一轮，记录总是新的；
/// 没有守护探测的节点（非控制端）在自动选路前按需补测，记录过期后再测一次。
pub const PROBE_TTL: f64 = 300.0;
/// 上一轮所有线路都不通时用的有效期：线路可能刚恢复，更快重测。
pub const PROBE_TTL_DEAD: f64 = 60.0;

#[derive(Clone, Debug, Default)]
pub struct Route {
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: i64,
    pub user: String,
    pub proxy: String,
    pub jump: String,
    pub command: String,
    pub raw: Map<String, Value>,
    pub proxy_argv: Vec<String>,
    pub transit: String,
    /// 发起端必须声明这个角色，这条线路才是候选（fleet.toml 的 `requires_role`）。
    pub requires_role: String,
    /// 优先级，越大越优先；默认 0。只有同优先级的健康线路才按延迟与质量比较（fleet.toml 的 `priority`）。
    pub priority: i64,
}

impl Route {
    pub fn new(name: &str, kind: &str) -> Route {
        Route { name: name.into(), kind: kind.into(), port: 22, ..Default::default() }
    }
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

fn or_text(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(x) if config::truthy(x) => text(Some(x)),
        _ => default.to_string(),
    }
}

fn jump_is_local(fleet: &Fleet, jump: &str) -> bool {
    let name = jump.strip_suffix(".hf").unwrap_or(jump);
    fleet.host_by_name(name).is_some_and(|h| h.name == config::load_node().name)
}

pub fn routes_for(fleet: &Fleet, node: &Node) -> Vec<Route> {
    let mut out = Vec::new();
    for r in node.raw.get("routes").and_then(Value::as_array).into_iter().flatten() {
        let Some(r) = r.as_object() else { continue };
        let kind = r.get("type").map(|v| text(Some(v))).unwrap_or_else(|| "ssh".into());
        let mut jump = r.get("jump").map(|v| text(Some(v))).unwrap_or_default();
        if !jump.is_empty() && jump_is_local(fleet, &jump) {
            jump.clear();
        }
        let default_host = if kind == "tailscale" { if node.host.is_empty() { node.name.clone() } else { node.host.clone() } } else { String::new() };
        let mut route = Route {
            name: or_text(r.get("name"), &kind),
            kind: kind.clone(),
            host: or_text(r.get("host"), &default_host),
            port: r.get("port").and_then(Value::as_i64).unwrap_or(22),
            user: or_text(r.get("user"), &node.user),
            proxy: r.get("proxy").map(|v| text(Some(v))).unwrap_or_default(),
            jump,
            command: r.get("command").map(|v| text(Some(v))).unwrap_or_default(),
            requires_role: r.get("requires_role").map(|v| text(Some(v))).unwrap_or_default(),
            priority: r.get("priority").and_then(Value::as_i64).unwrap_or(0),
            raw: r.clone(),
            ..Default::default()
        };
        if kind == "hop" {
            route.host = r.get("via").map(|v| text(Some(v))).unwrap_or_default();
        }
        out.push(route);
    }
    if let Some(parent) = node.raw.get("parent").filter(|p| config::truthy(p)) {
        let parent = text(Some(parent));
        out.push(Route { name: format!("via-{parent}"), kind: "parent".into(), host: parent, port: 22, ..Default::default() });
    }
    if out.is_empty() {
        let host = if node.host.is_empty() { node.name.clone() } else { node.host.clone() };
        out.push(Route { name: "ssh".into(), kind: "ssh".into(), host, port: 22, user: node.user.clone(), ..Default::default() });
    }
    out
}

pub fn has_routing(node: &Node) -> bool {
    node.raw.get("routes").is_some_and(config::truthy) || node.raw.get("parent").is_some_and(config::truthy)
}

/// 本机在舰队配置里声明的角色；本机没有登记时为空。
pub fn local_roles(fleet: &Fleet) -> Vec<String> {
    fleet.host_by_name(&config::load_node().name).map(|n| crate::roles::declared_roles(&n.raw)).unwrap_or_default()
}

/// 线路要求的角色发起端没有时返回原因（`requires_role`）。
pub fn missing_role(route: &Route, roles: &[String]) -> Option<String> {
    if route.requires_role.is_empty() || roles.iter().any(|r| *r == route.requires_role) {
        return None;
    }
    Some(format!("需要角色 {}（本机未声明）", route.requires_role))
}

/// 本机能用的线路：去掉要求的角色本机没有的。选路、探测和选择器用它；
/// 授权推导、配置同步等按配置而不是按发起端看线路的地方仍用 [`routes_for`]。
/// 全被去掉时退回完整列表，避免空列表让选路出错，连接失败时由连接失败的报错说明。
pub fn routes_here(fleet: &Fleet, node: &Node) -> Vec<Route> {
    let all = routes_for(fleet, node);
    let roles = local_roles(fleet);
    let usable: Vec<Route> = all.iter().filter(|r| missing_role(r, &roles).is_none()).cloned().collect();
    if usable.is_empty() { all } else { usable }
}

// ---- 本机选路状态（state/routes.json）----

pub struct State {
    pub data: Map<String, Value>,
    /// 各线路的冷启动与下行吞吐（state/routes-quality.json）。单独成文件：后台探测会整体写回节点条目，
    /// 放在同一个文件里会被它冲掉。`entry` 把它并进返回值的 `quality` 键供选路使用。
    pub quality: Map<String, Value>,
}

impl State {
    pub fn path() -> PathBuf {
        paths::state_dir().join("routes.json")
    }

    pub fn quality_path() -> PathBuf {
        paths::state_dir().join("routes-quality.json")
    }

    fn read_object(path: &std::path::Path) -> Map<String, Value> {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
    }

    pub fn load() -> State {
        State { data: Self::read_object(&Self::path()), quality: Self::read_object(&Self::quality_path()) }
    }

    /// 记录一次质量测量。加锁读改写质量文件，不碰 routes.json。
    pub fn save_quality(node: &str, route: &str, record: Value) -> std::io::Result<()> {
        let path = Self::quality_path();
        let _lock = util::lock_exclusive(&path.with_extension("lock"), false)?;
        let mut all = Self::read_object(&path);
        let slot = all.entry(node.to_string()).or_insert_with(|| json!({}));
        if !slot.is_object() {
            *slot = json!({});
        }
        slot[route] = record;
        util::atomic_write(&path, crate::pyjson::dumps_indent(&Value::Object(all), 1).as_bytes(), 0o600)
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        let _lock = util::lock_exclusive(&path.with_extension("lock"), false)?;
        util::atomic_write(&path, crate::pyjson::dumps_indent(&Value::Object(self.data.clone()), 1).as_bytes(), 0o600)
    }

    pub fn node(&mut self, name: &str) -> &mut Value {
        self.data.entry(name.to_string()).or_insert_with(|| json!({"current": null, "pinned": null, "history": {}}))
    }

    /// 只读视图：没有记录时返回空表，不写入；有质量数据时并进 `quality` 键。
    pub fn entry(&self, name: &str) -> Value {
        let mut entry = self.data.get(name).cloned().unwrap_or_else(|| json!({"current": null, "pinned": null, "history": {}}));
        if let (Some(quality), Some(map)) = (self.quality.get(name), entry.as_object_mut()) {
            map.insert("quality".into(), quality.clone());
        }
        entry
    }

    pub fn record(&mut self, node: &str, route: &str, ms: Option<f64>) {
        let entry = self.node(node);
        if !entry["history"].is_object() {
            entry["history"] = json!({});
        }
        let hist = entry["history"].as_object_mut().unwrap().entry(route.to_string()).or_insert(json!([]));
        if let Some(list) = hist.as_array_mut() {
            // 保留一位小数：按精确十进制值舍入，五成双。
            list.push(ms.map(|v| json!(format!("{v:.1}").parse::<f64>().unwrap_or(v))).unwrap_or(Value::Null));
            let excess = list.len().saturating_sub(HISTORY);
            list.drain(..excess);
        }
    }
}

fn history(entry: &Value, route: &str) -> Vec<Option<f64>> {
    entry
        .get("history")
        .and_then(|h| h.get(route))
        .and_then(Value::as_array)
        .map(|l| l.iter().map(Value::as_f64).collect())
        .unwrap_or_default()
}

pub fn healthy(hist: &[Option<f64>]) -> bool {
    !hist.is_empty()
        && !(hist.len() >= FAILS_TO_DROP && hist[hist.len() - FAILS_TO_DROP..].iter().all(Option::is_none))
        && hist.last().is_some_and(Option::is_some)
}

/// 最近三次中成功值的中位数。
pub fn latency(hist: &[Option<f64>]) -> Option<f64> {
    let mut ok: Vec<f64> = hist[hist.len().saturating_sub(3)..].iter().flatten().copied().collect();
    if ok.is_empty() {
        return None;
    }
    ok.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = ok.len();
    Some(if n % 2 == 1 { ok[n / 2] } else { (ok[n / 2 - 1] + ok[n / 2]) / 2.0 })
}

/// 一条线路的质量测量：冷启动与下行吞吐（`hb route probe` 和守护进程的低频重测写入）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quality {
    pub cold_ms: f64,
    pub down_kbps: Option<f64>,
}

/// 质量记录的存储形式；`ok` 为假的记录只用来给后台重测退避。
pub fn quality_record(measured: Option<Quality>, now: f64) -> Value {
    match measured {
        Some(q) => json!({"at": now, "ok": true, "cold_ms": q.cold_ms, "down_kbps": q.down_kbps}),
        None => json!({"at": now, "ok": false}),
    }
}

/// 未过期的有效质量数据。
fn quality_of(entry: &Value, route: &str, now: f64) -> Option<Quality> {
    let record = entry.get("quality")?.get(route)?;
    if !record.get("ok")?.as_bool()? || now - record.get("at")?.as_f64()? > QUALITY_TTL {
        return None;
    }
    Some(Quality { cold_ms: record.get("cold_ms")?.as_f64()?, down_kbps: record.get("down_kbps").and_then(Value::as_f64) })
}

/// 质量记录的测量时间；无论成败，后台据此退避。
pub fn quality_checked(entry: &Value, route: &str) -> Option<f64> {
    entry.get("quality")?.get(route)?.get("at")?.as_f64()
}

/// `hb route ls` 显示的质量说明，例如“下行 292KB/s · 冷启动 2.6s（3 小时前）”；没有有效数据时为 None。
pub fn quality_text(entry: &Value, route: &str, now: f64) -> Option<String> {
    let q = quality_of(entry, route, now)?;
    let age = now - quality_checked(entry, route)?;
    let ago = if age < 3600.0 { format!("{} 分钟前", (age / 60.0).max(1.0) as i64) } else if age < 86400.0 { format!("{} 小时前", (age / 3600.0) as i64) } else { format!("{} 天前", (age / 86400.0) as i64) };
    let down = q.down_kbps.map(|k| format!("下行 {}", crate::speedtest::format_rate(k))).unwrap_or_else(|| "下行 —".into());
    Some(format!("{down} · 冷启动 {:.1}s（{ago}）", q.cold_ms / 1000.0))
}

fn probeable(route: &Route) -> bool {
    matches!(route.kind.as_str(), "ssh" | "tailscale" | "parent")
}

/// 探测过但确认不通：有记录且当前不健康。
/// 本机直连项（kind=direct）沿用登记线路的名字，探测历史记的正是这条地址的直连握手，所以也适用。
pub fn known_dead(entry: &Value, route: &Route) -> bool {
    let hist = history(entry, &route.name);
    (probeable(route) || route.kind == "direct") && !hist.is_empty() && !healthy(&hist)
}

/// 自动选路前是否要先探测这个节点：用户没有钉住其中一条线路，有能测的线路，
/// 且还没有探测记录，或记录已超过有效期。没有记录时 `choose` 只能取配置里的第一条，
/// 那条线路不通（例如 Tailscale 掉线时的 MagicDNS 名）就会整体连不上。
pub fn needs_probe(routes: &[Route], entry: &Value, now: f64) -> bool {
    if let Some(pinned) = entry.get("pinned").and_then(Value::as_str) {
        if routes.iter().any(|r| r.name == pinned) {
            return false;
        }
    }
    let measurable: Vec<&Route> = routes.iter().filter(|r| TCP_TYPES.contains(&r.kind.as_str()) && !r.host.is_empty()).collect();
    if measurable.is_empty() || measurable.iter().all(|r| history(entry, &r.name).is_empty()) {
        return !measurable.is_empty();
    }
    let Some(checked) = entry.get("checked").and_then(Value::as_f64) else { return true };
    let alive = measurable.iter().any(|r| healthy(&history(entry, &r.name)));
    now - checked > if alive { PROBE_TTL } else { PROBE_TTL_DEAD }
}

/// 按需探测是否启用。单元测试里不探测（避免碰真实网络和状态目录）；
/// 约定测试与排障时可设 `HB_ROUTE_PROBE=0` 关闭。
fn on_demand_probe_enabled() -> bool {
    !cfg!(test) && std::env::var("HB_ROUTE_PROBE").map_or(true, |v| v != "0")
}

/// 选路用的状态条目：需要时先探测一次再读，探测不了就用现有的。
fn fresh_entry(fleet: &Fleet, node: &Node, routes: &[Route], state: &State) -> Value {
    let entry = state.entry(&node.name);
    if !on_demand_probe_enabled() || !needs_probe(routes, &entry, util::now()) {
        return entry;
    }
    crate::route_probe::probe_on_demand(fleet, node, routes).map(|latest| latest.entry(&node.name)).unwrap_or(entry)
}

/// 同优先级的健康线路折算成比较用的代价（毫秒）。全员有质量数据时，下行低于最快者一半的线路先被排除
/// （只要还有别的线路），其余线路的代价是延迟加冷启动折算；缺任何一条的数据就只比延迟，避免偏向没测过的线路。
fn pool_costs(pool: &[(&Route, f64)], entry: &Value, now: f64) -> Vec<(String, f64)> {
    let qualities: Vec<Option<Quality>> = pool.iter().map(|(r, _)| quality_of(entry, &r.name, now)).collect();
    if pool.len() < 2 || qualities.iter().any(Option::is_none) {
        return pool.iter().map(|(r, ms)| (r.name.clone(), *ms)).collect();
    }
    let best_down = qualities.iter().flatten().filter_map(|q| q.down_kbps).fold(0.0_f64, f64::max);
    let fast = |q: &Quality| best_down <= 0.0 || q.down_kbps.map_or(true, |d| d >= best_down * SLOW_RATIO);
    let any_fast = qualities.iter().flatten().any(fast);
    pool.iter()
        .zip(&qualities)
        .filter(|(_, q)| !any_fast || fast(q.as_ref().unwrap()))
        .map(|((r, ms), q)| (r.name.clone(), ms + q.unwrap().cold_ms / 1000.0 * COLD_MS_PER_SECOND))
        .collect()
}

/// 自动选择线路：钉住的优先；其次是最高优先级里的健康线路，同级按延迟与质量比较（带防抖动）。
/// 没有健康线路时，取第一个还有没被确认不通的线路的优先级；该级内先用无法探测的类型，再沿用当前选择，否则取配置里第一条。
pub fn choose(routes: &[Route], entry: &Value) -> String {
    choose_at(routes, entry, util::now())
}

pub fn choose_at(routes: &[Route], entry: &Value, now: f64) -> String {
    let names: Vec<&str> = routes.iter().map(|r| r.name.as_str()).collect();
    if let Some(pinned) = entry.get("pinned").and_then(Value::as_str) {
        if names.contains(&pinned) {
            return pinned.to_string();
        }
    }
    let scored: Vec<(&Route, f64)> = routes
        .iter()
        .filter(|r| probeable(r))
        .filter_map(|r| {
            let h = history(entry, &r.name);
            if healthy(&h) { latency(&h).map(|l| (r, l)) } else { None }
        })
        .collect();
    let current = entry.get("current").and_then(Value::as_str).filter(|c| names.contains(c));
    if scored.is_empty() {
        // 优先级从高到低，取第一个还有没被确认不通的线路的优先级；都不通就取最高的。
        // 确认不通只让不同优先级之间让位：同一级里没有任何健康线路时，沿用旧行为（无法探测的类型、当前线路、配置里第一条），
        // 没有用 priority 的配置因此不受影响。
        let mut levels: Vec<i64> = routes.iter().map(|r| r.priority).collect();
        levels.sort_unstable_by(|a, b| b.cmp(a));
        levels.dedup();
        let top = levels
            .iter()
            .copied()
            .find(|p| routes.iter().any(|r| r.priority == *p && !known_dead(entry, r)))
            .or_else(|| levels.first().copied())
            .unwrap_or(0);
        let tier: Vec<&Route> = routes.iter().filter(|r| r.priority == top).collect();
        let unmeasured: Vec<&str> = tier.iter().filter(|r| !probeable(r)).map(|r| r.name.as_str()).collect();
        if let Some(c) = current.filter(|c| unmeasured.contains(c)) {
            return c.to_string();
        }
        if let Some(first) = unmeasured.first() {
            return first.to_string();
        }
        return match current.filter(|c| tier.iter().any(|r| r.name == *c)) {
            Some(c) => c.to_string(),
            None => tier.first().map(|r| r.name.clone()).unwrap_or_else(|| names[0].to_string()),
        };
    }
    let top = scored.iter().map(|(r, _)| r.priority).max().unwrap_or(0);
    let pool: Vec<(&Route, f64)> = scored.into_iter().filter(|(r, _)| r.priority == top).collect();
    let costs = pool_costs(&pool, entry, now);
    let best = costs.iter().fold(&costs[0], |acc, x| if x.1 < acc.1 { x } else { acc });
    if let Some((cur_name, cur)) = current.and_then(|c| costs.iter().find(|(n, _)| n == c)) {
        if *cur_name != best.0 && !(best.1 < cur * SWITCH_RATIO && cur - best.1 >= SWITCH_MIN_MS) {
            return cur_name.clone();
        }
    }
    best.0.clone()
}

/// 筛除被策略拒绝的入口；全部被拒时报告第一条原因。
pub fn usable(fleet: &Fleet, node: &Node, routes: Vec<Route>, policy: Option<&Policy>) -> Result<Vec<Route>, String> {
    usable_service(fleet, node, routes, policy, None)
}

/// usable 的 service_port 版本：只为目标回环上的该端口做转发，桌面使用方按授权放行。
pub fn usable_service(fleet: &Fleet, node: &Node, routes: Vec<Route>, policy: Option<&Policy>, service_port: Option<i64>) -> Result<Vec<Route>, String> {
    let Some(policy) = policy else { return Ok(routes) };
    if routes.is_empty() {
        return Ok(routes);
    }
    let mut result = Vec::new();
    let mut errors = Vec::new();
    for route in routes {
        match ssh_access::check_connection_full(fleet, &node.name, Some(&route), Some(policy), None, false, service_port) {
            Ok(_) => result.push(route),
            Err(e) => errors.push(e),
        }
    }
    if result.is_empty() {
        return Err(errors.remove(0));
    }
    Ok(result)
}

pub fn pick(fleet: &Fleet, node: &Node, state: &State, policy: Option<&Policy>) -> Result<Route, String> {
    pick_service(fleet, node, state, policy, None)
}

pub fn pick_service(fleet: &Fleet, node: &Node, state: &State, policy: Option<&Policy>, service_port: Option<i64>) -> Result<Route, String> {
    let routes = usable_service(fleet, node, routes_here(fleet, node), policy, service_port)?;
    let name = choose(&routes, &fresh_entry(fleet, node, &routes, state));
    Ok(routes.into_iter().find(|r| r.name == name).unwrap())
}

/// 可承载 SSH 原始字节流的路由。
pub fn tcp_route(fleet: &Fleet, node: &Node, state: &State, policy: Option<&Policy>) -> Result<Option<Route>, String> {
    let carriers: Vec<Route> = routes_here(fleet, node)
        .into_iter()
        .filter(|r| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump" | "parent"))
        .collect();
    let carriers = usable(fleet, node, carriers, policy)?;
    if carriers.is_empty() {
        return Ok(None);
    }
    let chosen = choose(&carriers, &fresh_entry(fleet, node, &carriers, state));
    Ok(carriers.into_iter().find(|r| r.name == chosen))
}

pub fn with_connect_timeout(argv: &[String], hops: usize) -> Vec<String> {
    let value = format!("ConnectTimeout={}", CONNECT_TIMEOUT_PER_HOP * hops.max(1));
    argv.iter().map(|a| if a.starts_with("ConnectTimeout=") { value.clone() } else { a.clone() }).collect()
}

pub fn known_hosts_file() -> PathBuf {
    paths::state_dir().join("known_hosts")
}

/// 由各节点的主机公钥生成 hb 管理的 known_hosts（按节点名，配合 HostKeyAlias）。
pub fn write_known_hosts(fleet: &Fleet, policy: Option<&Policy>) -> std::io::Result<PathBuf> {
    let mut lines = Vec::new();
    for node in fleet.hosts() {
        let keys: Vec<Value> = match policy.and_then(|p| p.device(&node.name)) {
            Some(device) => device["host_keys"].as_array().cloned().unwrap_or_default(),
            None => node.raw.get("host_keys").and_then(Value::as_array).cloned().unwrap_or_default(),
        };
        for key in keys {
            let parts: Vec<String> = text(Some(&key)).split_whitespace().map(str::to_string).collect();
            if parts.len() >= 2 {
                lines.push(format!("{} {} {}", node.name, parts[0], parts[1]));
            }
        }
    }
    lines.sort();
    let path = known_hosts_file();
    let content = lines.join("\n") + if lines.is_empty() { "" } else { "\n" };
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        util::atomic_write(&path, content.as_bytes(), 0o644)?;
    }
    Ok(path)
}

/// hb 自身的路径：PATH 中的 hb，否则当前程序。
pub fn hf_bin() -> String {
    crate::hc::which("hb")
        .or_else(|| crate::paths::hf_exe().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hb".into())
}

/// 连到该路由目标 sshd 的 ssh 命令（不含远程命令）。
pub fn ssh_base(
    route: &Route,
    node: Option<&Node>,
    fleet: Option<&Fleet>,
    policy: Option<&Policy>,
    fingerprint: &str,
    forward: Option<(&str, &str, i64)>,
) -> Result<Vec<String>, String> {
    ssh_base_forward(route, node, fleet, policy, fingerprint, forward, false)
}

pub fn ssh_base_forward(
    route: &Route,
    node: Option<&Node>,
    fleet: Option<&Fleet>,
    policy: Option<&Policy>,
    fingerprint: &str,
    forward: Option<(&str, &str, i64)>,
    forward_account: bool,
) -> Result<Vec<String>, String> {
    ssh_base_full(route, node, fleet, policy, fingerprint, forward, forward_account, None, None)
}

/// ssh_base 的完整参数（含 service_port：只转发目标回环上的该端口）。
#[allow(clippy::too_many_arguments)]
pub fn ssh_base_full(
    route: &Route,
    node: Option<&Node>,
    fleet: Option<&Fleet>,
    policy: Option<&Policy>,
    fingerprint: &str,
    forward: Option<(&str, &str, i64)>,
    forward_account: bool,
    service_port: Option<i64>,
    service_identity: Option<&std::path::Path>,
) -> Result<Vec<String>, String> {
    let device = policy.zip(node).and_then(|(p, n)| p.device(&n.name));
    let mut argv: Vec<String> = vec!["ssh".into()];
    argv.extend(SSH_OPTS.iter().map(|s| s.to_string()));
    argv.extend(["-p".to_string(), route.port.to_string()]);
    let mut user = route.user.clone();
    if let (Some(p), Some(f), Some(n)) = (policy, fleet, node) {
        ssh_access::check_connection_full(f, &n.name, Some(route), Some(p), forward, forward_account, service_port)?;
    }
    if let (Some(device), Some(n)) = (device, node) {
        if device["host_keys"].as_array().is_none_or(Vec::is_empty) {
            return Err(format!("{} 缺少已核对的 SSH 主机公钥", n.name));
        }
        if !ssh_access::address_ok(&route.host) {
            return Err(format!("{} 的 SSH 目的地址无效", n.name));
        }
        if user.is_empty() {
            user = device["account"].as_str().unwrap_or("").to_string();
        }
    }
    // 终端专用密钥替代常规身份，SSH 拒绝它时不能回退到其他密钥。
    let identity = match service_identity {
        Some(path) => Some(path.to_path_buf()),
        None if device.is_some() => Some(ssh_access::identity(policy.unwrap(), &config::load_node().name, fingerprint)?),
        None => None,
    };
    if let Some(identity) = identity {
        let extra = [
            "-F", "/dev/null", "-i", &identity.to_string_lossy(), "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none", "-o",
            "ForwardAgent=no", "-o", "ControlPath=none", "-o", "PreferredAuthentications=publickey", "-o",
            "GlobalKnownHostsFile=/dev/null", "-o", "UpdateHostKeys=no",
        ]
        .map(str::to_string);
        argv.splice(1..1, extra);
    }
    let has_host_keys = node.is_some_and(|n| n.raw.get("host_keys").is_some_and(config::truthy));
    if device.is_some() || has_host_keys {
        let path = match fleet {
            Some(f) => write_known_hosts(f, policy).map_err(|e| util::os_error(&e, None))?,
            None => known_hosts_file(),
        };
        let i = argv.iter().position(|a| a == "StrictHostKeyChecking=accept-new").unwrap();
        argv.drain(i - 1..=i);
        argv.extend([
            "-o".into(), "StrictHostKeyChecking=yes".into(), "-o".into(), format!("UserKnownHostsFile={}", path.display()),
            "-o".into(), format!("HostKeyAlias={}", node.unwrap().name),
        ]);
    }
    let managed_jump = !route.jump.is_empty() && policy.is_some() && fleet.is_some_and(|f| ssh_access::jump_node(f, &route.jump).is_some());
    if !route.jump.is_empty() || !route.proxy_argv.is_empty() {
        argv = with_connect_timeout(&argv, 2);
    }
    let quote = crate::work::shell_quote;
    if !route.proxy_argv.is_empty() {
        let command = route.proxy_argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ").replace('%', "%%");
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={command}")]);
    } else if managed_jump {
        let jumped = jump_argv(fleet.unwrap(), route, policy.unwrap(), fingerprint, node.map(|n| n.name.as_str()).unwrap_or(""))?;
        let command = jumped.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ").replace('%', "%%");
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={command}")]);
    } else if route.kind == "direct" {
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={} direct-connect %h %p", quote(&hf_bin()))]);
    } else if !route.proxy.is_empty() {
        argv.extend([
            "-o".into(), "ProxyUseFdpass=no".into(), "-o".into(),
            format!("ProxyCommand={} proxy-connect {} %h %p", quote(&hf_bin()), quote(&route.proxy)),
        ]);
    }
    if !route.jump.is_empty() && !(managed_jump || !route.proxy_argv.is_empty()) {
        argv.extend(["-J".into(), route.jump.clone()]);
    }
    argv.push(ssh_destination(&user, &route.host)?);
    if service_identity.is_none() {
        if let (Some(fleet), Some(node), Some(policy)) = (fleet, node, policy) {
            crate::ssh_reuse::prepare(&mut argv, fleet, node, route, policy)?;
        }
    }
    Ok(argv)
}

/// ssh 的目标参数。以 - 开头时 ssh 会把它当成选项，含空白或控制字符的也不可能是真实地址，都拒绝。
pub(crate) fn ssh_destination(user: &str, host: &str) -> Result<String, String> {
    let bad = |s: &str| s.starts_with('-') || s.chars().any(|c| c.is_control() || c.is_whitespace());
    if bad(user) || bad(host) {
        return Err(format!("SSH 目标无效：{}", crate::out::clean_line(&format!("{user}@{host}"))));
    }
    Ok(if user.is_empty() { host.to_string() } else { format!("{user}@{host}") })
}

/// 用受管的第一跳 SSH 转发 TCP，目标认证留给外层 SSH。
pub fn jump_argv(fleet: &Fleet, route: &Route, policy: &Policy, fingerprint: &str, target: &str) -> Result<Vec<String>, String> {
    let jump = ssh_access::jump_node(fleet, &route.jump).ok_or("找不到已登记的 SSH 跳板")?;
    let candidates: Vec<Route> = routes_here(fleet, jump)
        .into_iter()
        .filter(|e| TCP_TYPES.contains(&e.kind.as_str()) && !e.host.is_empty() && e.jump.is_empty())
        .collect();
    if candidates.is_empty() {
        return Err(format!("{} 缺少可用的首跳 SSH 入口", jump.display_name()));
    }
    let selected = choose(&candidates, &State::load().entry(&jump.name));
    let entry = candidates.iter().find(|c| c.name == selected).unwrap();
    let forward = (!target.is_empty()).then_some((target, route.host.as_str(), route.port));
    let mut argv = ssh_base(entry, Some(jump), Some(fleet), Some(policy), fingerprint, forward)?;
    let host = if route.host.contains(':') { format!("[{}]", route.host) } else { route.host.clone() };
    argv.splice(1..1, ["-W".to_string(), format!("{host}:{}", route.port)]);
    Ok(argv)
}

/// 在节点上执行 shell 命令行的完整命令（hc --via 语义）。
pub fn remote_argv(
    fleet: &Fleet,
    node_name: &str,
    line: &str,
    state: &State,
    policy: Option<&Policy>,
    deps: &mut BTreeSet<String>,
    visited: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let node = fleet.host(node_name).ok_or_else(|| format!("舰队中没有机器 {node_name}"))?;
    if visited.contains(node_name) {
        return Err(format!("SSH 线路形成循环：{node_name}"));
    }
    let route = if !node.via.is_empty() && !has_routing(node) && policy.is_some() {
        Route { name: "via".into(), kind: "command".into(), command: node.via.clone(), port: 22, ..Default::default() }
    } else {
        pick(fleet, node, state, policy)?
    };
    let mut visited = visited.clone();
    visited.insert(node_name.to_string());
    route_argv(fleet, node, &route, line, state, policy, deps, &visited)
}

pub fn route_argv(
    fleet: &Fleet,
    node: &Node,
    route: &Route,
    line: &str,
    state: &State,
    policy: Option<&Policy>,
    deps: &mut BTreeSet<String>,
    visited: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    deps.extend(ssh_access::check_connection(fleet, &node.name, Some(route), policy, None)?);
    let quote = crate::work::shell_quote;
    match route.kind.as_str() {
        "command" => {
            let mut argv = shlex_split(&route.command)?;
            argv.push(line.to_string());
            Ok(argv)
        }
        "hop" => {
            let host = ssh_access::resolve(fleet, &route.host)?;
            let mut inner = shlex_split(&route.command)?;
            inner.push(line.to_string());
            if host == config::load_node().name {
                return Ok(inner);
            }
            let joined = inner.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
            remote_argv(fleet, &host, &joined, state, policy, deps, visited)
        }
        "parent" => {
            let container = text(node.raw.get("container"));
            let user = or_text(node.raw.get("container_user"), &node.user);
            if container.is_empty() {
                return Err(format!("{}：parent 路由需要 container 字段", node.name));
            }
            let home_fix = "HOME=$(getent passwd \"$(id -un)\" | cut -d: -f6); export HOME; cd \"$HOME\" 2>/dev/null; ";
            let mut inner: Vec<String> = vec!["docker".into(), "exec".into(), "-i".into()];
            if !user.is_empty() {
                inner.extend(["-u".into(), user]);
            }
            inner.extend([container, "sh".into(), "-c".into(), format!("{home_fix}{line}")]);
            let host = ssh_access::resolve(fleet, &route.host)?;
            if host == config::load_node().name {
                return Ok(inner);
            }
            let joined = inner.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
            remote_argv(fleet, &host, &joined, state, policy, deps, visited)
        }
        _ => {
            let mut argv = ssh_base(route, Some(node), Some(fleet), policy, "", None)?;
            argv.push(line.to_string());
            Ok(argv)
        }
    }
}

/// 按 POSIX shell 的规则切分成词，不处理注释。
pub fn shlex_split(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut token = String::new();
    let mut in_token = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_token {
                    out.push(std::mem::take(&mut token));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => token.push(ch),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.peek() {
                            Some('"' | '\\' | '$' | '`') => token.push(chars.next().unwrap()),
                            Some('\n') => {
                                chars.next();
                            }
                            _ => token.push('\\'),
                        },
                        Some(ch) => token.push(ch),
                        None => return Err("No closing quotation".into()),
                    }
                }
            }
            '\\' => {
                in_token = true;
                match chars.next() {
                    Some('\n') => {}
                    Some(ch) => token.push(ch),
                    None => return Err("No escaped character".into()),
                }
            }
            ch => {
                in_token = true;
                token.push(ch);
            }
        }
    }
    if in_token {
        out.push(token);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &str, kind: &str) -> Route {
        Route::new(name, kind)
    }

    #[test]
    fn choosing() {
        let routes = vec![r("a", "ssh"), r("b", "ssh")];
        assert_eq!(choose(&routes, &json!({})), "a");
        let e = json!({"history": {"a": [50.0, 52.0, 51.0], "b": [10.0, 11.0, 12.0]}, "current": "a"});
        assert_eq!(choose(&routes, &e), "b");
        let near = json!({"history": {"a": [50.0], "b": [45.0]}, "current": "a"});
        assert_eq!(choose(&routes, &near), "a");
        assert_eq!(choose(&routes, &json!({"pinned": "b"})), "b");
        let down = json!({"history": {"a": [null, null, null], "b": [null]}});
        assert_eq!(choose(&routes, &down), "a");
        assert_eq!(latency(&[Some(1.0), Some(3.0)]), Some(2.0));
        assert!(!healthy(&[Some(1.0), None]));
    }

    fn rp(name: &str, priority: i64) -> Route {
        Route { priority, ..Route::new(name, "ssh") }
    }

    fn host_route(name: &str, host: &str) -> Route {
        Route { host: host.into(), ..Route::new(name, "ssh") }
    }

    #[test]
    fn probes_before_choosing_when_unmeasured_or_stale() {
        let routes = vec![host_route("ssh", "ctl-linux"), host_route("easytier", "10.144.0.1")];
        let now = 1_000_000.0;
        // 没有任何记录：要探测（否则只能取配置里的第一条）。
        assert!(needs_probe(&routes, &json!({}), now));
        // 有记录且新：不探测。
        let fresh = json!({"checked": now - 30.0, "history": {"ssh": [null], "easytier": [5.0]}});
        assert!(!needs_probe(&routes, &fresh, now));
        // 有健康线路时 5 分钟内不重测，超过后重测。
        let aging = json!({"checked": now - 200.0, "history": {"easytier": [5.0]}});
        assert!(!needs_probe(&routes, &aging, now));
        let old = json!({"checked": now - 400.0, "history": {"easytier": [5.0]}});
        assert!(needs_probe(&routes, &old, now));
        // 全部不通时 1 分钟后就重测。
        let dead = json!({"checked": now - 90.0, "history": {"ssh": [null, null, null], "easytier": [null]}});
        assert!(needs_probe(&routes, &dead, now));
        let just_dead = json!({"checked": now - 20.0, "history": {"ssh": [null], "easytier": [null]}});
        assert!(!needs_probe(&routes, &just_dead, now));
        // 有历史却没有探测时间（旧状态文件）：当作过期。
        assert!(needs_probe(&routes, &json!({"history": {"easytier": [5.0]}}), now));
        // 钉住了其中一条：不探测、不改写；钉的线路不在候选里时照常探测。
        assert!(!needs_probe(&routes, &json!({"pinned": "easytier"}), now));
        assert!(needs_probe(&routes, &json!({"pinned": "gone"}), now));
    }

    #[test]
    fn nothing_to_probe_for_unmeasurable_routes() {
        let command = Route { command: "docker exec x".into(), ..Route::new("exec", "command") };
        let parent = Route { host: "ctl-linux".into(), ..Route::new("via-ctl-linux", "parent") };
        let no_host = Route::new("ssh", "ssh");
        assert!(!needs_probe(&[command, parent, no_host], &json!({}), 1.0e6));
        assert!(!needs_probe(&[], &json!({}), 1.0e6));
    }

    const NOW: f64 = 2_000_000.0;

    /// 一台 VPS 的三条线路：wireguard 最优先，via-vb 备用，公网 direct 最后。
    fn vps() -> Vec<Route> {
        vec![rp("direct", -10), rp("wireguard", 10), rp("via-vb", 0)]
    }

    fn quality(cold_ms: f64, down_kbps: Option<f64>, age: f64) -> Value {
        json!({"at": NOW - age, "ok": true, "cold_ms": cold_ms, "down_kbps": down_kbps})
    }

    #[test]
    fn priority_beats_latency() {
        let routes = vps();
        // WG 延迟比 via-vb 还高，仍应选 WG。
        let both = json!({"history": {"wireguard": [219.0, 219.0, 219.0], "via-vb": [206.0, 206.0, 206.0], "direct": [null, null, null]}, "current": "via-vb"});
        assert_eq!(choose_at(&routes, &both, NOW), "wireguard");
        // WG 不通时退到 via-vb，公网 direct 即使有响应也排在最后。
        let down = json!({"history": {"wireguard": [null, null, null], "via-vb": [200.0], "direct": [5.0]}});
        assert_eq!(choose_at(&routes, &down, NOW), "via-vb");
        let only_direct = json!({"history": {"wireguard": [null, null, null], "via-vb": [null, null, null], "direct": [5.0]}});
        assert_eq!(choose_at(&routes, &only_direct, NOW), "direct");
        // 钉住仍然最优先。
        assert_eq!(choose_at(&routes, &json!({"pinned": "via-vb", "history": {"wireguard": [10.0]}}), NOW), "via-vb");
    }

    #[test]
    fn unmeasured_default_follows_priority() {
        // 从未测量（例如没有守护进程的 Mac）：不再取列表第一条 direct。
        assert_eq!(choose_at(&vps(), &json!({}), NOW), "wireguard");
        // 没有 wg-peer 角色的设备，wireguard 已被过滤。
        let without: Vec<Route> = vps().into_iter().filter(|r| r.name != "wireguard").collect();
        assert_eq!(choose_at(&without, &json!({}), NOW), "via-vb");
        // 确认不通的线路让位给没测过的。
        let dead = json!({"history": {"wireguard": [null, null, null]}});
        assert_eq!(choose_at(&vps(), &dead, NOW), "via-vb");
        // 都确认不通：仍按优先级。
        let all_dead = json!({"history": {"wireguard": [null, null, null], "via-vb": [null, null, null], "direct": [null, null, null]}});
        assert_eq!(choose_at(&vps(), &all_dead, NOW), "wireguard");
        // 优先级相同：沿用当前，否则第一条（旧行为）。
        let same = vec![rp("a", 0), rp("b", 0)];
        assert_eq!(choose_at(&same, &json!({}), NOW), "a");
        assert_eq!(choose_at(&same, &json!({"current": "b"}), NOW), "b");
    }

    #[test]
    fn dead_routes_only_yield_across_priorities() {
        // 同一优先级里没有健康线路：沿用当前线路，哪怕它上次探测失败，别的线路只是没测过（没用 priority 的配置保持旧行为）。
        let same = vec![rp("ok", 0), rp("down", 0), rp("fresh", 0)];
        let hist = json!({"current": "ok", "history": {"ok": [1.5, null], "down": [null, null, null]}});
        assert_eq!(choose_at(&same, &hist, NOW), "ok");
        // 同级全部确认不通、也没有当前线路：配置里第一条。
        let none = json!({"history": {"ok": [null, null, null], "down": [null, null, null], "fresh": [null, null, null]}});
        assert_eq!(choose_at(&same, &none, NOW), "ok");
        // 不同优先级：高优先级整级确认不通，才让位给下一级里没测过的。
        let tiers = vec![rp("hi", 10), rp("lo", 0)];
        assert_eq!(choose_at(&tiers, &json!({"current": "hi", "history": {"hi": [null, null, null]}}), NOW), "lo");
        // 高优先级还没测过：不降级。
        assert_eq!(choose_at(&tiers, &json!({"current": "lo"}), NOW), "hi");
    }

    #[test]
    fn known_dead_covers_the_local_direct_entry() {
        // 选择器里的“本机直连”是 kind=direct，沿用登记线路的名字；探测全败就标为不通。
        let direct = Route { kind: "direct".into(), ..rp("direct", -10) };
        let dead = json!({"history": {"direct": [null, null, null]}});
        let alive = json!({"history": {"direct": [20.0, 20.0, 20.0]}});
        assert!(known_dead(&dead, &direct));
        assert!(!known_dead(&alive, &direct));
        // 没探测过不算不通。
        assert!(!known_dead(&json!({}), &direct));
    }

    #[test]
    fn quality_changes_choice_within_a_tier() {
        let routes = vec![rp("fast-rtt", 0), rp("fast-link", 0)];
        let hist = json!({"fast-rtt": [193.0, 193.0, 193.0], "fast-link": [219.0, 219.0, 219.0]});
        // 没有质量数据：按延迟。
        assert_eq!(choose_at(&routes, &json!({"history": hist}), NOW), "fast-rtt");
        // fast-rtt 下行只有 30KB/s（低于最快者一半）→ 排除，选吞吐高的。
        let measured = json!({"history": hist, "quality": {"fast-rtt": quality(4600.0, Some(30.0), 60.0), "fast-link": quality(2600.0, Some(292.0), 60.0)}, "current": "fast-rtt"});
        assert_eq!(choose_at(&routes, &measured, NOW), "fast-link");
        // 只有一条有质量数据：不偏向没测过的，仍按延迟。
        let partial = json!({"history": hist, "quality": {"fast-link": quality(2600.0, Some(292.0), 60.0)}});
        assert_eq!(choose_at(&routes, &partial, NOW), "fast-rtt");
        // 质量数据过期：不再采信。
        let stale = json!({"history": hist, "quality": {"fast-rtt": quality(4600.0, Some(30.0), QUALITY_TTL + 1.0), "fast-link": quality(2600.0, Some(292.0), QUALITY_TTL + 1.0)}});
        assert_eq!(choose_at(&routes, &stale, NOW), "fast-rtt");
        // 失败记录（ok 为假）不算数据。
        let failed = json!({"history": hist, "quality": {"fast-rtt": quality_record(None, NOW), "fast-link": quality(2600.0, Some(292.0), 60.0)}});
        assert_eq!(choose_at(&routes, &failed, NOW), "fast-rtt");
    }

    #[test]
    fn cold_start_is_charged_to_latency() {
        let routes = vec![rp("a", 0), rp("b", 0)];
        // 下行相当、都不算慢：a 延迟低 20ms 但冷启动多 3 秒（折合 150ms），总代价 b 更低。
        let hist = json!({"a": [100.0, 100.0, 100.0], "b": [120.0, 120.0, 120.0]});
        let measured = json!({"history": hist, "quality": {"a": quality(4000.0, Some(200.0), 10.0), "b": quality(1000.0, Some(220.0), 10.0)}});
        assert_eq!(choose_at(&routes, &measured, NOW), "b");
        // 防抖动仍然有效：当前线路只略差时不切换。
        let close = json!({"history": {"a": [100.0, 100.0, 100.0], "b": [100.0, 100.0, 100.0]}, "current": "a",
                           "quality": {"a": quality(2000.0, Some(200.0), 10.0), "b": quality(1700.0, Some(200.0), 10.0)}});
        assert_eq!(choose_at(&routes, &close, NOW), "a");
        // 没有测到吞吐（只有冷启动）时只按冷启动折算，不会因为缺吞吐把线路排除。
        let no_down = json!({"history": hist, "quality": {"a": quality(4000.0, None, 10.0), "b": quality(1000.0, None, 10.0)}});
        assert_eq!(choose_at(&routes, &no_down, NOW), "b");
    }

    #[test]
    fn role_gate_and_parsing() {
        let wg = Route { requires_role: "wg-peer".into(), ..rp("wireguard", 10) };
        let roles = vec!["workstation".to_string(), "wg-peer".to_string()];
        assert_eq!(missing_role(&wg, &roles), None);
        assert_eq!(missing_role(&wg, &["workstation".to_string()]).as_deref(), Some("需要角色 wg-peer（本机未声明）"));
        assert_eq!(missing_role(&rp("direct", 0), &[]), None);
        let fleet = config::parse_fleet(
            config::parse_text(
                "[nodes.vps]\nroutes = [{name = \"direct\", type = \"ssh\", host = \"198.51.100.7\", port = 2222},\
                 {name = \"wireguard\", type = \"ssh\", host = \"10.0.0.7\", port = 2222, requires_role = \"wg-peer\", priority = 10}]",
            )
            .unwrap(),
            true,
        )
        .unwrap();
        let parsed = routes_for(&fleet, fleet.node("vps").unwrap());
        assert_eq!((parsed[0].priority, parsed[0].requires_role.as_str()), (0, ""));
        assert_eq!((parsed[1].priority, parsed[1].requires_role.as_str()), (10, "wg-peer"));
        // 没写新字段的线路：列表顺序不变，ssh_endpoint 仍是第一条。
        assert_eq!(ssh_endpoint(&fleet, fleet.node("vps").unwrap()).unwrap().name, "direct");
    }

    #[test]
    fn named_routes_are_selectable_without_duplicating_direct() {
        let fleet = config::parse_fleet(
            config::parse_text(
                "[nodes.vps]\nroutes = [{name = \"direct\", type = \"ssh\", host = \"198.51.100.7\", port = 2222},\
                 {name = \"wireguard\", type = \"ssh\", host = \"10.0.0.7\", port = 2222},\
                 {name = \"via-vb\", type = \"ssh\", host = \"198.51.100.7\", port = 2222, jump = \"vb.hf\"},\
                 {name = \"clash\", type = \"ssh\", host = \"198.51.100.7\", port = 2222, proxy = \"http://127.0.0.1:7897\"}]",
            )
            .unwrap(),
            true,
        )
        .unwrap();
        let node = fleet.node("vps").unwrap();
        let direct = routes_for(&fleet, node).remove(0);
        let found = named_local_routes(&fleet, node, &[("direct".to_string(), direct)]);
        // direct 已占用 198.51.100.7:2222；via-vb 有跳板、clash 有代理、都不算具名线路。
        assert_eq!(found.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["route:wireguard"]);
        assert_eq!(named_key("route:wireguard"), Some("wireguard"));
        assert_eq!((named_key("route:"), named_key("route:a b"), named_key("direct")), (None, None, None));
    }

    #[test]
    fn route_field_typos_are_reported() {
        let parse = |route: &str| config::parse_fleet(config::parse_text(&format!("[nodes.vps]\nroutes = [{{name = \"w\", type = \"ssh\", host = \"10.0.0.1\", {route}}}]")).unwrap(), true);
        assert!(parse("priority = 10, requires_role = \"wg-peer\"").is_ok());
        let bad_priority = parse("priority = \"high\"").err().unwrap();
        assert!(bad_priority.contains("nodes.vps.routes[1]: priority 应为整数"), "{bad_priority}");
        let unknown = parse("requires_role = \"wg-peers\"").err().unwrap();
        assert!(unknown.contains("requires_role 是未知角色 wg-peers"), "{unknown}");
        assert!(parse("requires_role = 5").err().unwrap().contains("requires_role 应为角色名"));
    }

    #[test]
    fn quality_text_and_record() {
        let entry = json!({"quality": {"wireguard": quality(2600.0, Some(292.0 * 1024.0 / 1024.0), 3.0 * 3600.0)}});
        let text = quality_text(&entry, "wireguard", NOW).unwrap();
        assert!(text.contains("冷启动 2.6s") && text.contains("3 小时前") && text.contains("下行"), "{text}");
        assert_eq!(quality_text(&entry, "via-vb", NOW), None);
        assert_eq!(quality_record(None, NOW)["ok"], json!(false));
        let rec = quality_record(Some(Quality { cold_ms: 1500.0, down_kbps: None }), NOW);
        assert_eq!(quality_of(&json!({"quality": {"r": rec}}), "r", NOW), Some(Quality { cold_ms: 1500.0, down_kbps: None }));
    }

    #[test]
    fn splitting() {
        assert_eq!(shlex_split("sh -c").unwrap(), vec!["sh", "-c"]);
        assert_eq!(shlex_split(r#"a "b c" 'd e' f\ g"#).unwrap(), vec!["a", "b c", "d e", "f g"]);
        assert!(shlex_split("'x").is_err());
    }
}

// ---- 公共入口与本机线路（ssh_endpoint、local_ssh_routes）----

/// EasyTier 成员的虚拟地址：只有成员能到达。
pub fn member_addresses(fleet: &Fleet) -> Vec<String> {
    let table = fleet.raw.get("role_params").and_then(Value::as_object);
    let mut found = Vec::new();
    for node in fleet.hosts() {
        let params = table.and_then(|t| t.get(&node.name)).and_then(|p| p.get("easytier"));
        let declared = node.raw.get("roles").and_then(Value::as_array).is_some_and(|r| r.iter().any(|x| x == "easytier"))
            || table.and_then(|t| t.get(&node.name)).and_then(Value::as_object).is_some_and(|m| m.contains_key("easytier"));
        let Some(params) = params.filter(|_| declared).and_then(Value::as_object) else { continue };
        let ip = or_text(params.get("ip"), "");
        let public_ip = or_text(params.get("public_ip"), "");
        let ip_ok = ip.split_once('/').map(|(a, m)| a.parse::<std::net::Ipv4Addr>().is_ok() && m.parse::<u8>().is_ok_and(|m| m <= 32)).unwrap_or_else(|| ip.parse::<std::net::Ipv4Addr>().is_ok());
        if ip.is_empty() || !ip_ok || (!public_ip.is_empty() && public_ip.parse::<std::net::IpAddr>().is_err()) {
            continue;
        }
        found.push(ip.split('/').next().unwrap().to_string());
    }
    found
}

/// 已登记的 TCP 地址，优先普通 SSH，其次 Tailnet；EasyTier 虚拟地址不作为公共入口。
pub fn ssh_endpoint(fleet: &Fleet, node: &Node) -> Option<Route> {
    let overlay = member_addresses(fleet);
    let mut candidates: Vec<Route> = routes_for(fleet, node)
        .into_iter()
        .filter(|r| TCP_TYPES.contains(&r.kind.as_str()) && !r.host.is_empty() && r.proxy.is_empty() && r.jump.is_empty() && !overlay.contains(&r.host))
        .collect();
    // min(key=type != 'ssh')：第一条 ssh，否则第一条。
    match candidates.iter().position(|r| r.kind == "ssh") {
        Some(i) => Some(candidates.remove(i)),
        None => candidates.into_iter().next(),
    }
}

fn tailnet_address(address: &str) -> bool {
    match address.split('%').next().unwrap_or("").parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            let o = v4.octets();
            o[0] == 100 && (64..128).contains(&o[1])
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
        Err(_) => false,
    }
}

/// SSH 地址是否只能经 Tailnet 到达（裸名做一次 DNS 解析）。
pub fn tailnet_only(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.is_empty() {
        return false;
    }
    if host.to_lowercase().trim_end_matches('.').ends_with(".ts.net") || tailnet_address(host) {
        return true;
    }
    if host.contains('.') || host.contains(':') {
        return false;
    }
    // 裸名只解析一次并缓存（矩阵计算会反复询问同一批地址）。
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, bool>>> = std::sync::Mutex::new(None);
    if let Some(&known) = CACHE.lock().unwrap().get_or_insert_with(Default::default).get(host) {
        return known;
    }
    use std::net::ToSocketAddrs;
    let found = match (host, 0).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            !addrs.is_empty() && addrs.iter().all(|a| tailnet_address(&a.ip().to_string()))
        }
        Err(_) => false,
    };
    CACHE.lock().unwrap().get_or_insert_with(Default::default).insert(host.to_string(), found);
    found
}

fn clash_routes(fleet: &Fleet, node: &Node) -> Vec<Route> {
    routes_for(fleet, node)
        .into_iter()
        .filter(|r| r.kind == "ssh" && !r.host.is_empty() && r.jump.is_empty() && r.name.to_lowercase() == "clash" && crate::jump_relay::loopback_proxy(&r.proxy))
        .collect()
}

/// 本机出站方式：direct、clash、tailscale（local_ssh_routes），按插入顺序返回。
pub fn local_ssh_routes(fleet: &Fleet, node: &Node, state: &State) -> Vec<(String, Route)> {
    let target = ssh_endpoint(fleet, node);
    let mut direct = target.filter(|t| t.kind == "ssh");
    let mut implicit_tailnet = None;
    if let Some(d) = direct.as_ref().filter(|d| tailnet_only(&d.host)) {
        implicit_tailnet = Some(Route { kind: "tailscale".into(), ..d.clone() });
        direct = None;
    }
    let mut routes: Vec<(String, Route)> = Vec::new();
    if let Some(d) = direct.as_ref().filter(|_| crate::net::uplink_supported()) {
        routes.push(("direct".into(), Route { kind: "direct".into(), ..d.clone() }));
    }
    let clash = clash_routes(fleet, node).into_iter().next();
    let mut proxy = std::env::var("HB_CLASH_PROXY").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| clash.as_ref().map(|c| c.proxy.clone()).unwrap_or_default());
    if proxy.is_empty() {
        let mut proxies: Vec<String> = fleet.hosts().flat_map(|h| clash_routes(fleet, h)).map(|r| r.proxy).collect();
        proxies.sort();
        proxies.dedup();
        if proxies.len() == 1 {
            proxy = proxies.remove(0);
        }
    }
    if let Some(t) = clash.clone().or(direct.clone()) {
        if crate::jump_relay::loopback_proxy(&proxy) {
            routes.push(("clash".into(), Route { proxy, ..t }));
        }
    }
    let tailnet: Vec<Route> = routes_here(fleet, node).into_iter().filter(|r| r.kind == "tailscale" && !r.host.is_empty() && r.jump.is_empty()).collect();
    if !tailnet.is_empty() {
        let chosen = choose(&tailnet, &state.entry(&node.name));
        routes.push(("tailscale".into(), tailnet.into_iter().find(|r| r.name == chosen).unwrap()));
    } else if let Some(t) = implicit_tailnet {
        routes.push(("tailscale".into(), t));
    }
    routes
}

/// 其余登记的普通 ssh 线路（例如 wireguard），键为 route:<线路名>，让选择器、hb connect 和转发能手选。
/// 已被 `existing`（direct、clash、tailscale 等）占用的地址不重复列出。
/// 不并进 `local_ssh_routes`：延迟矩阵、跳板和容器探测各有自己的具名线路处理，并进去会重复。
pub fn named_local_routes(fleet: &Fleet, node: &Node, existing: &[(String, Route)]) -> Vec<(String, Route)> {
    let mut out: Vec<(String, Route)> = Vec::new();
    for r in routes_here(fleet, node) {
        let taken = existing.iter().chain(out.iter()).any(|(_, e)| e.host == r.host && e.port == r.port);
        if named_candidate(&r) && !taken && !tailnet_only(&r.host) {
            out.push((format!("{NAMED_PREFIX}{}", r.name), r));
        }
    }
    out
}

/// 本机线路键里具名线路的前缀。
pub const NAMED_PREFIX: &str = "route:";

/// 可以作为具名本机线路的：普通 ssh、有地址、不经跳板和代理，且不占用 direct、clash、tailscale、parent 这些固定键。
fn named_candidate(r: &Route) -> bool {
    r.kind == "ssh" && !r.host.is_empty() && r.jump.is_empty() && r.proxy.is_empty() && !matches!(r.name.as_str(), "direct" | "clash" | "tailscale" | "parent" | "ssh")
}

/// 配置了但本机用不了的具名线路：（键, 线路, 原因）。选择器据此直接标出原因，不让人等超时。
pub fn named_unavailable(fleet: &Fleet, node: &Node) -> Vec<(String, Route, String)> {
    let roles = local_roles(fleet);
    routes_for(fleet, node)
        .into_iter()
        .filter(named_candidate)
        .filter_map(|r| missing_role(&r, &roles).map(|reason| (format!("{NAMED_PREFIX}{}", r.name), r, reason)))
        .collect()
}

/// 具名本机线路键里的线路名；不是具名键时为 None。
pub fn named_key(key: &str) -> Option<&str> {
    key.strip_prefix(NAMED_PREFIX).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))
}

impl Route {
    /// 线路的文字说明（Route.describe）。
    pub fn describe(&self) -> String {
        match self.kind.as_str() {
            "parent" => format!("经 {}", self.host),
            "command" => self.command.clone(),
            "hop" => format!("在 {} 上执行 {}", self.host, self.command),
            _ => {
                let user = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
                let target = format!("{user}{}:{}", self.host, self.port);
                if !self.proxy.is_empty() {
                    format!("{target}（经 {}）", self.proxy)
                } else if !self.jump.is_empty() {
                    format!("{target}（经 {} 跳转）", self.jump)
                } else {
                    target
                }
            }
        }
    }
}

/// 先探测宿主机，再探测容器（probe_order）。
pub fn probe_order(fleet: &Fleet) -> Vec<&Node> {
    let mut nodes: Vec<&Node> = fleet.nodes.iter().filter(|n| has_routing(n) && !n.raw.get("maintenance").is_some_and(config::truthy)).collect();
    nodes.sort_by_key(|n| n.raw.get("parent").is_some_and(config::truthy));
    nodes
}

/// 历史记录（供 route ls 等使用）。
pub fn history_of(entry: &Value, route: &str) -> Vec<Option<f64>> {
    history(entry, route)
}
