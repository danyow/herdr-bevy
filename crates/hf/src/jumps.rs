//! 桌面跳板的两段连接。

#![allow(dead_code)]

use crate::config::{Fleet, Node};
use crate::routes::{self, Route, State};
use crate::ssh_access::{self, Policy};

pub const ENTRY_LABELS: [(&str, &str); 4] = [("auto", "自动选路"), ("direct", "本机直连"), ("clash", "本机 Clash"), ("tailscale", "Tailscale")];
pub const EGRESS_LABELS: [(&str, &str); 4] = [("system", "系统路由"), ("direct", "网卡直连"), ("clash", "跳板的 Clash"), ("tailscale", "Tailscale")];

fn label(table: &[(&str, &str)], key: &str) -> Option<String> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
}

/// 把现有自动选路与本机显式线路用于连接跳板（按插入顺序）。
pub fn entry_routes(fleet: &Fleet, jump: &Node, policy: Option<&Policy>) -> Result<Vec<(String, Route)>, String> {
    let state = State::load();
    let mut choices = Vec::new();
    if let Some(auto) = routes::tcp_route(fleet, jump, &state, policy)?.filter(|a| !a.host.is_empty() && a.jump.is_empty()) {
        choices.push(("auto".to_string(), auto));
    }
    for (name, route) in routes::local_ssh_routes(fleet, jump, &state) {
        match choices.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = route,
            None => choices.push((name, route)),
        }
    }
    Ok(choices)
}

fn on_tailnet(jump: &Node) -> bool {
    match jump.raw.get("roles") {
        Some(serde_json::Value::Array(roles)) => roles.iter().any(|r| r == "tailnet"),
        _ => true,
    }
}

/// 第二跳的目的地址：system / direct / clash（受限跳板）/ tailscale。
pub fn egress_routes(fleet: &Fleet, target: &Node, jump: &Node) -> Vec<(String, Route)> {
    let mut endpoint = routes::ssh_endpoint(fleet, target);
    let tailnet = on_tailnet(jump);
    if endpoint.as_ref().is_some_and(|e| !tailnet && (e.kind == "tailscale" || routes::tailnet_only(&e.host))) {
        endpoint = None;
    }
    let mut choices = Vec::new();
    if let Some(e) = &endpoint {
        choices.push(("system".to_string(), e.clone()));
    }
    let managed = jump.jump.as_ref().is_some_and(|j| !j.relay_user.is_empty());
    if let Some(e) = endpoint.as_ref().filter(|e| managed && e.kind == "ssh") {
        choices.push(("direct".into(), e.clone()));
        choices.push(("clash".into(), e.clone()));
    }
    let tailscale = routes::routes_for(fleet, target).into_iter().find(|r| r.kind == "tailscale" && !r.host.is_empty() && r.jump.is_empty());
    if let Some(t) = tailscale.filter(|_| tailnet) {
        choices.push(("tailscale".into(), t));
    }
    choices
}

pub fn get(list: &[(String, Route)], key: &str) -> Option<Route> {
    list.iter().find(|(k, _)| k == key).map(|(_, r)| r.clone())
}

pub fn entry_argv(fleet: &Fleet, jump: &Node, mode: &str, policy: Option<&Policy>) -> Result<Vec<String>, String> {
    let mut route = get(&entry_routes(fleet, jump, policy)?, mode)
        .ok_or_else(|| format!("第一跳到 {} 无法使用「{}」", jump.display_name(), label(&ENTRY_LABELS, mode).unwrap_or_default()))?;
    if let Some(user) = jump.jump.as_ref().map(|j| j.relay_user.clone()).filter(|u| !u.is_empty()) {
        route.user = user;
    }
    let mut argv = routes::ssh_base_forward(&route, Some(jump), Some(fleet), policy, "", None, true)?;
    let mut options: Vec<String> = ["-S", "none", "-a", "-x", "-o", "PermitLocalCommand=no", "-o", "RemoteCommand=none", "-o", "ForkAfterAuthentication=no", "-o", "ClearAllForwardings=yes"]
        .map(str::to_string)
        .to_vec();
    if routes::TCP_TYPES.contains(&route.kind.as_str()) && route.proxy.is_empty() {
        options.extend(["-o", "ProxyCommand=none", "-o", "ProxyJump=none"].map(str::to_string));
    }
    argv.splice(1..1, options);
    Ok(argv)
}

/// 构建 `-J`、`-W` 或受限转发所需的线路（resolve），返回 (首跳, 出站, 线路)。
pub fn resolve(
    fleet: &Fleet,
    target: &Node,
    jump: &Node,
    entry: Option<&str>,
    egress: Option<&str>,
    policy: Option<&Policy>,
) -> Result<(String, String, Route), String> {
    let jp = jump.jump.as_ref().ok_or_else(|| format!("跳板 {} 的策略无效", jump.display_name()))?;
    let (inbound, outbound) = jp.select(&target.name, entry, egress);
    if label(&ENTRY_LABELS, &inbound).is_none() || label(&EGRESS_LABELS, &outbound).is_none() {
        return Err("首跳或出站方式无效".into());
    }
    let destination = get(&egress_routes(fleet, target, jump), &outbound).ok_or_else(|| {
        format!("第二跳从 {} 到 {} 无法使用「{}」", jump.display_name(), target.display_name(), label(&EGRESS_LABELS, &outbound).unwrap())
    })?;
    let managed = !jp.relay_user.is_empty();
    let mut route = Route { kind: "jump".into(), name: jump.name.clone(), proxy: String::new(), jump: String::new(), transit: jump.name.clone(), ..destination.clone() };
    ssh_access::check_connection(fleet, &target.name, Some(&route), policy, None)?;
    if entry.is_none() && egress.is_none() && inbound == "auto" && outbound == "system" && !managed {
        route.jump = format!("{}.hf", jump.name);
        return Ok((inbound, outbound, route));
    }
    let mut argv = entry_argv(fleet, jump, &inbound, policy)?;
    if managed {
        let q = crate::work::shell_quote;
        argv.push([q("connect"), q(&target.name), q(&outbound), q(&destination.host), q(&destination.port.to_string())].join(" "));
    } else {
        let host = if destination.host.contains(':') && !destination.host.starts_with('[') { format!("[{}]", destination.host) } else { destination.host.clone() };
        argv.splice(1..1, ["-W".to_string(), format!("{host}:{}", destination.port)]);
    }
    route.proxy_argv = argv;
    Ok((inbound, outbound, route))
}
