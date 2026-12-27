//! `hb internal traffic-agent <run|status|install|uninstall> [--json]`：VPS 流量累计。
//!
//! 在设备上以 root 运行：定时读取网卡计数，按本地日期累计每日出入站字节，算出本计费周期的用量。
//!
//! - 读 /proc/net/dev 中指定网卡的 rx/tx 字节，未指定网卡时取默认路由所在的网卡；
//! - 记下 boot_id 和上次计数；boot_id 变化或计数变小（回绕）都视为重启，本次增量取当前计数本身；
//! - 增量记到当天，保留约 70 天；按 reset_day 算出本期起止，用本期各日之和得到本期用量。
//!
//! 定时器的 ExecStart 指向设备上 hb 的绝对路径（`<hb> internal traffic-agent run`）。
//! 早期安装把脚本落盘在 /usr/local/lib/hf/traffic_agent.py，这样的设备 status 回执带 `legacy: true`，
//! install 改写单元并删除脚本，回执带 `migrated: true`。

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::internal_agent::{self as agent, AgentError};
use crate::pyjson;
use crate::pyos::{py_repr, strftime_local};
use crate::traffic::{fromisoformat, isoformat};

pub const NAME: &str = "traffic-agent";
const CONFIG_PATH: &str = "/etc/hf-traffic.json";
const STATE_PATH: &str = "/var/lib/hf-traffic/state.json";
const LOCK_PATH: &str = "/var/lib/hf-traffic/lock";
const SERVICE_PATH: &str = "/etc/systemd/system/hf-traffic.service";
const TIMER_PATH: &str = "/etc/systemd/system/hf-traffic.timer";
const TIMER_NAME: &str = "hf-traffic.timer";
const NET_DEV: &str = "/proc/net/dev";
const NET_ROUTE: &str = "/proc/net/route";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const KEEP_DAYS: i64 = 70;
const RECENT_DAYS: i64 = 14;

fn service_source(hf: &str) -> String {
    format!(
        "[Unit]\nDescription=hb 流量累计（读取一次网卡计数）\n\n[Service]\nType=oneshot\nExecStart={} internal {NAME} run\n",
        agent::exec_path(hf)
    )
}

const TIMER_SOURCE: &str = "[Unit]
Description=定时累计网卡流量

[Timer]
OnBootSec=1min
OnUnitActiveSec=5min
AccuracySec=30s

[Install]
WantedBy=timers.target
";

type R<T> = Result<T, AgentError>;

fn err(text: impl Into<String>) -> AgentError {
    AgentError(text.into())
}

// ---- 配置与状态 ----

/// 校验 /etc/hf-traffic.json，补全默认值。
pub fn parse_config(raw: &Value) -> R<Value> {
    let empty = Value::Object(Map::new());
    let raw = if raw.is_null() { &empty } else { raw };
    let Value::Object(map) = raw else { return Err(err("流量配置必须是 JSON 对象")) };
    let interface = match map.get("interface") {
        Some(v) if crate::config::truthy(v) => v.clone(),
        _ => json!(""),
    };
    let valid = interface.as_str().is_some_and(|s| !s.chars().any(|c| " :/".contains(c)));
    if !valid {
        return Err(err(format!("网卡名无效：{}", py_repr(&interface))));
    }
    let reset_day = map.get("reset_day").cloned().unwrap_or(json!(1));
    match reset_day.as_i64() {
        Some(d) if (1..=28).contains(&d) && !reset_day.is_f64() => {}
        _ => return Err(err(format!("reset_day 须为 1–28 的整数：{}", py_repr(&reset_day)))),
    }
    Ok(json!({"interface": interface, "reset_day": reset_day}))
}

// ---- 读取计数 ----

/// 解析 /proc/net/dev，返回 [(网卡, rx 字节, tx 字节)]；计数很大时冒号后可能没有空格。
pub fn parse_net_dev(text: &str) -> Vec<(String, i64, i64)> {
    let mut out: Vec<(String, i64, i64)> = Vec::new();
    for line in crate::devcall::splitlines(text) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let fields = crate::devcall::split_ws(rest);
        if fields.len() < 9 {
            continue;
        }
        let (Ok(rx), Ok(tx)) = (fields[0].parse::<i64>(), fields[8].parse::<i64>()) else { continue };
        let name = crate::devcall::strip(name).to_string();
        out.retain(|(n, _, _)| n != &name);
        out.push((name, rx, tx));
    }
    out
}

/// 从 /proc/net/route 找默认路由（目标和掩码都为 0）的网卡，多条时取 metric 最小的。
pub fn default_interface(route_text: &str) -> String {
    let mut best: Option<(i64, String)> = None;
    for line in crate::devcall::splitlines(route_text).into_iter().skip(1) {
        let fields = crate::devcall::split_ws(line);
        if fields.len() < 8 || fields[1] != "00000000" || fields[7] != "00000000" {
            continue;
        }
        let Ok(metric) = fields[6].parse::<i64>() else { continue };
        if best.as_ref().is_none_or(|(m, _)| metric < *m) {
            best = Some((metric, fields[0].to_string()));
        }
    }
    best.map(|(_, n)| n).unwrap_or_default()
}

fn pick_interface(cfg: &Value, counters: &[(String, i64, i64)], route_text: &str) -> R<String> {
    let configured = cfg["interface"].as_str().unwrap_or("");
    let name = if configured.is_empty() { default_interface(route_text) } else { configured.to_string() };
    if name.is_empty() {
        return Err(err("没有默认路由，请在 [role_params.<设备>.traffic] 登记 interface"));
    }
    if !counters.iter().any(|(n, _, _)| n == &name) {
        return Err(err(format!("/proc/net/dev 中没有网卡 {name}")));
    }
    Ok(name)
}

// ---- 累计 ----

fn day_key(moment: f64) -> String {
    strftime_local("%Y-%m-%d", moment)
}

/// 换算成整数；失败时是可展示的错误。
fn int(value: &Value) -> R<i64> {
    crate::devcall::py_int(value).map_err(|e| err(e.text()))
}

/// value[i]（列表或字符串下标），越界或类型不对时报错。
fn index(value: &Value, i: usize) -> R<Value> {
    match value {
        Value::Array(items) => items.get(i).cloned().ok_or_else(|| err("list index out of range")),
        Value::String(s) => s.chars().nth(i).map(|c| json!(c.to_string())).ok_or_else(|| err("string index out of range")),
        other => Err(err(format!("'{}' object is not subscriptable", crate::devcall::py_type(other)))),
    }
}

/// 把本次读数并入 state（原地修改），返回记到当天的增量。
///
/// 首次运行或换了网卡时只记基线，不计增量：开机以来的计数分不清属于哪一天。
pub fn accumulate(state: &mut Map<String, Value>, interface: &str, boot_id: &str, rx: i64, tx: i64, moment: f64, keep_days: i64) -> R<(i64, i64)> {
    let last = state.get("last").and_then(Value::as_object).cloned();
    let delta = match last {
        Some(last) if last.get("interface").and_then(Value::as_str) == Some(interface) => {
            let rebooted = last.get("boot_id").and_then(Value::as_str) != Some(boot_id);
            let prev_rx = int(last.get("rx").unwrap_or(&json!(0)))?;
            let prev_tx = int(last.get("tx").unwrap_or(&json!(0)))?;
            (if rebooted || rx < prev_rx { rx } else { rx - prev_rx }, if rebooted || tx < prev_tx { tx } else { tx - prev_tx })
        }
        _ => (0, 0),
    };
    let mut days = state.get("days").and_then(Value::as_object).cloned().unwrap_or_default();
    let today = day_key(moment);
    let old = days.get(&today).filter(|v| crate::config::truthy(v)).cloned().unwrap_or(json!([0, 0]));
    let entry = json!([int(&index(&old, 0)?)? + delta.0, int(&index(&old, 1)?)? + delta.1]);
    days.insert(today.clone(), entry);
    let cutoff = isoformat(fromisoformat(&today).ok_or_else(|| err(format!("Invalid isoformat string: {}", py_repr(&json!(today)))))? - keep_days);
    let mut keys: Vec<String> = days.keys().cloned().collect();
    keys.sort();
    let kept: Map<String, Value> = keys.into_iter().filter(|k| k.as_str() > cutoff.as_str()).map(|k| (k.clone(), days[&k].clone())).collect();
    state.insert("days".into(), Value::Object(kept));
    state.insert("last".into(), json!({"interface": interface, "boot_id": boot_id, "rx": rx, "tx": tx}));
    state.insert("updated".into(), json!(moment));
    Ok(delta)
}

/// 本计费周期的起止日期（含首尾，按天数编号）；reset_day 限定在 1–28，每个月都有这一天。
pub fn period(today: i64, reset_day: i64) -> (i64, i64) {
    let (y, m, d) = crate::traffic::civil_from_days(today);
    let (sy, sm) = if d >= reset_day {
        (y, m)
    } else if m == 1 {
        (y - 1, 12)
    } else {
        (y, m - 1)
    };
    let (fy, fm) = if sm == 12 { (sy + 1, 1) } else { (sy, sm + 1) };
    let start = crate::traffic::days_from_civil(sy, sm, reset_day);
    let following = crate::traffic::days_from_civil(fy, fm, reset_day);
    (start, following - 1)
}

/// 本期起止、本期 rx/tx、最近 recent 天的每日数据（缺的日期补 0）。
pub fn summary(state: &Map<String, Value>, reset_day: i64, moment: f64, recent: i64) -> R<Value> {
    let today = fromisoformat(&day_key(moment)).ok_or_else(|| err("本地日期无效"))?;
    let (start, end) = period(today, reset_day);
    let (start, end) = (isoformat(start), isoformat(end));
    let empty = Map::new();
    let days = match state.get("days") {
        Some(Value::Object(m)) => m,
        Some(v) if crate::config::truthy(v) => return Err(err(format!("'{}' object has no attribute 'items'", crate::devcall::py_type(v)))),
        _ => &empty,
    };
    let (mut rx, mut tx) = (0i64, 0i64);
    for (key, value) in days {
        if start.as_str() <= key.as_str() && key.as_str() <= end.as_str() {
            rx += int(&index(value, 0)?)?;
            tx += int(&index(value, 1)?)?;
        }
    }
    let mut daily = Vec::new();
    for offset in (0..recent).rev() {
        let key = isoformat(today - offset);
        let value = days.get(&key).filter(|v| crate::config::truthy(v)).cloned().unwrap_or(json!([0, 0]));
        daily.push(json!([key, int(&index(&value, 0)?)?, int(&index(&value, 1)?)?]));
    }
    let interface = match state.get("last") {
        Some(Value::Object(last)) => last.get("interface").cloned().unwrap_or(json!("")),
        Some(v) if crate::config::truthy(v) => return Err(crate_no_get(v)),
        _ => json!(""),
    };
    let updated = match state.get("updated") {
        Some(v) if crate::config::truthy(v) => match v {
            Value::Number(n) => n.as_f64().unwrap_or(0.0),
            Value::String(s) => s.trim().parse::<f64>().map_err(|_| err(format!("could not convert string to float: {}", py_repr(v))))?,
            Value::Bool(b) => *b as i64 as f64,
            other => return Err(err(format!("float() argument must be a string or a real number, not '{}'", crate::devcall::py_type(other)))),
        },
        _ => 0.0,
    };
    Ok(json!({
        "interface": interface, "period_start": start, "period_end": end, "rx": rx, "tx": tx, "daily": daily,
        "updated": updated, "reset_day": reset_day, "tz": strftime_local("%Z", moment),
    }))
}

fn crate_no_get(value: &Value) -> AgentError {
    err(crate::devcall::no_get(value).text())
}

fn read_now(cfg: &Value) -> R<(String, String, i64, i64)> {
    let counters = parse_net_dev(&agent::read(NET_DEV)?);
    let route = if Path::new(NET_ROUTE).exists() { agent::read(NET_ROUTE)? } else { String::new() };
    let interface = pick_interface(cfg, &counters, &route)?;
    let boot_id = if Path::new(BOOT_ID).exists() { crate::devcall::strip(&agent::read(BOOT_ID)?).to_string() } else { String::new() };
    let (_, rx, tx) = counters.iter().find(|(n, _, _)| n == &interface).cloned().unwrap_or_default();
    Ok((interface, boot_id, rx, tx))
}

/// 读一次计数并累计；定时器和控制端可能同时执行，用文件锁串行。
fn run_once(cfg: &Value, reset_day: Option<i64>, recent: i64) -> R<Value> {
    let (state, moment) = {
        let _lock = agent::Lock::acquire(LOCK_PATH)?;
        let mut state = agent::load_json(STATE_PATH);
        let (interface, boot_id, rx, tx) = read_now(cfg)?;
        let moment = crate::util::now();
        accumulate(&mut state, &interface, &boot_id, rx, tx, moment, KEEP_DAYS)?;
        agent::atomic_write(STATE_PATH, &pyjson::dumps(&Value::Object(state.clone())), 0o644)?;
        (state, moment)
    };
    let reset_day = reset_day.unwrap_or_else(|| cfg["reset_day"].as_i64().unwrap_or(1));
    summary(&state, reset_day, moment, recent)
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
    // 立即记一次基线，之后定时器每 5 分钟累计。
    let usage = run_once(&cfg, None, RECENT_DAYS)?;
    Ok(json!({"config": cfg, "usage": usage}))
}

/// 停用定时器并删除单元、脚本和配置；累计数据保留，重新安装后接着用。
fn uninstall() -> R<Value> {
    agent::systemctl(&["disable", "--now", TIMER_NAME]);
    for path in [TIMER_PATH, SERVICE_PATH, CONFIG_PATH] {
        let _ = std::fs::remove_file(path);
    }
    agent::systemctl(&["daemon-reload"]);
    Ok(json!({"kept": STATE_PATH}))
}

fn status(reset_day: Option<i64>, recent: i64) -> R<Value> {
    let cfg = if Path::new(CONFIG_PATH).exists() { Some(parse_config(&Value::Object(agent::load_json(CONFIG_PATH)))?) } else { None };
    let timer = agent::systemctl(&["is-active", TIMER_NAME]);
    let state = agent::load_json(STATE_PATH);
    let mut usage = Value::Null;
    if state.get("last").is_some_and(crate::config::truthy) {
        let from_cfg = cfg.as_ref().and_then(|c| c["reset_day"].as_i64()).filter(|d| *d != 0);
        usage = summary(&state, reset_day.or(from_cfg).unwrap_or(1), crate::util::now(), recent)?;
    }
    Ok(json!({
        "installed": cfg.is_some(),
        "timer": timer.map(|o| crate::devcall::strip(&o.stdout).to_string()).unwrap_or_else(|| "unknown".into()),
        "config": cfg,
        "usage": usage,
    }))
}

fn act(action: &str, task: &Map<String, Value>, as_json: bool) -> R<Value> {
    let reset_day = match task.get("reset_day") {
        None | Some(Value::Null) => None,
        Some(v) => parse_config(&json!({"reset_day": v}))?["reset_day"].as_i64(),
    };
    let recent = match task.get("days") {
        Some(v) if crate::config::truthy(v) => int(v)?,
        _ => RECENT_DAYS,
    };
    match action {
        "install" => install(task.get("config").unwrap_or(&Value::Null)),
        "uninstall" => uninstall(),
        "status" => status(reset_day, recent),
        _ if !Path::new(CONFIG_PATH).exists() => Ok(json!({"installed": false})),
        _ => {
            let cfg = parse_config(&Value::Object(agent::load_json(CONFIG_PATH)))?;
            let usage = run_once(&cfg, reset_day, recent)?;
            if !as_json {
                agent::log(&format!(
                    "{} 本期 {}–{} 入站 {} 出站 {} 字节",
                    crate::pyos::py_str(&usage["interface"]),
                    crate::pyos::py_str(&usage["period_start"]),
                    crate::pyos::py_str(&usage["period_end"]),
                    usage["rx"],
                    usage["tx"]
                ));
            }
            let mut out = json!({"installed": true, "usage": usage});
            // 控制端读取时顺带回传 SSH 登录统计，不必为它另开一次 SSH 登录。
            if as_json && let Some(ssh) = crate::internal_ssh_logins::piggyback() {
                out["ssh_logins"] = ssh;
            }
            Ok(out)
        }
    }
}

pub fn main(args: &[String]) -> i32 {
    agent::main("traffic_agent", &["run", "status", "install", "uninstall"], args, act)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config() {
        assert_eq!(parse_config(&Value::Null).unwrap(), json!({"interface": "", "reset_day": 1}));
        assert_eq!(parse_config(&json!({"interface": "eth0", "reset_day": 28})).unwrap(), json!({"interface": "eth0", "reset_day": 28}));
        assert_eq!(parse_config(&json!([])).unwrap_err().0, "流量配置必须是 JSON 对象");
        assert_eq!(parse_config(&json!({"interface": "a b"})).unwrap_err().0, "网卡名无效：'a b'");
        assert_eq!(parse_config(&json!({"interface": 3})).unwrap_err().0, "网卡名无效：3");
        assert_eq!(parse_config(&json!({"reset_day": 29})).unwrap_err().0, "reset_day 须为 1–28 的整数：29");
        assert_eq!(parse_config(&json!({"reset_day": 1.0})).unwrap_err().0, "reset_day 须为 1–28 的整数：1.0");
        assert_eq!(parse_config(&json!({"reset_day": null})).unwrap_err().0, "reset_day 须为 1–28 的整数：None");
        assert!(parse_config(&json!({"reset_day": true})).is_err());
    }

    #[test]
    fn net_dev_and_route() {
        let dev = "Inter-|   Receive\n face |bytes\n  eth0: 100 1 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n    lo:12345678901 0 0 0 0 0 0 0 5 0 0 0 0 0 0 0\n bad: x\n";
        assert_eq!(parse_net_dev(dev), vec![("eth0".into(), 100, 200), ("lo".into(), 12345678901, 5)]);
        let route = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     eth0\t00000000\t0102A8C0\t0003\t0\t0\t100\t00000000\n\
                     wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\n\
                     eth1\t0002A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\n";
        assert_eq!(default_interface(route), "wg0");
        assert_eq!(default_interface(""), "");
        let cfg = json!({"interface": "", "reset_day": 1});
        let counters = parse_net_dev(dev);
        assert_eq!(pick_interface(&cfg, &counters, "").unwrap_err().0, "没有默认路由，请在 [role_params.<设备>.traffic] 登记 interface");
        assert_eq!(pick_interface(&json!({"interface": "x"}), &counters, "").unwrap_err().0, "/proc/net/dev 中没有网卡 x");
    }

    #[test]
    fn periods() {
        let d = |s: &str| fromisoformat(s).unwrap();
        let iso = |(a, b): (i64, i64)| (isoformat(a), isoformat(b));
        assert_eq!(iso(period(d("2026-12-16"), 5)), ("2026-12-05".into(), "2027-01-04".into()));
        assert_eq!(iso(period(d("2026-01-03"), 5)), ("2025-12-05".into(), "2026-01-04".into()));
        assert_eq!(iso(period(d("2026-03-01"), 2)), ("2026-02-02".into(), "2026-03-01".into()));
        assert_eq!(iso(period(d("2026-03-01"), 1)), ("2026-03-01".into(), "2026-03-31".into()));
    }

    #[test]
    fn accumulate_and_summary() {
        let moment = 1_800_000_000.0;
        let today = day_key(moment);
        let mut state = Map::new();
        state.insert("keep".into(), json!(1));
        assert_eq!(accumulate(&mut state, "eth0", "b1", 1000, 2000, moment, 70).unwrap(), (0, 0));
        assert_eq!(accumulate(&mut state, "eth0", "b1", 1500, 2600, moment, 70).unwrap(), (500, 600));
        // 计数变小视为回绕或重启
        assert_eq!(accumulate(&mut state, "eth0", "b1", 100, 2700, moment, 70).unwrap(), (100, 100));
        assert_eq!(accumulate(&mut state, "eth0", "b2", 50, 60, moment, 70).unwrap(), (50, 60));
        assert_eq!(accumulate(&mut state, "eth1", "b2", 70, 80, moment, 70).unwrap(), (0, 0));
        let keys: Vec<&String> = state.keys().collect();
        assert_eq!(keys, ["keep", "days", "last", "updated"]);
        assert_eq!(state["days"][&today], json!([650, 760]));
        // 旧的日期按 keep_days 清掉
        state["days"].as_object_mut().unwrap().insert("2000-01-01".into(), json!([1, 1]));
        accumulate(&mut state, "eth1", "b2", 70, 80, moment, 70).unwrap();
        assert!(state["days"].get("2000-01-01").is_none());
        let s = summary(&state, 1, moment, 3).unwrap();
        assert_eq!(s["interface"], "eth1");
        assert_eq!(s["rx"], 650);
        assert_eq!(s["daily"].as_array().unwrap().len(), 3);
        assert_eq!(s["daily"][2], json!([today, 650, 760]));
        assert_eq!(s["updated"], json!(moment));
        let keys: Vec<&String> = s.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["interface", "period_start", "period_end", "rx", "tx", "daily", "updated", "reset_day", "tz"]);
    }

    #[test]
    fn units() {
        let unit = service_source("/home/a/.local/bin/hb");
        assert!(unit.contains("ExecStart=/home/a/.local/bin/hb internal traffic-agent run\n"));
        assert!(!unit.contains("python"));
    }
}
