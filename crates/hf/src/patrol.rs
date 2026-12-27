//! 角色巡检。
//!
//! `hb role patrol` 与守护进程的定时巡检都只读，结果写入 patrol.json。扩展的审计经扩展点 `patrol` 并入：
//! 命令行沿用扩展上次的结果，守护进程让扩展重新检查。
//!
//! 定时巡检默认关闭，在 fleet.toml 中设置 [patrol] enabled = true 后由控制端守护进程运行。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet, Node, truthy};
use crate::roles::{self, Devices, Finding};
use crate::{fleetgit, hc, paths, pyjson, util};

pub fn state_file() -> PathBuf {
    paths::state_dir().join("patrol.json")
}

pub fn load_state() -> Map<String, Value> {
    std::fs::read_to_string(state_file()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn key(item: &Finding) -> String {
    format!("{}|{}|{}|{}", item.device, item.role, item.check, item.state)
}

/// 生成巡检快照；只有上次不存在的问题才算新增。
pub(crate) fn summarize(findings: &[Finding], previous: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let problems: Vec<&Finding> = findings.iter().filter(|f| f.state != "ok").collect();
    let known: Vec<String> = match previous.get("keys") {
        Some(Value::Array(list)) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => vec![],
    };
    let mut keys: Vec<String> = problems.iter().map(|f| key(f)).collect();
    keys.sort();
    let mut out = Map::new();
    out.insert("at".into(), json!(now));
    out.insert("summary".into(), Value::Object(roles::summary(findings)));
    out.insert("keys".into(), json!(keys));
    out.insert("new".into(), Value::Array(problems.iter().filter(|f| !known.contains(&key(f))).map(|f| f.to_json()).collect()));
    out.insert("excess".into(), Value::Array(roles::audit(findings).into_iter().map(Value::Object).collect()));
    out.insert("blocked".into(), Value::Array(problems.iter().filter(|f| f.state == "blocked").map(|f| f.to_json()).collect()));
    out.insert(
        "config".into(),
        Value::Array(problems.iter().filter(|f| f.role == "member" && f.check == "config" && f.state == "drift").map(|f| f.to_json()).collect()),
    );
    out
}

/// 执行一次只读巡检并保存结果。
pub fn run_once(fleet: &Fleet, devices: &Devices) -> Result<Map<String, Value>, String> {
    let mut found = roles::evaluate(fleet, devices, None, true)?;
    let names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
    found.extend(drift_findings(fleet, &names));
    let ext = crate::ext::patrol(true, &names);
    found.extend(ext.iter().flat_map(|e| e.findings.iter().cloned()));
    let previous = load_state();
    let mut result = summarize(&found, &previous, crate::pyos::now());
    if let Some(ext) = ext {
        ext.store(&mut result);
    }
    util::atomic_write(&state_file(), pyjson::dumps(&Value::Object(result.clone())).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    Ok(result)
}

// ---- 定时巡检 ----

const DEFAULT_INTERVAL: i64 = 3600;
const MIN_INTERVAL: i64 = 300;

/// 无效配置按关闭处理。
pub fn settings(fleet: &Fleet) -> (bool, i64) {
    let Some(Value::Object(raw)) = fleet.raw.get("patrol") else { return (false, DEFAULT_INTERVAL) };
    if raw.get("enabled") != Some(&Value::Bool(true)) {
        return (false, DEFAULT_INTERVAL);
    }
    match raw.get("interval") {
        None => (true, DEFAULT_INTERVAL.max(MIN_INTERVAL)),
        Some(Value::Number(n)) if n.is_i64() => (true, n.as_i64().unwrap_or(0).max(MIN_INTERVAL)),
        Some(Value::Number(n)) if n.is_u64() => (true, i64::MAX),
        _ => (false, DEFAULT_INTERVAL),
    }
}

/// 换算成浮点数：缺省、空值为 0，数字文本可解析；其余报错。
fn py_float(value: Option<&Value>) -> Result<f64, String> {
    match value.filter(|v| truthy(v)) {
        None => Ok(0.0),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(Value::String(s)) => crate::devcall::strip(s).parse::<f64>().map_err(|_| format!("could not convert string to float: {}", crate::pyos::py_repr(&json!(s)))),
        Some(other) => Err(format!("float() argument must be a string or a real number, not '{}'", crate::devcall::py_type(other))),
    }
}

/// 守护进程定期调用；未启用、非控制端或未到时间时不做任何事。Err 是没有就地处理的错误。
pub fn tick() -> Result<(), String> {
    let fleet = config::load_fleet()?;
    let (enabled, interval) = settings(&fleet);
    if !enabled || !config::load_node().controller {
        return Ok(());
    }
    if util::now() - py_float(load_state().get("at"))? < interval as f64 {
        return Ok(());
    }
    if let Err(e) = crate::role_overlay::strict() {
        util::log("WARNING", &format!("角色巡检失败：{e}"));
        return Ok(());
    }
    let (devices, errors) = match roles::load_declared(&fleet) {
        Ok(v) => v,
        Err(e) => {
            util::log("WARNING", &format!("角色巡检失败：{e}"));
            return Ok(());
        }
    };
    if !errors.is_empty() {
        util::log("WARNING", &format!("角色巡检失败：{}", errors.join("；")));
        return Ok(());
    }
    // 取值错误只记警告，其余错误交给调用方。
    let mut found = match roles::evaluate(&fleet, &devices, None, true) {
        Ok(found) => found,
        Err(e) if crate::role_live::value_error(&e) => {
            util::log("WARNING", &format!("角色巡检失败：{e}"));
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let mut ext_note = (String::new(), false);
    let result = (|| -> Result<Map<String, Value>, String> {
        let names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
        found.extend(drift_findings(&fleet, &names));
        let ext = crate::ext::patrol(false, &names);
        found.extend(ext.iter().flat_map(|e| e.findings.iter().cloned()));
        let previous = load_state();
        let mut result = summarize(&found, &previous, crate::pyos::now());
        if let Some(ext) = ext {
            ext_note = (ext.note(), ext.alerted());
            ext.store(&mut result);
        }
        let path = state_file();
        util::atomic_write(&path, pyjson::dumps(&Value::Object(result.clone())).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
        Ok(result)
    })();
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            util::log("WARNING", &format!("角色巡检失败：{e}"));
            return Ok(());
        }
    };
    let count = |k: &str| result.get(k).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let mut note = format!("新增 {} 项，越权 {} 项，阻断 {} 项，配置异常 {} 项", count("new"), count("excess"), count("blocked"), count("config"));
    note += &ext_note.0;
    if count("new") + count("excess") + count("blocked") + count("config") > 0 || ext_note.1 {
        util::log("WARNING", &format!("角色巡检：{note}"));
    }
    Ok(())
}

// ---- 配置仓库漂移 ----

/// 发布后节点需要时间拉取，超过宽限期仍落后才报告。
const BEHIND_GRACE: f64 = 900.0;
const READ_SCRIPT: &str = "cd \"$HOME/.config/hb/fleet\" 2>/dev/null || { echo missing; exit 0; }; printf \"%s %s\\n\" \"$(git rev-parse HEAD)\" \"$(git status --porcelain | wc -l | tr -d \" \")\"";
const STEP: &str = "git -C ~/.config/hb/fleet log --oneline origin/main..HEAD，确认本地提交后再同步";

fn git(args: &[&str]) -> (i32, String) {
    let mut argv: Vec<String> = vec!["git".into(), "-C".into(), fleetgit::fleet_dir().to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|s| s.to_string()));
    match hc::run(&argv, Duration::from_secs(30), None) {
        None => (1, String::new()),
        Some(r) => (roles::exit_code(&r.status), String::from_utf8_lossy(&r.stdout).trim().to_string()),
    }
}

/// 取远端主线并更新跟踪引用，不改动工作区。
fn main_commit() -> Result<String, String> {
    let (code, branch) = git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]);
    let name = if code == 0 && !branch.is_empty() { branch.strip_prefix("origin/").unwrap_or(&branch).to_string() } else { "main".into() };
    if git(&["fetch", "-q", "origin", &name]).0 != 0 {
        return Err("无法读取远端舰队配置".into());
    }
    let (code, commit) = git(&["rev-parse", &format!("refs/remotes/origin/{name}")]);
    if code != 0 || commit.is_empty() {
        return Err("无法确定舰队配置主线".into());
    }
    Ok(commit)
}

fn finding(device: &str, state: &str, detail: &str, level: &str, step: &str) -> Finding {
    Finding::new(device, "member", "config", state, detail, level, step)
}

/// 用控制端的完整历史判断节点版本；控制端没有的提交一定不在主线上。
fn classify(device: &str, head: &str, dirty: i64, main: &str, now: f64) -> Finding {
    let hex = head.len() >= 40 && head.len() <= 64 && head.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    if !hex {
        return finding(device, "unknown", "无法读取配置版本", "", "");
    }
    if git(&["cat-file", "-e", &format!("{head}^{{commit}}")]).0 != 0 || git(&["merge-base", "--is-ancestor", head, main]).0 != 0 {
        return finding(device, "drift", &format!("舰队配置已分叉，本地提交 {} 不在主线", &head[..7]), "manual", STEP);
    }
    if dirty != 0 {
        return finding(device, "drift", &format!("舰队配置有 {dirty} 个未提交改动"), "manual", "git -C ~/.config/hb/fleet status --short");
    }
    if head == main {
        return finding(device, "ok", "", "", "");
    }
    let listing = git(&["rev-list", "--reverse", &format!("{head}..{main}")]).1;
    let missing: Vec<&str> = listing.split_whitespace().collect();
    let first = missing.first().map(|m| git(&["show", "-s", "--format=%ct", m]).1).unwrap_or_default();
    if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) && first.parse::<f64>().is_ok_and(|t| now - t < BEHIND_GRACE) {
        return finding(device, "ok", "", "", "");
    }
    finding(device, "drift", &format!("舰队配置落后主线 {} 个提交", missing.len()), "manual", "git -C ~/.config/hb/fleet pull --ff-only")
}

/// 读节点的配置版本：Ok((HEAD, 未提交改动数)) 或 Err(说明)。
fn read(node: &Node, local: &str) -> Result<(String, i64), String> {
    const OFFLINE: &str = "无法连接节点，未核对配置版本";
    let result = if node.name == local {
        hc::run(&["sh".into(), "-c".into(), READ_SCRIPT.into()], Duration::from_secs(15), None)
    } else {
        roles::hc_exec(node.hc(), READ_SCRIPT, 15).ok()
    };
    let Some(result) = result.filter(|r| r.status.success()) else { return Err(OFFLINE.into()) };
    let text = String::from_utf8_lossy(&result.stdout).into_owned();
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts == ["missing"] {
        return Err("节点上没有舰队配置仓库".into());
    }
    if parts.len() != 2 || parts[1].is_empty() || !parts[1].chars().all(|c| c.is_ascii_digit()) {
        return Err("无法读取配置版本".into());
    }
    Ok((parts[0].to_string(), parts[1].parse().unwrap_or(i64::MAX)))
}

/// 逐节点核对配置版本；离线节点记为未知，不当作异常。
pub fn drift_findings(fleet: &Fleet, names: &[String]) -> Vec<Finding> {
    let wanted: BTreeSet<&String> = names.iter().collect();
    let nodes: Vec<&Node> = fleet.nodes.iter().filter(|n| wanted.contains(&n.name) && !n.raw.get("maintenance").is_some_and(config::truthy)).collect();
    if nodes.is_empty() {
        return vec![];
    }
    let local = config::load_node().name;
    let main = match main_commit() {
        Ok(m) => m,
        Err(e) => return vec![finding(&local, "unknown", &e, "", "")],
    };
    let now = crate::pyos::now();
    let mut states: Vec<Result<(String, i64), String>> = Vec::new();
    for batch in nodes.chunks(6) {
        let got: Vec<Result<(String, i64), String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch.iter().map(|n| scope.spawn(|| read(n, &local))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("无法读取配置版本".into()))).collect()
        });
        states.extend(got);
    }
    nodes
        .iter()
        .zip(states)
        .map(|(node, state)| match state {
            Err(text) => finding(&node.name, "unknown", &text, "", ""),
            Ok((head, dirty)) => classify(&node.name, &head, dirty, &main, now),
        })
        .collect()
}
