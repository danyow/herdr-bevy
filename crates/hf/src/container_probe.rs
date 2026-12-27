//! 容器的实际访问时间。
//! 测量（[`probe`]、[`probe_many`]）先只连宿主机取冷启动，再完整连进容器，两者之差即进容器的开销；
//! 结果写入 state/latency-containers.json（[`save_result`]，格式不变），供看板与守护进程复用。

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet, Node};
use crate::mountroutes::{self, Candidate};
use crate::routes::{self, Route, State};
use crate::sshconfig::Selection;
use crate::{connections, paths, route_probe, ssh_diag};

const SCHEMA: i64 = 1;

/// 一条线路进容器的分段结果；缺省值表示未测或该段失败。
#[derive(Clone, Debug)]
pub struct ContainerResult {
    pub(crate) container: String,
    pub(crate) spec: String,
    pub(crate) label: String,
    pub(crate) host_cold_ms: Option<f64>,
    pub(crate) total_cold_ms: Option<f64>,
    pub(crate) p50_ms: Option<f64>,
    pub(crate) p95_ms: Option<f64>,
    pub(crate) p99_ms: Option<f64>,
    pub(crate) jitter_ms: Option<f64>,
    pub(crate) retransmits: Value,
    pub(crate) throughput_kbps: Option<f64>,
    pub(crate) error: String,
    pub(crate) category: String,
    pub(crate) host_error: String,
    pub(crate) updated_at: f64,
    pub(crate) via_host: bool,
}

fn number(raw: &Map<String, Value>, name: &str) -> Option<f64> {
    raw.get(name).and_then(|v| if v.is_number() { v.as_f64() } else { None })
}

fn text_or(raw: &Map<String, Value>, name: &str) -> String {
    match raw.get(name) {
        Some(v) if config::truthy(v) => crate::latency::py_str(v),
        _ => String::new(),
    }
}

fn opt(value: Option<f64>) -> Value {
    value.map(|v| json!(v)).unwrap_or(Value::Null)
}

impl ContainerResult {
    pub(crate) fn from_dict(raw: &Value) -> Option<ContainerResult> {
        let raw = raw.as_object()?;
        let retransmits = match raw.get("retransmits") {
            Some(v @ (Value::Bool(_) | Value::Number(_))) if v.is_boolean() || v.is_i64() || v.is_u64() => v.clone(),
            _ => Value::Null,
        };
        Some(ContainerResult {
            container: crate::latency::py_str(raw.get("container")?),
            spec: crate::latency::py_str(raw.get("spec")?),
            label: text_or(raw, "label"),
            host_cold_ms: number(raw, "host_cold_ms"),
            total_cold_ms: number(raw, "total_cold_ms"),
            p50_ms: number(raw, "p50_ms"),
            p95_ms: number(raw, "p95_ms"),
            p99_ms: number(raw, "p99_ms"),
            jitter_ms: number(raw, "jitter_ms"),
            retransmits,
            throughput_kbps: number(raw, "throughput_kbps"),
            error: text_or(raw, "error"),
            category: text_or(raw, "category"),
            host_error: text_or(raw, "host_error"),
            updated_at: crate::latency::py_float(raw.get("updated_at")).ok()?,
            via_host: raw.get("via_host").is_none_or(config::truthy),
        })
    }

    pub fn to_dict(&self) -> Value {
        json!({
            "container": self.container, "spec": self.spec, "label": self.label,
            "host_cold_ms": opt(self.host_cold_ms), "total_cold_ms": opt(self.total_cold_ms),
            "p50_ms": opt(self.p50_ms), "p95_ms": opt(self.p95_ms), "p99_ms": opt(self.p99_ms), "jitter_ms": opt(self.jitter_ms),
            "retransmits": self.retransmits, "throughput_kbps": opt(self.throughput_kbps), "error": self.error,
            "category": self.category, "host_error": self.host_error, "updated_at": self.updated_at, "via_host": self.via_host,
        })
    }

    fn empty(container: &str, spec: &str, label: &str) -> ContainerResult {
        ContainerResult {
            container: container.into(),
            spec: spec.into(),
            label: label.into(),
            host_cold_ms: None,
            total_cold_ms: None,
            p50_ms: None,
            p95_ms: None,
            p99_ms: None,
            jitter_ms: None,
            retransmits: Value::Null,
            throughput_kbps: None,
            error: String::new(),
            category: String::new(),
            host_error: String::new(),
            updated_at: crate::util::now(),
            via_host: true,
        }
    }

    pub fn key(&self) -> String {
        result_key(&self.container, &self.spec)
    }

    pub fn container(&self) -> &str {
        &self.container
    }

    pub fn spec(&self) -> &str {
        &self.spec
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn successful(&self) -> bool {
        self.total_cold_ms.is_some()
    }

    pub(crate) fn enter_ms(&self) -> Option<f64> {
        Some((self.total_cold_ms? - self.host_cold_ms?).max(0.0))
    }
}

pub fn result_key(container: &str, spec: &str) -> String {
    format!("{container}|{spec}")
}

/// 宿主机上登记的容器，按配置顺序。
pub fn containers_of<'a>(fleet: &'a Fleet, host: &str) -> Vec<&'a Node> {
    let Some(parent) = fleet.host_by_name(host) else { return Vec::new() };
    fleet
        .hosts()
        .filter(|node| {
            let owner = node.raw.get("parent").filter(|v| config::truthy(v)).map(crate::latency::py_str).unwrap_or_default();
            fleet.host_by_name(&owner).is_some_and(|o| o.name == parent.name) && node.raw.get("container").is_some_and(config::truthy)
        })
        .collect()
}

/// 与挂载页一致的候选线路（不含自动选路）：(选择, 说明)。
pub fn candidates(fleet: &Fleet, container: &Node, local_name: &str, state: &State) -> Vec<(Selection, String)> {
    let mut items: Vec<(Selection, String)> = connections::local_routes(fleet, container, true, state)
        .into_iter()
        .map(|(key, route)| (Selection { local_route: Some(key), ..Default::default() }, connections::route_label(fleet, &route)))
        .collect();
    for name in connections::jump_routes(fleet, container, local_name) {
        let label = format!("经跳板 {}", fleet.host(&name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.clone()));
        items.push((Selection { via: Some(name), ..Default::default() }, label));
    }
    items
}

/// 读取与当前配置一致的结果；配置变化或文件损坏时视为未测。
pub fn load_results(fleet: &Fleet) -> Vec<(String, ContainerResult)> {
    let Ok(text) = std::fs::read_to_string(paths::state_dir().join("latency-containers.json")) else { return Vec::new() };
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    if !crate::latency::py_eq_int(raw.get("schema"), SCHEMA) || raw.get("config_digest").and_then(Value::as_str) != Some(&crate::latency::config_digest(fleet)) {
        return Vec::new();
    }
    let mut results = Vec::new();
    if let Some(Value::Object(rows)) = raw.get("results") {
        for (key, value) in rows {
            if let Some(result) = ContainerResult::from_dict(value) {
                results.push((key.clone(), result));
            }
        }
    }
    results
}

fn ms(value: Option<f64>) -> String {
    match value {
        None => "—".into(),
        Some(v) if v >= 1000.0 => format!("{:.1}s", v / 1000.0),
        Some(v) => format!("{v:.0}ms"),
    }
}

/// 命令行和挂载页使用的一行摘要。
pub fn summary(result: &ContainerResult) -> String {
    if !result.successful() {
        let host = if result.host_cold_ms.is_some() { format!("到宿主机 {} · ", ms(result.host_cold_ms)) } else { String::new() };
        return format!("{host}失败：{}", if result.error.is_empty() { "连接失败" } else { &result.error });
    }
    let mut parts = Vec::new();
    if result.host_cold_ms.is_some() {
        parts.push(format!("到宿主机 {} + 进容器 {} = {}", ms(result.host_cold_ms), ms(result.enter_ms()), ms(result.total_cold_ms)));
    } else if result.via_host {
        parts.push(format!("合计 {}（宿主机段未测出）", ms(result.total_cold_ms)));
    } else {
        parts.push(format!("直连容器 {}", ms(result.total_cold_ms)));
    }
    if result.p50_ms.is_some() {
        parts.push(format!("P50/95 {}/{} · 抖动 {}", ms(result.p50_ms), ms(result.p95_ms), ms(result.jitter_ms)));
    }
    if !result.host_error.is_empty() && result.host_cold_ms.is_none() {
        parts.push(format!("宿主机段：{}", result.host_error));
    }
    parts.join(" · ")
}

/// 同一选择下“只到宿主机”的那一段；线路不经宿主机（例如 Tailnet 直连容器）时返回空（host_leg）。
fn host_leg<'a>(fleet: &'a Fleet, container: &Node, selection: &Selection) -> Result<Option<(&'a Node, Route)>, String> {
    let route = route_probe::selected_route(fleet, container, selection)?;
    if route.kind != "parent" {
        return Ok(None);
    }
    let Some(parent) = fleet.host_by_name(&route.host) else { return Ok(None) };
    if !route.transit.is_empty() {
        let leg = Selection { via: Some(route.transit.clone()), entry: selection.entry.clone(), egress: selection.egress.clone(), local_route: None };
        let plan = crate::connect::jump_path(fleet, parent, &leg, crate::ssh_access::runtime()?.as_ref())?;
        return Ok(Some((parent, plan)));
    }
    // 经宿主机时，hb connect 用宿主机当前的自动选路执行 docker exec。
    let policy = crate::ssh_access::runtime()?;
    Ok(Some((parent, routes::pick(fleet, parent, &State::load(), policy.as_ref())?)))
}

/// 先测宿主机段的冷启动，再完整测进容器的连接。
pub fn probe(fleet: &Fleet, container: &Node, candidate: &Candidate) -> ContainerResult {
    let spec = candidate.selection.spec();
    let mut result = ContainerResult::empty(&container.name, &spec, &candidate.label);
    let leg = match host_leg(fleet, container, &candidate.selection) {
        Ok(leg) => leg,
        Err(e) => {
            let d = ssh_diag::summarize("", false, None, "", &e);
            result.error = d.reason;
            result.category = d.category;
            return result;
        }
    };
    let mut host_errors: Vec<String> = Vec::new();
    if let Some((parent, route)) = &leg {
        // 宿主机段只取冷启动，少量样本、跳过吞吐，避免把测量时间翻倍。
        let measured = route_probe::probe_route(fleet, parent, route, route_probe::MEASURE_TIMEOUT, 1, false, &mut |e| host_errors.push(e));
        result.host_cold_ms = measured.map(|m| m.cold_start_ms);
    }
    result.via_host = leg.is_some();
    result.host_error = host_errors.pop().unwrap_or_default();
    let mut errors: Vec<String> = Vec::new();
    let measured = mountroutes::probe(fleet, container, &candidate.selection, &mut |e| errors.push(e));
    let Some(m) = measured else {
        let reason = errors.pop().unwrap_or_else(|| "连接失败".into());
        let d = ssh_diag::summarize(&reason, false, None, "", "");
        result.error = d.reason;
        result.category = d.category;
        result.updated_at = crate::util::now();
        return result;
    };
    let have = !m.samples_ms.is_empty();
    result.total_cold_ms = Some(m.cold_start_ms);
    result.p50_ms = have.then(|| m.p50_ms());
    result.p95_ms = have.then(|| m.p95_ms());
    result.p99_ms = have.then(|| m.p99_ms());
    result.jitter_ms = have.then(|| m.jitter_ms());
    result.retransmits = m.tcp_retransmits.map(|r| json!(r)).unwrap_or(Value::Null);
    result.throughput_kbps = m.throughput_kbps;
    result.error = errors.join("；");
    result.updated_at = crate::util::now();
    result
}

/// 依次测量（避免并发连接互相挤占带宽），每条结果立即写入缓存并交给 `on_result`。
pub fn probe_many(fleet: &Fleet, items: &[(&Node, Candidate)], on_result: &mut dyn FnMut(&ContainerResult)) -> Vec<ContainerResult> {
    let mut results = Vec::new();
    for (container, candidate) in items {
        let result = probe(fleet, container, candidate);
        save_result(fleet, &result);
        on_result(&result);
        results.push(result);
    }
    results
}

/// 写入一条结果（latency-containers.json，紧凑 JSON，键的顺序固定）。
pub fn save_result(fleet: &Fleet, result: &ContainerResult) {
    let path = paths::state_dir().join("latency-containers.json");
    let saved = (|| -> std::io::Result<()> {
        let _lock = crate::util::lock_exclusive(&path.with_extension("lock"), false)?;
        let mut results = load_results(fleet);
        match results.iter_mut().find(|(k, _)| *k == result.key()) {
            Some(slot) => slot.1 = result.clone(),
            None => results.push((result.key(), result.clone())),
        }
        let rows: serde_json::Map<String, Value> = results.iter().map(|(k, v)| (k.clone(), v.to_dict())).collect();
        let data = json!({"schema": SCHEMA, "config_digest": crate::latency::config_digest(fleet), "results": rows});
        crate::util::atomic_write(&path, crate::pyjson::dumps_compact(&data).as_bytes(), 0o600)
    })();
    if let Err(e) = saved {
        // 写入失败只提示；测量结果照常输出。
        eprintln!("hb: {}", crate::util::os_error(&e, None));
    }
}
