//! 配置备份：`hb backup {push,restore,status}` 与 `hb config rollback`。
//!
//! 舰队配置仓库以 git bundle（含完整历史）上传到 [backup] targets 中的每个 rclone 远端。

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::secret::py_str;
use crate::{config, config_cmd, fleetgit, hc, paths, pyjson, util};

fn parser() -> Parser {
    Parser {
        prog: "hb backup",
        description: "",
        args: vec![
            Arg::option(&["--from"], "source", ""),
            Arg::option(&["--at"], "at", ""),
            Arg::flag(&["--json"], "json", ""),
            Arg::positional("action", "").choices(&["push", "restore", "status"]),
        ],
    }
}

/// 把 JSON 值换算成整数：整数、浮点（截断）和数字字符串。
pub fn py_int(value: &Value) -> Result<i64, String> {
    match value {
        Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Value::Bool(b) => Ok(*b as i64),
        Value::String(s) => s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{s}'")),
        other => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type(other))),
    }
}

fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        _ => "str",
    }
}

pub(crate) fn targets() -> Result<(Vec<String>, i64), String> {
    let fleet = config::load_fleet()?;
    let raw = fleet.raw.get("backup").filter(|v| config::truthy(v)).and_then(Value::as_object).cloned().unwrap_or_default();
    let targets = raw.get("targets").and_then(Value::as_array).map(|t| t.iter().map(py_str).collect()).unwrap_or_default();
    let keep = match raw.get("keep") {
        Some(v) => py_int(v)?,
        None => 30,
    };
    Ok((targets, keep))
}

fn rclone() -> Result<String, String> {
    hc::which("rclone")
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| "未安装 rclone（备份到 R2 / Google Drive 需要它：https://rclone.org/install/）".into())
}

fn ok(output: &Option<std::process::Output>) -> bool {
    output.as_ref().is_some_and(|o| o.status.success())
}

fn backup_state() -> PathBuf {
    paths::state_dir().join("backup.json")
}

pub(crate) fn last_backup() -> serde_json::Map<String, Value> {
    fs::read_to_string(backup_state())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn push() -> Result<Vec<String>, String> {
    let (targets, keep) = targets()?;
    if targets.is_empty() {
        return Ok(vec!["未配置备份目标（fleet.toml 的 [backup] targets）".into()]);
    }
    if !fleetgit::is_repo() {
        return Ok(vec!["没有舰队配置仓库".into()]);
    }
    let rclone = rclone()?;
    let stamp = util::strftime_local("%Y%m%d-%H%M%S", util::now());
    let mut notes = Vec::new();
    {
        let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
        let name = format!("fleet-{stamp}.bundle");
        let bundle = tmp.0.join(&name).to_string_lossy().into_owned();
        fleetgit::git(&["bundle", "create", &bundle, "--all"], true, 60)?;
        for target in &targets {
            let dest = target.trim_end_matches('/');
            let mut good = true;
            for remote in [name.as_str(), "latest.bundle"] {
                let r = hc::run(&[rclone.clone(), "copyto".into(), bundle.clone(), format!("{dest}/{remote}")], Duration::from_secs(300), None);
                good = good && ok(&r);
            }
            notes.push(format!("{target}: {}", if good { "已备份" } else { "备份失败" }));
            if good {
                prune(&rclone, dest, keep);
            }
        }
    }
    let state = json!({"ts": util::now(), "head": fleetgit::head()});
    util::atomic_write(&backup_state(), pyjson::dumps(&state).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    Ok(notes)
}

fn prune(rclone: &str, dest: &str, keep: i64) {
    let r = hc::run(&[rclone.into(), "lsf".into(), dest.into(), "--include".into(), "fleet-*.bundle".into()], Duration::from_secs(60), None);
    let Some(out) = r.filter(|o| o.status.success()) else { return };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut names: Vec<&str> = text.split_whitespace().filter(|n| n.starts_with("fleet-")).collect();
    names.sort();
    if keep <= 0 {
        return;
    }
    let cut = names.len().saturating_sub(keep as usize);
    for name in &names[..cut] {
        hc::run(&[rclone.into(), "deletefile".into(), format!("{dest}/{name}")], Duration::from_secs(60), None);
    }
}

/// 汇总备份目标和最近一次备份，不访问远端。
fn status() -> Result<Value, String> {
    let (targets, keep) = targets()?;
    let last = last_backup();
    Ok(json!({
        "targets": targets, "keep": keep,
        "last_at": last.get("ts").cloned().unwrap_or(Value::Null),
        "last_head": last.get("head").cloned().unwrap_or(Value::Null),
        "rclone": hc::which("rclone").is_some(),
    }))
}

/// 从 rclone 远端恢复配置仓库；未指定来源时依次尝试 HB_BACKUP 或 fleet.toml 里的目标。
pub fn restore(source: Option<&str>, at: Option<&str>) -> Result<Vec<String>, String> {
    let candidates: Vec<String> = match source.filter(|s| !s.is_empty()) {
        Some(s) => vec![s.to_string()],
        None => match std::env::var("HB_BACKUP").ok().filter(|v| !v.is_empty()) {
            Some(v) => vec![v],
            None => targets()?.0,
        },
    };
    if candidates.is_empty() {
        return Ok(vec!["不知道从哪里恢复：请用 --from 指定 rclone 远端，例如 r2:hf-backup".into()]);
    }
    let rclone = rclone()?;
    let fleet_dir = fleetgit::fleet_dir();
    for target in &candidates {
        let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
        let local = tmp.0.join("latest.bundle").to_string_lossy().into_owned();
        let r = hc::run(
            &[rclone.clone(), "copyto".into(), format!("{}/latest.bundle", target.trim_end_matches('/')), local.clone()],
            Duration::from_secs(300),
            None,
        );
        if !ok(&r) {
            continue;
        }
        if fleetgit::is_repo() {
            let moved = fleet_dir.with_file_name(format!("fleet.before-restore-{}", util::now() as i64));
            fs::rename(&fleet_dir, &moved).map_err(|e| util::os_error(&e, Some(&fleet_dir)))?;
        }
        if let Some(parent) = fleet_dir.parent() {
            fs::create_dir_all(parent).map_err(|e| util::os_error(&e, Some(parent)))?;
        }
        let c = hc::run(&["git".into(), "clone".into(), "-q".into(), local, fleet_dir.to_string_lossy().into_owned()], Duration::from_secs(60), None);
        if !ok(&c) {
            continue;
        }
        fleetgit::git(&["remote", "remove", "origin"], false, 60)?;
        let mut notes = vec![format!("已从 {target} 恢复配置")];
        if let Some(at) = at.filter(|a| !a.is_empty()) {
            notes.extend(rollback(at)?);
        }
        return Ok(notes);
    }
    Ok(vec!["所有备份目标都无法恢复".into()])
}

/// 把配置内容回滚到某个提交或日期（生成一个新提交，历史保留）。
pub fn rollback(at: &str) -> Result<Vec<String>, String> {
    let mut rev = fleetgit::git(&["rev-list", "-1", &format!("--before={at}"), "HEAD"], false, 60)?.stdout.trim().to_string();
    if rev.is_empty() {
        rev = fleetgit::git(&["rev-parse", "--verify", &format!("{at}^{{commit}}")], false, 60)?.stdout.trim().to_string();
    }
    if rev.is_empty() {
        return Ok(vec![format!("找不到 {at} 对应的配置版本")]);
    }
    {
        let _lock = fleetgit::config_lock()?;
        fleetgit::git(&["checkout", &rev, "--", "."], true, 60)?;
    }
    let short: String = rev.chars().take(8).collect();
    Ok(config_cmd::publish(&format!("回滚配置到 {at}（{short}）")))
}

fn run(m: &crate::args::Matches) -> Result<i32, String> {
    match m.value("action").unwrap_or("") {
        "status" => {
            let data = status()?;
            if m.flag("json") {
                println!("{}", pyjson::dumps_indent(&data, 2));
            } else if data["targets"].as_array().is_none_or(|t| t.is_empty()) {
                println!("还没有配置异地备份。在 fleet.toml 的 [backup] targets 写入 rclone 路径，例如 \"r2:hf-backup\"。");
            } else {
                let when = match &data["last_at"] {
                    v if config::truthy(v) => util::strftime_local("%Y-%m-%d %H:%M", v.as_f64().unwrap_or(0.0)),
                    _ => "从未".into(),
                };
                let targets: Vec<&str> = data["targets"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
                println!("目标：{}\n保留：{} 份\n最近备份：{when}", targets.join("、"), data["keep"]);
            }
        }
        "push" => config_cmd::print_notes(push()?),
        _ => config_cmd::print_notes(restore(m.value("source"), m.value("at"))?),
    }
    Ok(0)
}

pub fn main(args: &[OsString]) -> i32 {
    let m = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match run(&m) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
