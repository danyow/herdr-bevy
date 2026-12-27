//! SSH 策略接收端。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Fleet};
use crate::ssh_access::{self, Policy, Verified};
use crate::{hc, paths, routes, ssh_keyfiles, util};

pub fn request(policy: &Policy, node: &str, mode: &str) -> Value {
    let device = policy.device(node).unwrap();
    let digest: String = Sha256::digest(ssh_access::to_json(&policy.data).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    json!({
        "mode": mode, "account": device["account"], "mount": device.get("mount").cloned().unwrap_or(Value::Null),
        "revision": policy.revision(), "active": policy.active(), "digest": digest,
        "fingerprints": policy.fingerprints().into_iter().collect::<Vec<_>>(),
        "block": ssh_keyfiles::block_for(&policy.incoming(node), &policy.forwards(node)),
    })
}

/// 用本机固定的签名公钥验签，应用授权并回读本机连接状态（receive）。返回的 Map 保持键的顺序。
pub fn receive(document: &Map<String, Value>, mode: &str, fleet: &Fleet, expected: &str) -> Result<Map<String, Value>, String> {
    let me = config::load_node().name;
    if !expected.is_empty() && me != expected {
        return Err(format!("接收端登记为 {me}，预期是 {expected}"));
    }
    let _lock = util::lock_exclusive(&paths::state_dir().join("ssh-receive.lock"), false).map_err(|e| util::os_error(&e, None))?;
    let Verified::Current(policy) = ssh_access::verify_document(document, true, false)? else { unreachable!() };
    let previous = ssh_access::accepted(false, true)?;
    let current = Verified::Current(Policy { data: policy.data.clone() });
    ssh_access::check_revision(&current, previous.as_ref())?;
    if mode == "apply" {
        // 先持久化已经接受的版本。即便授权文件写失败，旧版本也无法覆盖。
        util::atomic_write(&ssh_access::accepted_path(), ssh_access::to_json(&Value::Object(document.clone())).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    }
    let row = policy.device(&me);
    if row.is_none_or(|r| r["kind"] == "ssh") {
        let mut out = Map::new();
        out.insert("revision".into(), json!(policy.revision()));
        out.insert("issues".into(), json!(["本机未登记为 HB 接收端"]));
        out.insert("sessions".into(), json!([]));
        return Ok(out);
    }
    let row = row.unwrap();
    let account = row["account"].as_str().unwrap_or("");
    if ssh_keyfiles::account_name() != account {
        return Err(format!("本机运行账户与 {me} 的受管账号 {account} 不符"));
    }
    let mut result: Map<String, Value> = if row["kind"] == "mount" {
        let mut m = Map::new();
        m.insert("revision".into(), json!(policy.revision()));
        m.insert("issues".into(), json!([]));
        m
    } else {
        match ssh_keyfiles::reconcile(&request(&policy, &me, mode)) {
            Ok(Value::Object(m)) => m,
            Ok(_) => unreachable!(),
            Err(e) => {
                let mut m = Map::new();
                m.insert("revision".into(), json!(policy.revision()));
                m.insert("error".into(), json!(e));
                m.insert("issues".into(), json!([]));
                m
            }
        }
    };
    result.insert("sessions".into(), json!([]));
    if mode == "apply" && policy.active() {
        let sessions = (|| -> Result<Vec<String>, String> {
            crate::sshconfig::install(fleet, Some(&policy), &routes::hf_bin())?;
            let mut issues = reconcile_sessions(fleet, &policy);
            let migration = paths::state_dir().join("ssh-hc-migration.json");
            let isolated = policy.data["isolation"].as_object().is_some_and(|i| !i.is_empty());
            if !isolated && (previous.as_ref().is_none_or(|p| !p.active()) || migration.exists()) {
                issues.extend(migrate_hc(fleet, &policy));
            }
            Ok(issues)
        })();
        result.insert("sessions".into(), json!(sessions.unwrap_or_else(|e| vec![e])));
    }
    Ok(result)
}

/// 从常规配置同步应用 SSH 策略（apply_from_repo）：返回（是否受管, 说明）。
pub fn apply_from_repo(fleet: &Fleet) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    let mut current: Option<(Policy, Map<String, Value>)> = if ssh_access::authority_path().exists() {
        match ssh_access::desired() {
            Ok(c) => c,
            Err(e) => {
                notes.push(format!("⚠ 共享仓库 SSH 策略未应用：{e}"));
                None
            }
        }
    } else {
        None
    };
    if current.as_ref().is_none_or(|(p, _)| !p.active()) {
        match ssh_access::runtime() {
            Err(e) => {
                notes.push(format!("⚠ 无法读取本机已接受的 SSH 策略：{e}"));
                return (true, notes);
            }
            Ok(Some(policy)) => {
                let document = ssh_access::read_document(&ssh_access::accepted_path()).ok().flatten().unwrap_or_default();
                current = Some((policy, document));
            }
            Ok(None) => {}
        }
    }
    let Some((policy, document)) = current.filter(|(p, _)| p.active()) else { return (false, notes) };
    match receive(&document, "apply", fleet, "") {
        Ok(result) => {
            let issues: Vec<String> = result["issues"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            let error = result.get("error").and_then(Value::as_str).map(str::to_string);
            if error.is_none() && issues.is_empty() {
                notes.push(format!("已接收 SSH 授权策略 {}", policy.revision()));
            }
            let sessions: Vec<String> = result["sessions"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            notes.extend(error.into_iter().chain(issues).chain(sessions).filter(|s| !s.is_empty()).map(|s| format!("⚠ {s}")));
        }
        Err(e) => notes.push(format!("⚠ {e}")),
    }
    (true, notes)
}

// ---- 会话隔离（ssh_sessions）----

fn stop_tracked(blocked: &BTreeSet<String>, revision: i64) -> Vec<String> {
    let mut issues = Vec::new();
    let Ok(_lock) = util::lock_exclusive(&paths::state_dir().join("ssh-sessions.lock"), false) else { return issues };
    let mut interrupted: Vec<(PathBuf, u32, String)> = Vec::new();
    for entry in std::fs::read_dir(paths::state_dir().join("ssh-sessions")).into_iter().flatten().filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let parsed = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let Some(saved) = parsed else {
            issues.push(format!("无法核对连接记录 {}：内容无效", path.file_name().unwrap().to_string_lossy()));
            continue;
        };
        let pid = saved["pid"].as_u64().unwrap_or(0) as u32;
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let stamp = saved["stamp"].as_str().unwrap_or("").to_string();
        if stem != pid.to_string() || crate::connect::process_stamp(pid) != stamp {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let nodes: Vec<String> = saved["nodes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
        if !nodes.iter().any(|n| blocked.contains(n)) && !saved["revision"].as_i64().is_some_and(|r| r != revision) {
            continue;
        }
        let group = saved["group"] == Value::Bool(true) && unsafe { libc::getpgid(pid as i32) } == pid as i32;
        unsafe {
            if group { libc::killpg(pid as i32, libc::SIGTERM) } else { libc::kill(pid as i32, libc::SIGTERM) };
        }
        interrupted.push((path, pid, stamp));
    }
    let end = Instant::now() + Duration::from_secs(2);
    while !interrupted.is_empty() && Instant::now() < end {
        interrupted.retain(|(path, pid, stamp)| {
            if crate::connect::process_stamp(*pid) == *stamp {
                true
            } else {
                let _ = std::fs::remove_file(path);
                false
            }
        });
        if !interrupted.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    issues.extend(interrupted.iter().map(|(_, pid, _)| format!("连接进程 {pid} 仍在运行")));
    issues
}

pub fn hc_machines() -> Result<Vec<Value>, String> {
    let data = hc::call(&["machine", "ls"], Duration::from_secs(20))?;
    Ok(data.get("machines").and_then(Value::as_array).cloned().or_else(|| data.as_array().cloned()).unwrap_or_default())
}

fn stop_hc(fleet: &Fleet, blocked: &BTreeSet<String>, policy: &Policy) -> Vec<String> {
    let Some(binary) = hc::find_tool("hc") else { return vec![] };
    let me = config::load_node().name;
    let state = routes::State::load();
    let mut candidates = BTreeSet::new();
    for node in &fleet.nodes {
        if node.name == me {
            continue;
        }
        let choices = routes::routes_here(fleet, node);
        let chosen = routes::choose(&choices, &state.entry(&node.name));
        let route = choices.iter().find(|r| r.name == chosen).unwrap();
        let mut via: Vec<Option<String>> = if route.jump.is_empty() { vec![] } else { route.jump.split(',').map(|h| ssh_access::jump_node(fleet, h).map(|n| n.name.clone())).collect() };
        if route.kind == "hop" || route.kind == "parent" {
            via.push(fleet.host_by_name(&route.host).map(|n| n.name.clone()));
        }
        if blocked.contains(&node.name) || via.iter().flatten().any(|n| blocked.contains(n)) {
            candidates.insert(node.hc().to_string());
        }
    }
    let _ = policy;
    if candidates.is_empty() {
        return vec![];
    }
    let present = match hc_machines() {
        Ok(rows) => rows.iter().filter_map(|r| r["name"].as_str().map(str::to_string)).filter(|n| candidates.contains(n)).collect::<BTreeSet<_>>(),
        Err(e) => return vec![format!("无法核对 hc 连接：{e}")],
    };
    for name in &present {
        let _ = hc::run(&[binary.to_string_lossy().into_owned(), "machine".into(), "rm".into(), name.clone()], Duration::from_secs(15), None);
    }
    match hc_machines() {
        Ok(rows) => rows.iter().filter_map(|r| r["name"].as_str()).filter(|n| candidates.contains(*n)).map(|n| format!("hc 连接 {n} 仍存在")).collect(),
        Err(e) => vec![format!("无法核对 hc 连接：{e}")],
    }
}

fn legacy_forwards(blocked: &BTreeSet<String>) -> Vec<String> {
    let path = paths::state_dir().join("forwards.json");
    let mut issues = Vec::new();
    let Ok(_lock) = util::lock_exclusive(&path.with_extension("lock"), false) else { return issues };
    let data: Map<String, Value> = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let unquote = |s: &str| crate::work::percent_decode_pub(s);
    let mut stopping = Vec::new();
    for (key, row) in &data {
        let (service, rest) = key.split_once('@').unwrap_or((key, ""));
        let target = unquote(service.split('#').next().unwrap_or("")).split('/').next().unwrap_or("").to_string();
        let jump = unquote(rest.split('!').next().unwrap_or(""));
        let mut involved: BTreeSet<String> = [target, jump].into();
        involved.extend(row["nodes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)));
        if involved.is_disjoint(blocked) {
            continue;
        }
        let pid = row["pid"].as_u64().unwrap_or(0) as u32;
        let stamp = crate::connect::process_stamp(pid);
        if stamp.is_empty() {
            continue;
        }
        let saved = row["stamp"].as_str().unwrap_or("");
        if saved.is_empty() {
            issues.push(format!("旧桌面转发 {key} 需要用 hb open --stop 核对并关闭"));
            continue;
        }
        if stamp != saved {
            continue;
        }
        if unsafe { libc::getpgid(pid as i32) } == pid as i32 {
            unsafe { libc::killpg(pid as i32, libc::SIGTERM) };
            stopping.push((key.clone(), pid, stamp));
        } else {
            issues.push(format!("无法核对桌面转发 {key} 的进程组"));
        }
    }
    let end = Instant::now() + Duration::from_secs(2);
    while !stopping.is_empty() && Instant::now() < end {
        stopping.retain(|(_, pid, stamp)| crate::connect::process_stamp(*pid) == *stamp);
        if !stopping.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    issues.extend(stopping.iter().map(|(k, _, _)| format!("桌面转发 {k} 仍在运行")));
    issues
}

fn tunnel_state(unit: &str) -> Result<String, String> {
    let out = hc::run(&["systemctl".into(), "--user".into(), "show".into(), "--property=ActiveState".into(), "--value".into(), unit.into()], Duration::from_secs(8), None);
    match out {
        Some(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        _ => Err(format!("无法核对用户服务 {unit}")),
    }
}

fn tunnels(policy: &Policy, me: &str, blocked: &BTreeSet<String>) -> Vec<String> {
    let path = paths::state_dir().join("ssh-tunnels.json");
    let mut saved: Map<String, Value> = ssh_access::read_document(&path).ok().flatten().unwrap_or_default();
    let mut issues = Vec::new();
    let save = |saved: &Map<String, Value>| util::atomic_write(&path, ssh_access::to_json(&Value::Object(saved.clone())).as_bytes(), 0o600);
    for (name, row) in policy.data["tunnels"].as_object().into_iter().flatten() {
        if row["owner"].as_str() != Some(me) {
            continue;
        }
        let unit = row["unit"].as_str().unwrap_or("").to_string();
        let nodes: Vec<&str> = row["nodes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let result = (|| -> Result<(), String> {
            let systemctl = |action: &str| hc::run(&["systemctl".into(), "--user".into(), action.into(), unit.clone()], Duration::from_secs(20), None);
            if nodes.iter().any(|n| blocked.contains(*n)) {
                let state = tunnel_state(&unit)?;
                if state != "inactive" && state != "failed" {
                    saved.insert(name.clone(), json!(unit));
                    let _ = save(&saved);
                    systemctl("stop");
                    if !matches!(tunnel_state(&unit)?.as_str(), "inactive" | "failed") {
                        issues.push(format!("反向隧道 {name} 仍在运行"));
                    }
                }
            } else if saved.get(name).and_then(Value::as_str) == Some(unit.as_str()) {
                systemctl("start");
                if tunnel_state(&unit)? == "active" {
                    saved.remove(name);
                    let _ = save(&saved);
                } else {
                    issues.push(format!("反向隧道 {name} 恢复后仍未运行"));
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            issues.push(e);
        }
    }
    issues
}

/// 在已经接受新策略的健康节点上结束相关连接并读取结果。
pub fn reconcile_sessions(fleet: &Fleet, policy: &Policy) -> Vec<String> {
    let me = config::load_node().name;
    if !policy.active() || policy.level(&me) != 0 {
        return vec![];
    }
    let blocked: BTreeSet<String> = policy.data["isolation"].as_object().into_iter().flatten().map(|(n, _)| n.clone()).filter(|n| policy.level(n) >= 2).collect();
    let mut issues = stop_tracked(&blocked, policy.revision());
    if !blocked.is_empty() {
        issues.extend(stop_hc(fleet, &blocked, policy));
        issues.extend(legacy_forwards(&blocked));
    }
    if policy.data["tunnels"].as_object().is_some_and(|t| !t.is_empty()) {
        issues.extend(tunnels(policy, &me, &blocked));
    }
    issues
}

/// 稳定的 hb 路径：优先正式安装的 ~/.local/bin/hb。
pub fn stable_hf() -> String {
    let installed = paths::home().join(".local/bin/hb");
    if crate::util::is_executable(&installed) { installed.to_string_lossy().into_owned() } else { routes::hf_bin() }
}

/// 验证新连接后，将已有的舰队 hc 登记改为受管入口。
pub fn migrate_hc(fleet: &Fleet, policy: &Policy) -> Vec<String> {
    let me = config::load_node().name;
    if policy.level(&me) != 0 || policy.device(&me).is_none() {
        return vec![];
    }
    let Some(binary) = hc::find_tool("hc") else { return vec![] };
    let Ok(rows) = hc_machines() else { return vec![] };
    let current: Map<String, Value> = rows.into_iter().filter_map(|r| r["name"].as_str().map(|n| (n.to_string(), r.clone()))).collect();
    let path = paths::state_dir().join("ssh-hc-migration.json");
    let mut issues = Vec::new();
    let Ok(_lock) = util::lock_exclusive(&path.with_extension("lock"), false) else { return issues };
    let mut pending: Map<String, Value> = ssh_access::read_document(&path).ok().flatten().unwrap_or_default();
    let save = |pending: &Map<String, Value>| util::atomic_write(&path, ssh_access::to_json(&Value::Object(pending.clone())).as_bytes(), 0o600);
    let bin = binary.to_string_lossy().into_owned();
    for node in &fleet.nodes {
        let hc_name = node.hc().to_string();
        let row = current.get(&hc_name).or_else(|| pending.get(&hc_name)).cloned();
        let Some(row) = row.filter(|r| r.as_object().is_some_and(|o| !o.is_empty())) else { continue };
        if !policy.decide(&me, &node.name).allowed || node.raw.get("maintenance").is_some_and(config::truthy) {
            continue;
        }
        let q = crate::work::shell_quote;
        let via = format!("{} via {}", q(&stable_hf()), q(&node.name));
        if row.get("via").is_some_and(config::truthy) && row.get("target").and_then(Value::as_str) == Some(via.as_str()) {
            pending.remove(&hc_name);
            continue;
        }
        let mut kept = Map::new();
        for key in ["target", "via", "session", "temporary"] {
            if let Some(v) = row.get(key) {
                kept.insert(key.into(), v.clone());
            }
        }
        pending.insert(hc_name.clone(), Value::Object(kept));
        let _ = save(&pending);
        let attempt = (|| -> Result<(), String> {
            let mut deps = BTreeSet::new();
            let probe = routes::remote_argv(fleet, &node.name, "true", &routes::State::load(), Some(policy), &mut deps, &BTreeSet::new())?;
            if !hc::run(&probe, Duration::from_secs(12), None).is_some_and(|o| o.status.success()) {
                return Err("专用 SSH 连接尚未核对".into());
            }
            if current.contains_key(&hc_name) && !hc::run(&[bin.clone(), "machine".into(), "rm".into(), hc_name.clone()], Duration::from_secs(10), None).is_some_and(|o| o.status.success()) {
                return Err("无法切换原 hc 连接".into());
            }
            let mut command = vec![bin.clone(), "machine".into(), "add".into(), "--via".into(), via.clone(), "--name".into(), hc_name.clone(), "--install".into()];
            if let Some(session) = row.get("session").filter(|s| config::truthy(s)).and_then(Value::as_str) {
                command.extend(["--session".into(), session.into()]);
            }
            if row.get("temporary").is_some_and(config::truthy) {
                command.push("--temp".into());
            }
            if !hc::run(&command, Duration::from_secs(25), None).is_some_and(|o| o.status.success()) {
                return Err("hc 受管连接待重试".into());
            }
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                pending.remove(&hc_name);
            }
            Err(e) => issues.push(format!("{} · {e}", node.name)),
        }
    }
    if !pending.is_empty() || path.is_file() {
        let _ = save(&pending);
    }
    issues
}
