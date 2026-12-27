//! `hb traffic [show|status|install|uninstall|calibrate]`：VPS 流量。
//!
//! 设备上的累计程序是 `hb internal traffic-agent`（internal_traffic.rs），
//! 经 `sudo -n <hb> internal traffic-agent <动作> --json` 执行；/etc/hf-traffic.json 与累计状态的格式不变。
//!
//! `--refresh` 立即并行读取全部设备并合并写入 traffic.json；`calibrate` 按 tomlkit 的排版改写
//! [role_params.<设备>.traffic] 并发布。
//!
//! 舰队配置有 [clash_compose] 时附带上游订阅额度（下载在 clash_compose）。
//! `calibrate` 的标准 traffic 表按原有的文本改写；内联表、点分键或带子表的写法经 tomlkit.rs 改写，
//! 它也改写不了时，在读取设备之前输出 `hb: 说明` 并退出 1；已用量不是有限数时在写入之前报错。
//! 守护进程里的定时读取见 daemon_tick（上游订阅刷新在 clash_compose::airport_tick）。

use std::ffi::OsString;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node, truthy};
use crate::devcall::{self, Fail, get};
use crate::monitor::{ago, human};
use crate::pyos::{py_repr, py_str};
use crate::{config_cmd, fleetgit, paths, pyjson, util};

const ROLE: &str = "traffic";
pub const RECENT_DAYS: i64 = 14;
const CALL_TIMEOUT: u64 = 60;
const GB: i128 = 1_000_000_000;
const STATE_PATH: &str = "/var/lib/hf-traffic/state.json";

/// Usage 的字段与默认值（按此顺序输出）。
fn defaults() -> Vec<(&'static str, Value)> {
    vec![
        ("device", Value::Null),
        ("at", json!(0)),
        ("checked", json!(0)),
        ("error", json!("")),
        ("installed", json!(false)),
        ("interface", json!("")),
        ("period_start", json!("")),
        ("period_end", json!("")),
        ("rx", json!(0)),
        ("tx", json!(0)),
        ("quota", json!(0)),
        ("mode", json!("sum")),
        ("reset_day", json!(1)),
        ("daily", json!([])),
        ("updated", json!(0)),
        ("seed", json!(0)),
        ("seed_base", json!(0)),
        ("seed_period", json!("")),
    ]
}

pub fn mode_label(mode: &str) -> Option<&'static str> {
    match mode {
        "out" => Some("只算出站"),
        "sum" => Some("出入站之和"),
        "max" => Some("出入站取大"),
        _ => None,
    }
}

// ---- 数值运算 ----

#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub enum Num {
    I(i128),
    F(f64),
}

impl Num {
    fn of(value: &Value) -> Result<Num, Fail> {
        match value {
            Value::Bool(b) => Ok(Num::I(*b as i128)),
            Value::Number(n) => Ok(match (n.as_i64(), n.as_u64()) {
                (Some(i), _) => Num::I(i as i128),
                (_, Some(u)) => Num::I(u as i128),
                _ => Num::F(n.as_f64().unwrap_or(0.0)),
            }),
            other => Err(Fail::Crash(format!("unsupported operand type(s): '{}'", devcall::py_type(other)))),
        }
    }
    pub fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }
    fn is_zero(self) -> bool {
        self.f() == 0.0
    }
    fn add(self, other: Num) -> Num {
        match (self, other) {
            (Num::I(a), Num::I(b)) => Num::I(a + b),
            (a, b) => Num::F(a.f() + b.f()),
        }
    }
    fn sub(self, other: Num) -> Num {
        match (self, other) {
            (Num::I(a), Num::I(b)) => Num::I(a - b),
            (a, b) => Num::F(a.f() - b.f()),
        }
    }
    fn gt(self, other: Num) -> bool {
        match (self, other) {
            (Num::I(a), Num::I(b)) => a > b,
            (a, b) => a.f() > b.f(),
        }
    }
    /// max(a, b)：后者严格更大时取后者。
    fn max(self, other: Num) -> Num {
        if other.gt(self) { other } else { self }
    }
    fn value(self) -> Value {
        match self {
            Num::I(i) => i64::try_from(i).map(Value::from).unwrap_or_else(|_| json!(i as f64)),
            Num::F(f) => json!(f),
        }
    }
}

/// 一行用量（字段值保持 JSON 原样）。
pub struct Usage(pub Map<String, Value>);

impl Usage {
    fn from_row(row: &Map<String, Value>) -> Usage {
        Usage(defaults().into_iter().map(|(k, d)| (k.to_string(), row.get(k).cloned().unwrap_or(d))).collect())
    }
    pub fn get(&self, key: &str) -> &Value {
        &self.0[key]
    }
    pub fn num(&self, key: &str) -> Result<Num, Fail> {
        Num::of(self.get(key))
    }
    pub fn collected(&self) -> Result<Num, Fail> {
        let (rx, tx) = (self.num("rx"), self.num("tx"));
        Ok(match self.get("mode").as_str() {
            Some("out") => tx?,
            Some("max") => rx?.max(tx?),
            _ => rx?.add(tx?),
        })
    }
    pub fn seeded(&self) -> bool {
        let period = self.get("seed_period");
        truthy(period) && period == self.get("period_start")
    }
    pub fn counted(&self) -> Result<Num, Fail> {
        let collected = self.collected()?;
        if self.seeded() {
            return Ok(collected.sub(self.num("seed_base")?).max(Num::I(0)).add(self.num("seed")?));
        }
        Ok(collected)
    }
    pub fn percent(&self) -> Result<Option<f64>, Fail> {
        if !truthy(self.get("quota")) {
            return Ok(None);
        }
        let quota = self.num("quota")?;
        if quota.is_zero() {
            return Ok(None);
        }
        let counted = self.counted()?;
        let scaled = match counted {
            Num::I(i) => Num::I(i * 100),
            Num::F(f) => Num::F(f * 100.0),
        };
        Ok(Some(scaled.f() / quota.f()))
    }
    pub fn text(&self, key: &str) -> String {
        py_str(self.get(key))
    }
    /// 下次重置的日期（本期结束的次日）。
    pub fn reset_on(&self) -> Result<String, Fail> {
        let end = self.get("period_end");
        if !truthy(end) {
            return Ok(String::new());
        }
        let Value::String(text) = end else {
            return Err(Fail::Crash(format!("fromisoformat: argument must be str, not {}", devcall::py_type(end))));
        };
        let days = fromisoformat(text).ok_or_else(|| Fail::Crash(format!("Invalid isoformat string: {}", py_repr(end))))?;
        Ok(isoformat(days + 1))
    }
}

// ---- 日期 ----

pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// date.fromisoformat：YYYY-MM-DD 与 YYYYMMDD。
pub(crate) fn fromisoformat(text: &str) -> Option<i64> {
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    let (y, m, d) = match text.len() {
        10 if text.as_bytes()[4] == b'-' && text.as_bytes()[7] == b'-' => (&text[..4], &text[5..7], &text[8..]),
        8 => (&text[..4], &text[4..6], &text[6..]),
        _ => return None,
    };
    if !(digits(y) && digits(m) && digits(d)) {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if y < 1 || !(1..=12).contains(&m) || d < 1 || d > month_days[(m - 1) as usize] {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

pub(crate) fn isoformat(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

// ---- 参数 ----

/// [role_params.*.traffic]，键换成登记名；别名写的也认。
fn entries(fleet: &Fleet) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, roles) in devcall::role_params(fleet) {
        let Some(table) = roles.as_object().filter(|t| t.contains_key(ROLE)) else { continue };
        if let Some(node) = fleet.host_by_name(&key) {
            out.insert(node.name.clone(), table[ROLE].clone());
        }
    }
    out
}

/// 登记了参数的设备，按舰队配置的顺序。
pub fn targets(fleet: &Fleet) -> Vec<String> {
    let found = entries(fleet);
    let mut out: Vec<String> = Vec::new();
    for node in fleet.hosts() {
        if found.contains_key(&node.name) && !out.contains(&node.name) {
            out.push(node.name.clone());
        }
    }
    out
}

/// 校验网卡名；返回规整后的网卡名。
fn agent_interface(value: Option<&Value>) -> Result<String, String> {
    match value.filter(|v| truthy(v)) {
        None => Ok(String::new()),
        Some(Value::String(s)) if !s.contains([' ', ':', '/']) => Ok(s.clone()),
        Some(other) => Err(format!("网卡名无效：{}", py_repr(other))),
    }
}

fn is_int(value: &Value) -> bool {
    matches!(value, Value::Number(n) if !n.is_f64())
}

/// 校验后的设备参数。
struct Params {
    quota: Num,
    mode: String,
    reset_day: i64,
    interface: Value,
    seed: Num,
    seed_base: Value,
    seed_period: String,
}

/// round(x * GB)：整数精确相乘，小数按银行家舍入。
fn gb_bytes(value: &Value) -> Num {
    match Num::of(value) {
        Ok(Num::I(i)) => Num::I(i * GB),
        Ok(Num::F(f)) => Num::I((f * GB as f64).round_ties_even() as i128),
        Err(_) => Num::I(0),
    }
}

/// 校验一台设备的参数，返回（每月重置日, 网卡名原值）。
fn params(fleet: &Fleet, name: &str) -> Result<(i64, Value), Fail> {
    params_full(fleet, name).map(|p| (p.reset_day, p.interface))
}

fn params_full(fleet: &Fleet, name: &str) -> Result<Params, Fail> {
    let node = fleet.host_by_name(name);
    let raw = node.and_then(|n| entries(fleet).get(&n.name).cloned());
    let where_ = format!("role_params.{}.{ROLE}", node.map(|n| n.name.as_str()).unwrap_or(name));
    let raw = match raw {
        None => return Err(Fail::Rt(format!("缺少 [{where_}]"))),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(Fail::Rt(format!("[{where_}] 应为配置表"))),
    };
    let known = ["quota_gb", "reset_day", "mode", "interface", "seed_gb", "seed_base", "seed_period"];
    let mut unknown: Vec<&String> = raw.keys().filter(|k| !known.contains(&k.as_str())).collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(Fail::Rt(format!("{where_} 有未知字段：{}", unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、"))));
    }
    if let Some(q) = raw.get("quota_gb") {
        if !matches!(q, Value::Number(_)) || q.as_f64().unwrap_or(0.0) <= 0.0 {
            return Err(Fail::Rt(format!("{where_}.quota_gb 须为正数（GB）：{}", py_repr(q))));
        }
    }
    let reset_day = raw.get("reset_day").cloned().unwrap_or(json!(1));
    if !is_int(&reset_day) || !(1..=28).contains(&reset_day.as_i64().unwrap_or(0)) {
        return Err(Fail::Rt(format!("{where_}.reset_day 须为 1–28 的整数：{}", py_repr(&reset_day))));
    }
    let mode = raw.get("mode").cloned().unwrap_or(json!("sum"));
    if matches!(mode, Value::Array(_) | Value::Object(_)) {
        return Err(Fail::Crash(format!("unhashable type: '{}'", devcall::py_type(&mode))));
    }
    if mode.as_str().and_then(mode_label).is_none() {
        return Err(Fail::Rt(format!("{where_}.mode 须为 out、sum 或 max：{}", py_repr(&mode))));
    }
    let interface = raw.get("interface").cloned().unwrap_or(json!(""));
    agent_interface(Some(&interface)).map_err(|e| Fail::Rt(format!("{where_}.interface：{e}")))?;
    if let Some(seed_gb) = raw.get("seed_gb") {
        let seed_base = raw.get("seed_base").cloned().unwrap_or(json!(0));
        let seed_period = raw.get("seed_period").cloned().unwrap_or(json!(""));
        if !matches!(seed_gb, Value::Number(_)) || seed_gb.as_f64().unwrap_or(0.0) < 0.0 {
            return Err(Fail::Rt(format!("{where_}.seed_gb 须为非负数（GB）：{}", py_repr(seed_gb))));
        }
        if !is_int(&seed_base) || seed_base.as_f64().unwrap_or(0.0) < 0.0 {
            return Err(Fail::Rt(format!("{where_}.seed_base 须为非负整数（字节）：{}", py_repr(&seed_base))));
        }
        if fromisoformat(&py_str(&seed_period)).is_none() {
            return Err(Fail::Rt(format!("{where_}.seed_period 须为日期，例如 \"2026-01-05\"：{}", py_repr(&seed_period))));
        }
    }
    let quota = match raw.get("quota_gb") {
        Some(q) if truthy(q) => gb_bytes(q),
        _ => Num::I(0),
    };
    let (seed, seed_base, seed_period) = match raw.get("seed_gb") {
        Some(seed_gb) => (
            gb_bytes(seed_gb),
            raw.get("seed_base").cloned().unwrap_or(json!(0)),
            py_str(&raw.get("seed_period").cloned().unwrap_or(json!(""))),
        ),
        None => (Num::I(0), json!(0), String::new()),
    };
    Ok(Params {
        quota,
        mode: mode.as_str().unwrap_or("sum").to_string(),
        reset_day: reset_day.as_i64().unwrap_or(1),
        interface,
        seed,
        seed_base,
        seed_period,
    })
}

/// [traffic]：默认开启，非法值回退默认，error 不低于 warn。返回（warn, error）。
pub fn thresholds(fleet: &Fleet) -> (f64, f64) {
    let raw = fleet.raw.get("traffic").and_then(Value::as_object).cloned().unwrap_or_default();
    let pick = |key: &str, default: f64| match raw.get(key) {
        Some(Value::Number(n)) if n.as_f64().unwrap_or(0.0) > 0.0 => n.as_f64().unwrap_or(default),
        _ => default,
    };
    let (warn, error) = (pick("warn", 80.0), pick("error", 95.0));
    if warn > error { (80.0, 95.0) } else { (warn, error) }
}

// ---- 状态 ----

/// 比较用的键：1、1.0 与 true 视为相同。
fn key_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(format!("s{s}")),
        Value::Number(n) => Some(format!("n{}", n.as_f64().unwrap_or(0.0))),
        Value::Bool(b) => Some(format!("n{}", *b as i64 as f64)),
        Value::Null => Some("null".into()),
        _ => None,
    }
}

/// load_state()[1]：读取失败或格式不对时为空。
pub fn load_rows() -> Vec<(String, Usage)> {
    load_state().1
}

/// load_state()：读取失败或格式不对时为 (0, 空)。
fn load_state() -> (f64, Vec<(String, Usage)>) {
    let path = paths::state_dir().join("traffic.json");
    let Some(data) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return (0.0, vec![]) };
    let Value::Object(data) = data else { return (0.0, vec![]) };
    let mut rows: Vec<(String, Usage)> = Vec::new();
    match data.get("rows") {
        None => {}
        Some(Value::Array(items)) => {
            for row in items {
                let Value::Object(row) = row else { return (0.0, vec![]) };
                let Some(device) = row.get("device") else { return (0.0, vec![]) };
                let Some(key) = key_of(device) else { return (0.0, vec![]) };
                let usage = Usage::from_row(row);
                match rows.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = usage,
                    None => rows.push((key, usage)),
                }
            }
        }
        Some(Value::Object(m)) if m.is_empty() => {}
        Some(Value::String(s)) if s.is_empty() => {}
        Some(_) => return (0.0, vec![]),
    }
    // 时间无法换算成数字时整份状态作废。
    let at = match data.get("at") {
        None => Some(0.0),
        Some(v) if !truthy(v) => Some(0.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(*b as i64 as f64),
        Some(Value::String(s)) => parse_py_float(devcall::strip(s)),
        Some(_) => None,
    };
    match at {
        Some(at) => (at, rows),
        None => (0.0, vec![]),
    }
}

// ---- 判断与显示 ----

pub fn findings(row: &Usage, warn: f64, error: f64) -> Result<Vec<(&'static str, String)>, Fail> {
    let percent = row.percent()?;
    let Some(percent) = percent.filter(|_| truthy(row.get("at"))) else { return Ok(vec![]) };
    let mode = row.text("mode");
    let text = format!(
        "本期已用 {} / 额度 {}（{percent:.0}%，{}），{} 重置",
        human(row.counted()?.f()),
        human(row.num("quota")?.f()),
        mode_label(&mode).map(str::to_string).unwrap_or(mode.clone()),
        row.reset_on()?
    );
    Ok(if percent >= error {
        vec![("error", text)]
    } else if percent >= warn {
        vec![("warn", text)]
    } else {
        vec![]
    })
}

fn summary(row: &Usage, now: f64) -> Result<String, Fail> {
    let mut parts = Vec::new();
    if truthy(row.get("at")) {
        parts.push(format!("本期 {}–{}", row.text("period_start"), row.text("period_end")));
        parts.push(format!("出站 {}  入站 {}", human(row.num("tx")?.f()), human(row.num("rx")?.f())));
        if truthy(row.get("quota")) {
            let percent = row.percent()?.unwrap_or(0.0);
            parts.push(format!("计费 {} / {}（{percent:.0}%）", human(row.counted()?.f()), human(row.num("quota")?.f())));
            if row.seeded() {
                parts.push("含面板校准".into());
            }
        } else {
            parts.push(format!("计费 {}（未设额度）", human(row.counted()?.f())));
        }
        parts.push(format!("读取于 {}", ago(now - row.num("at")?.f())));
    }
    if truthy(row.get("error")) {
        parts.push(format!("最近一次失败：{}", row.text("error")));
    }
    Ok(parts.join("  "))
}

fn level_label(level: &str) -> &'static str {
    if level == "error" { "错误" } else { "警告" }
}

// ---- 上游订阅额度 ----

const GIB: f64 = 1_073_741_824.0;

struct Feed {
    name: String,
    upload: i64,
    download: i64,
    total: i64,
    expire: i64,
    fetched: f64,
    stale: bool,
    error: String,
}

impl Feed {
    fn named(name: &str, error: &str) -> Feed {
        Feed { name: name.into(), upload: 0, download: 0, total: 0, expire: 0, fetched: 0.0, stale: false, error: error.into() }
    }
    fn used(&self) -> i64 {
        self.upload.saturating_add(self.download)
    }
    fn percent(&self) -> Option<f64> {
        (self.total != 0).then(|| (self.used() as f64) * 100.0 / self.total as f64)
    }
    fn expire_date(&self) -> String {
        if self.expire != 0 { crate::pyos::strftime_local("%Y-%m-%d", self.expire as f64) } else { String::new() }
    }
}

fn gib(value: i64) -> String {
    format!("{:.1} GiB", value as f64 / GIB)
}

/// clash-upstream-url → upstream；其他写法原样显示。
fn feed_name(secret: &str) -> String {
    let name = secret.strip_prefix("clash-").unwrap_or(secret);
    let name = name.strip_suffix("-url").unwrap_or(name);
    if !name.is_empty() {
        name.into()
    } else if !secret.is_empty() {
        secret.into()
    } else {
        "上游".into()
    }
}

/// 非数字的字段忽略；上标等无法换算的数字字符报错。
fn parse_userinfo(text: &str) -> Result<Vec<(String, i64)>, Fail> {
    use crate::devcall::strip;
    let mut out: Vec<(String, i64)> = Vec::new();
    for part in text.split(';') {
        let Some((key, value)) = strip(part).split_once('=') else { continue };
        let (key, value) = (strip(key), strip(value));
        if key.is_empty() || value.is_empty() || !value.chars().all(char::is_numeric) {
            continue;
        }
        let digits: Option<Vec<u32>> = value.chars().map(crate::args::py_decimal).collect();
        let Some(digits) = digits else {
            return Err(Fail::Crash(format!("invalid literal for int() with base 10: {}", py_repr(&json!(value)))));
        };
        let number = digits.iter().fold(0i64, |acc, d| acc.saturating_mul(10).saturating_add(*d as i64));
        match out.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = number,
            None => out.push((key.to_string(), number)),
        }
    }
    Ok(out)
}

fn feed_from_meta(name: &str, meta: &Map<String, Value>) -> Result<Feed, Fail> {
    let info = meta.get("subscription-userinfo").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let fields = parse_userinfo(&info)?;
    let get = |k: &str| fields.iter().find(|(f, _)| f == k).map(|(_, v)| *v).unwrap_or(0);
    let fetched = match meta.get("fetched_at").filter(|v| truthy(v)) {
        None => 0.0,
        Some(v) => crate::clash_compose::py_float(v).map_err(|e| Fail::Crash(e.text()))?,
    };
    let mut row = Feed {
        name: name.into(),
        upload: get("upload"),
        download: get("download"),
        total: get("total"),
        expire: get("expire"),
        fetched,
        stale: meta.get("stale").is_some_and(truthy),
        error: String::new(),
    };
    if !meta.is_empty() && fields.is_empty() {
        row.error = "订阅响应里没有流量信息（subscription-userinfo）".into();
    }
    Ok(row)
}

/// 读缓存，不联网；没有登记 [clash_compose] 时为 None。
fn feed_load(fleet: &Fleet) -> Result<Option<Feed>, Fail> {
    let secret = match crate::clash_compose::airport_secret(fleet.raw.get("clash_compose")) {
        Ok(None) => return Ok(None),
        Ok(Some(secret)) => secret,
        Err(e) => return Ok(Some(Feed::named("上游", &e))),
    };
    let name = feed_name(&secret);
    let path = crate::clash_compose::upstream_meta_path();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(Feed::named(&name, "本机还没有下载过订阅（只在控制端下载）"))),
        Err(e) => {
            let text = util::os_error(&e, Some(std::path::Path::new(&path)));
            return Ok(Some(Feed::named(&name, &format!("读取订阅缓存失败：{text}"))));
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => return Ok(Some(Feed::named(&name, &format!("读取订阅缓存失败：{}", crate::yaml_load::utf8_error_text(e.as_bytes()))))),
    };
    let meta = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => Map::new(),
        Err(e) => return Ok(Some(Feed::named(&name, &format!("读取订阅缓存失败：{}", pyjson::loads_error(&text, &e))))),
    };
    feed_from_meta(&name, &meta).map(Some)
}

/// 重新下载订阅以刷新额度；失败时沿用旧缓存并标注。
fn feed_refresh(fleet: &Fleet) -> Result<Option<Feed>, Fail> {
    let downloaded = crate::clash_compose::airport_download(fleet).map_err(|e| match e {
        crate::clash_ops::Fail::Error(e) => Fail::Rt(e),
        crate::clash_ops::Fail::Fatal(e) => Fail::Crash(e),
    })?;
    let Some((secret, result)) = downloaded else { return Ok(None) };
    match result {
        Err(e) => {
            let mut row = feed_load(fleet)?.unwrap_or_else(|| Feed::named(&feed_name(&secret), ""));
            row.error = e;
            Ok(Some(row))
        }
        Ok(meta) => {
            let mut row = feed_from_meta(&feed_name(&secret), &meta)?;
            if meta.get("stale").is_some_and(truthy) {
                row.error = "下载失败，显示的是上次缓存".into();
            }
            Ok(Some(row))
        }
    }
}

/// 已用比例按流量告警的阈值；到期前 7 天警告，过期报错。
fn feed_findings(row: &Feed, warn: f64, error: f64, now: f64) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if row.fetched == 0.0 {
        return out;
    }
    if let Some(percent) = row.percent() {
        let text = format!("已用 {} / {}（{percent:.0}%）", gib(row.used()), gib(row.total));
        if percent >= error {
            out.push(("error", text));
        } else if percent >= warn {
            out.push(("warn", text));
        }
    }
    if row.expire != 0 {
        let days = (row.expire as f64 - now) / 86400.0;
        if days < 0.0 {
            out.push(("error", format!("订阅已于 {} 到期", row.expire_date())));
        } else if days < 7.0 {
            out.push(("warn", format!("订阅将于 {} 到期（剩 {days:.0} 天）", row.expire_date())));
        }
    }
    out
}

fn feed_summary(row: &Feed, now: f64) -> String {
    let mut parts = Vec::new();
    if row.fetched != 0.0 {
        parts.push(format!("上传 {}  下载 {}", gib(row.upload), gib(row.download)));
        parts.push(match row.percent() {
            Some(p) => format!("已用 {} / {}（{p:.0}%）", gib(row.used()), gib(row.total)),
            None => format!("已用 {}（无总额）", gib(row.used())),
        });
        if row.expire != 0 {
            parts.push(format!("到期 {}", row.expire_date()));
        }
        parts.push(format!("下载于 {}", ago(now - row.fetched)));
    }
    if !row.error.is_empty() {
        parts.push(row.error.clone());
    }
    parts.join("  ")
}

fn show(fleet: &Fleet, as_json: bool, refresh: bool) -> Result<i32, Fail> {
    let (warn, error) = thresholds(fleet);
    let names = targets(fleet);
    let rows = if names.is_empty() {
        vec![]
    } else if refresh {
        run_once(fleet)?
    } else {
        load_rows()
    };
    let mut alarms = false;
    for (_, row) in &rows {
        alarms = alarms || !findings(row, warn, error)?.is_empty();
    }
    let feed = if refresh { feed_refresh(fleet)? } else { feed_load(fleet)? };
    let feed_found = feed.as_ref().map(|f| feed_findings(f, warn, error, util::now())).unwrap_or_default();
    alarms = alarms || !feed_found.is_empty();
    if as_json {
        let mut payload = Vec::new();
        for (_, row) in &rows {
            let mut item = row.0.clone();
            item.insert("counted".into(), row.counted()?.value());
            item.insert("percent".into(), row.percent()?.map(|p| json!(p)).unwrap_or(Value::Null));
            let found = findings(row, warn, error)?;
            item.insert("findings".into(), Value::Array(found.into_iter().map(|(l, t)| json!({"level": l, "text": t})).collect()));
            payload.push(Value::Object(item));
        }
        if let Some(feed) = &feed {
            payload.push(json!({
                "airport": feed.name, "name": feed.name, "upload": feed.upload, "download": feed.download, "total": feed.total,
                "expire": feed.expire, "fetched": feed.fetched, "stale": feed.stale, "error": feed.error, "used": feed.used(),
                "percent": feed.percent(),
                "findings": feed_found.iter().map(|(l, t)| json!({"level": l, "text": t})).collect::<Vec<_>>(),
            }));
        }
        println!("{}", pyjson::dumps_indent(&Value::Array(payload), 2));
        return Ok(if alarms { 1 } else { 0 });
    }
    if names.is_empty() {
        println!("没有设备登记 [role_params.<设备>.{ROLE}]");
    } else if !rows.is_empty() {
        let now = util::now();
        let mut lines = Vec::new();
        for name in &names {
            let label = fleet.host(name).map(Node::display_name).unwrap_or(name);
            match rows.iter().find(|(k, _)| *k == format!("s{name}")) {
                None => lines.push(format!("{label}  还没有读取")),
                Some((_, row)) => {
                    lines.push(format!("{label}  {}", summary(row, now)?));
                    for (level, text) in findings(row, warn, error)? {
                        lines.push(format!("  [{}] {text}", level_label(level)));
                    }
                }
            }
        }
        println!("{}", lines.join("\n"));
    } else {
        println!("还没有读取结果；控制端守护进程会定时读取，或运行 hb traffic --refresh");
    }
    if let Some(feed) = &feed {
        println!("{}（上游）  {}", feed.name, feed_summary(feed, util::now()));
        for (level, text) in &feed_found {
            println!("  [{}] {text}", level_label(level));
        }
    }
    Ok(if alarms { 1 } else { 0 })
}

fn resolve<'a>(fleet: &'a Fleet, name: &str) -> Result<&'a Node, Fail> {
    fleet.host_by_name(name).ok_or_else(|| Fail::Rt(format!("舰队中没有设备 {name}")))
}

fn call(fleet: &Fleet, name: &str, action: &str, task: Value) -> Result<Value, Fail> {
    devcall::call(fleet, name, crate::internal_traffic::NAME, action, &task, CALL_TIMEOUT)
}

/// `value or {}`：假值换成空字典。
fn or_empty(value: Value) -> Value {
    if truthy(&value) { value } else { Value::Object(Map::new()) }
}

/// 按 8 个字符宽右对齐。
fn right(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{}{text}", " ".repeat(width - n)) }
}

fn key<'a>(value: &'a Value, name: &str) -> Result<&'a Value, Fail> {
    match value {
        Value::Object(map) => map.get(name).ok_or_else(|| Fail::Crash(format!("KeyError: {}", py_repr(&json!(name))))),
        other => Err(Fail::Crash(format!("'{}' object is not subscriptable", devcall::py_type(other)))),
    }
}

fn print_status(node: &Node, info: &Value) -> Result<(), Fail> {
    println!("{}", node.display_name());
    let cfg = get(info, "config")?;
    let mut line = format!(
        "  {}  定时器 {}",
        if truthy(get(info, "installed")?) { "已安装" } else { "未安装" },
        py_str(get(info, "timer")?)
    );
    if truthy(cfg) {
        let interface = get(cfg, "interface")?;
        let interface = if truthy(interface) { py_str(interface) } else { "默认路由".into() };
        line += &format!("  网卡 {interface}  每月 {} 号重置", py_str(get(cfg, "reset_day")?));
    }
    println!("{line}");
    let usage = get(info, "usage")?;
    if !truthy(usage) {
        println!("  还没有累计数据");
        return Ok(());
    }
    let (start, end) = (py_str(key(usage, "period_start")?), py_str(key(usage, "period_end")?));
    let interface = py_str(get(usage, "interface")?);
    let tx = human(Num::of(key(usage, "tx")?)?.f());
    let rx = human(Num::of(key(usage, "rx")?)?.f());
    let updated = Num::of(key(usage, "updated")?)?.f();
    println!("  本期 {start}–{end}  {interface}  出站 {tx}  入站 {rx}  最后累计 {}", ago(util::now() - updated));
    let daily = get(usage, "daily")?;
    let days: Vec<Value> = match daily {
        Value::Array(a) => a.clone(),
        v if !truthy(v) => vec![],
        other => return Err(Fail::Crash(format!("cannot unpack {}", devcall::py_type(other)))),
    };
    for day in days {
        let Value::Array(parts) = &day else { return Err(Fail::Crash("cannot unpack non-iterable".into())) };
        let [d, rx, tx] = parts.as_slice() else {
            return Err(Fail::Crash(format!("expected 3 values to unpack, got {}", parts.len())));
        };
        let (tx, rx) = (human(Num::of(tx)?.f()), human(Num::of(rx)?.f()));
        println!("  {}  出站 {}  入站 {}", py_str(d), right(&tx, 8), right(&rx, 8));
    }
    Ok(())
}

fn run_device(fleet: &Fleet, action: &str, wanted: &str) -> Result<i32, Fail> {
    let node = resolve(fleet, wanted)?;
    let display = node.display_name();
    match action {
        "install" => {
            let node = resolve(fleet, &node.name)?;
            let (reset_day, interface) = params(fleet, &node.name)?;
            let interface = agent_interface(Some(&interface)).map_err(Fail::Crash)?;
            let config = json!({"interface": interface, "reset_day": reset_day});
            let result = call(fleet, &node.name, "install", json!({"config": config}))?;
            let usage = or_empty(get(&result, "usage")?.clone());
            let iface = get(&usage, "interface")?;
            println!(
                "{display}：已安装流量累计，每 5 分钟累计一次网卡 {}，本期 {}–{}",
                if truthy(iface) { py_str(iface) } else { "?".into() },
                py_str(get(&usage, "period_start")?),
                py_str(get(&usage, "period_end")?)
            );
        }
        "uninstall" => {
            let result = or_empty(call(fleet, &node.name, "uninstall", json!({}))?);
            let kept = get(&result, "kept")?;
            println!("{display}：已移除流量累计，累计数据保留在 {}", if truthy(kept) { py_str(kept) } else { STATE_PATH.into() });
        }
        _ => {
            let mut task = json!({"days": RECENT_DAYS});
            match params(fleet, &node.name) {
                Ok((reset_day, _)) => {
                    task["reset_day"] = json!(reset_day);
                }
                Err(Fail::Rt(_)) => {}
                Err(e) => return Err(e),
            }
            let info = or_empty(devcall::call_installed(fleet, &node.name, crate::internal_traffic::NAME, "status", &task, CALL_TIMEOUT)?);
            print_status(node, &info)?;
        }
    }
    Ok(0)
}

// ---- 读取设备与写入状态（sample_one、save_state、run_once）----

/// Usage(name, **字段)：未给出的字段取默认值。
fn usage_of(device: &str, fields: Vec<(&str, Value)>) -> Usage {
    let mut map: Map<String, Value> = defaults().into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    map.insert("device".into(), json!(device));
    for (k, v) in fields {
        map.insert(k.to_string(), v);
    }
    Usage(map)
}

fn seed_fields(p: &Params) -> Vec<(&'static str, Value)> {
    vec![("seed", p.seed.value()), ("seed_base", p.seed_base.clone()), ("seed_period", json!(p.seed_period))]
}

/// list(value)：列表原样，字符串拆成字符，字典取键；其余不可迭代。
fn py_list(value: &Value) -> Result<Vec<Value>, Fail> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::String(s) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Value::Object(map) => Ok(map.keys().map(|k| json!(k)).collect()),
        other => Err(Fail::Crash(format!("'{}' object is not iterable", devcall::py_type(other)))),
    }
}

/// float(value)
fn py_float(value: &Value) -> Result<f64, Fail> {
    match value {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(*b as i64 as f64),
        Value::String(s) => parse_py_float(s).ok_or_else(|| Fail::Crash(format!("could not convert string to float: {}", py_repr(value)))),
        other => Err(Fail::Crash(format!("float() argument must be a string or a real number, not '{}'", devcall::py_type(other)))),
    }
}

/// 解析浮点数：允许首尾空白、数字间单个下划线、inf/nan。
fn parse_py_float(text: &str) -> Option<f64> {
    let t = devcall::strip(text);
    if t.contains('_') {
        let b = t.as_bytes();
        for (i, c) in b.iter().enumerate() {
            if *c == b'_' && !(i > 0 && i + 1 < b.len() && b[i - 1].is_ascii_digit() && b[i + 1].is_ascii_digit()) {
                return None;
            }
        }
    }
    let t = t.replace('_', "");
    let body = t.trim_start_matches(['+', '-']);
    if body.len() + 1 < t.len() {
        return None;
    }
    let low = body.to_ascii_lowercase();
    if matches!(low.as_str(), "inf" | "infinity" | "nan") {
        return t.parse::<f64>().ok().or_else(|| {
            let v = if low == "nan" { f64::NAN } else { f64::INFINITY };
            Some(if t.starts_with('-') { -v } else { v })
        });
    }
    if !body.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')) {
        return None;
    }
    t.parse::<f64>().ok()
}

/// `x or 默认`：假值换成默认值。
fn or_value(value: &Value, default: Value) -> Value {
    if truthy(value) { value.clone() } else { default }
}

fn build(name: &str, p: &Params, usage: &Value, now: f64) -> Result<Usage, Fail> {
    let text = |key: &str| -> Result<Value, Fail> { Ok(json!(py_str(&or_value(get(usage, key)?, json!(""))))) };
    let int = |key: &str| -> Result<Value, Fail> { Ok(json!(devcall::py_int(&or_value(get(usage, key)?, json!(0)))?)) };
    let mut daily = Vec::new();
    for day in py_list(&or_value(get(usage, "daily")?, json!([])))? {
        daily.push(Value::Array(py_list(&day)?));
    }
    let updated = py_float(&or_value(get(usage, "updated")?, json!(0)))?;
    let mut fields = vec![
        ("at", json!(now)),
        ("checked", json!(now)),
        ("installed", json!(true)),
        ("interface", text("interface")?),
        ("period_start", text("period_start")?),
        ("period_end", text("period_end")?),
        ("rx", int("rx")?),
        ("tx", int("tx")?),
        ("quota", p.quota.value()),
        ("mode", json!(p.mode)),
        ("reset_day", json!(p.reset_day)),
        ("daily", Value::Array(daily)),
        ("updated", json!(updated)),
    ];
    fields.extend(seed_fields(p));
    Ok(usage_of(name, fields))
}

/// 读取一台设备：让它立即累计一次并回传本期用量；维护中、离线、未安装都记错误。
fn sample_one(fleet: &Fleet, name: &str) -> Result<Usage, Fail> {
    let now = util::now();
    let Some(node) = fleet.host(name) else {
        return Ok(usage_of(name, vec![("checked", json!(now)), ("error", json!("舰队中没有这台设备"))]));
    };
    let p = match params_full(fleet, name) {
        Ok(p) => p,
        Err(Fail::Rt(e)) => return Ok(usage_of(name, vec![("checked", json!(now)), ("error", json!(e))])),
        Err(e) => return Err(e),
    };
    let failed = |error: String| {
        let mut fields = vec![
            ("checked", json!(now)),
            ("error", json!(error)),
            ("quota", p.quota.value()),
            ("mode", json!(p.mode)),
            ("reset_day", json!(p.reset_day)),
        ];
        fields.extend(seed_fields(&p));
        usage_of(name, fields)
    };
    if node.raw.get("maintenance").is_some_and(truthy) {
        return Ok(failed("维护中".into()));
    }
    // 守护进程定时调用：设备上缺 hb 时只报告，不安装。
    let task = json!({"reset_day": p.reset_day, "days": RECENT_DAYS});
    let result = match devcall::call_installed(fleet, name, crate::internal_traffic::NAME, "run", &task, CALL_TIMEOUT) {
        Ok(v) => or_empty(v),
        Err(Fail::Rt(e)) => return Ok(failed(e)),
        Err(e) => return Err(e),
    };
    crate::ssh_logins::absorb(name, get(&result, "ssh_logins")?);
    if !truthy(get(&result, "installed")?) {
        return Ok(failed(format!("未安装，运行 hb traffic install {}", node.display_name())));
    }
    let usage = or_empty(get(&result, "usage")?.clone());
    build(name, &p, &usage, now)
}

/// 并行读取（最多 8 台同时），结果按输入顺序；遇到第一个内部错误时原样返回。
pub fn sample(fleet: &Fleet, names: &[String]) -> Result<Vec<Usage>, Fail> {
    let mut out = Vec::new();
    for chunk in names.chunks(8) {
        let results: Vec<Result<Usage, Fail>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk.iter().map(|name| scope.spawn(move || sample_one(fleet, name))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(Fail::Crash("读取线程异常退出".into())))).collect()
        });
        for result in results {
            out.push(result?);
        }
    }
    Ok(out)
}

/// 合并写入 traffic.json：失败时保留上次成功的数字并标注错误；keep 给出时丢弃已不再采集的设备。
pub fn save_state(rows: Vec<Usage>, keep: Option<&[String]>) -> Result<Vec<(String, Usage)>, Fail> {
    let previous = load_rows();
    let mut merged: Vec<(String, Usage)> = load_rows();
    for row in rows {
        let key = key_of(row.get("device")).unwrap_or_default();
        let old = previous.iter().find(|(k, _)| *k == key).map(|(_, u)| u);
        let value = match old {
            Some(old) if truthy(row.get("error")) && truthy(old.get("at")) => {
                let mut map = old.0.clone();
                for field in ["checked", "error", "quota", "mode", "reset_day", "seed", "seed_base", "seed_period"] {
                    map.insert(field.into(), row.get(field).clone());
                }
                Usage(map)
            }
            _ => row,
        };
        match merged.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => merged.push((key, value)),
        }
    }
    if let Some(keep) = keep {
        merged.retain(|(k, _)| k.strip_prefix('s').is_some_and(|name| keep.iter().any(|n| n == name)));
    }
    let payload = json!({"at": util::now(), "rows": merged.iter().map(|(_, u)| Value::Object(u.0.clone())).collect::<Vec<_>>()});
    let path = paths::state_dir().join("traffic.json");
    util::atomic_write(&path, pyjson::dumps(&payload).as_bytes(), 0o600).map_err(|e| Fail::Crash(util::os_error(&e, Some(&path))))?;
    Ok(merged)
}

fn run_once(fleet: &Fleet) -> Result<Vec<(String, Usage)>, Fail> {
    let names = targets(fleet);
    let rows = sample(fleet, &names)?;
    save_state(rows, Some(&names))
}

// ---- 校准 ----

/// TOML 基本字符串（tomlkit 的转义）。
fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 按 tomlkit 的排版改写 [role_params.<键>.traffic]：已有的键原位换值，缺少的键追加在表内最后一行
/// （含注释）之后、尾随空行之前。返回 Err 表示写法不是本实现处理的标准表（调用方改用 calibrate_tomlkit），
/// Ok(None) 表示配置里没有这一节。
fn calibrate_text(text: &str, fleet: &Fleet, node: &str, values: &[(&str, String)]) -> Result<Option<String>, ()> {
    use toml_edit::{Document, Item};
    let doc = Document::parse(text.to_string()).map_err(|_| ())?;
    let Some(params) = doc.as_table().get("role_params") else { return Ok(None) };
    let Item::Table(params) = params else { return Err(()) };
    let Some((_, entry)) = params.iter().find(|(k, _)| fleet.host_by_name(k).is_some_and(|h| h.name == node)) else {
        return Ok(None);
    };
    let entry = match entry {
        Item::Table(t) => t,
        _ => return Err(()),
    };
    let Some(item) = entry.get(ROLE) else { return Ok(None) };
    let Item::Table(table) = item else { return Err(()) };
    if table.is_implicit() || table.is_dotted() {
        return Err(());
    }
    let header = table.span().ok_or(())?;
    let line_end = |pos: usize| text[pos..].find('\n').map(|i| pos + i + 1).unwrap_or(text.len());
    let mut last = line_end(header.end);
    let mut spans = Vec::new();
    for (key, value) in table.iter() {
        let Item::Value(v) = value else { return Err(()) };
        let span = v.span().ok_or(())?;
        last = last.max(line_end(span.end));
        spans.push((key.to_string(), span));
    }
    // 最后一个键之后的注释行也算表内内容；空行留在新键之后。
    let mut pos = last;
    while pos < text.len() {
        let end = line_end(pos);
        let line = text[pos..end].trim();
        if line.starts_with('#') {
            last = end;
        } else if !line.is_empty() {
            break;
        }
        pos = end;
    }
    // 已有的键都在表头与 last 之间：原位换值，再在 last 处追加缺少的键。
    let mut edits: Vec<(std::ops::Range<usize>, &String)> =
        values.iter().filter_map(|(k, v)| spans.iter().find(|(name, _)| name == k).map(|(_, s)| (s.clone(), v))).collect();
    edits.sort_by_key(|(s, _)| s.start);
    let mut out = String::new();
    let mut cursor = 0;
    for (span, value) in edits {
        out += &text[cursor..span.start];
        out += value;
        cursor = span.end;
    }
    out += &text[cursor..last];
    let appended: String = values.iter().filter(|(k, _)| !spans.iter().any(|(name, _)| name == k)).map(|(k, v)| format!("{k} = {v}\n")).collect();
    if !appended.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out += &appended;
    out += &text[last..];
    Ok(Some(out))
}

/// 内联表、点分键或带子表的 traffic 段：经 tomlkit.rs 改写
/// （seed_gb、seed_base、seed_period 依次赋值）。
/// Ok(None) 表示没有这一节；Err 是 tomlkit.rs 不支持的写法。
fn calibrate_tomlkit(text: &str, fleet: &Fleet, node: &str, seed_gb: f64, seed_base: &Num, seed_period: &str) -> Result<Option<String>, String> {
    use crate::tomlkit::{Document, PyVal};
    let unsupported = |e: crate::tomlkit::Unsupported| e.0;
    let mut doc = Document::parse(text).map_err(unsupported)?;
    let root = doc.root_view();
    let Some(params) = doc.get(&root, "role_params").map_err(unsupported)? else { return Ok(None) };
    if !doc.is_dict(&params) {
        return Err("role_params 不是表".into());
    }
    let Some(key) = doc.keys(&params).into_iter().find(|k| fleet.host_by_name(k).is_some_and(|h| h.name == node)) else { return Ok(None) };
    let Some(entry) = doc.get(&params, &key).map_err(unsupported)? else { return Ok(None) };
    if !doc.is_dict(&entry) {
        return Err(format!("role_params.{key} 不是表"));
    }
    if !doc.contains(&entry, ROLE) {
        return Ok(None);
    }
    let Some(mut table) = doc.get(&entry, ROLE).map_err(unsupported)? else { return Ok(None) };
    if !doc.is_dict(&table) {
        return Err(format!("role_params.{key}.{ROLE} 不是表"));
    }
    let base = match seed_base {
        Num::I(i) => PyVal::Int(i64::try_from(*i).map_err(|_| "seed_base 超出 64 位".to_string())?),
        Num::F(f) => PyVal::Float(*f),
    };
    doc.set(&mut table, "seed_gb", PyVal::Float(seed_gb)).map_err(unsupported)?;
    doc.set(&mut table, "seed_base", base).map_err(unsupported)?;
    doc.set(&mut table, "seed_period", PyVal::Str(seed_period.to_string())).map_err(unsupported)?;
    Ok(Some(doc.dumps()))
}

/// 改写校准值后的 fleet.toml 全文：标准表按原有的文本改写，其余写法经 tomlkit.rs。
fn calibrate_edit(text: &str, fleet: &Fleet, node: &str, seed_gb: f64, seed_base: &Num, seed_period: &str) -> Result<Option<String>, String> {
    let values = [("seed_gb", pyjson::float_repr(seed_gb)), ("seed_base", pyjson::dumps(&seed_base.value())), ("seed_period", toml_string(seed_period))];
    match calibrate_text(text, fleet, node, &values) {
        Ok(found) => Ok(found),
        Err(()) => calibrate_tomlkit(text, fleet, node, seed_gb, seed_base, seed_period),
    }
}

/// 读取设备之前的核对：traffic 段的写法 tomlkit.rs 也改写不了时，返回报错说明。
fn calibrate_precheck(fleet: &Fleet, wanted: &str, used_gb: f64) -> Option<String> {
    if used_gb < 0.0 {
        return None;
    }
    let node = fleet.host_by_name(wanted)?;
    let original = std::fs::read_to_string(paths::fleet_file()).unwrap_or_default();
    calibrate_edit(&original, fleet, &node.name, 0.0, &Num::I(0), "").err().map(|e| config_cmd::toml_unsupported(&e))
}

fn calibrate(fleet: &Fleet, wanted: &str, used_gb: f64) -> Result<i32, Fail> {
    if used_gb < 0.0 {
        return Err(Fail::Rt("已用量不能为负数".into()));
    }
    let node = resolve(fleet, wanted)?;
    let display = node.display_name().to_string();
    let row = sample_one(fleet, &node.name)?;
    if truthy(row.get("error")) {
        return Err(Fail::Rt(format!("{display} 读取失败，未校准：{}", row.text("error"))));
    }
    // 已用量必须是有限数，在写入之前报错。
    if !used_gb.is_finite() {
        return Err(Fail::Rt(format!("已用量必须是有限数（得到 {}），未校准", pyjson::float_repr(used_gb))));
    }
    let collected = row.collected()?;
    let period_start = row.text("period_start");
    {
        let _lock = fleetgit::config_lock()?;
        let text = std::fs::read_to_string(paths::fleet_file()).unwrap_or_default();
        let rounded: f64 = format!("{used_gb:.3}").parse().unwrap_or(used_gb);
        let edited = match calibrate_edit(&text, fleet, &node.name, rounded, &collected, &period_start) {
            Ok(Some(t)) => t,
            Ok(None) => return Err(Fail::Rt(format!("缺少 [role_params.{}.{ROLE}]", node.name))),
            Err(e) => return Err(Fail::Rt(config_cmd::toml_unsupported(&e))),
        };
        config_cmd::save_doc(&edited)?;
    }
    for note in config_cmd::publish(&format!("{} 按服务商面板校准本期流量：{} GB", node.name, pyjson::float_repr(used_gb))) {
        println!("{note}");
    }
    let seed = Num::I((used_gb * GB as f64).round_ties_even() as i128);
    let mut map = row.0.clone();
    map.insert("seed".into(), seed.value());
    map.insert("seed_base".into(), collected.value());
    map.insert("seed_period".into(), json!(period_start));
    let row = Usage(map);
    save_state(vec![Usage(row.0.clone())], None)?;
    println!(
        "{display}：本期 {}–{} 计费量按面板 {} 起算（当时自采 {}），下一期自动不再计入",
        row.text("period_start"),
        row.text("period_end"),
        human(seed.f()),
        human(collected.f())
    );
    Ok(0)
}

const ACTIONS: [&str; 5] = ["show", "calibrate", "install", "uninstall", "status"];
const HELPS: [&str; 5] = [
    "显示最近一次读取的结果（默认操作）",
    "用服务商面板上本期已用量校准（先登记好 reset_day 和 mode）",
    "安装或更新设备上的流量累计（推送脚本、配置与定时器）",
    "移除设备上的定时器、脚本和配置，保留累计数据",
    "查看设备上的配置、定时器状态和当前累计",
];

/// 视作位置参数的写法：不以 - 开头、单独的 -、负数或含空格。
fn is_word(text: &str) -> bool {
    if !text.starts_with('-') || text == "-" || text.contains(' ') {
        return true;
    }
    let body = &text[1..];
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(body) || body.split_once('.').is_some_and(|(a, b)| (a.is_empty() || digits(a)) && digits(b))
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    // 子命令名的位置：第一个位置参数（“--” 之后的第一个词也算）。
    let mut at = None;
    let mut i = 0;
    while i < words.len() {
        if words[i] == "--" {
            at = (i + 1 < words.len()).then_some(i + 1);
            break;
        }
        if is_word(&words[i]) {
            at = Some(i);
            break;
        }
        i += 1;
    }
    let top = Parser {
        prog: "hb traffic",
        description: "",
        args: vec![
            Arg::flag(&["--refresh"], "refresh", "先立即读取全部设备"),
            Arg::flag(&["--json"], "json", ""),
            Arg::subcommand("action", &ACTIONS).metavar("<操作>").subhelp(&HELPS).optional(),
        ],
    };
    let head = at.map(|i| &args[..=i]).unwrap_or(args);
    let root = match top.parse(head) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let action = root.value("action").unwrap_or("show").to_string();
    let rest = at.map(|i| &args[i + 1..]).unwrap_or(&[]);
    let (sub, node) = match action.as_str() {
        "show" => (
            Parser {
                prog: "hb traffic show",
                description: "",
                args: vec![Arg::flag(&["--refresh"], "refresh", "先立即读取全部设备"), Arg::flag(&["--json"], "json", "")],
            },
            false,
        ),
        "calibrate" => (
            Parser {
                prog: "hb traffic calibrate",
                description: "",
                args: vec![
                    Arg::positional("node", "").metavar("设备"),
                    Arg::positional("used_gb", "面板当前显示的本期已用量，按计费方式口径").metavar("已用GB"),
                ],
            },
            true,
        ),
        "install" => (Parser { prog: "hb traffic install", description: "", args: vec![Arg::positional("node", "").metavar("设备")] }, true),
        "uninstall" => (Parser { prog: "hb traffic uninstall", description: "", args: vec![Arg::positional("node", "").metavar("设备")] }, true),
        _ => (Parser { prog: "hb traffic status", description: "", args: vec![Arg::positional("node", "").metavar("设备")] }, true),
    };
    let m = if at.is_some() {
        match sub.parse(rest) {
            Ok(m) => m,
            Err(Exit::Code(code)) => return code,
        }
    } else {
        Default::default()
    };
    // type=float：取值须能被 float() 解析。
    let mut used_gb = 0.0;
    if action == "calibrate" {
        let text = m.value("used_gb").unwrap_or("");
        match parse_py_float(text) {
            Some(v) => used_gb = v,
            None => {
                eprintln!("{}\n{}: error: argument 已用GB: invalid float value: {}", sub.usage(), sub.prog, py_repr(&json!(text)));
                return 2;
            }
        }
    }
    let refresh = root.flag("refresh") || m.flag("refresh");
    let as_json = root.flag("json") || m.flag("json");
    config::hold_warnings();
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            config::release_warnings(true);
            return devcall::report(Fail::Rt(e));
        }
    };
    config::release_warnings(true);
    if action == "calibrate" {
        if let Some(e) = calibrate_precheck(&fleet, m.value("node").unwrap_or(""), used_gb) {
            return devcall::report(Fail::Rt(e));
        }
    }
    let result = if action == "calibrate" {
        calibrate(&fleet, m.value("node").unwrap_or(""), used_gb)
    } else if node {
        run_device(&fleet, &action, m.value("node").unwrap_or(""))
    } else {
        show(&fleet, as_json, refresh)
    };
    match result {
        Ok(code) => code,
        Err(e) => devcall::report(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(fromisoformat("2026-11-30").map(|d| isoformat(d + 1)), Some("2026-12-01".into()));
        assert_eq!(fromisoformat("2024-02-28").map(|d| isoformat(d + 1)), Some("2024-02-29".into()));
        assert_eq!(fromisoformat("20261231").map(|d| isoformat(d + 1)), Some("2027-01-01".into()));
        assert!(fromisoformat("2026-02-30").is_none());
        assert!(fromisoformat("x").is_none());
    }
}

// ---- 守护进程的定时读取 ----

static TICK_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 流量设置里的 enabled 与 interval。
fn tick_settings(fleet: &Fleet) -> (bool, f64) {
    let raw = fleet.raw.get("traffic").and_then(Value::as_object).cloned().unwrap_or_default();
    let enabled = raw.get("enabled") != Some(&Value::Bool(false));
    let interval = match raw.get("interval") {
        Some(Value::Number(n)) if n.as_f64().unwrap_or(0.0) > 0.0 => n.as_f64().unwrap_or(600.0),
        _ => 600.0,
    };
    (enabled, interval.trunc().max(60.0))
}

/// 由控制端守护进程调用；上一轮未结束、未到间隔或没有采集目标时直接返回。
/// airport 是上游订阅的刷新。Err 是没有就地处理的错误。
pub(crate) fn daemon_tick(airport: &dyn Fn(&Fleet, f64)) -> Result<String, String> {
    use std::sync::atomic::Ordering;
    if TICK_BUSY.swap(true, Ordering::SeqCst) {
        return Ok(String::new());
    }
    let result = (|| -> Result<String, Fail> {
        let fleet = config::load_fleet()?;
        let (enabled, interval) = tick_settings(&fleet);
        if !enabled || !config::load_node().controller {
            return Ok(String::new());
        }
        let moment = util::now();
        airport(&fleet, moment);
        if targets(&fleet).is_empty() || moment - load_state().0 < interval - 1.0 {
            return Ok(String::new());
        }
        let rows = run_once(&fleet)?;
        let failed = rows.iter().filter(|(_, r)| truthy(r.get("error"))).count();
        Ok(if failed > 0 { format!("{failed} 台设备流量读取失败") } else { String::new() })
    })();
    TICK_BUSY.store(false, Ordering::SeqCst);
    match result {
        Ok(note) => Ok(note),
        Err(Fail::Rt(e)) => {
            util::log("WARNING", &format!("流量读取失败：{e}"));
            Ok(String::new())
        }
        Err(Fail::Crash(e)) => Err(e),
    }
}
