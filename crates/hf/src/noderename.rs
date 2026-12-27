//! 节点改名。
//!
//! 只改写已知是节点引用的位置，其余与旧名相同的字符串只在预览中列出供人工核对。
//! 预览与改动清单在解析后的配置上计算；`--apply` 在 tomlkit 文档（crate::tomlkit）上按同样的顺序
//! 做同样的改写，再严格校验、写入并发布。文档有 tomlkit.rs 不支持的写法时，
//! 在加锁和任何写入之前报错。

use serde_json::{Map, Value};

use crate::config;
use crate::pyos::py_repr;
use crate::tomlkit::{self as tk, Document, PyVal, View};
use crate::role_catalog::py_str;
use crate::fleetgit;

/// 以节点登记名为键的顶层表
const KEYED_TABLES: [&str; 5] = ["nodes", "ssh_hosts", "node_aliases", "role_params", "container_hosts"];
const SUFFIX: &str = ".hf";

struct Change {
    path: String,
    before: String,
    after: String,
}

impl Change {
    fn new(path: impl Into<String>, before: impl Into<String>, after: impl Into<String>) -> Self {
        Change { path: path.into(), before: before.into(), after: after.into() }
    }
    fn text(&self) -> String {
        if self.after.is_empty() { format!("{}：删除 {}", self.path, self.before) } else { format!("{}：{} → {}", self.path, self.before, self.after) }
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return false };
    first.is_ascii_alphanumeric() && name.chars().count() <= 63 && chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// 取文本；缺失时为空串。
fn text(value: Option<&Value>) -> String {
    value.map(py_str).unwrap_or_default()
}

/// 删除旧键，在表尾以新键加回。
fn rename_key(table: &mut Map<String, Value>, old: &str, new: &str) {
    if let Some(item) = table.shift_remove(old) {
        table.insert(new.to_string(), item);
    }
}

/// 线路 via:<跳板>[/<首跳>/<出站>] 只改写跳板节点。
fn via(value: &str, old: &str, new: &str) -> String {
    let Some(rest) = value.strip_prefix("via:") else { return value.to_string() };
    let (jump, tail) = match rest.split_once('/') {
        Some((j, t)) => (j, format!("/{t}")),
        None => (rest, String::new()),
    };
    if jump == old { format!("via:{new}{tail}") } else { value.to_string() }
}

/// 挂载标签 <节点>/<会话>。
fn label(value: &str, old: &str, new: &str) -> String {
    match value.split_once('/') {
        Some((node, rest)) if node == old => format!("{new}/{rest}"),
        _ => value.to_string(),
    }
}

fn contains(doc: &Map<String, Value>, table: &str, key: &str) -> bool {
    doc.get(table).and_then(Value::as_object).is_some_and(|t| t.contains_key(key))
}

/// 扩展在 node_refs 里登记的配置路径。
fn ext_refs(doc: &Map<String, Value>) -> Vec<Vec<String>> {
    crate::ext::node_refs(doc).into_iter().filter(|p| p.iter().all(|k| !k.is_empty())).collect()
}

/// 在文档上就地改写，返回（改动，存疑位置，受影响的窗口）。
fn build(doc: &mut Map<String, Value>, old: &str, new: &str) -> Result<(Vec<Change>, Vec<String>, Vec<String>), String> {
    let q = |s: &str| py_repr(&Value::String(s.to_string()));
    if !contains(doc, "nodes", old) && !contains(doc, "ssh_hosts", old) {
        return Err(format!("舰队中没有节点 {}（需要登记名）", q(old)));
    }
    if !valid_name(new) {
        return Err(format!("新名 {} 无效：只能用字母、数字、点、下划线和连字符", q(new)));
    }
    if new == old {
        return Err("新名与旧名相同".into());
    }
    if contains(doc, "nodes", new) || contains(doc, "ssh_hosts", new) {
        return Err(format!("已有节点 {}", q(new)));
    }
    if let Some(aliases) = doc.get("node_aliases").and_then(Value::as_object) {
        if let Some((name, _)) = aliases.iter().find(|(name, alias)| py_str(alias) == new && *name != old) {
            return Err(format!("{} 已是节点 {name} 的别名", q(new)));
        }
    }

    let mut changes = Vec::new();
    // 1. 以节点名为键的表
    for name in KEYED_TABLES {
        if let Some(table) = doc.get_mut(name).and_then(Value::as_object_mut) {
            if table.contains_key(old) {
                rename_key(table, old, new);
                changes.push(Change::new(format!("{name}.{old}"), old, new));
            }
        }
    }
    // 原别名正是新名时，别名已无意义
    if let Some(aliases) = doc.get_mut("node_aliases").and_then(Value::as_object_mut) {
        if aliases.get(new).map(py_str).as_deref() == Some(new) {
            aliases.shift_remove(new);
            if aliases.is_empty() {
                doc.shift_remove("node_aliases");
            }
            changes.push(Change::new(format!("node_aliases.{new}"), format!("别名 {new}（已与登记名相同）"), ""));
        }
    }

    // 2. 节点间的引用：容器宿主、父节点、工作区来源、跳板线路
    if let Some(hosts) = doc.get_mut("container_hosts").and_then(Value::as_object_mut) {
        for (key, value) in hosts.iter_mut() {
            if py_str(value) == old {
                *value = Value::String(new.into());
                changes.push(Change::new(format!("container_hosts.{key}"), old, new));
            }
        }
    }
    for table_name in ["nodes", "ssh_hosts"] {
        let Some(table) = doc.get_mut(table_name).and_then(Value::as_object_mut) else { continue };
        for (name, node) in table.iter_mut() {
            let Some(node) = node.as_object_mut() else { continue };
            if text(node.get("parent")) == old {
                node.insert("parent".into(), Value::String(new.into()));
                changes.push(Change::new(format!("{table_name}.{name}.parent"), old, new));
            }
            if let Some(workspace) = node.get_mut("workspace").and_then(Value::as_object_mut) {
                // 旧写法的来源在 workspace 顶层，新写法在 workspace.sources 的每一项里。
                for field in ["source", "via"] {
                    if text(workspace.get(field)) == old {
                        workspace.insert(field.into(), Value::String(new.into()));
                        changes.push(Change::new(format!("{table_name}.{name}.workspace.{field}"), old, new));
                    }
                }
                if let Some(sources) = workspace.get_mut("sources").and_then(Value::as_array_mut) {
                    for (i, item) in sources.iter_mut().enumerate() {
                        let Some(entry) = item.as_object_mut() else { continue };
                        for field in ["source", "via"] {
                            if text(entry.get(field)) == old {
                                entry.insert(field.into(), Value::String(new.into()));
                                changes.push(Change::new(format!("{table_name}.{name}.workspace.sources[{i}].{field}"), old, new));
                            }
                        }
                    }
                }
            }
            if let Some(routes) = node.get_mut("routes").and_then(Value::as_array_mut) {
                for (index, route) in routes.iter_mut().enumerate() {
                    let Some(route) = route.as_object_mut() else { continue };
                    let before = text(route.get("jump"));
                    if before == old || before == format!("{old}{SUFFIX}") {
                        let after = if before.ends_with(SUFFIX) { format!("{new}{SUFFIX}") } else { new.to_string() };
                        route.insert("jump".into(), Value::String(after.clone()));
                        changes.push(Change::new(format!("{table_name}.{name}.routes[{index}].jump"), before, after));
                    }
                }
            }
        }
    }

    // 扩展登记的设备名数组
    for path in ext_refs(doc) {
        let Some(list) = path[1..].iter().try_fold(doc.get_mut(&path[0]), |at, key| Some(at?.as_object_mut()?.get_mut(key))).flatten().and_then(Value::as_array_mut) else { continue };
        if list.iter().any(|v| v.as_str() == Some(old)) {
            for value in list.iter_mut().filter(|v| v.as_str() == Some(old)) {
                *value = Value::String(new.into());
            }
            changes.push(Change::new(path.join("."), old, new));
        }
    }

    // 4. 会话挂载、挂载线路和会话别名
    let mut windows = Vec::new();
    if let Some(sessions) = doc.get_mut("sessions").and_then(Value::as_object_mut) {
        for (win, cfg) in sessions.iter_mut() {
            let Some(cfg) = cfg.as_object_mut() else { continue };
            let mut touched = false;
            if text(cfg.get("node")) == old {
                cfg.insert("node".into(), Value::String(new.into()));
                changes.push(Change::new(format!("sessions.{win}.node"), old, new));
                touched = true;
            }
            if let Some(machines) = cfg.get_mut("machines").and_then(Value::as_array_mut) {
                for value in machines.iter_mut() {
                    let Some(current) = value.as_str().map(str::to_string) else { continue };
                    let renamed = label(&current, old, new);
                    if renamed != current {
                        *value = Value::String(renamed.clone());
                        changes.push(Change::new(format!("sessions.{win}.machines"), current, renamed));
                        touched = true;
                    }
                }
            }
            if let Some(routes) = cfg.get_mut("routes").and_then(Value::as_object_mut) {
                let keys: Vec<String> = routes.keys().cloned().collect();
                for key in keys {
                    let value = text(routes.get(&key));
                    let (renamed_key, renamed_value) = (label(&key, old, new), via(&value, old, new));
                    if renamed_key != key {
                        rename_key(routes, &key, &renamed_key);
                        changes.push(Change::new(format!("sessions.{win}.routes"), key.clone(), renamed_key.clone()));
                        touched = true;
                    }
                    if renamed_value != value {
                        routes.insert(renamed_key.clone(), Value::String(renamed_value.clone()));
                        changes.push(Change::new(format!("sessions.{win}.routes.{renamed_key}"), value, renamed_value));
                        touched = true;
                    }
                }
            }
            if touched {
                windows.push(win.clone());
            }
        }
    }
    if let Some(aliases) = doc.get_mut("session_aliases").and_then(Value::as_object_mut) {
        let keys: Vec<String> = aliases.keys().cloned().collect();
        for key in keys {
            let renamed = label(&key, old, new);
            if renamed != key {
                rename_key(aliases, &key, &renamed);
                changes.push(Change::new("session_aliases", key, renamed));
            }
        }
    }
    Ok((changes, leftovers(doc, old), windows))
}

/// 改写后仍与旧名相同的键或值。
fn leftovers(doc: &Map<String, Value>, old: &str) -> Vec<String> {
    let hit = |t: &str| t == old || t == format!("{old}{SUFFIX}") || t == format!("via:{old}") || t.starts_with(&format!("{old}/")) || t.starts_with(&format!("via:{old}/"));
    fn walk(value: &Value, path: &str, hit: &dyn Fn(&str) -> bool, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => walk_map(map, path, hit, found),
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    walk(child, &format!("{path}[{i}]"), hit, found);
                }
            }
            Value::String(s) if hit(s) => found.push(format!("{path} = {}", py_repr(value))),
            _ => {}
        }
    }
    fn walk_map(map: &Map<String, Value>, path: &str, hit: &dyn Fn(&str) -> bool, found: &mut Vec<String>) {
        for (key, child) in map {
            let child_path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
            if hit(key) {
                found.push(format!("{child_path}（键）"));
            }
            walk(child, &child_path, hit, found);
        }
    }
    let mut found = Vec::new();
    walk_map(doc, "", &hit, &mut found);
    found
}

/// 预览改名；old 也可以是别名。
pub fn preview(old: &str, new: &str) -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let old = fleet.host_by_name(old).map(|h| h.name.clone()).unwrap_or_else(|| old.to_string());
    let _lock = fleetgit::config_lock()?;
    let mut doc = match crate::config_cmd::read_fleet_text() {
        Ok(text) => config::parse_text(&text)?,
        Err(_) => Map::new(),
    };
    let (changes, leftovers, windows) = build(&mut doc, &old, new)?;
    let mut out = plan_lines(&old, new, &changes, &leftovers, &windows);
    out.push("预览完成，未修改配置；加 --apply 提交并分发".into());
    Ok(out)
}

// ---- 在 tomlkit 文档上执行（与 build 同样的顺序和判断） ----

/// 取字段的文本，缺失时为空串；表与数组不会等于节点名，用不可能出现的文字代替。
fn tk_text(doc: &Document, v: &View, key: &str) -> tk::Res<String> {
    Ok(match doc.get(v, key)? {
        None => String::new(),
        Some(child) => doc.py_str(&child).unwrap_or_else(|| "\u{0}".into()),
    })
}

/// 给表里的一个键改名：取出值，删掉原来的键，再用新名字写入。
fn tk_rename_key(doc: &mut Document, table: &mut View, old: &str, new: &str) -> tk::Res<()> {
    let item = doc.take(table, old)?.unwrap();
    doc.del(table, old)?;
    doc.set(table, new, item)
}

fn tk_set(doc: &mut Document, v: &View, key: &str, value: &str) -> tk::Res<()> {
    doc.set(&mut v.clone(), key, PyVal::Str(value.to_string()))
}

/// 取子表；不存在或不是表时为 None。
fn tk_dict(doc: &Document, v: &View, key: &str) -> tk::Res<Option<View>> {
    Ok(doc.get(v, key)?.filter(|c| doc.is_dict(c)))
}

fn tk_mutate(doc: &mut Document, old: &str, new: &str, refs: &[Vec<String>]) -> tk::Res<()> {
    let root = doc.root_view();
    // 1. 以节点名为键的表
    for name in KEYED_TABLES {
        if let Some(mut table) = tk_dict(doc, &root, name)? {
            if doc.contains(&table, old) {
                tk_rename_key(doc, &mut table, old, new)?;
            }
        }
    }
    if let Some(mut aliases) = tk_dict(doc, &root, "node_aliases")? {
        if tk_text(doc, &aliases, new)? == new {
            doc.del(&mut aliases, new)?;
            if doc.is_empty(&aliases) {
                doc.del(&mut root.clone(), "node_aliases")?;
            }
        }
    }
    // 2. 节点间的引用
    if let Some(hosts) = tk_dict(doc, &root, "container_hosts")? {
        for key in doc.keys(&hosts) {
            if tk_text(doc, &hosts, &key)? == old {
                tk_set(doc, &hosts, &key, new)?;
            }
        }
    }
    let suffix_old = format!("{old}{SUFFIX}");
    for table_name in ["nodes", "ssh_hosts"] {
        let Some(table) = tk_dict(doc, &root, table_name)? else { continue };
        for name in doc.keys(&table) {
            let Some(node) = tk_dict(doc, &table, &name)? else { continue };
            if tk_text(doc, &node, "parent")? == old {
                tk_set(doc, &node, "parent", new)?;
            }
            if let Some(workspace) = tk_dict(doc, &node, "workspace")? {
                let mut entries = vec![workspace.clone()];
                if let Some(sources) = doc.get(&workspace, "sources")?.filter(|v| doc.is_list(v)) {
                    entries.extend(doc.elements(&sources).into_iter().filter(|e| doc.is_dict(e)));
                }
                for entry in entries {
                    for field in ["source", "via"] {
                        if tk_text(doc, &entry, field)? == old {
                            tk_set(doc, &entry, field, new)?;
                        }
                    }
                }
            }
            if let Some(routes) = doc.get(&node, "routes")?.filter(|v| doc.is_list(v)) {
                for route in doc.elements(&routes) {
                    if !doc.is_dict(&route) {
                        continue;
                    }
                    let before = tk_text(doc, &route, "jump")?;
                    if before == old || before == suffix_old {
                        let after = if before.ends_with(SUFFIX) { format!("{new}{SUFFIX}") } else { new.to_string() };
                        tk_set(doc, &route, "jump", &after)?;
                    }
                }
            }
        }
    }
    // 扩展登记的设备名数组
    for path in refs {
        let (last, parents) = path.split_last().unwrap();
        let mut table = Some(root.clone());
        for key in parents {
            table = match &table {
                Some(t) => tk_dict(doc, t, key)?,
                None => None,
            };
        }
        let Some(table) = table else { continue };
        if let Some(list) = doc.get(&table, last)?.filter(|v| doc.is_list(v)) {
            let hits: Vec<usize> = doc.elements(&list).iter().enumerate().filter(|(_, e)| doc.as_str(e) == Some(old)).map(|(i, _)| i).collect();
            for i in hits {
                doc.array_set(&list, i, PyVal::Str(new.to_string()))?;
            }
        }
    }
    // 4. 会话挂载、挂载线路和会话别名
    if let Some(sessions) = tk_dict(doc, &root, "sessions")? {
        for win in doc.keys(&sessions) {
            let Some(cfg) = tk_dict(doc, &sessions, &win)? else { continue };
            if tk_text(doc, &cfg, "node")? == old {
                tk_set(doc, &cfg, "node", new)?;
            }
            if let Some(machines) = doc.get(&cfg, "machines")?.filter(|v| doc.is_list(v)) {
                let values: Vec<Option<String>> = doc.elements(&machines).iter().map(|e| doc.as_str(e).map(str::to_string)).collect();
                for (i, value) in values.into_iter().enumerate() {
                    let Some(value) = value else { continue };
                    let renamed = label(&value, old, new);
                    if renamed != value {
                        doc.array_set(&machines, i, PyVal::Str(renamed))?;
                    }
                }
            }
            if let Some(mut routes) = tk_dict(doc, &cfg, "routes")? {
                for key in doc.keys(&routes) {
                    let value = tk_text(doc, &routes, &key)?;
                    let (renamed_key, renamed_value) = (label(&key, old, new), via(&value, old, new));
                    if renamed_key != key {
                        tk_rename_key(doc, &mut routes, &key, &renamed_key)?;
                    }
                    if renamed_value != value {
                        doc.set(&mut routes, &renamed_key, PyVal::Str(renamed_value))?;
                    }
                }
            }
        }
    }
    if let Some(mut aliases) = tk_dict(doc, &root, "session_aliases")? {
        for key in doc.keys(&aliases) {
            let renamed = label(&key, old, new);
            if renamed != key {
                tk_rename_key(doc, &mut aliases, &key, &renamed)?;
            }
        }
    }
    Ok(())
}

/// fleet rename 的其他报错原样输出，这条报错自带 `hb: ` 前缀。
fn unsupported(reason: &str) -> String {
    format!("hb: {}", crate::config_cmd::toml_unsupported(reason))
}

/// 读出 fleet.toml 的 tomlkit 文档；文件不存在时为空文档，写法超出 tomlkit.rs 的改写范围时报错。
fn tk_load() -> Result<Document, String> {
    match crate::config_cmd::read_fleet_text() {
        Ok(text) => Document::parse(&text).map_err(|e| unsupported(&e.0)),
        Err(_) => Ok(Document::empty()),
    }
}

/// 执行改名（`--apply`）：返回输出行。
/// fleet.toml 的写法超出 tomlkit.rs 的改写范围时，在加锁和任何写入之前报错。
pub fn apply(old: &str, new: &str) -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let old = fleet.host_by_name(old).map(|h| h.name.clone()).unwrap_or_else(|| old.to_string());
    if old == config::load_node().name {
        return Err("不能在被改名的节点上改自己的登记名：请在控制端执行，之后在本机执行 hb node --name".into());
    }
    // 先在锁外试做一遍：文档或改写超出 tomlkit.rs 的范围时，不加锁直接报错。
    {
        let mut doc = tk_load()?;
        let mut plain = config::parse_text(&doc.dumps())?;
        let refs = ext_refs(&plain);
        if build(&mut plain, &old, new).is_ok() {
            tk_mutate(&mut doc, &old, new, &refs).map_err(|e| unsupported(&e.0))?;
        }
    }
    let lines = {
        let _lock = fleetgit::config_lock()?;
        let mut doc = tk_load()?;
        let mut plain = config::parse_text(&doc.dumps())?;
        let refs = ext_refs(&plain);
        let (changes, leftovers, windows) = build(&mut plain, &old, new)?;
        tk_mutate(&mut doc, &old, new, &refs).map_err(|e| unsupported(&e.0))?;
        let out = plan_lines(&old, new, &changes, &leftovers, &windows);
        crate::config_cmd::save_doc(&doc.dumps())?;
        out
    };
    let mut out = lines;
    out.extend(crate::config_cmd::publish(&format!("节点 {old} 改名为 {new}")));
    Ok(out)
}

fn plan_lines(old: &str, new: &str, changes: &[Change], leftovers: &[String], windows: &[String]) -> Vec<String> {
    let mut out = vec![format!("节点 {old} 改名为 {new}：{} 处改写", changes.len())];
    out.extend(changes.iter().map(|c| format!("  {}", c.text())));
    if !leftovers.is_empty() {
        out.push("以下位置与旧名相同，但不确定是节点引用，未改写，请人工核对：".into());
        out.extend(leftovers.iter().map(|p| format!("  {p}")));
    }
    if !windows.is_empty() {
        out.push(format!("受影响的窗口挂载：{}（配置分发后，各节点守护进程会自动对齐本机入口）", windows.join("、")));
    }
    out.push(format!("改名不涉及 hc 机器名、Tailscale 设备名；被改名的节点上还需执行 hb node --name {new}"));
    out
}
