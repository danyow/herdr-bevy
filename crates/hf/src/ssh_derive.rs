//! 运维端按舰队角色推导 SSH 授权，以及隔离线路与回执日志。
//!
//! 推导只在运维端进行，结果写入签名策略后下发；接收端只按签名快照判断，不读 fleet.toml 或角色目录。

use serde_json::{Map, Value, json};

use crate::config::{Fleet, truthy};
use crate::pyos::py_str;
use crate::ssh_access::{self, Policy, address_ok};

pub const VERIFIED: &str = "已验证";
pub const WAITING: &str = "待同步";
pub const MANUAL: &str = "待人工";

/// 角色目录（配置仓库版本优先）中各角色的 ssh 字段，按角色名排序（catalog_grants）。
pub fn catalog_grants() -> Result<Map<String, Value>, String> {
    let catalog = crate::role_catalog::load()?;
    let mut roles: Vec<&crate::role_catalog::RoleSpec> = catalog.roles.iter().filter(|r| !r.ssh.is_empty()).collect();
    roles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(roles.into_iter().map(|r| (r.name.clone(), json!(r.ssh))).collect())
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(py_str).collect()
}

/// 与 SSH 有关的角色：能发起的角色，以及被授权表点名的目标角色（relevant_roles）。
fn relevant_roles(grants: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = grants.keys().cloned().collect();
    for targets in grants.values() {
        for target in strings(targets) {
            if target != ssh_access::ALL && target != ssh_access::WORKSPACE_SOURCE {
                out.push(target);
            }
        }
    }
    out
}

/// 设备在策略中的 roles 和 workspace；只保留授权表用得到的角色（device_fields）。
/// 返回 (roles, workspace)，workspace 为 Null 表示没有。
pub fn device_fields(fleet: &Fleet, name: &str, grants: &Map<String, Value>) -> (Vec<String>, Value) {
    let node = fleet.host(name);
    let declared = node.map(|n| crate::roles::declared_roles(&n.raw)).unwrap_or_default();
    let wanted = relevant_roles(grants);
    let roles: Vec<String> = declared.into_iter().filter(|r| wanted.contains(r)).collect();
    let uses_source = roles.iter().any(|role| grants.get(role).is_some_and(|t| strings(t).iter().any(|x| x == ssh_access::WORKSPACE_SOURCE)));
    let mut workspace = Value::Null;
    if uses_source {
        let mut found: Vec<String> = Vec::new();
        let sources = match node.and_then(|n| n.raw.get("workspace")).and_then(Value::as_object) {
            Some(w) => crate::roles::workspace_sources(w),
            None => vec![],
        };
        for item in sources {
            let source = item.get("source").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let target = if source.is_empty() { None } else { fleet.host_by_name(&source) };
            if let Some(target) = target {
                if target.name != name && !found.contains(&target.name) {
                    found.push(target.name.clone());
                }
            }
        }
        // 只有一个来源时仍写字符串，未升级的 hb 才能验证新策略。
        workspace = match found.len() {
            0 => Value::Null,
            1 => json!(found[0]),
            _ => json!(found),
        };
    }
    (roles, workspace)
}

/// 把角色与目录映射写入设备登记；没有目录映射时删掉该字段。
pub fn apply_fields(row: &mut Value, fields: (Vec<String>, Value)) {
    let Some(row) = row.as_object_mut() else { return };
    row.insert("roles".into(), json!(fields.0));
    if truthy(&fields.1) {
        row.insert("workspace".into(), fields.1);
    } else {
        row.shift_remove("workspace");
    }
}

/// 换算成整数：整数、浮点（截断）、整数字符串和布尔值；其余报错。
fn py_int(value: &Value) -> Result<i64, String> {
    match value {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or_else(|| "int too large".into()),
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: {}", crate::pyos::py_repr(value))),
        other => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", crate::role_catalog::py_type(other))),
    }
}

/// fleet.toml 中经跳板 J 到 T 的线路：J 可以转发到该线路地址，以及 T 的各条直连地址（forwarding）。
fn forwarding(fleet: &Fleet, devices: &Map<String, Value>) -> Result<Value, String> {
    let mut result: Vec<(String, Vec<(String, Vec<(String, i64)>)>)> = Vec::new();
    let mut names: Vec<&String> = devices.keys().collect();
    names.sort();
    for target in names {
        let Some(node) = fleet.host(target) else { continue };
        let direct: Vec<(String, i64)> = crate::routes::routes_for(fleet, node)
            .into_iter()
            .filter(|r| (r.kind == "ssh" || r.kind == "tailscale") && !r.host.is_empty() && r.proxy.is_empty() && r.jump.is_empty() && !r.raw.get("jump").is_some_and(truthy))
            .map(|r| (r.host.clone(), if r.port == 0 { 22 } else { r.port }))
            .collect();
        for raw in node.raw.get("routes").filter(|v| truthy(v)).and_then(Value::as_array).into_iter().flatten() {
            let hop = raw.get("jump").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let kind_ok = raw.get("type").map(|t| t == "ssh").unwrap_or(true);
            if hop.is_empty() || hop.contains(',') || !kind_ok || !raw.get("host").is_some_and(truthy) {
                continue;
            }
            let Some(jump) = ssh_access::jump_node(fleet, &hop) else { continue };
            if jump.name == *target || !devices.contains_key(&jump.name) {
                continue;
            }
            let port = match raw.get("port").filter(|v| truthy(v)) {
                Some(v) => py_int(v)?,
                None => 22,
            };
            let first = (py_str(&raw["host"]), port);
            let slot = match result.iter().position(|(j, _)| *j == jump.name) {
                Some(i) => i,
                None => {
                    result.push((jump.name.clone(), Vec::new()));
                    result.len() - 1
                }
            };
            let targets = &mut result[slot].1;
            let at = match targets.iter().position(|(t, _)| t == target) {
                Some(i) => i,
                None => {
                    targets.push((target.clone(), Vec::new()));
                    targets.len() - 1
                }
            };
            let endpoints = &mut targets[at].1;
            for endpoint in std::iter::once(first).chain(direct.iter().cloned()) {
                if !endpoints.contains(&endpoint) && address_ok(&endpoint.0) {
                    endpoints.push(endpoint);
                }
            }
        }
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Map::new();
    for (jump, mut targets) in result {
        targets.sort_by(|a, b| a.0.cmp(&b.0));
        let mut inner = Map::new();
        for (target, mut values) in targets {
            values.sort();
            inner.insert(target, Value::Array(values.into_iter().map(|(h, p)| json!([h, p])).collect()));
        }
        out.insert(jump, Value::Object(inner));
    }
    Ok(Value::Object(out))
}

/// 按舰队角色算出新策略内容。selected 时只重算这台设备，并沿用已签名的授权表和转发（target）。
pub fn target(fleet: &Fleet, base: &Value, selected: &str) -> Result<Value, String> {
    let mut data = base.clone();
    if selected.is_empty() {
        data["grants"] = Value::Object(catalog_grants()?);
    }
    let grants = data["grants"].as_object().cloned().unwrap_or_default();
    let isolation = data["isolation"].as_object().cloned().unwrap_or_default();
    let names: Vec<String> = data["devices"].as_object().map(|d| d.keys().cloned().collect()).unwrap_or_default();
    for name in names {
        let row = &data["devices"][&name];
        // 外部发起端的角色在登记时签入策略，不从 fleet.toml 推导。
        if (!selected.is_empty() && name != selected) || isolation.contains_key(&name) || ssh_access::is_external(Some(row)) {
            continue;
        }
        let fields = device_fields(fleet, &name, &grants);
        apply_fields(&mut data["devices"][&name], fields);
    }
    if selected.is_empty() {
        let devices = data["devices"].as_object().cloned().unwrap_or_default();
        data["forwarding"] = forwarding(fleet, &devices)?;
    }
    Ok(data)
}

fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|m| m.get(key))
}

/// 值是否等于 n（整数、浮点和布尔值按数值比较）。
pub fn py_eq_int(value: Option<&Value>, n: i64) -> bool {
    match value {
        Some(Value::Number(x)) => x.as_i64() == Some(n) || (x.as_i64().is_none() && x.as_f64() == Some(n as f64)),
        Some(Value::Bool(b)) => (*b as i64) == n,
        _ => false,
    }
}

/// 把两版策略之间的授权表、设备角色和转发差异写成可读的预览（describe_changes）。
pub fn describe_changes(fleet: &Fleet, before: &Value, after: &Value) -> Vec<String> {
    let empty = Value::Object(Map::new());
    let before_devices = get(before, "devices").filter(|v| truthy(v)).unwrap_or(&empty);
    let alias = |name: &str| -> String {
        if let Some(node) = fleet.host(name) {
            return node.display_name().to_string();
        }
        let row = after["devices"].get(name).filter(|v| truthy(v)).or_else(|| before_devices.get(name).filter(|v| truthy(v))).unwrap_or(&empty);
        row.get("alias").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| name.to_string())
    };
    let targets = |values: &Value| -> String {
        let text = values.as_array().into_iter().flatten().map(|v| ssh_access::target_label(&py_str(v)).to_string()).collect::<Vec<_>>().join("、");
        if text.is_empty() { "无".into() } else { text }
    };
    let mut lines = Vec::new();
    let old = get(before, "grants").filter(|v| truthy(v)).and_then(Value::as_object).cloned().unwrap_or_default();
    let new = after["grants"].as_object().cloned().unwrap_or_default();
    let mut roles: Vec<&String> = old.keys().chain(new.keys()).collect();
    roles.sort();
    roles.dedup();
    let none = Value::Array(vec![]);
    for role in roles {
        if old.get(role) != new.get(role) {
            lines.push(format!("角色 {role} 可登录：{} → {}", targets(old.get(role).unwrap_or(&none)), targets(new.get(role).unwrap_or(&none))));
        }
    }
    let after_devices = after["devices"].as_object().cloned().unwrap_or_default();
    let mut names: Vec<&String> = after_devices.keys().collect();
    names.sort();
    let legacy = py_eq_int(get(before, "schema"), 1);
    for name in names {
        let was = before_devices.get(name).unwrap_or(&empty);
        let now = &after_devices[name];
        let old_roles: Vec<Value> = match was.get("roles") {
            Some(Value::Array(a)) => a.clone(),
            _ => match was.get("role").filter(|v| truthy(v)) {
                Some(r) => vec![r.clone()],
                None => vec![],
            },
        };
        let null = Value::Null;
        let changed = Value::Array(old_roles.clone()) != now["roles"] || was.get("workspace").unwrap_or(&null) != now.get("workspace").unwrap_or(&null);
        // 升级旧格式时逐台列出：旧值是 SSH 角色，新值是舰队角色，名称相同也要显示。
        if legacy || changed {
            let sources = ssh_access::workspace_targets(now);
            let source = if sources.is_empty() { String::new() } else { format!("，工作区来源 {}", sources.iter().map(|t| alias(t)).collect::<Vec<_>>().join("、")) };
            let old_text = old_roles.iter().map(py_str).collect::<Vec<_>>().join("、");
            let new_text = strings(&now["roles"]).join("、");
            lines.push(format!(
                "{}：{} → {}{source}",
                alias(name),
                if old_text.is_empty() { "无" } else { &old_text },
                if new_text.is_empty() { "仅接收" } else { &new_text }
            ));
        }
    }
    let old_fw = get(before, "forwarding").filter(|v| truthy(v)).and_then(Value::as_object).cloned().unwrap_or_default();
    let new_fw = after["forwarding"].as_object().cloned().unwrap_or_default();
    let mut jumps: Vec<&String> = old_fw.keys().chain(new_fw.keys()).collect();
    jumps.sort();
    jumps.dedup();
    let show = |values: Option<&Value>| -> String {
        let text = values
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| format!("{}:{}", py_str(&e[0]), py_str(&e[1])))
            .collect::<Vec<_>>()
            .join("、");
        if text.is_empty() { "无".into() } else { text }
    };
    for jump in jumps {
        let a_map = old_fw.get(jump).and_then(Value::as_object).cloned().unwrap_or_default();
        let b_map = new_fw.get(jump).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut dests: Vec<&String> = a_map.keys().chain(b_map.keys()).collect();
        dests.sort();
        dests.dedup();
        for dest in dests {
            let (a, b) = (a_map.get(dest), b_map.get(dest));
            if a != b {
                lines.push(format!("跳板 {} → {}：{} → {}", alias(jump), alias(dest), show(a), show(b)));
            }
        }
    }
    lines
}

// ---- 隔离线路与回执 ----

/// 补出尚无机外控制点的线路，这些线路必须独立确认（bindings）。保持插入顺序。
pub fn bindings(fleet: &Fleet, policy: &Policy, node: &str) -> Vec<(String, Value)> {
    let row = &policy.devices()[node];
    let level = policy.level(node);
    let mut result: Vec<(String, Value)> = row["network"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, b)| b["level"].as_i64().is_some_and(|l| l <= level))
        .map(|(n, b)| (n.clone(), b.clone()))
        .collect();
    let routes = fleet.host(node).map(|n| crate::routes::routes_for(fleet, n)).unwrap_or_default();
    let mut all_networks = result.iter().any(|(_, e)| e.get("complete").is_some_and(truthy) && py_eq_int(e.get("level"), 3));
    if level == 3 && row["kind"] == "mount" {
        result.push(("container".into(), json!({"kind": "container", "resource": row["mount"]["container"], "level": 3})));
        all_networks = true;
    }
    if level == 3 && !all_networks {
        result.push((
            "other-networks".into(),
            json!({"kind": "manual", "resource": "public-lan", "level": 3, "note": "从机外阻断其余公网、局域网和业务入口，并验证已有连接"}),
        ));
    }
    if level == 3 && routes.iter().any(|r| r.kind == "tailscale") && !all_networks && !result.iter().any(|(_, e)| e["kind"] == "tailscale") {
        result.push(("tailnet".into(), json!({"kind": "manual", "resource": "tailnet", "level": 3, "note": "从 Tailnet 控制台撤销设备批准并回读"})));
    }
    if level == 2 && !result.iter().any(|(_, e)| e.get("complete").is_some_and(truthy)) {
        result.push((
            "other-management".into(),
            json!({"kind": "manual", "resource": "other-ssh", "level": 2, "note": "核对手工 SSH、Tailscale SSH 和与业务共用的管理线路"}),
        ));
    }
    result
}

/// 运维端的回执日志（Journal，只读）。
pub struct Journal {
    receipts: Map<String, Value>,
}

impl Journal {
    /// 读取 ssh-operations.json；内容结构异常时返回 Ok(None)。
    pub fn load() -> Result<Option<Journal>, String> {
        let path = crate::paths::state_dir().join("ssh-operations.json");
        let data = ssh_access::read_document(&path)?;
        match data {
            None => Ok(Some(Journal { receipts: Map::new() })),
            Some(d) if d.is_empty() => Ok(Some(Journal { receipts: Map::new() })),
            Some(d) => match d.get("receipts") {
                Some(Value::Object(r)) if r.values().all(Value::is_object) => Ok(Some(Journal { receipts: r.clone() })),
                _ => Ok(None),
            },
        }
    }

    pub fn get(&self, key: &str, marker: i64) -> Value {
        match self.receipts.get(key) {
            Some(row) if py_eq_int(row.get("revision"), marker) => row.clone(),
            _ => json!({"status": WAITING, "detail": "等待回读"}),
        }
    }
}
