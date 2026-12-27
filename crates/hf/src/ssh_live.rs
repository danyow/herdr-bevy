use serde_json::Value;
use std::time::Duration;

use crate::{config, hc, ssh_access, ssh_manage, ssh_ops};

/// 设备端采集与断开由 `hb internal ssh-live` 执行。
const INTERNAL: &str = "ssh-live";

/// 经 hc exec 在节点上执行 sh 脚本（超时 `timeout` 秒）。
pub(crate) fn hc_exec(bin: &std::path::Path, machine: &str, timeout: u64, script: &str) -> Option<std::process::Output> {
    let argv = [bin.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(),
        timeout.to_string(), "--".into(), "sh".into(), "-c".into(), script.into()];
    hc::run(&argv, Duration::from_secs(timeout + 2), None)
}

/// 采集一个节点的会话：本机直接执行 `hb internal ssh-live`；远端经 hc exec，设备上没有可用的 hb 时只报告，不安装。
fn collect(node: &config::Node, local: bool) -> Result<Vec<Value>, String> {
    let parse = |out: std::process::Output| {
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        serde_json::from_slice::<Vec<Value>>(&out.stdout).map_err(|e| e.to_string())
    };
    if local {
        let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?;
        let argv = [exe.to_string_lossy().into_owned(), "internal".into(), INTERNAL.into()];
        return hc::run(&argv, Duration::from_secs(8), None).ok_or_else(|| "读取超时".to_string()).and_then(parse);
    }
    let bin = hc::find_tool("hc").ok_or("找不到 hc")?;
    let script = crate::internal::script(INTERNAL, &[], false);
    let out = hc_exec(&bin, node.hc(), 6, &script).ok_or_else(|| "读取超时".to_string())?;
    let code = out.status.code().unwrap_or(-1);
    if !crate::internal::missing(code, &String::from_utf8_lossy(&out.stderr)) {
        return parse(out);
    }
    Err(crate::devcall::OUTDATED.into())
}

pub struct Snapshot {
    pub rows: Vec<Value>,
    pub errors: Vec<String>,
}

pub fn label(row: &Value) -> String {
    let s = |key: &str| row[key].as_str().unwrap_or("");
    format!("{} → {}  #{}  {}  {}  {}  {}", s("source"), s("alias"), s("id"),
        s("account"), s("purpose"), s("since"), s("state"))
}

pub fn sessions(target: &str) -> Result<Snapshot, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let policy = ssh_access::runtime()?;
    let selected = if target.is_empty() { None } else {
        Some(fleet.host_by_name(target).ok_or_else(|| format!("未知设备 {target}"))?)
    };
    let machines = ssh_manage::hc_machines().unwrap_or_default();
    let mut snapshot = Snapshot { rows: vec![], errors: vec![] };
    for node in fleet.hosts().filter(|n| selected.is_none_or(|s| s.name == n.name)) {
        if node.name != me && !machines.iter().any(|m| m["name"] == node.hc() && m["state"] == "connected") {
            if selected.is_some() {
                snapshot.errors.push(format!("{}：hc 未连接", node.display_name()));
            }
            continue;
        }
        if node.name != me && hc::find_tool("hc").is_none() {
            return Err("找不到 hc".into());
        }
        let result = collect(node, node.name == me);
        match result {
            Ok(rows) => for mut row in rows {
                let fingerprint = row["fingerprint"].as_str().unwrap_or("");
                let owners: Vec<_> = policy.iter().flat_map(|p| p.devices()).filter(|(_, d)| {
                    !fingerprint.is_empty() && ssh_access::login_keys(d).any(|key| ssh_access::fingerprint(key) == fingerprint)
                }).map(|(name, d)| d["alias"].as_str().filter(|a| !a.is_empty())
                    .or_else(|| fleet.host_by_name(name).map(|n| n.display_name())).unwrap_or(name)).collect();
                let address = row["remote"].as_str().unwrap_or("");
                row["source"] = if let [owner] = owners.as_slice() {
                    format!("{owner}（{address}）").into()
                } else {
                    format!("{address}（来源未确认）").into()
                };
                row["target"] = node.name.clone().into();
                row["alias"] = node.display_name().into();
                snapshot.rows.push(row);
            },
            Err(e) => snapshot.errors.push(format!("{}：{e}", node.display_name())),
        }
    }
    Ok(snapshot)
}

pub fn disconnect(target: &str, id: &str, expect: &str) -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let node = fleet.host_by_name(target).ok_or_else(|| format!("未知设备 {target}"))?;
    let me = config::load_node().name;
    let policy = ssh_access::runtime()?.ok_or("SSH 策略尚未启用")?;
    let controller = policy.device(&me).and_then(|d| d["roles"].as_array())
        .is_some_and(|roles| roles.iter().any(|role| role == "controller"));
    if !controller || policy.level(&me) != 0 || !ssh_ops::operator() {
        return Err("需要健康的正式控制端和 SSH 运维凭据".into());
    }
    if policy.device(&node.name).is_none() {
        return Err("目标未登记 SSH 运维端点".into());
    }
    let argv = crate::internal::argv(INTERNAL, &[id.to_string(), expect.to_string()], false);
    match ssh_ops::call(&policy, &node.name, &argv, None, 20, false) {
        Err(ssh_ops::CallError::Failed(m)) if m.contains(crate::internal::MISSING_MARK) => {
            crate::internal::ensure_hf(&node.display_name(), |script| {
                ssh_ops::call(&policy, &node.name, &["sh".to_string(), "-c".to_string(), script.to_string()], None, 300, false)
                    .map_err(|e| e.message().to_string())
            })?;
            ssh_ops::call(&policy, &node.name, &argv, None, 20, false)
        }
        other => other,
    }
    .map_err(|e| e.message().to_string())
}
