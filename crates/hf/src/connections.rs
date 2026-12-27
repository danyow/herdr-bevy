//! 通用连接线路。
//! 线路选择 Selection 在 sshconfig.rs。

use serde_json::Value;

use crate::config::{self, Fleet, Node};
use crate::routes::{self, Route, State};

const LOCAL_ROUTE_LABELS: [(&str, &str); 4] = [("direct", "本机直连"), ("clash", "经本机 Clash"), ("tailscale", "经 Tailscale"), ("parent", "经宿主机")];

/// 目标可从本机发起的入口；`include_parent` 时追加容器的 parent 路由。
pub fn local_routes(fleet: &Fleet, target: &Node, include_parent: bool, state: &State) -> Vec<(String, Route)> {
    let mut list = routes::local_ssh_routes(fleet, target, state);
    if include_parent {
        if let Some(parent) = routes::routes_for(fleet, target).into_iter().find(|r| r.kind == "parent") {
            match list.iter_mut().find(|(n, _)| n == "parent") {
                Some(entry) => entry.1 = parent,
                None => list.push(("parent".into(), parent)),
            }
        }
    }
    list
}

/// `local_routes` 加上其余具名 ssh 线路（route:<线路名>），插在宿主机线路之前。选择器、`hb connect` 和服务转发用它；
/// 延迟矩阵与容器探测仍用 `local_routes`，它们有自己的具名线路。
pub fn selectable_routes(fleet: &Fleet, target: &Node, include_parent: bool, state: &State) -> Vec<(String, Route)> {
    let mut list = local_routes(fleet, target, include_parent, state);
    let extra = routes::named_local_routes(fleet, target, &list);
    let at = list.iter().position(|(n, _)| n == "parent").unwrap_or(list.len());
    list.splice(at..at, extra);
    list
}

fn raw_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(v) if config::truthy(v) => v.to_string(),
        _ => String::new(),
    }
}

/// 只有显式 TCP 入口的独立主机才可能转发；家用机和容器不作为候选。
fn jump_candidate(fleet: &Fleet, node: &Node) -> bool {
    let entries = node.raw.get("routes").is_some_and(config::truthy);
    let plausible = !node.raw.get("parent").is_some_and(config::truthy) && (entries || !node.host.is_empty());
    plausible && routes::routes_for(fleet, node).iter().any(|r| routes::TCP_TYPES.contains(&r.kind.as_str()) && !r.host.is_empty())
}

/// 对目标可用的显式 SSH 跳板名（按配置顺序）；`local_name` 是发起设备。
pub fn jump_routes(fleet: &Fleet, target: &Node, local_name: &str) -> Vec<String> {
    let parent_raw = raw_text(target.raw.get("parent"));
    let reachable = fleet.host_by_name(&parent_raw).unwrap_or(target);
    let endpoint = routes::ssh_endpoint(fleet, reachable).or_else(|| {
        routes::routes_for(fleet, reachable).into_iter().find(|r| r.kind == "tailscale" && !r.host.is_empty() && r.jump.is_empty())
    });
    if endpoint.is_none() {
        return Vec::new();
    }
    let me = fleet.host_by_name(local_name).map(|n| n.name.clone()).unwrap_or_else(|| local_name.to_string());
    let parent = target.raw.get("parent").and_then(Value::as_str);
    let mut names: Vec<String> = Vec::new();
    for node in fleet.hosts() {
        if node.name == me || node.name == target.name || parent == Some(node.name.as_str()) {
            continue;
        }
        if node.raw.get("maintenance").is_some_and(config::truthy) || node.jump.is_none() || !jump_candidate(fleet, node) {
            continue;
        }
        if !names.contains(&node.name) {
            names.push(node.name.clone());
        }
    }
    names
}

/// 本机线路键的名称：固定键用固定名称，`route:<线路名>` 显示为“线路 <线路名>”。
pub fn local_route_label(key: &str) -> Option<String> {
    LOCAL_ROUTE_LABELS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
        .or_else(|| routes::named_key(key).map(|name| format!("线路 {name}")))
}

/// 线路菜单中的短名称（route_label）。
pub fn route_label(fleet: &Fleet, route: &Route) -> String {
    if route.kind == "parent" {
        if !route.transit.is_empty() {
            let jump = fleet.host_by_name(&route.transit);
            return format!("经跳板 {}", jump.map(|n| n.display_name().to_string()).unwrap_or_else(|| route.transit.clone()));
        }
        let host = fleet.host_by_name(&route.host);
        return format!("经宿主机 {}", host.map(|n| n.display_name().to_string()).unwrap_or_else(|| route.host.clone()));
    }
    if route.kind == "jump" {
        let key = if route.transit.is_empty() { &route.name } else { &route.transit };
        let host = fleet.host_by_name(key);
        return format!("经跳板 {}", host.map(|n| n.display_name().to_string()).unwrap_or_else(|| route.name.clone()));
    }
    LOCAL_ROUTE_LABELS.iter().find(|(k, _)| *k == route.name).map(|(_, v)| v.to_string()).unwrap_or_else(|| route.describe())
}
