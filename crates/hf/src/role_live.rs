//! 角色在线核对中依赖 DERP、EasyTier 与桌面服务状态的部分。
//!
//! 远程调用沿用已有的模块：服务状态（services::status_many）、DERP 状态（derp::status）、EasyTier 状态
//! （easytier::status）。
//! 可预料的失败在这里处理；其余错误（Fail::Crash）向上传给调用方。

use std::collections::BTreeSet;

use serde_json::Value;

use crate::config::Fleet;
use crate::devcall::Fail;
use crate::roles::{Device, Finding};
use crate::services::{self, Service, ServiceState};
use crate::{derp, easytier};

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// 说明是否属于取值错误（整数、IP 地址与 JSON 的解析），守护进程的巡检对这类错误只记警告。
pub fn value_error(text: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "invalid literal for int()", "Expected 4 octets", "Only decimal digits", "At most 3 characters", "Leading zeros",
        "Empty octet", "Octet ", "Address cannot be empty", "Unexpected '/'",
    ];
    PREFIXES.iter().any(|p| text.starts_with(p)) || text.contains(": line ") && text.contains(" column ")
}

// ---- 桌面与 Android 服务 ----

/// evaluate 在线核对前一次性查询的桌面与 Android 服务状态，按服务键取用。
pub struct ServiceStates(Vec<(String, ServiceState)>);

impl ServiceStates {
    fn get(&self, key: &str) -> Option<&ServiceState> {
        // 同名键以后者为准。
        self.0.iter().rev().find(|(k, _)| k == key).map(|(_, s)| s)
    }
}

pub fn service_states(fleet: &Fleet, chosen: &[&Device]) -> ServiceStates {
    let desktops: Vec<&str> = chosen.iter().filter(|d| d.has("desktop")).map(|d| d.name.as_str()).collect();
    let androids: Vec<&str> = chosen.iter().filter(|d| d.has("android")).map(|d| d.name.as_str()).collect();
    let items: Vec<Service> = services::services(fleet)
        .into_iter()
        .filter(|item| {
            !item.lifecycle.is_empty()
                && ((item.name == "chromium" && desktops.contains(&if item.container.is_empty() { item.node.as_str() } else { item.container.as_str() }))
                    || (item.name == "android" && !item.systemd_unit.is_empty() && androids.contains(&item.node.as_str())))
        })
        .collect();
    if items.is_empty() {
        return ServiceStates(vec![]);
    }
    let states = services::status_many(fleet, &items, 20);
    ServiceStates(items.iter().map(Service::key).zip(states).collect())
}

/// (角色, 检查, 状态, 说明, 步骤, 等级)，由 roles::Report::add 补齐默认步骤与等级。
pub type Row = (&'static str, &'static str, String, String, String, String);

/// 核对桌面服务的登记和容器状态，按需桌面停止属于正常状态。
pub fn desktop(fleet: &Fleet, device: &Device, states: &ServiceStates) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    if !device.has("desktop") {
        return rows;
    }
    let items: Vec<Service> = services::services(fleet)
        .into_iter()
        .filter(|item| item.name == "chromium" && (item.container == device.name || (item.container.is_empty() && item.node == device.name)))
        .collect();
    let empty = items.is_empty();
    rows.push(("desktop", "service", if empty { "missing" } else { "ok" }.into(), if empty { "没有登记 chromium 服务".into() } else { String::new() }, String::new(), String::new()));
    for item in &items {
        let state = states.get(&item.key());
        let status = state.map(|s| s.status.clone()).unwrap_or_else(|| "unknown".into());
        let detail = state.map(|s| s.detail.clone()).unwrap_or_default();
        let row = |state: &str, detail: String, step: &str, level: &str| ("desktop", "container", state.to_string(), detail, step.to_string(), level.to_string());
        if detail.contains("REMOTE HOST IDENTIFICATION") {
            rows.push(row("blocked", "宿主机公钥不符，未继续核对".into(), "从服务商控制台核对主机公钥", "manual"));
        } else if status == "running" || (matches!(status.as_str(), "stopped" | "exited") && item.lifecycle == "on_demand") {
            rows.push(row("ok", status, "", ""));
        } else if status == "unknown" {
            let text = if detail.is_empty() { "状态不可读".to_string() } else { head(crate::roles::splitlines(&detail).first().copied().unwrap_or(""), 100) };
            rows.push(row("unknown", text, "", ""));
        } else {
            rows.push(row("drift", format!("容器状态 {status}"), "", ""));
        }
    }
    rows
}

/// Waydroid 由宿主机 systemd 单元管理。
pub fn android(fleet: &Fleet, device: &Device, states: &ServiceStates) -> Result<Vec<Row>, String> {
    let name = &device.name;
    let registered = fleet.host(name).and_then(|n| n.raw.get("services")).and_then(Value::as_object).is_some_and(|s| s.contains_key("android"));
    if !device.has("android") || !registered {
        return Ok(vec![]);
    }
    let item = services::find(fleet, &format!("{name}/android")).map_err(|e| format!("KeyError: '{e}'"))?;
    let row = |state: &str, detail: String| vec![("android", "unit", state.to_string(), detail, String::new(), String::new())];
    if item.systemd_unit.is_empty() || item.lifecycle.is_empty() {
        return Ok(row("missing", "android 服务缺少 systemd_unit 或 lifecycle".into()));
    }
    let unknown = ServiceState::new("unknown", "状态不可读");
    let state = states.get(&item.key()).unwrap_or(&unknown);
    Ok(if state.running() {
        row("ok", "运行中".into())
    } else if state.status == "exited" && item.lifecycle == "on_demand" {
        row("ok", "按需待启动".into())
    } else if matches!(state.status.as_str(), "missing" | "unknown") {
        row(&state.status, if state.detail.is_empty() { services::describe(state) } else { state.detail.clone() })
    } else {
        row("drift", services::describe(state))
    })
}

// ---- 自建 DERP（derp_findings）----

pub fn derp_findings(fleet: &Fleet, chosen: &[&Device]) -> Result<Vec<Finding>, String> {
    let mut rows = Vec::new();
    for device in chosen {
        if !device.has("tailnet-derp") {
            continue;
        }
        let add = format!("hb role change {} --add tailnet-derp", device.name);
        let checks = match derp::status(fleet, &device.name) {
            Ok(c) => c,
            Err(Fail::Rt(e)) => {
                rows.push(Finding::new(&device.name, "tailnet-derp", "deploy", "unknown", &e, "confirm", &add));
                continue;
            }
            Err(Fail::Crash(e)) => return Err(e),
        };
        for (check, state, detail) in checks {
            if check == "derpMap" {
                rows.push(Finding::new(&device.name, "tailnet-derp", &check, &state, &detail, "manual", "hb derp snippet，把输出并入 Tailscale ACL 后保存"));
            } else {
                rows.push(Finding::new(&device.name, "tailnet-derp", &check, &state, &detail, "confirm", &add));
            }
        }
    }
    Ok(rows)
}

// ---- EasyTier（easytier_findings）----

struct Peer {
    hostname: String,
    cost: String,
    latency: String,
}

/// | ipv4 | hostname | cost | lat | loss | rx | tx | tunnel | NAT | version |
fn parse_peers(lines: &[String]) -> Vec<Peer> {
    let py_ws = |c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c);
    let mut peers = Vec::new();
    for line in lines {
        if !line.trim_start_matches(py_ws).starts_with('|') {
            continue;
        }
        let cells: Vec<String> = line.trim_matches(py_ws).trim_matches('|').split('|').map(|c| c.trim_matches(py_ws).to_string()).collect();
        if cells.len() < 8 || cells[1].is_empty() || cells[1] == "hostname" || cells[2] == "Local" || cells[1].chars().all(|c| c == '-') {
            continue;
        }
        peers.push(Peer { hostname: cells[1].clone(), cost: cells[2].clone(), latency: cells[3].clone() });
    }
    peers
}

/// 同一虚拟地址登记在多台成员上（地址 → 设备，按首次出现次序）。
fn duplicate_ips(fleet: &Fleet) -> Result<Vec<Vec<String>>, String> {
    let mut owners: Vec<(String, Vec<String>)> = Vec::new();
    for name in easytier::declared(fleet) {
        let params = match easytier::params_for(fleet, &name) {
            Ok(p) => p,
            Err(Fail::Rt(_)) => continue,
            Err(Fail::Crash(e)) => return Err(e),
        };
        if params.ip.is_empty() {
            continue;
        }
        let ip = params.ip.split('/').next().unwrap_or("").to_string();
        match owners.iter_mut().find(|(k, _)| *k == ip) {
            Some((_, names)) => names.push(name),
            None => owners.push((ip, vec![name])),
        }
    }
    Ok(owners.into_iter().map(|(_, names)| names).filter(|n| n.len() > 1).collect())
}

pub fn easytier_findings(fleet: &Fleet, chosen: &[&Device]) -> Result<Vec<Finding>, String> {
    let mut rows = Vec::new();
    let duplicates = duplicate_ips(fleet)?;
    let mut relayed_by_design: BTreeSet<String> = BTreeSet::new();
    for name in easytier::declared(fleet) {
        match easytier::params_for(fleet, &name) {
            Ok(p) if !p.p2p => {
                relayed_by_design.insert(name);
            }
            Ok(_) | Err(Fail::Rt(_)) => {}
            Err(Fail::Crash(e)) => return Err(e),
        }
    }
    let label = |name: &str| fleet.host(name).map(|h| h.display_name().to_string()).unwrap_or_else(|| name.to_string());
    for device in chosen {
        if !device.has("easytier") {
            continue;
        }
        let name = &device.name;
        let add = format!("hb role change {name} --add easytier --apply --confirm");
        let checked = easytier::params_for(fleet, name).and_then(|p| easytier::system_of(fleet, name).map(|_| p));
        let params = match checked {
            Ok(p) => p,
            Err(Fail::Rt(e)) => {
                rows.push(Finding::new(name, "easytier", "params", "missing", &e, "manual", &format!("hb config set role_params.{name}.easytier.ip 10.10.0.N/24")));
                continue;
            }
            Err(Fail::Crash(e)) => return Err(e),
        };
        let others: Vec<String> = duplicates.iter().filter(|names| names.contains(name)).flat_map(|names| names.iter().filter(|o| *o != name).cloned()).collect();
        if !others.is_empty() {
            let labels: Vec<String> = others.iter().map(|o| label(o)).collect();
            rows.push(Finding::new(name, "easytier", "params", "drift", &format!("虚拟地址与 {} 重复", labels.join("、")), "manual",
                &format!("hb config set role_params.{name}.easytier.ip <未占用的地址>")));
        }
        let lines = match easytier::status(fleet, name) {
            Ok(l) => l,
            Err(Fail::Rt(e)) => {
                rows.push(Finding::new(name, "easytier", "service", "unknown", &e, "", ""));
                continue;
            }
            Err(Fail::Crash(e)) => return Err(e),
        };
        if let Some(state) = lines.first().and_then(|l| l.strip_prefix("服务 ")) {
            if state == "no-helper" {
                rows.push(Finding::new(name, "easytier", "service", "missing", "macOS 受管入口未安装", "manual",
                    &format!("hb easytier bootstrap {name}，在该 Mac 的终端运行给出的命令")));
            } else {
                rows.push(Finding::new(name, "easytier", "service", "missing", &format!("服务 {state}"), "confirm", &add));
            }
            continue;
        }
        rows.push(Finding::new(name, "easytier", "service", "ok", "运行中", "", ""));
        let peers = parse_peers(&lines);
        if peers.is_empty() {
            rows.push(Finding::new(name, "easytier", "peers", "missing", "没有对端", "confirm", &add));
            continue;
        }
        let relayed: Vec<&Peer> =
            peers.iter().filter(|p| p.cost != "p2p" && !relayed_by_design.contains(&p.hostname) && !relayed_by_design.contains(name)).collect();
        let detail = peers.iter().map(|p| format!("{} {} {}ms", label(&p.hostname), p.cost, p.latency)).collect::<Vec<_>>().join("；");
        if !relayed.is_empty() && !params.hub_only() {
            let names: Vec<String> = relayed.iter().map(|p| label(&p.hostname)).collect();
            rows.push(Finding::new(name, "easytier", "peers", "drift", &format!("{} 经中转。{detail}", names.join("、")), "manual", &format!("hb easytier status {name}")));
        } else {
            rows.push(Finding::new(name, "easytier", "peers", "ok", &detail, "", ""));
        }
    }
    Ok(rows)
}

// ---- 内网出口 ----

pub fn mesh_exit_findings(fleet: &Fleet, chosen: &[&Device]) -> Result<Vec<Finding>, String> {
    let role = crate::mesh_exit::ROLE;
    let mut rows = Vec::new();
    for device in chosen.iter().filter(|d| d.has(role)) {
        let name = &device.name;
        rows.push(match crate::mesh_exit::running(fleet, name) {
            Ok(true) => Finding::new(name, role, "service", "ok", "运行中", "", ""),
            Ok(false) => Finding::new(name, role, "service", "missing", "出口没有监听", "confirm", &format!("hb role change {name} --add {role} --apply --confirm")),
            Err(Fail::Rt(e)) => Finding::new(name, role, "service", "unknown", &e, "", ""),
            Err(Fail::Crash(e)) => return Err(e),
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers() {
        let lines: Vec<String> = [
            "| ipv4 | hostname | cost | lat_ms | loss | rx | tx | tunnel | NAT | version |",
            "|------|----------|------|--------|------|----|----|--------|-----|---------|",
            "| 10.144.0.1 | me | Local | - | - | - | - | - | - | 2 |",
            "| 10.144.0.2 | vps | p2p | 12 | 0 | 1 | 1 | udp | x | 2 |",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_peers(&lines);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].hostname, "vps");
    }
}
