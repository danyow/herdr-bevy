//! `hb monitor [--json]`：查看各设备最近一次资源采样。
//!
//! 采样平时由控制端守护进程完成；`--now` 用 monitor_sample::run_once 立即采样全部设备。

use std::ffi::OsString;
use std::fs;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::{paths, pyjson, topology};

pub const GB: f64 = 1e9;
const MIN_INTERVAL: i64 = 30;
const DEFAULTS: [(&str, i64); 8] = [
    ("interval", 60),
    ("disk_warn", 85),
    ("disk_error", 95),
    ("disk_free_gb", 5),
    ("memory_warn", 90),
    ("memory_error", 97),
    ("cpu_warn", 90),
    ("cpu_samples", 5),
];
/// Sample 的字段与默认值（按此顺序输出）。
const FIELDS: [&str; 15] = [
    "device", "at", "checked", "error", "cpu", "cores", "load", "memory_total", "memory_used", "disks", "top", "history",
    "container", "cpu_limit", "memory_limited",
];

fn default_of(field: &str) -> Value {
    match field {
        "error" => json!(""),
        "cpu" => Value::Null,
        "load" | "disks" | "top" | "history" => json!([]),
        "container" | "memory_limited" => json!(false),
        _ => json!(0),
    }
}

fn parser() -> Parser {
    Parser {
        prog: "hb monitor",
        description: "",
        args: vec![Arg::flag(&["--now"], "now", "先立即采样全部设备"), Arg::flag(&["--json"], "json", "")],
    }
}

/// 读回的一台设备采样（字段表）。
pub struct Sample(pub Map<String, Value>);

pub struct Disk {
    pub mount: String,
    pub total: f64,
    pub used: f64,
    pub free: f64,
}

pub fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => *b as i64 as f64,
        _ => 0.0,
    }
}

/// 取整，恰好一半时取偶数。
fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

impl Sample {
    pub fn get(&self, key: &str) -> &Value {
        &self.0[key]
    }
    pub fn truthy(&self, key: &str) -> bool {
        config::truthy(self.get(key))
    }
    pub fn disks(&self) -> Vec<Disk> {
        self.get("disks")
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| Disk { mount: crate::secret::py_str(&d["mount"]), total: num(&d["total"]), used: num(&d["used"]), free: num(&d["free"]) })
            .collect()
    }
    pub fn numbers(&self, key: &str) -> Vec<f64> {
        self.get(key).as_array().into_iter().flatten().map(num).collect()
    }
    pub fn memory_percent(&self) -> i64 {
        let total = num(self.get("memory_total"));
        if total != 0.0 { py_round(num(self.get("memory_used")) * 100.0 / total) } else { 0 }
    }
}

impl Disk {
    pub fn percent(&self) -> i64 {
        let span = self.used + self.free;
        if span != 0.0 { py_round(self.used * 100.0 / span) } else { 0 }
    }
}

/// 只取已知字段，disks 必须是恰好含 mount/total/used/free 的表，否则整份状态作废。
fn from_dict(row: &Value) -> Option<(String, Sample)> {
    let row = row.as_object()?;
    let device = row.get("device")?;
    let mut fields = Map::new();
    for field in FIELDS {
        fields.insert(field.into(), row.get(field).cloned().unwrap_or_else(|| default_of(field)));
    }
    let disks = match row.get("disks") {
        None => vec![],
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let disk = item.as_object()?;
                let keys = ["mount", "total", "used", "free"];
                if disk.len() != keys.len() || !keys.iter().all(|k| disk.contains_key(*k)) {
                    return None;
                }
                out.push(json!({"mount": disk["mount"], "total": disk["total"], "used": disk["used"], "free": disk["free"]}));
            }
            out
        }
        Some(_) => return None,
    };
    fields.insert("disks".into(), Value::Array(disks));
    let key = match device {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    Some((key, Sample(fields)))
}

fn load_state() -> Vec<(String, Sample)> {
    load_state_at().1
}

/// (上次采样时间, 各设备)；读取或解析失败时为 (0, 空)。
pub fn load_state_at() -> (f64, Vec<(String, Sample)>) {
    let path = paths::state_dir().join("monitor.json");
    let Some(data) = fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return (0.0, vec![]) };
    let Some(data) = data.as_object() else { return (0.0, vec![]) };
    // 采样时间无法换算成数字时整份作废。
    let at = match data.get("at") {
        Some(Value::String(s)) if !s.is_empty() => match s.trim().parse::<f64>() {
            Ok(v) => v,
            Err(_) => return (0.0, vec![]),
        },
        Some(Value::Array(a)) if !a.is_empty() => return (0.0, vec![]),
        Some(Value::Object(o)) if !o.is_empty() => return (0.0, vec![]),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => *b as i64 as f64,
        _ => 0.0,
    };
    let rows = match data.get("rows") {
        None => return (at, vec![]),
        Some(Value::Array(rows)) => rows,
        Some(_) => return (0.0, vec![]),
    };
    let mut out: Vec<(String, Sample)> = Vec::new();
    for row in rows {
        let Some((key, sample)) = from_dict(row) else { return (0.0, vec![]) };
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = sample,
            None => out.push((key, sample)),
        }
    }
    (at, out)
}

/// 读取 [monitor]；默认开启，非法值回退默认。
pub fn settings(fleet: &Fleet) -> Map<String, Value> {
    let empty = Map::new();
    let raw = fleet.raw.get("monitor").and_then(Value::as_object).unwrap_or(&empty);
    let mut out = Map::new();
    out.insert("enabled".into(), json!(raw.get("enabled") != Some(&Value::Bool(false))));
    for (key, default) in DEFAULTS {
        let value = raw.get(key).and_then(|v| v.as_i64().filter(|n| *n > 0)).unwrap_or(default);
        out.insert(key.into(), json!(value));
    }
    let interval = out["interval"].as_i64().unwrap_or(60).max(MIN_INTERVAL);
    out.insert("interval".into(), json!(interval));
    out
}

pub fn human(value: f64) -> String {
    let mut size = value;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1000.0 || unit == "TB" {
            return if unit == "B" || unit == "KB" { format!("{size:.0}{unit}") } else { format!("{size:.1}{unit}") };
        }
        size /= 1000.0;
    }
    format!("{size:.1}TB")
}

/// 返回（级别, 说明）列表；只看最近成功的数字。
pub fn findings(row: &Sample, config: &Map<String, Value>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if !row.truthy("at") {
        return out;
    }
    let c = |k: &str| config[k].as_i64().unwrap_or(0);
    let container = row.truthy("container");
    // 容器的磁盘就是宿主机的磁盘，由宿主机报告；没有限额时 CPU 和内存的压力也看宿主机。
    if !container {
        for disk in row.disks() {
            let text = format!("磁盘 {} 已用 {}%，剩余 {}", disk.mount, disk.percent(), human(disk.free));
            if disk.percent() >= c("disk_error") {
                out.push(("error", text));
            } else if disk.percent() >= c("disk_warn") || disk.free < (c("disk_free_gb") as f64) * GB {
                out.push(("warn", text));
            }
        }
    }
    if row.truthy("memory_total") && (row.truthy("memory_limited") || !container) {
        let percent = row.memory_percent();
        let text = format!("内存已用 {percent}%");
        if percent >= c("memory_error") {
            out.push(("error", text));
        } else if percent >= c("memory_warn") {
            out.push(("warn", text));
        }
    }
    let samples = c("cpu_samples") as usize;
    let recent: Vec<f64> = if row.truthy("cpu_limit") || !container {
        let history = row.numbers("history");
        history[history.len().saturating_sub(samples)..].to_vec()
    } else {
        vec![]
    };
    if recent.len() >= samples && recent.iter().cloned().fold(f64::INFINITY, f64::min) >= c("cpu_warn") as f64 {
        out.push(("warn", format!("CPU 连续 {} 次采样不低于 {}%（当前 {:.0}%）", recent.len(), c("cpu_warn"), recent[recent.len() - 1])));
    }
    out
}

fn is_container(fleet: &Fleet, node: &config::Node) -> bool {
    node.raw.get("parent").is_some_and(config::truthy)
        || node.raw.get("container").is_some_and(config::truthy)
        || fleet.container_hosts.iter().any(|(n, _)| *n == node.name)
}

pub fn ago(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as i64;
    if seconds < 90 {
        format!("{seconds} 秒前")
    } else if seconds < 5400 {
        format!("{} 分钟前", seconds / 60)
    } else {
        format!("{} 小时前", seconds / 3600)
    }
}

fn summary(row: &Sample, now: f64) -> String {
    let mut parts = Vec::new();
    if row.truthy("at") {
        if !row.get("cpu").is_null() {
            parts.push(format!("CPU {:.0}%", num(row.get("cpu"))));
        }
        let load = row.numbers("load");
        if !load.is_empty() {
            parts.push(format!("负载 {}", load.iter().map(|x| format!("{x:.2}")).collect::<Vec<_>>().join(" ")));
        }
        if row.truthy("memory_total") {
            parts.push(format!(
                "内存 {}%（{}/{}）",
                row.memory_percent(),
                human(num(row.get("memory_used"))),
                human(num(row.get("memory_total")))
            ));
        }
        for disk in row.disks() {
            parts.push(format!("{} {}% 剩余 {}", disk.mount, disk.percent(), human(disk.free)));
        }
        parts.push(format!("采样于 {}", ago(now - num(row.get("at")))));
    }
    if row.truthy("error") {
        parts.push(format!("最近一次失败：{}", crate::secret::py_str(row.get("error"))));
    }
    parts.join("  ")
}

fn render(fleet: &Fleet, rows: &[(String, Sample)], config: &Map<String, Value>) -> String {
    let now = crate::util::now();
    let names: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).collect();
    let order = |name: &str| names.iter().position(|n| n == name).unwrap_or(usize::MAX);
    let mut lines = Vec::new();
    for (name, prefix) in topology::tree_rows(&names, &topology::parents(fleet), order) {
        let node = fleet.node(&name).expect("树里只有舰队节点");
        let label = format!("{prefix}{}{}", node.display_name(), if is_container(fleet, node) { "（容器）" } else { "" });
        let Some((_, row)) = rows.iter().find(|(k, _)| *k == name) else {
            lines.push(format!("{label}  还没有采样"));
            continue;
        };
        lines.push(format!("{label}  {}", summary(row, now)));
        let indent = " ".repeat(prefix.chars().count());
        for (level, text) in findings(row, config) {
            lines.push(format!("{indent}  [{}] {text}", if level == "error" { "错误" } else { "警告" }));
        }
    }
    lines.join("\n")
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let m = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let rows = if m.flag("now") {
        let previous: Vec<(String, Map<String, Value>)> = load_state().into_iter().map(|(k, s)| (k, s.0)).collect();
        match crate::monitor_sample::run_once(&fleet, previous) {
            Ok(rows) => rows.into_iter().map(|(k, r)| (k, Sample(r))).collect(),
            Err(e) => {
                eprintln!("hb: {e}");
                return 1;
            }
        }
    } else {
        load_state()
    };
    let config = settings(&fleet);
    let alarms = rows.iter().any(|(_, row)| !findings(row, &config).is_empty());
    if m.flag("json") {
        let payload: Vec<Value> = rows
            .iter()
            .map(|(_, row)| {
                let mut item = row.0.clone();
                let found: Vec<Value> = findings(row, &config).into_iter().map(|(l, t)| json!({"level": l, "text": t})).collect();
                item.insert("findings".into(), Value::Array(found));
                Value::Object(item)
            })
            .collect();
        println!("{}", pyjson::dumps_indent(&Value::Array(payload), 2));
    } else if !rows.is_empty() {
        println!("{}", render(&fleet, &rows, &config));
    } else {
        println!("还没有采样结果；控制端守护进程会定时采样，或运行 hb monitor --now");
    }
    if alarms { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_matches_python() {
        assert_eq!(human(999.0), "999B");
        assert_eq!(human(1500.0), "2KB");
        assert_eq!(human(2_500_000.0), "2.5MB");
        assert_eq!(human(3.2e15), "3200.0TB");
        assert_eq!(ago(30.0), "30 秒前");
        assert_eq!(ago(600.0), "10 分钟前");
        assert_eq!(ago(7200.0), "2 小时前");
    }
}

// ---- 看板总览 ----

/// 看板总览用的资源监视状态：[monitor] 设置、最近一次采样时间、各设备的告警（级别, 说明）。
pub struct Overview {
    pub enabled: bool,
    pub interval: i64,
    pub at: f64,
    pub rows: Vec<(String, Vec<(&'static str, String)>)>,
}

pub fn overview(fleet: &Fleet) -> Overview {
    let config = settings(fleet);
    let (at, rows) = load_state_at();
    Overview {
        enabled: config["enabled"].as_bool().unwrap_or(true),
        interval: config["interval"].as_i64().unwrap_or(60),
        at,
        rows: rows.iter().map(|(name, row)| (name.clone(), findings(row, &config))).collect(),
    }
}

/// 看板顶栏的本机摘要。
pub fn headline(row: &Map<String, Value>) -> String {
    let row = Sample(row.clone());
    if row.truthy("error") || !row.truthy("at") {
        return String::new();
    }
    let mut parts = Vec::new();
    if !row.get("cpu").is_null() {
        parts.push(format!("CPU {:.0}%", num(row.get("cpu"))));
    }
    if row.truthy("memory_total") {
        parts.push(format!("内存 {}%", row.memory_percent()));
    }
    let disks = row.disks();
    let root = disks.iter().find(|d| d.mount == "/").or_else(|| {
        // max(key=(percent, -free))：并列时取第一个。
        let mut best: Option<&Disk> = None;
        for d in &disks {
            if best.is_none_or(|b| (d.percent(), -d.free) > (b.percent(), -b.free)) {
                best = Some(d);
            }
        }
        best
    });
    if let Some(d) = root {
        parts.push(format!("磁盘剩余 {}", human(d.free)));
    }
    if parts.is_empty() { String::new() } else { format!("本机 {}", parts.join(" ")) }
}
