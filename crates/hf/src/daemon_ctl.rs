//! 控制端守护进程余下的定时任务，由 daemon_loop.rs 的控制端主循环在后台线程里调用。
//!
//! 写出的状态文件（routes.json、clash/scenes|guard|devices/*.json、clash/audit.jsonl、patrol.json、
//! traffic.json、上游订阅缓存）格式要与已有的文件兼容。
//!
//! Clash 定时任务、局域网网关与上游订阅刷新读出本程序值模型之外的 YAML、登记写法超出
//! tomlkit.rs 的改写范围等情形，在任何改动之前记日志（错误或警告）。

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::config::{self, Fleet, truthy};
use crate::pyos::py_str;
use crate::routes::{self, State};
use crate::util;

pub const GATEWAY_SECONDS: f64 = 120.0;
/// 线路质量重测任务的检查间隔；每条线路的实际重测间隔见 `routes::QUALITY_RETRY`。
pub const QUALITY_SECONDS: f64 = 600.0;
pub const MACHINES_SECONDS: f64 = 600.0;

fn info(msg: &str) {
    util::log("INFO", msg);
}

fn warning(msg: &str) {
    util::log("WARNING", msg);
}

/// 记一条错误，说明写在下一行。
fn exception(msg: &str, detail: &str) {
    util::log("ERROR", &format!("{msg}\n{detail}"));
}

/// 后台线程出错：报出线程名与说明。
fn thread_crash(name: &str, detail: &str) {
    eprintln!("Exception in thread {name}:\n{detail}");
}

// ---- 选路探测 ----

/// 探测各节点的连接方式；选择变化时让 hc 重连。
pub fn probe_routes(fleet: &Fleet) {
    let mut state = State::load();
    // 探测可能持续数秒。先记录用户选择，结束时只在未被用户改写时合并结果，
    // 避免后台线程把刚钉住的路由用探测前的旧快照覆盖。
    let pinned = |data: &serde_json::Map<String, Value>, name: &str| -> Option<Value> { data.get(name).map(|e| e.get("pinned").cloned().unwrap_or(Value::Null)) };
    let initial = state.data.clone();
    let mut changed: Vec<(String, Value, String)> = Vec::new();
    let mut probed: Vec<String> = Vec::new();
    for node in routes::probe_order(fleet) {
        let (old, new) = crate::route_probe::probe_node(fleet, node, &mut state);
        probed.push(node.name.clone());
        if truthy(&old) && old != Value::String(new.clone()) {
            changed.push((node.name.clone(), old, new));
        }
    }
    let mut latest = State::load();
    let mut applied: Vec<String> = Vec::new();
    for name in &probed {
        let current = latest.node(name).get("pinned").cloned().unwrap_or(Value::Null);
        if Some(current) != pinned(&initial, name).or(Some(Value::Null)) {
            continue;
        }
        let value = state.data.get(name).cloned().unwrap_or(Value::Null);
        latest.data.insert(name.clone(), value);
        applied.push(name.clone());
    }
    if let Err(e) = latest.save() {
        thread_crash("probe", &util::os_error(&e, Some(&State::path())));
        return;
    }
    for (name, old, new) in changed {
        if !applied.contains(&name) {
            continue;
        }
        let n = crate::route_cmd::reconnect_via(&name);
        info(&format!("{name}：连接方式 {} → {new}（重连 {n} 条连接）", py_str(&old)));
    }
}

// ---- 线路质量重测 ----

/// 低频重测冷启动与下行吞吐，供自动选路在同优先级的线路间比较。
/// 只测“选哪条会有区别”的节点：最高优先级的健康线路至少两条。每条线路超过 `QUALITY_RETRY` 才重测，
/// 成败都记录以便退避；每次只测一个节点，把每条 512KB 的带宽测试分散到各轮。
/// 只写质量文件；当前选择由下一轮 `probe_routes` 按新数据重算并在变化时重连。
pub fn quality_routes(fleet: &Fleet) {
    let state = State::load();
    let now = util::now();
    for node in routes::probe_order(fleet) {
        let entry = state.entry(&node.name);
        let healthy: Vec<routes::Route> = routes::routes_here(fleet, node)
            .into_iter()
            .filter(|r| routes::TCP_TYPES.contains(&r.kind.as_str()) && !r.host.is_empty() && routes::healthy(&routes::history_of(&entry, &r.name)))
            .collect();
        let top = healthy.iter().map(|r| r.priority).max().unwrap_or(0);
        let tier: Vec<&routes::Route> = healthy.iter().filter(|r| r.priority == top).collect();
        if tier.len() < 2 {
            continue;
        }
        let stale: Vec<&&routes::Route> = tier.iter().filter(|r| routes::quality_checked(&entry, &r.name).is_none_or(|at| now - at >= routes::QUALITY_RETRY)).collect();
        if stale.is_empty() {
            continue;
        }
        for route in stale {
            let mut errors: Vec<String> = Vec::new();
            let result = crate::route_probe::probe_route(fleet, node, route, crate::route_probe::MEASURE_TIMEOUT, 4, true, &mut |e| errors.push(e));
            let quality = result.as_ref().and_then(crate::route_probe::quality_of_result);
            if let Err(e) = State::save_quality(&node.name, &route.name, routes::quality_record(quality, util::now())) {
                warning(&format!("线路质量写入失败：{}", util::os_error(&e, Some(&State::quality_path()))));
                return;
            }
            match (&result, quality) {
                (_, Some(_)) => info(&format!("线路质量 {}/{}：{}", node.name, route.name, result.as_ref().map(|r| r.summary()).unwrap_or_default())),
                _ => info(&format!("线路质量 {}/{} 测量失败：{}", node.name, route.name, errors.first().cloned().unwrap_or_else(|| "交互样本全部超时".into()))),
            }
        }
        return;
    }
}

// ---- Clash ----

/// 场景自动切换与受管规则守护（Daemon.run 的 clash_tick）。
pub fn clash_tick() {
    use crate::clash_live::{self, TickFail};
    let me = config::load_node().name;
    for name in ["auto_tick", "guard_tick"] {
        let fleet = match config::load_fleet() {
            Ok(f) => f,
            Err(e) => {
                exception("Clash 定时任务失败", &e);
                continue;
            }
        };
        let settings = match &fleet.clash {
            Some(s) => s.clone(),
            // 没有 [clash] 时是默认的停用设置；[clash] 无效时重新解析一遍，取得与配置警告相同的说明。
            None if !fleet.raw.contains_key("clash") => crate::clash::ClashSettings::default(),
            None => match crate::clash::parse_settings(fleet.raw.get("clash")) {
                Ok(settings) => settings,
                Err(e) => {
                    exception("Clash 定时任务失败", &e);
                    continue;
                }
            },
        };
        let result = if name == "auto_tick" { clash_live::auto_tick(&settings, &me) } else { clash_live::guard_tick(&fleet, &settings, &me) };
        match result {
            Ok(note) if !note.is_empty() => info(&format!("Clash {note}")),
            Ok(_) => {}
            Err(TickFail::Crash(e)) => exception("Clash 定时任务失败", e.trim_start_matches('\u{1}')),
        }
    }
}

// ---- 角色巡检 ----

/// 守护进程的巡检线程：出错时报出线程名与说明。
pub fn patrol_tick_thread() {
    if let Err(e) = patrol_tick() {
        thread_crash("role-patrol", &e);
    }
}

/// 定时角色巡检；Err 是没有就地处理的错误。
pub fn patrol_tick() -> Result<(), String> {
    crate::patrol::tick()
}

// ---- 残留扫描 ----

pub fn residue_tick_thread() {
    if let Err(e) = crate::daemon_ticks::residue_tick() {
        thread_crash("role-residue", &e);
    }
}

// ---- VPS 流量 ----

/// 上游订阅缓存过期时重新下载一次，失败只记日志。
fn refresh_airport(fleet: &Fleet, moment: f64) {
    match crate::clash_compose::airport_tick(fleet, moment) {
        Ok(Some(error)) => warning(&format!("上游订阅刷新失败：{error}")),
        Ok(None) => {}
        // 订阅缓存、机密或 [clash_compose] 的写法超出本程序的核对范围：记警告。
        Err(_) => warning("上游订阅刷新失败：订阅缓存、机密或 [clash_compose] 的写法超出本程序支持的范围"),
    }
}

pub fn traffic_tick() -> String {
    match crate::traffic::daemon_tick(&refresh_airport) {
        Ok(note) => note,
        Err(e) => {
            thread_crash("traffic", &e);
            String::new()
        }
    }
}

// ---- 局域网 Tailnet 网关（Daemon.run 的 gateway_tick）----

static GATEWAY_BUSY: AtomicBool = AtomicBool::new(false);

/// 重建和重新发布可能要一两分钟，上一轮没结束时跳过。
pub fn gateway_tick() {
    if GATEWAY_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    match crate::tailnet_gateway::tick() {
        Ok(note) if !note.is_empty() => info(&format!("局域网网关：{note}")),
        Ok(_) => {}
        Err(e) => exception("局域网网关检查失败", &e),
    }
    GATEWAY_BUSY.store(false, Ordering::SeqCst);
}
