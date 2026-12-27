//! 机器与容器的归属关系。

use std::collections::HashSet;

use serde_json::Value;

use crate::config::Fleet;

/// 有序的 {节点: 宿主机}，保持插入顺序。
pub type Parents = Vec<(String, String)>;

fn get<'a>(parents: &'a Parents, name: &str) -> Option<&'a str> {
    parents.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn set(parents: &mut Parents, name: String, parent: String) {
    match parents.iter_mut().find(|(k, _)| *k == name) {
        Some(entry) => entry.1 = parent,
        None => parents.push((name, parent)),
    }
}

fn pop(parents: &mut Parents, name: &str) -> Option<String> {
    let index = parents.iter().position(|(k, _)| k == name)?;
    Some(parents.remove(index).1)
}

/// 把本机空地址、别名和 hc 地址转换成节点键（local 为空）。
fn resolve(fleet: &Fleet, name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    fleet
        .host(name)
        .or_else(|| fleet.node_by_hc(name))
        .or_else(|| fleet.host_by_name(name))
        .map(|h| h.name.clone())
        .unwrap_or_else(|| name.to_string())
}

/// 每台机器的宿主机（父节点）。
pub fn parents(fleet: &Fleet) -> Parents {
    let mut parents = Parents::new();
    for host in fleet.hosts() {
        if let Some(Value::String(parent)) = host.raw.get("parent") {
            if !parent.is_empty() {
                set(&mut parents, host.name.clone(), resolve(fleet, parent));
            }
        }
    }
    // 显式的展示归属优先于旧配置里的 Docker 接入路径。
    for (name, parent) in &fleet.container_hosts {
        set(&mut parents, resolve(fleet, name), resolve(fleet, parent));
    }
    // 循环配置中的节点仍可见，保留其他有效的子树。
    let mut checked: HashSet<String> = HashSet::new();
    let names: Vec<String> = parents.iter().map(|(k, _)| k.clone()).collect();
    for start in names {
        let mut name = start;
        let mut path: Vec<String> = Vec::new();
        while let Some(next) = get(&parents, &name).map(str::to_string) {
            if checked.contains(&name) || path.contains(&name) {
                break;
            }
            path.push(name.clone());
            name = next;
        }
        if path.contains(&name) {
            let mut member = pop(&mut parents, &name).unwrap_or_default();
            while member != name {
                match pop(&mut parents, &member) {
                    Some(next) => member = next,
                    None => break,
                }
            }
        }
        checked.extend(path);
    }
    parents
}

/// 按宿主机归属把节点排成树，返回（节点, 缩进前缀）；key 决定同级顺序。
pub fn tree_rows(names: &[String], parents: &Parents, key: impl Fn(&str) -> usize) -> Vec<(String, String)> {
    let mut wanted: Vec<String> = Vec::new();
    for name in names {
        if !wanted.contains(name) {
            wanted.push(name.clone());
        }
    }
    let present: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut children: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for name in &wanted {
        let mut parent = get(parents, name).map(str::to_string);
        let mut seen: HashSet<String> = HashSet::from([name.clone()]);
        while let Some(p) = parent.clone() {
            if present.contains(p.as_str()) || seen.contains(&p) {
                break;
            }
            seen.insert(p.clone());
            parent = get(parents, &p).map(str::to_string);
        }
        let slot = parent.filter(|p| present.contains(p.as_str()) && p != name);
        match children.iter_mut().find(|(k, _)| *k == slot) {
            Some(entry) => entry.1.push(name.clone()),
            None => children.push((slot, vec![name.clone()])),
        }
    }
    let mut rows = Vec::new();
    let mut placed: HashSet<String> = HashSet::new();
    fn walk(
        parent: Option<&str>, indent: &str, children: &[(Option<String>, Vec<String>)], key: &dyn Fn(&str) -> usize,
        placed: &mut HashSet<String>, rows: &mut Vec<(String, String)>,
    ) {
        let mut items: Vec<String> = children
            .iter()
            .find(|(k, _)| k.as_deref() == parent)
            .map(|(_, v)| v.iter().filter(|n| !placed.contains(*n)).cloned().collect())
            .unwrap_or_default();
        items.sort_by_key(|n| key(n));
        let count = items.len();
        for (index, name) in items.into_iter().enumerate() {
            let last = index + 1 == count;
            placed.insert(name.clone());
            let prefix = if parent.is_none() { String::new() } else { format!("{indent}{}", if last { "└─ " } else { "├─ " }) };
            rows.push((name.clone(), prefix));
            let next = if parent.is_none() { String::new() } else { format!("{indent}{}", if last { "   " } else { "│  " }) };
            walk(Some(&name), &next, children, key, placed, rows);
        }
    }
    walk(None, "", &children, &key, &mut placed, &mut rows);
    // 归属成环时整组都没有顶层入口，仍放到顶层，不让节点消失。
    for name in wanted {
        if !placed.contains(&name) {
            rows.push((name, String::new()));
        }
    }
    rows
}
