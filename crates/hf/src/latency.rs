//! `hb latency status|scan|best|containers`：全设备连接延迟矩阵（控制端部分：路径矩阵、缓存、就绪度、状态摘要、最佳线路和扫描）。
//!
//! `prepare`、`revoke`、`scan --prepare` 由 latency_prepare.rs 执行；fleet.toml 的写法超出 tomlkit.rs 的改写范围时
//! 在任何副作用之前报错。

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Fleet, LatencyProbe, Node};
use crate::latency_prepare as prep;
use crate::latency_worker::{self as worker, PathSpec};
use crate::routes::{self, Route, State};
use crate::ssh_access::Policy;
use crate::{connections, container_probe, jumps, latency_auth, paths, pyjson, ssh_diag, util};

pub(crate) const SCHEMA: i64 = worker::SCHEMA;
pub(crate) const PROTOCOL_VERSION: i64 = worker::PROTOCOL_VERSION;
pub(crate) const STALE_SECONDS: f64 = 15.0 * 60.0;
const MAX_ROUNDS: usize = 12;
const MAX_SOURCES: usize = 2;
const LOCAL_ROUTES: [&str; 3] = ["direct", "clash", "tailscale"];
const ENTRY_ROUTES: [&str; 3] = ["direct", "clash", "tailscale"];
const EGRESS_ROUTES: [&str; 4] = ["system", "direct", "clash", "tailscale"];
const REMOTE_HF: &str = r#"h="$HOME/.local/bin/hb"; [ -x "$h" ] || h=hb; exec "$h" "$@""#;

pub(crate) fn status_word(status: &str) -> Option<&'static str> {
    Some(match status {
        "normal" => "正常",
        "partial" => "部分失败",
        "failed" => "失败",
        "unmeasured" => "未测",
        "no_path" => "无合法路径",
        "unauthorized" => "缺少探测授权",
        "offline" => "源端离线",
        "installing" => "安装中",
        "scanning" => "扫描中",
        "stale" => "旧数据",
        _ => return None,
    })
}

pub(crate) fn category_word(key: &str) -> String {
    match key {
        "timeout" => "超时",
        "refused" => "拒绝连接",
        "host_key" => "主机公钥不符",
        "unauthorized" => "未授权",
        "proxy" => "代理或出口失败",
        "forward" => "跳板拒绝转发",
        "dns" => "地址解析失败",
        "interrupted" => "已中断",
        "other" => "其他",
        other => other,
    }
    .to_string()
}

// ---- 取值换算 ----

/// JSON 值的文本：字符串原样，null、true、false 写成 None、True、False。
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
        other => other.to_string(),
    }
}

/// 换算成浮点数：缺省、空值为 0；数字字符串可解析；其余报错。
pub fn py_float(value: Option<&Value>) -> Result<f64, String> {
    match value {
        None => Ok(0.0),
        Some(v) if !config::truthy(v) => Ok(0.0),
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| "无效数字".into()),
        Some(Value::String(s)) => s.trim().replace('_', "").parse::<f64>().map_err(|e| e.to_string()),
        Some(_) => Err("无效数字".into()),
    }
}

/// 值是否等于 n（true 等于 1，1.0 等于 1）。
pub fn py_eq_int(value: Option<&Value>, n: i64) -> bool {
    match value {
        Some(Value::Bool(b)) => i64::from(*b) == n,
        Some(Value::Number(x)) => x.as_i64() == Some(n) || x.as_f64() == Some(n as f64),
        _ => false,
    }
}

/// 有限数字（数字字符串也接受），布尔与非数值为空。
fn finite(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().replace('_', "").parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn opt(value: Option<f64>) -> Value {
    value.map(|v| json!(v)).unwrap_or(Value::Null)
}

/// 保留一位小数（按精确十进制值四舍六入五成双，与格式化一致）。
fn round1(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

/// 6 位有效数字的紧凑写法（`%g`）。
pub(crate) fn py_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{value:.5e}");
    let (mantissa, exponent) = sci.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let strip = |s: String| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if !(-4..6).contains(&exponent) {
        format!("{}e{}{:02}", strip(mantissa.to_string()), if exponent < 0 { '-' } else { '+' }, exponent.abs())
    } else {
        strip(format!("{value:.*}", (5 - exponent) as usize))
    }
}

/// 按字符数左对齐。
pub(crate) fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

unsafe extern "C" {
    fn tzset();
}

/// `time.strftime('%Y-%m-%d %H:%M', time.localtime(ts))`
fn local_minute(ts: f64) -> String {
    let t = ts.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        tzset();
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

fn now() -> f64 {
    worker::now()
}

// ---- 设备 ----

fn is_container(node: &Node) -> bool {
    node.raw.get("parent").is_some_and(config::truthy) || node.raw.get("container").is_some_and(config::truthy) || node.tags.iter().any(|t| t == "container")
}

pub(crate) fn maintenance(node: &Node) -> bool {
    node.raw.get("maintenance").is_some_and(config::truthy)
}

pub(crate) fn node_name(fleet: &Fleet, name: &str) -> String {
    fleet.host_by_name(name).map(|n| n.name.clone()).unwrap_or_else(|| name.to_string())
}

/// 本机的规范设备名。
pub fn local_device_name(fleet: &Fleet) -> String {
    node_name(fleet, &config::load_node().name)
}

pub(crate) fn registered_devices(fleet: &Fleet) -> Vec<&Node> {
    let mut seen = BTreeSet::new();
    fleet.hosts().filter(|n| !is_container(n) && seen.insert(n.name.clone())).collect()
}

pub(crate) fn source_devices(fleet: &Fleet, local: &str) -> Vec<String> {
    let mut names = vec![local.to_string()];
    names.extend(registered_devices(fleet).into_iter().filter(|n| n.name != local).map(|n| n.name.clone()));
    names
}

fn target_devices(fleet: &Fleet) -> Vec<String> {
    registered_devices(fleet).into_iter().map(|n| n.name.clone()).collect()
}

pub(crate) fn display_name(fleet: &Fleet, name: &str, local: &str) -> String {
    let label = fleet.host_by_name(name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.to_string());
    if name == local { format!("{label}（本机）") } else { label }
}

/// 只摘要非敏感舰队配置，用于判断缓存是否仍对应当前拓扑。
pub fn config_digest(fleet: &Fleet) -> String {
    let encoded = pyjson::dumps_sorted_compact(&Value::Object(fleet.raw.clone()));
    Sha256::digest(encoded.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

// ---- 路径 ----

fn path_dict(path: &PathSpec) -> Value {
    json!({
        "id": path.id(), "source": path.source, "target": path.target, "jump": path.jump,
        "first_hop": path.first_hop, "second_hop": path.second_hop, "local_route": path.local_route,
        "available": path.available, "reason": path.reason,
    })
}

pub(crate) fn path_label(fleet: &Fleet, path: &PathSpec, local: &str) -> String {
    let target = display_name(fleet, &path.target, local);
    let word = |mode: &str| if mode.is_empty() { "未知".to_string() } else { worker::route_word(mode) };
    if path.jump.is_empty() {
        return format!("{} {target}", word(&path.local_route));
    }
    format!("{} {} → {} {target}", word(&path.first_hop), display_name(fleet, &path.jump, local), word(&path.second_hop))
}

fn unavailable(source: &str, target: &str, local_route: &str, jump: &str, first: &str, second: &str, reason: String) -> PathSpec {
    PathSpec {
        source: source.into(),
        target: target.into(),
        jump: jump.into(),
        first_hop: first.into(),
        second_hop: second.into(),
        local_route: local_route.into(),
        available: false,
        reason,
    }
}

fn available(source: &str, target: &str, local_route: &str, jump: &str, first: &str, second: &str) -> PathSpec {
    PathSpec { available: true, ..unavailable(source, target, local_route, jump, first, second, String::new()) }
}

fn contains(list: &[(String, Route)], key: &str) -> bool {
    list.iter().any(|(k, _)| k == key)
}

/// 一次矩阵计算内复用的只读结果。
pub struct Topology<'a> {
    fleet: &'a Fleet,
    pub local: String,
    state: State,
    policy: RefCell<Option<Result<Option<Policy>, String>>>,
    local_routes: RefCell<HashMap<String, Vec<(String, Route)>>>,
    entry_routes: RefCell<HashMap<String, Vec<(String, Route)>>>,
    egress: RefCell<HashMap<(String, String), Vec<(String, Route)>>>,
    jumps: RefCell<HashMap<(String, String), Vec<String>>>,
}

impl<'a> Topology<'a> {
    pub fn new(fleet: &'a Fleet) -> Self {
        Topology {
            fleet,
            local: local_device_name(fleet),
            state: State::load(),
            policy: RefCell::new(None),
            local_routes: RefCell::default(),
            entry_routes: RefCell::default(),
            egress: RefCell::default(),
            jumps: RefCell::default(),
        }
    }

    fn policy(&self) -> Result<Option<Policy>, String> {
        self.policy.borrow_mut().get_or_insert_with(crate::ssh_access::runtime).clone()
    }

    /// 源设备直接访问目标的全部方式：三种标准出口加具名入口。
    fn local_path_routes(&self, target: &Node) -> Vec<(String, Route)> {
        if let Some(found) = self.local_routes.borrow().get(&target.name) {
            return found.clone();
        }
        let list = worker::merge(connections::local_routes(self.fleet, target, false, &self.state), worker::named_routes(self.fleet, target));
        self.local_routes.borrow_mut().insert(target.name.clone(), list.clone());
        list
    }

    /// 首跳到跳板的全部方式；`auto` 已解析成实际线路，不单独成为路径。
    fn jump_entry_routes(&self, jump: &Node) -> Result<Vec<(String, Route)>, String> {
        if let Some(found) = self.entry_routes.borrow().get(&jump.name) {
            return Ok(found.clone());
        }
        let policy = self.policy()?;
        let mut list: Vec<(String, Route)> = jumps::entry_routes(self.fleet, jump, policy.as_ref())?.into_iter().filter(|(n, _)| n != "auto").collect();
        if !jump.jump.as_ref().is_some_and(|j| !j.relay_user.is_empty()) {
            list = worker::merge(list, worker::named_routes(self.fleet, jump));
        }
        self.entry_routes.borrow_mut().insert(jump.name.clone(), list.clone());
        Ok(list)
    }

    fn egress_routes(&self, target: &Node, jump: &Node) -> Vec<(String, Route)> {
        let key = (target.name.clone(), jump.name.clone());
        if let Some(found) = self.egress.borrow().get(&key) {
            return found.clone();
        }
        let list = jumps::egress_routes(self.fleet, target, jump);
        self.egress.borrow_mut().insert(key, list.clone());
        list
    }

    fn jump_routes(&self, target: &Node, source: &str) -> Vec<String> {
        let key = (target.name.clone(), source.to_string());
        if let Some(found) = self.jumps.borrow().get(&key) {
            return found.clone();
        }
        let list = connections::jump_routes(self.fleet, target, source);
        self.jumps.borrow_mut().insert(key, list.clone());
        list
    }

    fn missing_reason(&self, node: &Node, mode: &str, owner: &str) -> String {
        if mode == "direct" || mode == "clash" {
            if let Some(endpoint) = routes::ssh_endpoint(self.fleet, node) {
                if routes::tailnet_only(&endpoint.host) {
                    return format!("{owner}只有 Tailnet 地址");
                }
            }
        }
        String::new()
    }

    /// 枚举源设备的标准出口、具名入口及每台合法跳板的实际首跳与出站组合。
    fn enumerate_paths(&self, source: &str, target: &str) -> Result<Vec<PathSpec>, String> {
        let fleet = self.fleet;
        if source == target {
            return Ok(Vec::new());
        }
        let Some(destination) = fleet.host_by_name(target).filter(|d| !is_container(d)) else { return Ok(Vec::new()) };
        let mut local = self.local_path_routes(destination);
        let on_tailnet = fleet.host_by_name(source).is_none_or(|origin| match origin.raw.get("roles") {
            Some(Value::Array(roles)) => roles.iter().any(|r| r == "tailnet"),
            _ => true,
        });
        if !on_tailnet {
            local.retain(|(name, route)| name != "tailscale" && !routes::tailnet_only(&route.host));
        }
        let mut paths = Vec::new();
        for mode in LOCAL_ROUTES {
            if mode == "tailscale" && !on_tailnet {
                paths.push(unavailable(source, target, mode, "", "", "", "源设备不在 Tailnet".into()));
            } else if contains(&local, mode) {
                paths.push(available(source, target, mode, "", "", ""));
            } else {
                let mut reason = self.missing_reason(destination, mode, "目标");
                if reason.is_empty() {
                    reason = format!("源设备缺少{}出口", worker::route_word(mode));
                }
                paths.push(unavailable(source, target, mode, "", "", "", reason));
            }
        }
        for (name, _) in local.iter().filter(|(n, _)| !LOCAL_ROUTES.contains(&n.as_str())) {
            paths.push(available(source, target, name, "", "", ""));
        }
        for jump_name in self.jump_routes(destination, source) {
            let Some(jump) = fleet.host_by_name(&jump_name) else { continue };
            let mut entry = self.jump_entry_routes(jump)?;
            if !on_tailnet {
                entry.retain(|(name, route)| name != "tailscale" && route.kind != "tailscale" && !routes::tailnet_only(&route.host));
            }
            let egress = self.egress_routes(destination, jump);
            let mut firsts: Vec<String> = ENTRY_ROUTES.iter().map(|s| s.to_string()).collect();
            firsts.extend(entry.iter().map(|(n, _)| n.clone()).filter(|n| !ENTRY_ROUTES.contains(&n.as_str())));
            for first in firsts {
                if !contains(&entry, &first) {
                    let mut reason = if first == "tailscale" && !on_tailnet { "源设备不在 Tailnet".to_string() } else { String::new() };
                    if reason.is_empty() {
                        reason = self.missing_reason(jump, &first, &format!("跳板 {} ", jump.display_name()));
                    }
                    if reason.is_empty() {
                        reason = format!("跳板 {} 缺少{}入口", jump.display_name(), worker::route_word(&first));
                    }
                    paths.push(unavailable(source, target, "", &jump.name, &first, "system", reason));
                    continue;
                }
                for second in EGRESS_ROUTES {
                    if contains(&egress, second) {
                        paths.push(available(source, target, "", &jump.name, &first, second));
                    } else {
                        let reason = format!("跳板 {} 不能使用{}出站", jump.display_name(), worker::route_word(second));
                        paths.push(unavailable(source, target, "", &jump.name, &first, second, reason));
                    }
                }
            }
        }
        Ok(paths)
    }

    /// 构造当前拓扑的完整路径集合，默认包含本机和全部登记设备。
    fn build_matrix(&self, sources: Option<&[String]>) -> Result<Snapshot, String> {
        let fleet = self.fleet;
        let sources: Vec<String> = match sources {
            Some(list) if !list.is_empty() => list.iter().map(|s| node_name(fleet, s)).collect(),
            _ => source_devices(fleet, &self.local),
        };
        let targets: Vec<String> = target_devices(fleet);
        let mut paths = Vec::new();
        for source in &sources {
            for target in &targets {
                paths.extend(self.enumerate_paths(source, target)?);
            }
        }
        let stamp = now();
        Ok(Snapshot {
            sources,
            targets,
            paths,
            results: Vec::new(),
            index: HashMap::new(),
            config_digest: config_digest(fleet),
            started_at: stamp,
            updated_at: stamp,
            scanning: BTreeSet::new(),
        })
    }

    /// 拓扑刷新时保留同一稳定路径 ID 的缓存结果。
    pub(crate) fn merge_snapshot(&self, previous: Option<Snapshot>, sources: Option<&[String]>) -> Result<Snapshot, String> {
        let mut current = self.build_matrix(sources)?;
        if let Some(previous) = previous.filter(|p| p.config_digest == current.config_digest) {
            let valid: BTreeSet<String> = current.paths.iter().map(|p| p.id()).collect();
            for result in previous.results {
                if valid.contains(&result.path_id) {
                    current.put(result);
                }
            }
        }
        Ok(current)
    }
}

// ---- 结果 ----

/// 一轮精测样本：t、p50、p95、jitter、loss。
type Round = [Option<f64>; 5];
const ROUND_KEYS: [&str; 5] = ["t", "p50", "p95", "jitter", "loss"];

#[derive(Clone, Debug, Default)]
pub struct PathResult {
    pub(crate) path_id: String,
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) status: String,
    pub(crate) cold_start_ms: Option<f64>,
    pub(crate) p50_ms: Option<f64>,
    pub(crate) p95_ms: Option<f64>,
    pub(crate) p99_ms: Option<f64>,
    pub(crate) jitter_ms: Option<f64>,
    pub(crate) timeout_percent: Option<f64>,
    pub(crate) retransmits: Option<i64>,
    pub(crate) throughput_kbps: Option<f64>,
    pub(crate) error: String,
    pub(crate) updated_at: f64,
    pub(crate) category: String,
    pub(crate) detailed: bool,
    pub(crate) rounds: Vec<Round>,
}

impl PathResult {
    fn simple(path: &PathSpec, status: &str, error: &str) -> PathResult {
        PathResult {
            path_id: path.id(),
            source: path.source.clone(),
            target: path.target.clone(),
            status: status.into(),
            error: error.into(),
            updated_at: now(),
            ..Default::default()
        }
    }

    fn from_measured(m: worker::Measured, path: &PathSpec) -> PathResult {
        PathResult {
            path_id: path.id(),
            source: path.source.clone(),
            target: path.target.clone(),
            status: m.status,
            cold_start_ms: m.cold_start_ms,
            p50_ms: m.p50_ms,
            p95_ms: m.p95_ms,
            p99_ms: m.p99_ms,
            jitter_ms: m.jitter_ms,
            timeout_percent: m.timeout_percent,
            retransmits: m.retransmits,
            throughput_kbps: m.throughput_kbps,
            error: m.error,
            updated_at: m.updated_at,
            category: m.category,
            detailed: false,
            rounds: Vec::new(),
        }
    }

    pub(crate) fn successful(&self) -> bool {
        (self.status == "normal" || self.status == "partial") && self.cold_start_ms.is_some()
    }

    fn as_round(&self) -> Round {
        if !self.successful() || self.p95_ms.is_none() {
            return [Some(self.updated_at), None, None, None, Some(100.0)];
        }
        [Some(self.updated_at), self.p50_ms, self.p95_ms, self.jitter_ms, Some(self.timeout_percent.unwrap_or(0.0))]
    }

    pub(crate) fn loss_percent(&self) -> Option<f64> {
        if self.rounds.is_empty() {
            return None;
        }
        Some(self.rounds.iter().map(|r| r[4].unwrap_or(0.0)).sum::<f64>() / self.rounds.len() as f64)
    }

    fn median(&self, index: usize) -> Option<f64> {
        let mut values: Vec<f64> = self.rounds.iter().filter_map(|r| r[index]).collect();
        if values.is_empty() {
            return None;
        }
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let middle = values.len() / 2;
        Some(if values.len() % 2 == 1 { values[middle] } else { (values[middle - 1] + values[middle]) / 2.0 })
    }

    fn p95_median(&self) -> Option<f64> {
        self.median(2)
    }

    fn jitter_median(&self) -> Option<f64> {
        self.median(3)
    }

    pub(crate) fn stable(&self) -> bool {
        self.p95_median().is_some()
    }

    /// 先比稳定（丢失率），再比延迟（P95 中位数 + 抖动中位数）；没有精测时按冷启动兜底。
    fn rank(&self) -> (i32, f64, f64) {
        if self.stable() {
            let loss = round1(self.loss_percent().unwrap_or(0.0));
            return (0, loss, self.p95_median().unwrap_or(0.0) + self.jitter_median().unwrap_or(0.0));
        }
        (1, 0.0, self.cold_start_ms.unwrap_or(f64::INFINITY))
    }

    pub(crate) fn metric_label(&self) -> String {
        if self.stable() {
            let loss = self.loss_percent().unwrap_or(0.0);
            let lost = if loss >= 0.5 { format!("丢{loss:.0}%") } else { String::new() };
            return format!("{:.0}ms{lost}", self.p95_median().unwrap_or(0.0));
        }
        if let Some(cold) = self.cold_start_ms {
            return format!("冷{:.1}s", cold / 1000.0);
        }
        status_word(&self.status).unwrap_or("—").to_string()
    }

    pub(crate) fn stability_label(&self) -> String {
        if self.rounds.is_empty() {
            return "未精测".into();
        }
        let ok = self.rounds.iter().filter(|r| r[2].is_some()).count();
        let loss = self.loss_percent().unwrap_or(0.0);
        let p95 = self.p95_median().map(|v| format!(" · P95中位 {v:.0}ms")).unwrap_or_default();
        let jitter = self.jitter_median().map(|v| format!(" · 抖动 {v:.0}ms")).unwrap_or_default();
        format!("{ok}/{}轮成功 · 丢失 {loss:.1}%{p95}{jitter}", self.rounds.len())
    }

    fn to_dict(&self) -> Value {
        let rounds: Vec<Value> = self.rounds.iter().map(|r| Value::Object(ROUND_KEYS.iter().zip(r).map(|(k, v)| (k.to_string(), opt(*v))).collect())).collect();
        json!({
            "path_id": self.path_id, "source": self.source, "target": self.target, "status": self.status,
            "cold_start_ms": opt(self.cold_start_ms), "p50_ms": opt(self.p50_ms), "p95_ms": opt(self.p95_ms), "p99_ms": opt(self.p99_ms),
            "jitter_ms": opt(self.jitter_ms), "timeout_percent": opt(self.timeout_percent),
            "retransmits": self.retransmits.map(|r| json!(r)).unwrap_or(Value::Null), "throughput_kbps": opt(self.throughput_kbps),
            "error": self.error, "updated_at": self.updated_at, "category": self.category, "detailed": self.detailed, "rounds": rounds,
        })
    }

    fn from_dict(raw: &Value) -> Result<PathResult, String> {
        let raw = raw.as_object().ok_or("结果不是对象")?;
        let required = |key: &str| raw.get(key).map(py_str).ok_or_else(|| format!("'{key}'"));
        let text = |key: &str, default: &str| match raw.get(key) {
            Some(v) if config::truthy(v) => py_str(v),
            _ => default.to_string(),
        };
        let retransmits = match raw.get("retransmits") {
            Some(Value::Bool(b)) => Some(i64::from(*b)),
            Some(Value::Number(n)) => n.as_i64(),
            _ => None,
        };
        let rounds = match raw.get("rounds") {
            Some(Value::Array(items)) => items[items.len().saturating_sub(MAX_ROUNDS)..]
                .iter()
                .filter_map(Value::as_object)
                .map(|item| ROUND_KEYS.map(|k| finite(item.get(k))))
                .collect(),
            _ => Vec::new(),
        };
        Ok(PathResult {
            path_id: required("path_id")?,
            source: required("source")?,
            target: required("target")?,
            status: text("status", "unmeasured"),
            cold_start_ms: finite(raw.get("cold_start_ms")),
            p50_ms: finite(raw.get("p50_ms")),
            p95_ms: finite(raw.get("p95_ms")),
            p99_ms: finite(raw.get("p99_ms")),
            jitter_ms: finite(raw.get("jitter_ms")),
            timeout_percent: finite(raw.get("timeout_percent")),
            retransmits,
            throughput_kbps: finite(raw.get("throughput_kbps")),
            error: text("error", ""),
            updated_at: py_float(raw.get("updated_at"))?,
            category: text("category", ""),
            detailed: raw.get("detailed").is_some_and(config::truthy),
            rounds,
        })
    }
}

pub(crate) struct Cell {
    pub(crate) status: &'static str,
    pub(crate) best: Option<PathResult>,
    pub(crate) total: usize,
    pub(crate) completed: usize,
    pub(crate) reason: String,
}

impl Cell {
    fn to_dict(&self) -> Value {
        json!({"status": self.status, "best": self.best.as_ref().map(PathResult::to_dict).unwrap_or(Value::Null),
               "total": self.total, "completed": self.completed, "reason": self.reason})
    }
}

fn unique_join<'b>(items: impl Iterator<Item = &'b str>) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for item in items {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen.join("；")
}

fn authorization_error(text: &str) -> bool {
    let low = text.to_lowercase();
    ["permission denied", "publickey", "缺少探测私钥", "授权行数", "authorized_keys"].iter().any(|m| low.contains(m))
}

/// 面板与服务共享的路径集合、增量结果和扫描进度。
pub struct Snapshot {
    pub(crate) sources: Vec<String>,
    pub(crate) targets: Vec<String>,
    pub(crate) paths: Vec<PathSpec>,
    /// 保持插入顺序。
    pub(crate) results: Vec<PathResult>,
    pub(crate) index: HashMap<String, usize>,
    pub(crate) config_digest: String,
    pub(crate) started_at: f64,
    pub(crate) updated_at: f64,
    pub(crate) scanning: BTreeSet<String>,
}

impl Snapshot {
    pub(crate) fn get(&self, id: &str) -> Option<&PathResult> {
        self.index.get(id).map(|i| &self.results[*i])
    }

    fn put(&mut self, result: PathResult) {
        match self.index.get(&result.path_id) {
            Some(i) => self.results[*i] = result,
            None => {
                self.index.insert(result.path_id.clone(), self.results.len());
                self.results.push(result);
            }
        }
    }

    pub(crate) fn paths_for(&self, source: &str, target: &str) -> Vec<&PathSpec> {
        self.paths.iter().filter(|p| p.source == source && p.target == target).collect()
    }

    pub(crate) fn cell(&self, source: &str, target: &str) -> Cell {
        let empty = |status, total, completed, reason: String| Cell { status, best: None, total, completed, reason };
        if source == target {
            return empty("no_path", 0, 0, "同一设备".into());
        }
        let paths = self.paths_for(source, target);
        let completed: Vec<&PathResult> = paths.iter().filter_map(|p| self.get(&p.id())).collect();
        let mut best: Option<&PathResult> = None;
        for result in completed.iter().filter(|r| r.successful() || r.stable()) {
            if best.is_none_or(|b| result.rank().partial_cmp(&b.rank()) == Some(std::cmp::Ordering::Less)) {
                best = Some(result);
            }
        }
        let best = best.cloned();
        if self.scanning.contains(source) {
            return Cell { status: "scanning", best, total: paths.len(), completed: completed.len(), reason: "正在扫描".into() };
        }
        if !paths.iter().any(|p| p.available) {
            let reason = unique_join(paths.iter().filter(|p| !p.reason.is_empty()).map(|p| p.reason.as_str()));
            let status = if reason.contains("授权") { "unauthorized" } else { "no_path" };
            return empty(status, 0, 0, if reason.is_empty() { "没有可用探测路径".into() } else { reason });
        }
        if completed.is_empty() {
            return empty("unmeasured", paths.len(), 0, String::new());
        }
        let successes = completed.iter().filter(|r| r.successful()).count();
        let failures: Vec<&&PathResult> = completed.iter().filter(|r| !r.successful()).collect();
        if successes > 0 && !failures.is_empty() {
            return Cell { status: "partial", best, total: paths.len(), completed: completed.len(), reason: "部分路径失败".into() };
        }
        if successes > 0 {
            return Cell { status: "normal", best, total: paths.len(), completed: completed.len(), reason: String::new() };
        }
        let reason = unique_join(failures.iter().filter(|r| !r.error.is_empty()).map(|r| r.error.as_str()));
        if !failures.is_empty() && failures.iter().all(|r| authorization_error(&r.error)) {
            return empty("unauthorized", paths.len(), completed.len(), reason);
        }
        empty("failed", paths.len(), completed.len(), if reason.is_empty() { "全部路径失败".into() } else { reason })
    }

    pub(crate) fn completed(&self) -> usize {
        self.paths.iter().filter(|p| p.available && self.index.contains_key(&p.id())).count()
    }

    pub(crate) fn total(&self) -> usize {
        self.paths.iter().filter(|p| p.available).count()
    }

    /// 保存最新结果；精测结果追加一轮稳定性样本，轻扫结果沿用已有轮次。
    pub(crate) fn with_result(&mut self, mut result: PathResult) {
        let mut history = self.get(&result.path_id).map(|p| p.rounds.clone()).unwrap_or_default();
        if result.detailed && result.status != "unmeasured" && result.status != "offline" {
            history.push(result.as_round());
            let excess = history.len().saturating_sub(MAX_ROUNDS);
            history.drain(..excess);
        }
        result.rounds = history;
        self.updated_at = result.updated_at;
        self.put(result);
    }

    fn to_dict(&self) -> Value {
        json!({
            "schema": SCHEMA, "protocol": PROTOCOL_VERSION, "sources": self.sources, "targets": self.targets,
            "paths": self.paths.iter().map(path_dict).collect::<Vec<_>>(),
            "results": Value::Object(self.results.iter().map(|r| (r.path_id.clone(), r.to_dict())).collect::<Map<String, Value>>()),
            "config_digest": self.config_digest, "started_at": self.started_at, "updated_at": self.updated_at,
            "scanning": self.scanning.iter().collect::<Vec<_>>(),
        })
    }

    fn from_dict(raw: &Value) -> Result<Snapshot, String> {
        let raw = raw.as_object().ok_or("缓存不是对象")?;
        if !py_eq_int(raw.get("schema"), SCHEMA) || !py_eq_int(raw.get("protocol"), PROTOCOL_VERSION) {
            return Err("不兼容的延迟缓存版本".into());
        }
        let list = |key: &str| -> Result<Vec<Value>, String> {
            match raw.get(key) {
                None => Ok(Vec::new()),
                Some(Value::Array(items)) => Ok(items.clone()),
                Some(Value::Object(m)) if m.is_empty() => Ok(Vec::new()),
                Some(Value::String(s)) if s.is_empty() => Ok(Vec::new()),
                Some(_) => Err(format!("{key} 格式无效")),
            }
        };
        let mut paths = Vec::new();
        for row in list("paths")? {
            if !row.is_object() {
                return Err("路径不是对象".into());
            }
            paths.push(PathSpec::from_dict(&row)?);
        }
        let mut snapshot = Snapshot {
            sources: list("sources")?.iter().map(py_str).collect(),
            targets: list("targets")?.iter().map(py_str).collect(),
            paths,
            results: Vec::new(),
            index: HashMap::new(),
            config_digest: match raw.get("config_digest") {
                Some(v) if config::truthy(v) => py_str(v),
                _ => String::new(),
            },
            started_at: py_float(raw.get("started_at"))?,
            updated_at: py_float(raw.get("updated_at"))?,
            scanning: BTreeSet::new(),
        };
        match raw.get("results") {
            None => {}
            Some(Value::Object(rows)) => {
                // 以表里的键为准：同一结果可能存在不同键下。
                for (key, row) in rows {
                    let result = PathResult::from_dict(row)?;
                    match snapshot.index.get(key) {
                        Some(i) => snapshot.results[*i] = result,
                        None => {
                            snapshot.index.insert(key.clone(), snapshot.results.len());
                            snapshot.results.push(result);
                        }
                    }
                }
            }
            Some(_) => return Err("results 格式无效".into()),
        }
        Ok(snapshot)
    }
}

// ---- 缓存与准备回执 ----

fn cache_path() -> PathBuf {
    paths::state_dir().join("latency.json")
}

pub(crate) struct Cache {
    pub(crate) snapshot: Snapshot,
    pub(crate) stale: bool,
    pub(crate) compatible: bool,
}

/// 读取缓存；过期与配置摘要不匹配仍保留展示，但不作为新鲜结果。
pub(crate) fn load_cache(fleet: &Fleet) -> Option<Cache> {
    let text = std::fs::read_to_string(cache_path()).ok()?;
    let raw: Value = serde_json::from_str(&text).ok()?;
    let snapshot = Snapshot::from_dict(&raw).ok()?;
    let compatible = snapshot.config_digest == config_digest(fleet);
    let stale = now() - snapshot.updated_at > STALE_SECONDS;
    Some(Cache { snapshot, stale, compatible })
}

/// 看板总览：缓存里最近一次测量的时间，没有缓存时为 0。
pub fn cache_updated_at(fleet: &Fleet) -> f64 {
    load_cache(fleet).map(|c| c.snapshot.updated_at).unwrap_or(0.0)
}

/// 打开并锁住文件（权限受 umask 约束）。
fn lock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().append(true).create(true).mode(0o666).open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

/// 在进程锁内原子更新缓存，避免看板与命令行互相覆盖。
fn save_cache(snapshot: &Snapshot) -> Result<(), String> {
    let path = cache_path();
    let _guard = lock(&path.with_extension("lock")).map_err(|e| util::os_error(&e, None))?;
    util::atomic_write(&path, pyjson::dumps_compact(&snapshot.to_dict()).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

fn prepared_raw() -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(paths::state_dir().join("latency-prepared.json")) else { return Map::new() };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(raw)) if py_eq_int(raw.get("schema"), SCHEMA) => raw,
        _ => Map::new(),
    }
}

pub(crate) fn prepared_keys() -> Map<String, Value> {
    match prepared_raw().remove("sources") {
        Some(Value::Object(sources)) => sources.into_iter().filter(|(_, v)| v.is_object()).collect(),
        _ => Map::new(),
    }
}

pub(crate) fn receiver_protocols() -> Map<String, Value> {
    match prepared_raw().remove("receivers") {
        Some(Value::Object(receivers)) => receivers.into_iter().filter(|(_, v)| v.is_boolean() || v.is_i64() || v.is_u64()).collect(),
        _ => Map::new(),
    }
}

fn local_probe() -> LatencyProbe {
    std::fs::read_to_string(paths::state_dir().join("latency-local.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|raw| LatencyProbe::parse(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn probe_for(fleet: &Fleet, source: &str, local: &str) -> Option<LatencyProbe> {
    if let Some(probe) = fleet.host_by_name(source).and_then(|n| n.latency_probe.clone()) {
        return Some(probe);
    }
    (source == local).then(local_probe)
}

fn same_public(value: Option<&Value>, probe: &LatencyProbe) -> bool {
    let Some(Value::Object(map)) = value else { return false };
    map.len() == 2
        && map.get("target_key").and_then(Value::as_str) == Some(probe.target_key.as_str())
        && map.get("jump_key").and_then(Value::as_str) == Some(probe.jump_key.as_str())
}

/// 不执行安装时只接受已有专用公钥；远端私钥与协议在启动时再核对。
pub(crate) fn source_ready(fleet: &Fleet, source: &str, local: &str) -> (bool, &'static str, String) {
    let source = node_name(fleet, source);
    if fleet.host_by_name(&source).is_some_and(maintenance) {
        return (false, "offline", "维护中".into());
    }
    let probe = match probe_for(fleet, &source, local) {
        Some(p) if !p.target_key.is_empty() && !p.jump_key.is_empty() => p,
        _ => return (false, "unauthorized", "尚未准备延迟探测密钥".into()),
    };
    if source == local {
        for (name, expected) in [("target", &probe.target_key), ("jump", &probe.jump_key)] {
            let private = latency_auth::key_dir().join(name);
            if !private.is_file() {
                return (false, "installing", format!("缺少本机探测私钥 {}", private.display()));
            }
            let observed = std::fs::read_to_string(latency_auth::key_dir().join(format!("{name}.pub")))
                .map_err(|e| e.to_string())
                .and_then(|t| latency_auth::public_key(&t, true));
            match observed {
                Err(_) => return (false, "installing", format!("无法核对本机探测公钥 {name}")),
                Ok(o) if o != *expected => return (false, "unauthorized", format!("本机探测公钥 {name} 与配置不一致")),
                Ok(_) => {}
            }
        }
    } else if !same_public(prepared_keys().get(&source), &probe) {
        return (false, "unauthorized", "源设备尚未完成探测准备".into());
    }
    (true, "normal", String::new())
}

/// 授权区块仍是旧协议的接收端。
pub(crate) fn outdated_receivers(fleet: &Fleet, local: &str) -> Vec<String> {
    if prepared_keys().is_empty() && probe_for(fleet, local, local).is_none() {
        return Vec::new();
    }
    let applied = receiver_protocols();
    registered_devices(fleet)
        .into_iter()
        .filter(|n| !maintenance(n) && !py_eq_int(applied.get(&n.name), PROTOCOL_VERSION))
        .map(|n| n.name.clone())
        .collect()
}

// ---- 状态 ----

pub(crate) fn failure_categories(snapshot: &Snapshot) -> Vec<(String, usize)> {
    let valid: BTreeSet<String> = snapshot.paths.iter().filter(|p| p.available).map(|p| p.id()).collect();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (key, result) in snapshot.index.iter().map(|(k, i)| (k, &snapshot.results[*i])) {
        if valid.contains(key) && !result.successful() && (result.status == "failed" || result.status == "unauthorized") {
            let category = if result.category.is_empty() { "other".to_string() } else { result.category.clone() };
            match counts.iter_mut().find(|(c, _)| *c == category) {
                Some(entry) => entry.1 += 1,
                None => counts.push((category, 1)),
            }
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

fn current_snapshot(topology: &Topology) -> Result<(Option<Cache>, Snapshot), String> {
    let mut cache = load_cache(topology.fleet);
    let previous = cache.as_mut().filter(|c| c.compatible).map(|c| {
        let stamp = c.snapshot.updated_at;
        std::mem::replace(&mut c.snapshot, empty_snapshot(stamp))
    });
    let snapshot = topology.merge_snapshot(previous, None)?;
    Ok((cache, snapshot))
}

/// 只保留缓存的更新时间（状态摘要只用到它）。
fn empty_snapshot(updated_at: f64) -> Snapshot {
    Snapshot {
        sources: Vec::new(),
        targets: Vec::new(),
        paths: Vec::new(),
        results: Vec::new(),
        index: HashMap::new(),
        config_digest: String::new(),
        started_at: 0.0,
        updated_at,
        scanning: BTreeSet::new(),
    }
}

/// 不做网络扫描的状态、源就绪度、缓存新鲜度和矩阵摘要。
fn status_data(fleet: &Fleet) -> Result<Value, String> {
    let topology = Topology::new(fleet);
    let local = topology.local.clone();
    let (cache, snapshot) = current_snapshot(&topology)?;
    let mut readiness = Map::new();
    for source in &snapshot.sources {
        let (ready, status, reason) = source_ready(fleet, source, &local);
        readiness.insert(source.clone(), json!({"ready": ready, "status": status, "reason": reason, "display": display_name(fleet, source, &local)}));
    }
    let mut rows = Vec::new();
    for source in &snapshot.sources {
        let mut cells = Map::new();
        for target in &snapshot.targets {
            cells.insert(target.clone(), snapshot.cell(source, target).to_dict());
        }
        rows.push(json!({"source": source, "display": display_name(fleet, source, &local), "cells": cells}));
    }
    let categories: Map<String, Value> = failure_categories(&snapshot).into_iter().map(|(k, v)| (k, json!(v))).collect();
    Ok(json!({
        "schema": SCHEMA, "protocol": PROTOCOL_VERSION, "config_digest": snapshot.config_digest,
        "sources": snapshot.sources, "targets": snapshot.targets,
        "target_labels": snapshot.targets.iter().map(|t| (t.clone(), json!(display_name(fleet, t, &local)))).collect::<Map<String, Value>>(),
        "readiness": readiness, "rows": rows,
        "paths": snapshot.total(), "completed": snapshot.completed(),
        "unavailable_paths": snapshot.paths.iter().filter(|p| !p.available).count(),
        "outdated_receivers": outdated_receivers(fleet, &local),
        "failure_categories": categories,
        "cache": match &cache {
            None => Value::Null,
            Some(c) => json!({"updated_at": c.snapshot.updated_at, "stale": c.stale, "compatible": c.compatible}),
        },
    }))
}

pub(crate) fn status_text(fleet: &Fleet) -> Result<String, String> {
    let data = status_data(fleet)?;
    let local = local_device_name(fleet);
    let mut lines = vec![format!("连接延迟协议 {} · 路径 {}/{}", data["protocol"], data["completed"], data["paths"])];
    match data.get("cache").filter(|c| !c.is_null()) {
        None => lines.push("缓存：无".into()),
        Some(cache) => lines.push(format!(
            "缓存：{}{}{}",
            local_minute(cache["updated_at"].as_f64().unwrap_or(0.0)),
            if cache["stale"] == true { " · 已过期" } else { "" },
            if cache["compatible"] == false { " · 配置已变化" } else { "" },
        )),
    }
    for source in data["sources"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let state = &data["readiness"][source];
        let status = state["status"].as_str().unwrap_or("");
        let detail = if state["ready"] == true {
            "已就绪".to_string()
        } else {
            format!("{} · {}", status_word(status).unwrap_or(status), state["reason"].as_str().unwrap_or(""))
        };
        lines.push(format!("{}：{detail}", state["display"].as_str().unwrap_or("")));
    }
    if let Some(categories) = data["failure_categories"].as_object().filter(|c| !c.is_empty()) {
        lines.push(format!("失败类别：{}", categories.iter().map(|(k, v)| format!("{} {v}", category_word(k))).collect::<Vec<_>>().join(" · ")));
    }
    if let Some(outdated) = data["outdated_receivers"].as_array().filter(|o| !o.is_empty()) {
        let names = outdated.iter().filter_map(Value::as_str).map(|n| display_name(fleet, n, &local)).collect::<Vec<_>>().join("、");
        lines.push(format!("接收端授权需更新：{names}。旧入口的冷启动包含远端程序启动时间，运行 hb latency prepare --all 重写授权"));
    }
    Ok(lines.join("\n"))
}

// ---- 最佳线路 ----

fn best_routes(fleet: &Fleet, source: &str, top: i64) -> Result<Vec<(String, Vec<(PathSpec, PathResult)>)>, String> {
    let topology = Topology::new(fleet);
    let (_, snapshot) = current_snapshot(&topology)?;
    let mut ranked = Vec::new();
    for target in &snapshot.targets {
        if target == source {
            continue;
        }
        let mut rows: Vec<(PathSpec, PathResult)> = snapshot
            .paths_for(source, target)
            .into_iter()
            .filter_map(|p| snapshot.get(&p.id()).filter(|r| r.successful() || r.stable()).map(|r| (p.clone(), r.clone())))
            .collect();
        rows.sort_by(|a, b| a.1.rank().partial_cmp(&b.1.rank()).unwrap_or(std::cmp::Ordering::Equal));
        rows.truncate(top.max(1) as usize);
        ranked.push((target.clone(), rows));
    }
    Ok(ranked)
}

fn best_command(fleet: &Fleet, source: Option<&str>, top: i64, as_json: bool) -> Result<i32, String> {
    let local = local_device_name(fleet);
    let source = source.map(|s| node_name(fleet, s)).unwrap_or_else(|| local.clone());
    let ranked = best_routes(fleet, &source, top)?;
    if as_json {
        let data: Map<String, Value> = ranked
            .iter()
            .map(|(target, rows)| {
                let items: Vec<Value> = rows
                    .iter()
                    .map(|(path, result)| json!({"path": path_dict(path), "label": path_label(fleet, path, &local), "result": result.to_dict()}))
                    .collect();
                (target.clone(), Value::Array(items))
            })
            .collect();
        println!("{}", pyjson::dumps_indent(&Value::Object(data), 2));
        return Ok(0);
    }
    println!("{} 发起 · 先比丢失率，再比 P95 中位数 + 抖动；“冷”表示还没有精测，只按冷启动排序", display_name(fleet, &source, &local));
    for (target, rows) in &ranked {
        println!("{}：{}", display_name(fleet, target, &local), if rows.is_empty() { "没有成功的路径" } else { "" });
        for (index, (path, result)) in rows.iter().enumerate() {
            let detail = if result.rounds.is_empty() {
                format!("冷启动 {:.0}ms", result.cold_start_ms.filter(|v| *v != 0.0).unwrap_or(0.0))
            } else {
                result.stability_label()
            };
            println!("  {}. {} · {} · {detail}", index + 1, path_label(fleet, path, &local), result.metric_label());
        }
    }
    Ok(0)
}

// ---- 容器 ----

fn containers_command(fleet: &Fleet, name: Option<&str>, probe: bool, as_json: bool) -> i32 {
    let boxes: Vec<&Node> = match name {
        Some(name) => {
            let Some(node) = fleet.host_by_name(name) else {
                eprintln!("hb latency：舰队中没有设备 {name}");
                return 2;
            };
            if node.raw.get("container").is_some_and(config::truthy) { vec![node] } else { container_probe::containers_of(fleet, &node.name) }
        }
        None => fleet.hosts().filter(|n| n.raw.get("parent").is_some_and(config::truthy) && n.raw.get("container").is_some_and(config::truthy)).collect(),
    };
    if boxes.is_empty() {
        eprintln!("没有登记的容器");
        return 1;
    }
    let local = local_device_name(fleet);
    let me = config::load_node().name;
    let state = State::load();
    if probe {
        let items: Vec<(&Node, crate::mountroutes::Candidate)> = boxes
            .iter()
            .flat_map(|b| {
                container_probe::candidates(fleet, b, &me, &state).into_iter().map(move |(selection, label)| (*b, crate::mountroutes::Candidate { selection, label }))
            })
            .collect();
        let results = container_probe::probe_many(fleet, &items, &mut |result| {
            if !as_json {
                println!("{}  {} {} · {}", display_name(fleet, result.container(), &local), pad(result.spec(), 22), result.label(), container_probe::summary(result));
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
        });
        if as_json {
            println!("{}", pyjson::dumps_indent(&Value::Array(results.iter().map(|r| r.to_dict()).collect()), 2));
        }
        return if results.iter().any(|r| r.successful()) { 0 } else { 1 };
    }
    let cached = container_probe::load_results(fleet);
    let mut rows = Vec::new();
    for b in &boxes {
        for (selection, label) in container_probe::candidates(fleet, b, &me, &state) {
            let key = container_probe::result_key(&b.name, &selection.spec());
            let result = cached.iter().find(|(k, _)| *k == key).map(|(_, r)| r);
            rows.push((b, selection.spec(), label, result));
        }
    }
    if as_json {
        let items: Vec<Value> = rows
            .iter()
            .map(|(b, spec, label, result)| json!({"container": b.name, "spec": spec, "label": label, "result": result.map(|r| r.to_dict()).unwrap_or(Value::Null)}))
            .collect();
        println!("{}", pyjson::dumps_indent(&Value::Array(items), 2));
        return 0;
    }
    for (b, spec, label, result) in rows {
        let text = result.map(container_probe::summary).unwrap_or_else(|| "未测（加 --probe 测量）".into());
        println!("{}  {} {label} · {text}", display_name(fleet, &b.name, &local), pad(&spec, 22));
    }
    0
}

// ---- 扫描 ----

pub(crate) fn remote_hf(args: &[&str]) -> String {
    let mut argv = vec!["sh", "-c", REMOTE_HF, "hf"];
    argv.extend_from_slice(args);
    argv.iter().map(|a| crate::work::shell_quote(a)).collect::<Vec<_>>().join(" ")
}

type Progress<'p> = &'p (dyn Fn(&str) + Sync);

struct Scanner<'a> {
    fleet: &'a Fleet,
    local: String,
    policy: Result<Option<Policy>, String>,
    detailed: bool,
    snapshot: Mutex<Snapshot>,
    paths: Vec<PathSpec>,
    on_source: &'a (dyn Fn(&str, &str, &str) + Sync),
    /// 看板的 Esc 中断；命令行扫描为空。
    cancel: Option<&'a Cancel>,
    /// 看板逐条接收结果；命令行扫描为空。
    on_result: Option<&'a (dyn Fn(&PathResult) + Sync)>,
}

/// 看板扫描的中断开关：停止尚未开始的路径，结束正在运行的远端工作器。
#[derive(Default)]
pub(crate) struct Cancel {
    flag: std::sync::atomic::AtomicBool,
    pids: Mutex<Vec<u32>>,
}

impl Cancel {
    pub(crate) fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        for pid in self.pids.lock().unwrap().iter() {
            unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) };
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Scanner<'_> {
    fn record(&self, mut result: PathResult) -> Result<(), String> {
        if self.detailed && !result.detailed && result.status != "unmeasured" && result.status != "offline" {
            // 远端工作器可能是不认识 detailed 字段的旧版本，由控制端按本次扫描方式标记。
            result.detailed = true;
        }
        let copy = self.on_result.map(|_| result.clone());
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.with_result(result);
            save_cache(&snapshot)?;
        }
        if let (Some(f), Some(result)) = (self.on_result, copy) {
            f(&result);
        }
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(Cancel::is_set)
    }

    /// 在本机最多并行四条路径，逐条记录结果。
    fn probe_local(&self, paths: &[PathSpec]) -> Result<(), String> {
        let items: Vec<&PathSpec> = paths.iter().filter(|p| p.available).collect();
        let queue = Mutex::new(items.into_iter());
        let policy = self.policy.as_ref().ok().and_then(|p| p.as_ref());
        let errors = Mutex::new(Vec::<String>::new());
        let workers = worker::MAX_PATHS.min(paths.len().max(1));
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let Some(path) = queue.lock().unwrap().next() else { return };
                        if self.cancelled() {
                            if let Err(e) = self.record(PathResult::simple(path, "unmeasured", "扫描已中断")) {
                                errors.lock().unwrap().push(e);
                            }
                            continue;
                        }
                        let measured = match worker::path_argv(self.fleet, path, policy) {
                            Ok(argv) => worker::measure(&argv, self.detailed, if path.jump.is_empty() { worker::LIGHT_TIMEOUT } else { worker::JUMP_TIMEOUT }),
                            Err(e) => {
                                let d = ssh_diag::summarize("", false, None, "", &e);
                                worker::Measured { status: "failed".into(), error: d.reason, category: d.category, updated_at: now(), ..Default::default() }
                            }
                        };
                        if let Err(e) = self.record(PathResult::from_measured(measured, path)) {
                            errors.lock().unwrap().push(e);
                        }
                    }
                });
            }
        });
        match errors.into_inner().unwrap().into_iter().next() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 启动一次远端管理连接，等工作器 ready 后只消费 NDJSON。
    fn remote_worker(&self, source: &str, paths: &[PathSpec]) -> Result<(), String> {
        let request = json!({
            "schema": SCHEMA, "protocol": PROTOCOL_VERSION, "fleet": Value::Object(self.fleet.raw.clone()),
            "paths": paths.iter().map(path_dict).collect::<Vec<_>>(), "detailed": self.detailed,
        });
        let command = remote_hf(&["latency-worker", "--source", source]);
        let policy = self.policy.clone()?;
        let argv = routes::remote_argv(self.fleet, source, &command, &State::load(), policy.as_ref(), &mut BTreeSet::new(), &BTreeSet::new())?;
        let mut child = {
            use std::os::unix::process::CommandExt;
            Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .map_err(|e| util::os_error(&e, Some(std::path::Path::new(&argv[0]))))?
        };
        if let Some(cancel) = self.cancel {
            cancel.pids.lock().unwrap().push(child.id());
            if cancel.is_set() {
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            }
        }
        let result = (|| -> Result<(), String> {
            let mut stdin = child.stdin.take().unwrap();
            stdin
                .write_all(format!("{}\n", pyjson::dumps_compact(&request)).as_bytes())
                .and_then(|_| stdin.flush())
                .map_err(|e| util::os_error(&e, None))?;
            let stdout = BufReader::new(child.stdout.take().unwrap());
            let mut ready = false;
            for line in stdout.lines() {
                if self.cancelled() {
                    break;
                }
                let Ok(line) = line else { break };
                let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                match event.get("type").and_then(Value::as_str) {
                    Some("ready") => {
                        if !py_eq_int(event.get("schema"), SCHEMA) || !py_eq_int(event.get("protocol"), PROTOCOL_VERSION) {
                            return Err("源设备延迟协议版本不兼容".into());
                        }
                        ready = true;
                        (self.on_source)(source, "scanning", "");
                    }
                    Some("result") => {
                        let result = PathResult::from_dict(event.get("result").unwrap_or(&Value::Null))?;
                        self.record(result)?;
                    }
                    Some("error") => {
                        let message = event.get("error").filter(|v| config::truthy(v)).map(py_str).unwrap_or_else(|| "远端工作器失败".into());
                        return Err(message);
                    }
                    _ => {}
                }
            }
            drop(stdin);
            if self.cancelled() {
                return Ok(());
            }
            let status = child.wait().map_err(|e| util::os_error(&e, None))?;
            if !status.success() {
                return Err(process_error(&mut child));
            }
            if !ready {
                let detail = process_error(&mut child);
                return Err(if detail.is_empty() { "源设备工作器没有就绪".into() } else { detail });
            }
            Ok(())
        })();
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(cancel) = self.cancel {
            cancel.pids.lock().unwrap().retain(|p| *p != child.id());
        }
        result
    }

    fn scan_source(&self, source: &str, paths: &[PathSpec]) -> Result<(), String> {
        let (ready, status, reason) = source_ready(self.fleet, source, &self.local);
        if self.cancelled() {
            return Ok(());
        }
        if !ready {
            for path in paths {
                self.record(PathResult::simple(path, status, &reason))?;
            }
            (self.on_source)(source, status, &reason);
            return Ok(());
        }
        (self.on_source)(source, "scanning", "");
        let outcome = if source == self.local { self.probe_local(paths) } else { self.remote_worker(source, paths) };
        match outcome {
            Ok(()) => {
                if !self.cancelled() {
                    (self.on_source)(source, "normal", "")
                }
            }
            Err(e) => {
                let detail = if e.is_empty() { "源设备扫描失败".to_string() } else { e };
                for path in paths {
                    let successful = self.snapshot.lock().unwrap().get(&path.id()).is_some_and(PathResult::successful);
                    if !successful {
                        self.record(PathResult::simple(path, "offline", &detail))?;
                    }
                }
                (self.on_source)(source, "offline", &detail);
            }
        }
        Ok(())
    }

    /// 最多两台源并行，每台最多四路径；失败只影响当前来源。
    fn run(self) -> Result<Snapshot, String> {
        let mut grouped: Vec<(String, Vec<PathSpec>)> = Vec::new();
        for path in self.paths.iter().filter(|p| p.available) {
            match grouped.iter_mut().find(|(s, _)| *s == path.source) {
                Some(entry) => entry.1.push(path.clone()),
                None => grouped.push((path.source.clone(), vec![path.clone()])),
            }
        }
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.scanning = grouped.iter().map(|(s, _)| s.clone()).collect();
            save_cache(&snapshot)?;
        }
        let queue = Mutex::new(grouped.iter());
        let failure = Mutex::new(None::<String>);
        std::thread::scope(|scope| {
            for _ in 0..MAX_SOURCES {
                scope.spawn(|| {
                    loop {
                        let Some((source, paths)) = queue.lock().unwrap().next() else { return };
                        let outcome = self.scan_source(source, paths);
                        let mut snapshot = self.snapshot.lock().unwrap();
                        snapshot.scanning.remove(source);
                        let saved = save_cache(&snapshot);
                        let mut first = failure.lock().unwrap();
                        if first.is_none() {
                            *first = outcome.err().or(saved.err());
                        }
                    }
                });
            }
        });
        let mut snapshot = self.snapshot.into_inner().unwrap();
        snapshot.scanning.clear();
        save_cache(&snapshot)?;
        match failure.into_inner().unwrap() {
            Some(e) => Err(e),
            None => Ok(snapshot),
        }
    }
}

/// 只提取有限的 SSH 错误尾部，避免把完整管理连接日志写入看板。
fn process_error(child: &mut std::process::Child) -> String {
    let Some(mut stderr) = child.stderr.take() else { return String::new() };
    let mut buffer = Vec::new();
    let _ = (&mut stderr).take(8192 * 4).read_to_end(&mut buffer);
    let text: String = String::from_utf8_lossy(&buffer).chars().take(8192).collect();
    if text.trim().is_empty() { String::new() } else { ssh_diag::summarize(&text, false, None, "", "").reason }
}

fn scan(fleet: &Fleet, sources: &[String], detailed: bool, on_source: &(dyn Fn(&str, &str, &str) + Sync)) -> Result<Snapshot, String> {
    let topology = Topology::new(fleet);
    let names: Vec<String> = sources.iter().map(|s| node_name(fleet, s)).collect();
    let previous = load_cache(fleet).filter(|c| c.compatible).map(|c| c.snapshot);
    let snapshot = topology.merge_snapshot(previous, Some(&names))?;
    let scanner = Scanner {
        fleet,
        local: topology.local.clone(),
        policy: topology.policy(),
        detailed,
        paths: snapshot.paths.clone(),
        snapshot: Mutex::new(snapshot),
        on_source,
        cancel: None,
        on_result: None,
    };
    scanner.run()
}

/// 看板的扫描：只扫所选路径，逐条回调结果，可中断。
pub(crate) fn board_scan(
    fleet: &Fleet,
    sources: &[String],
    paths: Option<&[String]>,
    detailed: bool,
    cancel: &Cancel,
    on_result: &(dyn Fn(&PathResult) + Sync),
    on_source: &(dyn Fn(&str, &str, &str) + Sync),
) -> Result<Snapshot, String> {
    let topology = Topology::new(fleet);
    let previous = load_cache(fleet).filter(|c| c.compatible).map(|c| c.snapshot);
    let snapshot = topology.merge_snapshot(previous, Some(sources))?;
    let selected: Vec<PathSpec> = snapshot.paths.iter().filter(|p| paths.is_none_or(|ids| ids.contains(&p.id()))).cloned().collect();
    let scanner = Scanner {
        fleet,
        local: topology.local.clone(),
        policy: topology.policy(),
        detailed,
        paths: selected,
        snapshot: Mutex::new(snapshot),
        on_source,
        cancel: Some(cancel),
        on_result: Some(on_result),
    };
    scanner.run()
}

/// 准备流程的纯文字确认页。
pub(crate) fn prepare_plan(fleet: &Fleet, sources: &[String]) -> Vec<String> {
    let local = local_device_name(fleet);
    let mut lines = Vec::new();
    for source in sources {
        let node = fleet.host_by_name(source);
        if node.is_none() && *source != local {
            lines.push(format!("{source}：不是已登记设备，跳过"));
            continue;
        }
        let label = display_name(fleet, source, &local);
        if node.is_some_and(maintenance) {
            lines.push(format!("{label}：维护中，本次跳过"));
            continue;
        }
        let (ready, _, _) = source_ready(fleet, source, &local);
        let state = if ready { "已就绪，核对并补齐授权" } else { "检查 uv/hb 与协议并生成或复用两把 Ed25519 专用密钥" };
        lines.push(format!("{label}：{state}"));
    }
    lines.push("目标设备：更新独立 authorized_keys 区块，只允许延迟协议".into());
    lines.push("跳板设备：为每把跳板密钥写入精确 permitopen，不授予普通 shell".into());
    lines.push("配置仓库：只写入成功源设备的 target_key 与 jump_key 公钥".into());
    lines.push("离线容错：离线或维护中的设备将跳过，不会阻断其余在线设备就绪".into());
    lines
}

fn scan_command(fleet: &Fleet, sources: Vec<String>, detail: bool, rounds: i64, interval: f64, as_json: bool, prepare: Option<&prep::Context>) -> Result<i32, String> {
    let local = local_device_name(fleet);
    let print_line = |line: &str| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    let progress: Progress = if as_json { &|_: &str| {} } else { &print_line };
    let rounds = if detail { rounds.max(1) } else { 1 };
    let on_source = |source: &str, status: &str, reason: &str| {
        let suffix = if reason.is_empty() { String::new() } else { format!(" · {reason}") };
        progress(&format!("{}：{status}{suffix}", display_name(fleet, source, &local)));
    };
    let mut last = None;
    for index in 0..rounds {
        if index > 0 {
            progress(&format!("等待 {} 秒后开始第 {}/{rounds} 轮", py_g(interval), index + 1));
            std::thread::sleep(std::time::Duration::from_secs_f64(if interval > 0.0 && interval.is_finite() { interval } else { 0.0 }));
        }
        let mode = if detail { "精测" } else { "轻扫" };
        let round = if rounds > 1 { format!("（第 {}/{rounds} 轮）", index + 1) } else { String::new() };
        let names = sources.iter().map(|s| display_name(fleet, s, &local)).collect::<Vec<_>>().join(", ");
        progress(&format!("开始{mode}{round} {names}"));
        if let Some(context) = prepare.filter(|_| index == 0) {
            // scan(prepare_it=True)：先准备，再用重新读取的配置扫描本轮。
            let outcome = prep::prepare(fleet, &sources, context, progress);
            let reloaded = config::load_fleet()?;
            if outcome.succeeded_sources.is_empty() || outcome.succeeded_targets.is_empty() {
                return Err(if outcome.lines.is_empty() { "延迟探测准备失败".into() } else { outcome.summary(&reloaded) });
            }
            if outcome.partial() {
                progress(&format!("部分设备跳过，将继续扫描已就绪设备：{}", outcome.summary(&reloaded)));
            }
            last = Some(scan(&reloaded, &sources, detail, &on_source)?);
            continue;
        }
        last = Some(scan(fleet, &sources, detail, &on_source)?);
    }
    if as_json {
        println!("{}", pyjson::dumps_indent(&last.unwrap().to_dict(), 2));
    } else {
        let refreshed = config::load_fleet()?;
        println!("{}", status_text(&refreshed)?);
    }
    Ok(0)
}

// ---- 参数解析（子命令、互斥组与类型转换报错）----

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Flag,
    Text,
    Int,
    Float,
}

struct Opt {
    flag: &'static str,
    kind: Kind,
}

struct Sub {
    prog: &'static str,
    usage: &'static str,
    help: &'static str,
    opts: &'static [Opt],
    positional: Option<&'static str>,
    /// 必选的互斥组（--source | --all）。
    group: bool,
}

const fn arg(flag: &'static str, kind: Kind) -> Opt {
    Opt { flag, kind }
}

const LATENCY_USAGE: &str = "usage: hb latency [-h] <操作> ...";
const LATENCY_HELP: &str = "usage: hb latency [-h] <操作> ...

positional arguments:
  <操作>
    status      查看矩阵缓存与探测就绪状态
    prepare     一键为源设备与接收端安装延迟探测授权
    scan        扫描一台源设备或全矩阵
    best        按稳定性和延迟列出每个目标该走的线路
    revoke      撤销一台或全部源设备的探测授权和私钥
    containers  查看或测量容器的实际访问时间（到宿主机 + 进容器）

options:
  -h, --help    show this help message and exit
";
const ACTIONS: [&str; 6] = ["status", "prepare", "scan", "best", "revoke", "containers"];

const STATUS: Sub = Sub {
    prog: "hb latency status",
    usage: "usage: hb latency status [-h] [--json]",
    help: "usage: hb latency status [-h] [--json]

options:
  -h, --help  show this help message and exit
  --json
",
    opts: &[arg("--json", Kind::Flag)],
    positional: None,
    group: false,
};

const SCAN: Sub = Sub {
    prog: "hb latency scan",
    usage: "usage: hb latency scan [-h] (--source 名称 | --all) [--prepare] [--detail]
                       [--rounds N] [--interval 秒] [--json]",
    help: "usage: hb latency scan [-h] (--source 名称 | --all) [--prepare] [--detail]
                       [--rounds N] [--interval 秒] [--json]

options:
  -h, --help    show this help message and exit
  --source 名称
  --all
  --prepare     确认安装和更新专用密钥与授权
  --detail      精测交互往返 P50/P95、抖动、丢失和吞吐，并累积为稳定性样本
  --rounds N    精测轮数（配合 --detail）
  --interval 秒  两轮之间的间隔
  --json
",
    opts: &[
        arg("--source", Kind::Text),
        arg("--all", Kind::Flag),
        arg("--prepare", Kind::Flag),
        arg("--detail", Kind::Flag),
        arg("--rounds", Kind::Int),
        arg("--interval", Kind::Float),
        arg("--json", Kind::Flag),
    ],
    positional: None,
    group: true,
};

const PREPARE: Sub = Sub {
    prog: "hb latency prepare",
    usage: "usage: hb latency prepare [-h] (--source 名称 | --all) [--json]",
    help: "usage: hb latency prepare [-h] (--source 名称 | --all) [--json]

options:
  -h, --help   show this help message and exit
  --source 名称
  --all
  --json
",
    opts: &[arg("--source", Kind::Text), arg("--all", Kind::Flag), arg("--json", Kind::Flag)],
    positional: None,
    group: true,
};

const REVOKE: Sub = Sub {
    prog: "hb latency revoke",
    usage: "usage: hb latency revoke [-h] [--all] [--json] [name]",
    help: "usage: hb latency revoke [-h] [--all] [--json] [name]

positional arguments:
  name

options:
  -h, --help  show this help message and exit
  --all
  --json
",
    opts: &[arg("--all", Kind::Flag), arg("--json", Kind::Flag)],
    positional: Some("name"),
    group: false,
};

const BEST: Sub = Sub {
    prog: "hb latency best",
    usage: "usage: hb latency best [-h] [--source 名称] [--top N] [--json]",
    help: "usage: hb latency best [-h] [--source 名称] [--top N] [--json]

options:
  -h, --help   show this help message and exit
  --source 名称  发起设备，默认本机
  --top N      每个目标列出前 N 条
  --json
",
    opts: &[arg("--source", Kind::Text), arg("--top", Kind::Int), arg("--json", Kind::Flag)],
    positional: None,
    group: false,
};

const CONTAINERS: Sub = Sub {
    prog: "hb latency containers",
    usage: "usage: hb latency containers [-h] [--probe] [--json] [name]",
    help: "usage: hb latency containers [-h] [--probe] [--json] [name]

positional arguments:
  name        宿主机或容器；省略时列出全部容器

options:
  -h, --help  show this help message and exit
  --probe     逐条测量候选线路（只从本机发起）
  --json
",
    opts: &[arg("--probe", Kind::Flag), arg("--json", Kind::Flag)],
    positional: Some("name"),
    group: false,
};

#[derive(Default)]
struct Parsed {
    values: HashMap<&'static str, String>,
    flags: BTreeSet<&'static str>,
    ints: HashMap<&'static str, i64>,
    floats: HashMap<&'static str, f64>,
    positional: Option<String>,
}

enum Stop {
    Exit(i32),
}

/// 视为负数（而不是选项）的写法。
fn negative_number(word: &str) -> bool {
    let rest = &word[1..];
    !rest.is_empty()
        && (rest.chars().all(|c| c.is_ascii_digit())
            || rest.split_once('.').is_some_and(|(a, b)| a.chars().all(|c| c.is_ascii_digit()) && !b.is_empty() && b.chars().all(|c| c.is_ascii_digit())))
}

/// 解析十进制整数，允许首尾空白、正负号与数字间的单个下划线。
fn py_int(text: &str) -> Option<i64> {
    let t = text.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    t.replace('_', "").parse().ok()
}

impl Sub {
    fn fail(&self, message: &str) -> Stop {
        eprintln!("{}\n{}: error: {message}", self.usage, self.prog);
        Stop::Exit(2)
    }

    fn parse(&self, argv: &[String], unknown: &mut Vec<String>) -> Result<Parsed, Stop> {
        let mut parsed = Parsed::default();
        let mut seen_group: Option<&'static str> = None;
        let mut only_positional = false;
        let mut i = 0;
        while i < argv.len() {
            let word = &argv[i];
            i += 1;
            if !only_positional && word == "--" {
                only_positional = true;
                continue;
            }
            let optional = !only_positional && word.starts_with('-') && word.len() > 1 && !negative_number(word);
            if !optional {
                if self.positional.is_some() && parsed.positional.is_none() {
                    parsed.positional = Some(word.clone());
                } else {
                    if only_positional && !unknown.iter().any(|w| w == "--") {
                        unknown.push("--".into());
                    }
                    unknown.push(word.clone());
                }
                continue;
            }
            if word == "-h" || word == "--help" {
                print!("{}", self.help);
                return Err(Stop::Exit(0));
            }
            let (name, inline) = match word.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
                _ => (word.as_str(), None),
            };
            let found = match self.opts.iter().find(|o| o.flag == name) {
                Some(o) => Some(o),
                None if name.starts_with("--") => {
                    let mut matches: Vec<&Opt> = self.opts.iter().filter(|o| o.flag.starts_with(name)).collect();
                    let help = "--help".starts_with(name);
                    if matches.len() + usize::from(help) > 1 {
                        let mut names: Vec<&str> = Vec::new();
                        if help {
                            names.push("--help");
                        }
                        names.extend(matches.iter().map(|o| o.flag));
                        return Err(self.fail(&format!("ambiguous option: {name} could match {}", names.join(", "))));
                    }
                    if help {
                        print!("{}", self.help);
                        return Err(Stop::Exit(0));
                    }
                    matches.pop()
                }
                None => None,
            };
            let Some(option) = found else {
                unknown.push(word.clone());
                continue;
            };
            if self.group && (option.flag == "--source" || option.flag == "--all") {
                if let Some(other) = seen_group.filter(|o| *o != option.flag) {
                    return Err(self.fail(&format!("argument {}: not allowed with argument {other}", option.flag)));
                }
                seen_group = Some(option.flag);
            }
            if option.kind == Kind::Flag {
                if let Some(value) = inline {
                    return Err(self.fail(&format!("argument {}: ignored explicit argument '{value}'", option.flag)));
                }
                parsed.flags.insert(option.flag);
                continue;
            }
            let value = match inline {
                Some(v) => v,
                None if i < argv.len() && !(argv[i].starts_with('-') && argv[i].len() > 1 && !negative_number(&argv[i])) && argv[i] != "--" => {
                    i += 1;
                    argv[i - 1].clone()
                }
                None => return Err(self.fail(&format!("argument {}: expected one argument", option.flag))),
            };
            match option.kind {
                Kind::Int => match py_int(&value) {
                    Some(n) => {
                        parsed.ints.insert(option.flag, n);
                    }
                    None => return Err(self.fail(&format!("argument {}: invalid int value: '{value}'", option.flag))),
                },
                Kind::Float => match value.trim().replace('_', "").parse::<f64>() {
                    Ok(n) => {
                        parsed.floats.insert(option.flag, n);
                    }
                    Err(_) => return Err(self.fail(&format!("argument {}: invalid float value: '{value}'", option.flag))),
                },
                _ => {
                    parsed.values.insert(option.flag, value);
                }
            }
        }
        if self.group && seen_group.is_none() {
            return Err(self.fail("one of the arguments --source --all is required"));
        }
        Ok(parsed)
    }
}

/// 准备流程开始前的核对：fleet.toml 写法超出 tomlkit.rs 的改写范围时返回报错；远端工具只读预检，缺 hb 时在流程中安装。
/// prepare 先查源设备，只有源密钥阶段可能成功时才查接收端。
pub(crate) fn prepare_context(fleet: &Fleet, sources: &[String], with_sources: bool) -> Result<prep::Context, String> {
    let chosen = prep::selected(fleet, sources);
    let context = prep::Context::new();
    prep::keys_check(&chosen)?;
    if chosen.is_empty() {
        return Ok(context);
    }
    if with_sources {
        let devices = prep::source_tool_devices(fleet, &chosen);
        context.precheck(fleet, &devices);
        if !prep::sources_viable(fleet, &chosen, &context) {
            return Ok(context);
        }
    }
    let remaining: Vec<String> = prep::target_tool_devices(fleet).into_iter().filter(|d| !(with_sources && prep::source_tool_devices(fleet, &chosen).contains(d))).collect();
    context.precheck(fleet, &remaining);
    Ok(context)
}

/// `hb latency prepare` 与 `hb latency revoke`（dispatch 的对应分支）。
fn prepare_command(fleet: &Fleet, action: &str, parsed: &Parsed) -> i32 {
    let local = local_device_name(fleet);
    let as_json = parsed.flags.contains("--json");
    let every = parsed.flags.contains("--all");
    let sources = if action == "prepare" {
        let sources = if every { source_devices(fleet, &local) } else { vec![node_name(fleet, parsed.values.get("--source").map(String::as_str).unwrap_or(""))] };
        if let Some(name) = parsed.values.get("--source").filter(|n| fleet.host_by_name(n).is_none() && **n != local) {
            config::release_warnings(true);
            eprintln!("hb latency：舰队中没有设备 {name}");
            return 2;
        }
        sources
    } else {
        if parsed.positional.is_some() == every {
            config::release_warnings(true);
            eprintln!("用法：hb latency revoke <名称> 或 hb latency revoke --all");
            return 2;
        }
        if every { source_devices(fleet, &local) } else { vec![parsed.positional.clone().unwrap_or_default()] }
    };
    config::release_warnings(true);
    let context = match prepare_context(fleet, &sources, action == "prepare") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let print_line = |line: &str| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    let sink: &(dyn Fn(&str) + Sync) = if as_json { &|_: &str| {} } else { &print_line };
    if action == "revoke" {
        let outcome = match prep::revoke(fleet, &sources, &context, sink) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("hb: {e}");
                return 1;
            }
        };
        if as_json {
            println!("{}", pyjson::dumps_indent(&json!({"ok": outcome.ok, "lines": outcome.lines}), 2));
        }
        return if outcome.ok { 0 } else { 1 };
    }
    let outcome = prep::prepare(fleet, &sources, &context, sink);
    let refreshed = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    if as_json {
        println!("{}", pyjson::dumps_indent(&outcome.to_json(&refreshed), 2));
    } else {
        println!("{}", outcome.summary(&refreshed));
    }
    if outcome.ok { 0 } else { 1 }
}

fn fleet_or_exit() -> Result<Fleet, i32> {
    config::load_fleet().map_err(|e| {
        eprintln!("hb: {e}");
        1
    })
}

fn finish(result: Result<i32, String>) -> i32 {
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let argv: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut unknown: Vec<String> = Vec::new();
    let mut position = None;
    for (i, word) in argv.iter().enumerate() {
        if word == "-h" || word == "--help" {
            print!("{LATENCY_HELP}");
            return 0;
        }
        if word.starts_with('-') && word.len() > 1 {
            unknown.push(word.clone());
            continue;
        }
        position = Some(i);
        break;
    }
    let Some(position) = position else {
        eprintln!("{LATENCY_USAGE}\nhb latency: error: the following arguments are required: <操作>");
        return 2;
    };
    let action = argv[position].as_str();
    if !ACTIONS.contains(&action) {
        let choices = ACTIONS.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
        eprintln!("{LATENCY_USAGE}\nhb latency: error: argument <操作>: invalid choice: '{action}' (choose from {choices})");
        return 2;
    }
    let sub = match action {
        "status" => &STATUS,
        "scan" => &SCAN,
        "best" => &BEST,
        "prepare" => &PREPARE,
        "revoke" => &REVOKE,
        _ => &CONTAINERS,
    };
    let parsed = match sub.parse(&argv[position + 1..], &mut unknown) {
        Ok(p) => p,
        Err(Stop::Exit(code)) => return code,
    };
    if !unknown.is_empty() {
        eprintln!("{}\nhb: error: unrecognized arguments: {}", crate::args::ROOT_USAGE, unknown.join(" "));
        return 2;
    }
    let as_json = parsed.flags.contains("--json");
    // prepare、revoke 与 scan --prepare：先暂存配置警告，核对参数后再输出。
    let preparing = matches!(action, "prepare" | "revoke") || (action == "scan" && parsed.flags.contains("--prepare"));
    if preparing {
        config::hold_warnings();
    }
    let fleet = match fleet_or_exit() {
        Ok(f) => f,
        Err(code) => {
            config::release_warnings(true);
            return code;
        }
    };
    if matches!(action, "prepare" | "revoke") {
        return prepare_command(&fleet, action, &parsed);
    }
    match action {
        "status" => finish((|| {
            if as_json {
                println!("{}", pyjson::dumps_indent(&status_data(&fleet)?, 2));
            } else {
                println!("{}", status_text(&fleet)?);
            }
            Ok(0)
        })()),
        "best" => finish(best_command(&fleet, parsed.values.get("--source").map(String::as_str), parsed.ints.get("--top").copied().unwrap_or(3), as_json)),
        "containers" => containers_command(&fleet, parsed.positional.as_deref(), parsed.flags.contains("--probe"), as_json),
        _ => {
            let local = local_device_name(&fleet);
            let sources = match parsed.values.get("--source") {
                Some(name) => {
                    if fleet.host_by_name(name).is_none() && *name != local {
                        config::release_warnings(true);
                        eprintln!("hb latency：舰队中没有设备 {name}");
                        return 2;
                    }
                    vec![node_name(&fleet, name)]
                }
                None => source_devices(&fleet, &local),
            };
            let rounds = parsed.ints.get("--rounds").copied().unwrap_or(1);
            let interval = parsed.floats.get("--interval").copied().unwrap_or(300.0);
            config::release_warnings(true);
            let context = if preparing {
                match prepare_context(&fleet, &sources, true) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("hb: {e}");
                        return 1;
                    }
                }
            } else {
                None
            };
            finish(scan_command(&fleet, sources, parsed.flags.contains("--detail"), rounds, interval, as_json, context.as_ref()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_formatting() {
        assert_eq!(py_g(300.0), "300");
        assert_eq!(py_g(0.5), "0.5");
        assert_eq!(py_g(1e6), "1e+06");
        assert_eq!(py_g(123456.0), "123456");
        assert_eq!(py_g(0.0001), "0.0001");
        assert_eq!(py_g(0.00001), "1e-05");
        assert_eq!(py_g(2.5e-7), "2.5e-07");
        assert_eq!(round1(0.25), 0.2);
        assert_eq!(round1(8.333333), 8.3);
        assert_eq!(py_int(" +1_0 "), Some(10));
        assert_eq!(py_int("1.5"), None);
        assert!(negative_number("-1") && negative_number("-.5") && !negative_number("-x") && !negative_number("-"));
        assert_eq!(pad("ab", 4), "ab  ");
    }

    #[test]
    fn rank_prefers_stability() {
        let stable = PathResult { rounds: vec![[Some(1.0), Some(10.0), Some(20.0), Some(2.0), Some(0.0)]], status: "failed".into(), ..Default::default() };
        let cold = PathResult { status: "normal".into(), cold_start_ms: Some(5.0), ..Default::default() };
        assert!(stable.rank() < cold.rank());
        assert_eq!(stable.metric_label(), "20ms");
        assert_eq!(cold.metric_label(), "冷0.0s");
        assert_eq!(stable.stability_label(), "1/1轮成功 · 丢失 0.0% · P95中位 20ms · 抖动 2ms");
    }
}
