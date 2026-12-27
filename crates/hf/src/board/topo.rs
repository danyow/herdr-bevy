//! 看板各页共同的机器与容器归属：按登记名组织节点，接受 hc 名与别名。

use std::collections::HashSet;

use serde_json::Value;

use crate::config::{Fleet, truthy};

pub struct Topo {
    pub fleet: Fleet,
    pub local: String,
    /// 有序的 {节点: 宿主机}。
    pub parents: Vec<(String, String)>,
    pub containers: HashSet<String>,
}

impl Topo {
    pub fn new(fleet: &Fleet, local: &str) -> Topo {
        let mut parents = crate::topology::parents(fleet);
        // topology::parents 以空串为本机；这里本机用登记名。
        for (_, p) in parents.iter_mut() {
            if p.is_empty() {
                *p = local.to_string();
            }
        }
        let mut containers = HashSet::new();
        for host in fleet.hosts() {
            let parent = host.raw.get("parent").is_some_and(truthy);
            if parent || host.raw.get("container").is_some_and(truthy) || host.tags.iter().any(|t| t == "container") {
                containers.insert(host.name.clone());
            }
        }
        containers.extend(parents.iter().map(|(k, _)| k.clone()));
        Topo { fleet: fleet.clone(), local: local.to_string(), parents, containers }
    }

    pub fn parent(&self, name: &str) -> Option<&str> {
        self.parents.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// 本机空地址、别名和 hc 地址 → 节点键。
    pub fn resolve(&self, name: &str) -> String {
        if name.is_empty() || name == self.local {
            return self.local.clone();
        }
        self.fleet
            .host(name)
            .or_else(|| self.fleet.node_by_hc(name))
            .or_else(|| self.fleet.host_by_name(name))
            .map(|h| h.name.clone())
            .unwrap_or_else(|| name.to_string())
    }

    /// 宿主机和容器的可见名称。
    pub fn title(&self, name: &str, hc_name: &str) -> String {
        let alias = self.fleet.host(name).map(|h| h.alias.clone()).unwrap_or_default();
        let mut title = if !alias.is_empty() {
            alias
        } else if !hc_name.is_empty() {
            hc_name.to_string()
        } else {
            name.to_string()
        };
        if name == self.local && title != "本机" {
            title += "（本机）";
        }
        if self.containers.contains(name) {
            title += "（容器）";
            if self.parent(name).is_none() {
                title += "  宿主机未知";
            }
        }
        title
    }

    /// 列出需要的节点及其祖先（父节点总在前），返回 [(节点, 宿主机)]。
    pub fn ordered<'a>(&self, names: impl IntoIterator<Item = &'a String>) -> Vec<(String, Option<String>)> {
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        for name in names {
            let mut path = Vec::new();
            let mut current = Some(name.clone());
            while let Some(c) = current.clone() {
                if out.iter().any(|(k, _)| *k == c) || path.contains(&c) {
                    break;
                }
                path.push(c.clone());
                current = self.parent(&c).map(str::to_string);
            }
            for a in path.into_iter().rev() {
                let p = self.parent(&a).map(str::to_string);
                out.push((a, p));
            }
        }
        out
    }
}

/// 登记名或 hc 地址 → 别名（没有别名时原样）。
pub fn machine_display_name(fleet: &Fleet, name: &str) -> String {
    match fleet.node_by_hc(name).or_else(|| fleet.host_by_name(name)) {
        Some(n) if !n.alias.is_empty() => n.alias.clone(),
        _ => name.to_string(),
    }
}

pub fn mirror_session(fleet: &Fleet) -> String {
    fleet.raw.get("mirror").and_then(|m| m.get("session")).map(crate::pyos::py_str).unwrap_or_else(|| "fleet".into())
}

pub fn mirror_workspace_name(fleet: &Fleet, workspace: &str) -> String {
    let name = workspace.strip_suffix("（本机）").unwrap_or(workspace);
    machine_display_name(fleet, name) + &workspace[name.len()..]
}

/// Herdr App 位置中的镜像工作区显示机器别名。
pub fn app_location(fleet: &Fleet, where_: &str) -> String {
    let mirror = mirror_session(fleet);
    let mut out = where_.to_string();
    if let Some((space, rest)) = where_.split_once(" · ") {
        if space == mirror {
            let (workspace, slash, tab) = match rest.split_once(" / ") {
                Some((w, t)) => (w, " / ", t),
                None => match rest.split_once('/') {
                    Some((w, t)) => (w, "/", t),
                    None => (rest, "", ""),
                },
            };
            out = format!("{space} · {}{slash}{tab}", mirror_workspace_name(fleet, workspace));
        }
    }
    out.replace(" / ", "/")
}

/// 按显示宽度截断，超出以 … 结尾。
pub fn cut(text: &str, width: usize) -> String {
    if super::ui::sw(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = super::ui::cw(c);
        if used + w > width.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += w;
    }
    out + "…"
}

pub fn raw_str(v: Option<&Value>) -> String {
    v.map(crate::pyos::py_str).unwrap_or_default()
}
