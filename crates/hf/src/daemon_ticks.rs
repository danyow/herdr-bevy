//! 控制端守护进程的定时任务与消费线程。
//!
//! 这些函数由控制端主循环（daemon_loop.rs）调用；选路探测、Clash、巡检、流量与局域网网关在 daemon_ctl.rs。
//! 约定测试经环境变量 HB_DAEMON_TICK 单独运行其中一项（见 run_tick）。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, truthy};
use crate::pyos::py_str;
use crate::{apply, backup, derp, fleet_ops, fleet_sync, fleetgit, hc, monitor, monitor_sample, mountjobs, paths, pyjson, residue, role_catalog, roles, util};

fn info(msg: &str) {
    util::log("INFO", msg);
}

fn warning(msg: &str) {
    util::log("WARNING", msg);
}

fn exception(msg: &str, detail: &str) {
    util::log("ERROR", &format!("{msg}\n{detail}"));
}

fn head8(text: &str) -> String {
    text.chars().take(8).collect()
}

/// 换算成浮点数：数字与数字文本，缺省与空值为 0；其他值报错。
fn py_float(value: Option<&Value>) -> Result<f64, String> {
    match value.filter(|v| truthy(v)) {
        None => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| format!("could not convert string to float: {}", crate::pyos::py_repr(&json!(s)))),
        Some(other) => Err(format!("float() argument must be a string or a real number, not '{}'", crate::devcall::py_type(other))),
    }
}

// ---- 配置通知队列（configsync）----

const RETRY_SECONDS: f64 = 30.0;
const POLL_SECONDS: u64 = 5;
const MARKER: &str = "HB_CONFIG_STATE ";

fn queue_path() -> std::path::PathBuf {
    paths::state_dir().join("config-notifications.json")
}

fn queue_lock() -> Result<util::Lock, String> {
    let path = paths::state_dir().join("config-notifications.lock");
    util::lock_exclusive(&path, false).map_err(|e| util::os_error(&e, Some(&path)))
}

/// 读取队列；损坏的旧状态视为空队列。
fn load_queue() -> Map<String, Value> {
    std::fs::read(queue_path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn write_queue(state: &Map<String, Value>) -> Result<(), String> {
    if state.is_empty() {
        let _ = std::fs::remove_file(queue_path());
        return Ok(());
    }
    util::atomic_write(&queue_path(), pyjson::dumps(&Value::Object(state.clone())).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

/// 单台节点拉取失败：说明与节点实际 HEAD。
struct PullError {
    message: String,
    head: String,
}

/// 从远程回执中取得实际 HEAD 与去敏后的错误摘要。
fn parse_reply(output: &std::process::Output, expected: &str) -> Result<String, PullError> {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let (mut actual, mut applied, mut status_error) = (String::new(), String::new(), String::new());
    let mut kept: Vec<&str> = Vec::new();
    for line in crate::roles::splitlines(&stdout) {
        if let Some(rest) = line.strip_prefix(MARKER) {
            if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(rest) {
                let text = |k: &str| payload.get(k).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                actual = text("head");
                applied = text("applied_head");
                status_error = text("last_error");
            }
            continue;
        }
        kept.push(line);
    }
    let joined = kept.join("\n");
    let reason = [joined.as_str(), stderr.as_str(), status_error.as_str()].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("\n").trim().to_string();
    let code = roles::exit_code(&output.status);
    if code != 0 {
        let message = if reason.is_empty() { format!("节点命令退出码 {code}") } else { reason };
        return Err(PullError { message, head: actual });
    }
    if actual != expected {
        let shown = if actual.is_empty() { "缺失".to_string() } else { head8(&actual) };
        return Err(PullError { message: format!("节点 HEAD 回读 {shown}，预期 {}", head8(expected)), head: actual });
    }
    if applied != expected {
        let shown = if applied.is_empty() { "缺失".to_string() } else { head8(&applied) };
        return Err(PullError { message: format!("节点已应用 {shown}，预期 {}", head8(expected)), head: actual });
    }
    Ok(actual)
}

/// 向单台节点发送不含配置内容的拉取通知。
fn notify(machine: &str, version: &str) -> Result<String, PullError> {
    let command = format!(
        "HB_BIN=\"$HOME/.local/bin/hb\"; [ -x \"$HB_BIN\" ] || HB_BIN=$(command -v hb 2>/dev/null || true); \
         if [ -z \"$HB_BIN\" ]; then echo \"找不到 hb\" >&2; exit 127; fi; \"$HB_BIN\" config pull --expected {}; rc=$?; \
         printf \"\\n{MARKER}\"; \"$HB_BIN\" config status --json | tr \"\\n\" \" \" || true; printf \"\\n\"; exit \"$rc\"",
        crate::work::shell_quote(version)
    );
    let output = fleet_ops::hc_exec_input(machine, &command, 150, None).map_err(|message| PullError { message, head: String::new() })?;
    parse_reply(&output, version)
}

/// 在线的 hc 机器。
fn connected_machines() -> Result<HashSet<String>, String> {
    let data = hc::call(&["machine", "ls"], Duration::from_secs(20))?;
    let rows = match &data {
        Value::Null => vec![],
        Value::Object(map) => match map.get("machines") {
            Some(Value::Array(rows)) => rows.clone(),
            Some(other) => return Err(format!("CRASH:'{}' object is not iterable", crate::devcall::py_type(other))),
            None => vec![],
        },
        other if truthy(other) => return Err(format!("CRASH:'{}' object has no attribute 'get'", crate::devcall::py_type(other))),
        _ => vec![],
    };
    Ok(rows.iter().filter(|r| r.get("state").and_then(Value::as_str) == Some("connected")).map(|r| r.get("name").map(py_str).unwrap_or_else(|| "None".into())).collect())
}

/// 尝试所有到期节点；返回本轮是否处理了队列。
pub fn dispatch_once() -> Result<bool, String> {
    if !config::load_node().controller {
        return Ok(false);
    }
    let snapshot = load_queue();
    let target = snapshot.get("target").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let nodes = snapshot.get("nodes").and_then(Value::as_object).cloned().unwrap_or_default();
    if target.is_empty() || nodes.is_empty() {
        if !snapshot.is_empty() {
            let _lock = queue_lock()?;
            if load_queue().get("target") == Some(&json!(target)) {
                write_queue(&Map::new())?;
            }
        }
        return Ok(false);
    }
    let now = util::now();
    let mut due: Vec<(String, Map<String, Value>)> = Vec::new();
    for (name, row) in &nodes {
        let Some(row) = row.as_object() else { continue };
        if row.get("state").and_then(Value::as_str) == Some("applied") {
            continue;
        }
        if py_float(row.get("retry_at"))? <= now {
            due.push((name.clone(), row.clone()));
        }
    }
    if due.is_empty() {
        return Ok(false);
    }
    let connected = match connected_machines() {
        Ok(c) => c,
        Err(e) if e.starts_with("CRASH:") => return Err(e["CRASH:".len()..].to_string()),
        Err(e) => {
            let _lock = queue_lock()?;
            let mut current = load_queue();
            if current.get("target") == Some(&json!(target)) {
                current.insert("last_error".into(), json!(format!("无法读取在线节点：{e}")));
                current.insert("updated_at".into(), json!(util::now()));
                write_queue(&current)?;
            }
            warning(&format!("配置通知 {}：无法读取在线节点：{e}", head8(&target)));
            return Ok(true);
        }
    };
    let mut results: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut online: Vec<(String, String, Map<String, Value>)> = Vec::new();
    for (name, row) in &due {
        let machine = row.get("machine").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| name.clone());
        if connected.contains(&machine) {
            online.push((name.clone(), machine, row.clone()));
        } else {
            let mut r = Map::new();
            r.insert("state".into(), json!("pending"));
            r.insert("retry_at".into(), json!(util::now() + RETRY_SECONDS));
            r.insert("last_error".into(), json!("节点离线"));
            results.push((name.clone(), r));
        }
    }
    // 单节点失败不能阻塞其他节点；最多 8 个并行。
    for chunk in online.chunks(8) {
        let handles: Vec<_> = chunk
            .iter()
            .cloned()
            .map(|(name, machine, current)| {
                let target = target.clone();
                std::thread::spawn(move || {
                    let started = util::now();
                    let attempts = current.get("attempts").filter(|v| truthy(v)).map(backup::py_int).unwrap_or(Ok(0)).unwrap_or(0) + 1;
                    let mut r = Map::new();
                    match notify(&machine, &target) {
                        Ok(actual) => {
                            r.insert("state".into(), json!("applied"));
                            r.insert("attempts".into(), json!(attempts));
                            r.insert("retry_at".into(), json!(0));
                            r.insert("last_error".into(), json!(""));
                            r.insert("head".into(), json!(actual));
                            r.insert("last_attempt".into(), json!(started));
                            r.insert("applied_at".into(), json!(util::now()));
                        }
                        Err(e) => {
                            let head = if e.head.is_empty() { current.get("head").filter(|v| truthy(v)).cloned().unwrap_or(json!("")) } else { json!(e.head) };
                            r.insert("state".into(), json!("pending"));
                            r.insert("attempts".into(), json!(attempts));
                            r.insert("retry_at".into(), json!(util::now() + RETRY_SECONDS));
                            r.insert("last_error".into(), json!(e.message));
                            r.insert("head".into(), head);
                            r.insert("last_attempt".into(), json!(started));
                        }
                    }
                    (name, r)
                })
            })
            .collect();
        results.extend(handles.into_iter().filter_map(|h| h.join().ok()));
    }
    let _lock = queue_lock()?;
    let mut current = load_queue();
    if current.get("target") != Some(&json!(target)) {
        return Ok(true); // 本轮完成前已有更新版本，旧结果必须丢弃
    }
    let mut current_nodes = current.get("nodes").and_then(Value::as_object).cloned().unwrap_or_default();
    for (name, result) in &results {
        let Some(Value::Object(row)) = current_nodes.get_mut(name) else { continue };
        for (k, v) in result {
            row.insert(k.clone(), v.clone());
        }
        let display = row.get("display").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| name.clone());
        let head = result.get("head").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "未知".into());
        if result.get("state").and_then(Value::as_str) == Some("applied") {
            info(&format!("配置通知 {}：{display} 已应用 {}", head8(&target), head8(&py_str(&result["head"]))));
        } else if result.get("last_error").and_then(Value::as_str) == Some("节点离线") {
            info(&format!("配置通知 {}：{display} 离线，保留待重试（本机 {}）", head8(&target), head8(&head)));
        } else {
            let error = result.get("last_error").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "未知错误".into());
            warning(&format!("配置通知 {}：{display} 拉取失败（本机 {}）：{error}", head8(&target), head8(&head)));
        }
    }
    if current.get("nodes").is_some_and(Value::is_object) {
        current.insert("nodes".into(), Value::Object(current_nodes.clone()));
    }
    current.insert("last_error".into(), json!(""));
    current.insert("updated_at".into(), json!(util::now()));
    let outstanding = current_nodes.values().any(|row| row.as_object().is_some_and(|r| r.get("state").and_then(Value::as_str) != Some("applied")));
    let empty = Map::new();
    write_queue(if outstanding { &current } else { &empty })?;
    Ok(true)
}

/// 控制端守护进程循环；普通节点会快速返回而不参与通知调度。
pub fn configsync_consume() -> ! {
    loop {
        if let Err(e) = dispatch_once() {
            exception("配置通知队列处理失败", &e);
        }
        std::thread::sleep(Duration::from_secs(POLL_SECONDS));
    }
}

// ---- 会话挂载待办 ----

/// 持续推进会话挂载待办：mount_once（本机挂载）或 distribute_once（配置分发）。
pub fn mount_consume(name: &'static str, work: fn() -> Result<(), String>) -> ! {
    loop {
        if let Err(e) = work() {
            exception(&format!("挂载待办处理失败（{name}）"), &e);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn mount_once_consume() -> ! {
    mount_consume("mount_once", mountjobs::mount_once)
}

pub fn distribute_once_consume() -> ! {
    mount_consume("distribute_once", mountjobs::distribute_once)
}

// ---- 资源采样 ----

static MONITOR_BUSY: AtomicBool = AtomicBool::new(false);

/// 由控制端守护进程调用；上一轮未结束或未到间隔时直接返回。
pub fn monitor_tick() -> String {
    if MONITOR_BUSY.swap(true, Ordering::SeqCst) {
        return String::new();
    }
    let result = (|| -> Result<String, String> {
        let fleet = config::load_fleet()?;
        let settings = monitor::settings(&fleet);
        if !settings.get("enabled").is_some_and(truthy) || !config::load_node().controller {
            return Ok(String::new());
        }
        let interval = settings.get("interval").and_then(Value::as_i64).unwrap_or(60) as f64;
        let (at, previous) = monitor::load_state_at();
        if util::now() - at < interval - 1.0 {
            return Ok(String::new());
        }
        let rows = monitor_sample::run_once(&fleet, previous.into_iter().map(|(k, s)| (k, s.0)).collect())?;
        let failed = rows.iter().filter(|(_, r)| r.get("error").is_some_and(truthy)).count();
        Ok(if failed > 0 { format!("{failed} 台设备采样失败") } else { String::new() })
    })();
    MONITOR_BUSY.store(false, Ordering::SeqCst);
    result.unwrap_or_else(|e| {
        warning(&format!("资源采样失败：{e}"));
        String::new()
    })
}


// ---- DERP 白名单 ----

/// 新设备入网后补进自建 DERP 的准入白名单；只在控制端运行。
pub fn derp_tick() {
    let result = (|| -> Result<String, String> {
        if !config::load_node().controller {
            return Ok(String::new());
        }
        let fleet = config::load_fleet()?;
        derp::sync(&fleet, false).map(|notes| notes.join("；")).map_err(|e| e.text().to_string())
    })();
    match result {
        Ok(note) if !note.is_empty() => info(&format!("DERP {note}")),
        Ok(_) => {}
        Err(e) => exception("DERP 白名单同步失败", &e),
    }
}

// ---- 残留扫描 ----

const RESIDUE_DEFAULT_INTERVAL: i64 = 86400;
const RESIDUE_MIN_INTERVAL: i64 = 3600;

/// 定时扫描默认关闭，需要 [residue] enabled = true。
fn residue_schedule(fleet: &config::Fleet) -> (bool, i64) {
    let Some(Value::Object(raw)) = fleet.raw.get("residue") else { return (false, RESIDUE_DEFAULT_INTERVAL) };
    if raw.get("enabled") != Some(&Value::Bool(true)) {
        return (false, RESIDUE_DEFAULT_INTERVAL);
    }
    match raw.get("interval") {
        None => (true, RESIDUE_DEFAULT_INTERVAL.max(RESIDUE_MIN_INTERVAL)),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => (true, n.as_i64().unwrap_or(i64::MAX).max(RESIDUE_MIN_INTERVAL)),
        _ => (false, RESIDUE_DEFAULT_INTERVAL),
    }
}

/// 由控制端守护进程调用，只扫描和记录，绝不清理。
pub fn residue_tick() -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let (enabled, interval) = residue_schedule(&fleet);
    if !enabled || !config::load_node().controller {
        return Ok(String::new());
    }
    if util::now() - residue::load_state(&fleet).0 < interval as f64 {
        return Ok(String::new());
    }
    let scanned = (|| -> Result<Vec<residue::DeviceScan>, String> {
        let (devices, errors) = roles::load_declared(&fleet)?;
        if !errors.is_empty() {
            return Err(errors.join("；"));
        }
        let catalog = role_catalog::load()?;
        let rows = residue::scan(&fleet, &devices, None, &catalog);
        residue::save_state(&fleet, &rows, true)?;
        Ok(rows)
    })();
    let rows = match scanned {
        Ok(rows) => rows,
        Err(e) => {
            warning(&format!("残留扫描失败：{e}"));
            return Ok(String::new());
        }
    };
    let note = format!("{} 台设备有资源告警", rows.iter().filter(|r| !r.alerts.is_empty()).count());
    info(&format!("残留扫描：{note}"));
    Ok(note)
}

// ---- hc 机器网格 ----

static MACHINES_BUSY: AtomicBool = AtomicBool::new(false);

/// 控制端定期补登记缺失的 hc 机器、修复失效的登记；上一轮没结束时跳过。
pub fn machines_tick() {
    if MACHINES_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    match fleet_sync::sync_machines(false) {
        Ok(notes) => {
            for note in notes {
                info(&format!("hc 机器网格：{note}"));
            }
        }
        Err(e) => exception("补登记 hc 机器失败", &e),
    }
    MACHINES_BUSY.store(false, Ordering::SeqCst);
}

// ---- 每小时维护 ----

const DAY: f64 = 86400.0;

/// 控制端每小时调用：配置有变化或距上次备份超过一天时备份。
pub fn backup_auto() -> Result<(), String> {
    if !config::load_node().controller || !fleetgit::is_repo() || backup::targets()?.0.is_empty() {
        return Ok(());
    }
    let last = backup::last_backup();
    let ts = last.get("ts").map(|v| py_float(Some(v))).unwrap_or(Ok(0.0))?;
    if last.get("head") == Some(&json!(fleetgit::head())) && util::now() - ts < DAY {
        return Ok(());
    }
    match backup::push() {
        Ok(notes) => {
            for note in notes {
                info(&format!("备份：{note}"));
            }
        }
        Err(e) => warning(&format!("备份失败：{e}")),
    }
    Ok(())
}

/// 每小时：配置过期则拉取应用，按需备份。
pub fn maintenance() -> Result<(), String> {
    apply::apply(true, "")?;
    backup_auto()
}

// ---- 约定测试入口 ----

/// HB_DAEMON_TICK=<名字> 时只运行一项定时任务一次后退出（供约定测试使用）。
pub fn run_tick(name: &str) -> i32 {
    let result: Result<(), String> = match name {
        "configsync" => dispatch_once().map(|_| ()),
        "monitor" => {
            monitor_tick();
            Ok(())
        }
        "derp" => {
            derp_tick();
            Ok(())
        }
        "residue" => residue_tick().map(|_| ()),
        "machines" => {
            machines_tick();
            Ok(())
        }
        "maintenance" => maintenance(),
        "probe" => config::load_fleet().map(|fleet| crate::daemon_ctl::probe_routes(&fleet)),
        "quality" => config::load_fleet().map(|fleet| crate::daemon_ctl::quality_routes(&fleet)),
        "clash" => {
            crate::daemon_ctl::clash_tick();
            Ok(())
        }
        "patrol" => crate::daemon_ctl::patrol_tick(),
        "traffic" => {
            crate::daemon_ctl::traffic_tick();
            Ok(())
        }
        "gateway" => {
            crate::daemon_ctl::gateway_tick();
            Ok(())
        }
        other => match other.split_once('/') {
            Some((ext, name)) => crate::ext_daemon::run_once(ext, name),
            None => Err(format!("未知的定时任务：{other}")),
        },
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
