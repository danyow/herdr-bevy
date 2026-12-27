//! 角色目录：角色 ↔ 功能 ↔ 组件 ↔ 资源。只读取和校验，不修改设备。
//!
//! 舰队配置仓库中的 role-catalog.toml 优先；没有时用编译进来的内置版本（crates/hf/assets/role-catalog.toml）。
//! 校验命令归属时用的命令树取自 crates/hf/assets/cli.json。

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value, json};

use crate::{config, fleetgit};

pub const BUILTIN: &str = include_str!("../assets/role-catalog.toml");
const CLI_SPEC: &str = include_str!("../assets/cli.json");
const FILENAME: &str = "role-catalog.toml";
/// 内置目录的来源说明。
pub const BUILTIN_SOURCE: &str = "内置";

const RESOURCE_KINDS: [&str; 7] = ["bin", "container", "image", "volume", "unit", "path", "block"];
pub const STATUS_LABELS: [(&str, &str); 5] = [("have", "有"), ("partial", "部分"), ("missing", "缺"), ("manual", "人工"), ("declare", "只改声明")];
/// 目录只能引用这里登记的处理器，避免配置仓库变成远程执行入口。
const HANDLERS: [&str; 28] = [
    "manual", "provision", "controller", "backup", "herdr", "agent_cli", "agent_hooks", "workspace_mount",
    "workspace_hc", "tailscale", "clash", "jump", "latency", "docker", "chromium",
    "tailnet_derp", "easytier", "desktop_client", "desktop_terminal_client", "github_keys", "disk_care", "android_on_demand", "clash_verge_runtime",
    "agent_skills", "agent_rules", "gh_cli", "tailnet_gateway", "mesh_exit",
];

#[derive(Clone, Debug)]
pub struct Component {
    pub name: String,
    pub label: String,
    pub handler: String,
    pub resources: Vec<String>,
    pub data: Vec<String>,
    pub keep_on_remove: bool,
}

#[derive(Clone, Debug)]
pub struct RoleSpec {
    pub name: String,
    pub commands: Vec<String>,
    pub board: Vec<String>,
    pub components: Vec<String>,
    pub install: String,
    pub remove: String,
    pub on_remove: String,
    pub ssh: Vec<String>,
}

pub struct Catalog {
    pub components: Vec<Component>,
    pub roles: Vec<RoleSpec>,
    pub shared: Vec<String>,
    pub source: String,
}

impl Catalog {
    pub fn component(&self, name: &str) -> Option<&Component> {
        self.components.iter().find(|c| c.name == name)
    }
    pub fn role(&self, name: &str) -> Option<&RoleSpec> {
        self.roles.iter().find(|r| r.name == name)
    }

    /// 声明了该资源的（角色，组件）。
    pub fn owners(&self, resource: &str) -> Vec<(String, String)> {
        let hits: Vec<&str> = self
            .components
            .iter()
            .filter(|c| c.resources.iter().chain(c.data.iter()).any(|p| matches(p, resource)))
            .map(|c| c.name.as_str())
            .collect();
        let mut out = Vec::new();
        for role in &self.roles {
            for name in &role.components {
                if hits.contains(&name.as_str()) {
                    out.push((role.name.clone(), name.clone()));
                }
            }
        }
        out
    }

    /// 当前角色应拥有的全部资源模式；组件被多个角色共享时只算一次。
    pub fn expected(&self, roles: &[String]) -> Vec<String> {
        let mut names: Vec<&str> = Vec::new();
        for role in roles {
            if let Some(spec) = self.role(role) {
                for c in &spec.components {
                    if !names.contains(&c.as_str()) {
                        names.push(c);
                    }
                }
            }
        }
        let mut patterns: Vec<String> = Vec::new();
        for name in names {
            if let Some(c) = self.component(name) {
                for p in c.resources.iter().chain(c.data.iter()) {
                    if !patterns.contains(p) {
                        patterns.push(p.clone());
                    }
                }
            }
        }
        patterns
    }
}

/// fnmatch.fnmatchcase：`*`、`?`、`[…]`、`[!…]`。
pub fn fnmatch(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        let Some((&first, rest)) = p.split_first() else { return t.is_empty() };
        match first {
            '*' => (0..=t.len()).any(|i| go(rest, &t[i..])),
            '?' => !t.is_empty() && go(rest, &t[1..]),
            '[' => {
                // 找到结束的 ]（紧跟 [ 或 [! 的 ] 算字面字符）
                let mut i = 0;
                if rest.first() == Some(&'!') {
                    i = 1;
                }
                if rest.get(i) == Some(&']') {
                    i += 1;
                }
                while i < rest.len() && rest[i] != ']' {
                    i += 1;
                }
                if i >= rest.len() {
                    return !t.is_empty() && t[0] == '[' && go(rest, &t[1..]);
                }
                let class = &rest[..i];
                let after = &rest[i + 1..];
                let Some(&c) = t.first() else { return false };
                let (negate, body) = if class.first() == Some(&'!') { (true, &class[1..]) } else { (false, class) };
                let mut hit = false;
                let mut j = 0;
                while j < body.len() {
                    if j + 2 < body.len() && body[j + 1] == '-' {
                        if body[j] <= c && c <= body[j + 2] {
                            hit = true;
                        }
                        j += 3;
                    } else {
                        if body[j] == c {
                            hit = true;
                        }
                        j += 1;
                    }
                }
                hit != negate && go(after, &t[1..])
            }
            other => !t.is_empty() && t[0] == other && go(rest, &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// 同类资源按通配符匹配；路径同时匹配其子路径。
pub fn matches(pattern: &str, resource: &str) -> bool {
    let (kind, value) = pattern.split_once(':').unwrap_or((pattern, ""));
    let (other_kind, other) = resource.split_once(':').unwrap_or((resource, ""));
    if kind != other_kind {
        return false;
    }
    if fnmatch(value, other) {
        return true;
    }
    kind == "path" && other.starts_with(&format!("{}/", value.trim_end_matches('/')))
}

fn strings(raw: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match raw.get(key) {
        None => Ok(vec![]),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => Ok(items.iter().map(|v| v.as_str().unwrap().to_string()).collect()),
        Some(_) => Err(format!("{key} 应为字符串数组")),
    }
}

/// 取值文本：字符串原样，其余按常见类型的写法。
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => crate::pyjson::float_repr(f),
            _ => n.to_string(),
        },
        other => py_repr(other),
    }
}

/// 带引号的取值文本（用于列表、对象等出现在说明中的值）。
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{s}\"")
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        }
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!("{{{}}}", map.iter().map(|(k, v)| format!("{}: {}", py_repr(&json!(k)), py_repr(v))).collect::<Vec<_>>().join(", ")),
        other => py_str(other),
    }
}

fn truthy_text(value: Option<&Value>) -> Option<String> {
    value.filter(|v| config::truthy(v)).map(py_str)
}

/// 把 TOML 数据转成目录；结构错误直接报告。
pub fn parse(raw: &Map<String, Value>, source: &str) -> Result<Catalog, String> {
    let wrap = |e: String| format!("角色目录格式错误：{e}");
    let empty = Map::new();
    let table = |key: &str| -> Result<Map<String, Value>, String> {
        match raw.get(key) {
            None => Ok(Map::new()),
            Some(Value::Object(m)) => Ok(m.clone()),
            Some(other) => Err(format!("'{}' object has no attribute 'items'", py_type(other))),
        }
    };
    let mut components = Vec::new();
    for (name, item) in table("components").map_err(wrap)? {
        let item = item.as_object().ok_or_else(|| wrap(format!("'{}' object has no attribute 'get'", py_type(&item))))?;
        components.push(Component {
            name: name.clone(),
            label: truthy_text(item.get("label")).unwrap_or_else(|| name.clone()),
            handler: truthy_text(item.get("handler")).unwrap_or_default(),
            resources: strings(item, "resources").map_err(wrap)?,
            data: strings(item, "data").map_err(wrap)?,
            keep_on_remove: item.get("keep_on_remove") == Some(&Value::Bool(true)),
        });
    }
    let mut roles = Vec::new();
    for (name, item) in table("roles").map_err(wrap)? {
        let item = item.as_object().ok_or_else(|| wrap(format!("'{}' object has no attribute 'get'", py_type(&item))))?;
        roles.push(RoleSpec {
            name: name.clone(),
            commands: strings(item, "commands").map_err(wrap)?,
            board: strings(item, "board").map_err(wrap)?,
            components: strings(item, "components").map_err(wrap)?,
            install: item.get("install").map(py_str).unwrap_or_else(|| "missing".into()),
            remove: item.get("remove").map(py_str).unwrap_or_else(|| "missing".into()),
            on_remove: item.get("on_remove").map(py_str).unwrap_or_default(),
            ssh: strings(item, "ssh").map_err(wrap)?,
        });
    }
    let shared = match raw.get("shared") {
        None => strings(&empty, "commands"),
        Some(Value::Object(m)) => strings(m, "commands"),
        Some(other) => Err(format!("'{}' object has no attribute 'get'", py_type(other))),
    }
    .map_err(wrap)?;
    Ok(Catalog { components, roles, shared, source: source.to_string() })
}

pub fn py_type(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Null => "NoneType",
        Value::Object(_) => "dict",
    }
}

/// 是不是内置处理器。
pub fn is_handler(name: &str) -> bool {
    HANDLERS.contains(&name)
}

/// 资源写作 `<种类>:<名字或通配符>`。
pub fn valid_resource(resource: &str) -> bool {
    resource.split_once(':').is_some_and(|(kind, value)| !value.is_empty() && RESOURCE_KINDS.contains(&kind))
}

/// 合并了 roles.d 的目录；叠加文件有错误时报错。盘点、清理、授权推导都用它：
/// 角色不全时不能得出“多余”的结论。
pub fn load() -> Result<Catalog, String> {
    crate::role_overlay::strict()?;
    load_lenient()
}

/// 只用于显示：忽略出错的叠加文件。
pub fn load_lenient() -> Result<Catalog, String> {
    let mut catalog = load_base()?;
    let overlay = crate::role_overlay::current();
    if !overlay.specs.is_empty() || !overlay.components.is_empty() || !overlay.shared.is_empty() {
        catalog.components.extend(overlay.components.iter().cloned());
        catalog.roles.extend(overlay.specs.iter().cloned());
        catalog.shared.extend(overlay.shared.iter().cloned());
        catalog.source += "，叠加 roles.d";
    }
    Ok(catalog)
}

/// 优先读取舰队配置仓库中的目录，否则使用内置版本。
fn load_base() -> Result<Catalog, String> {
    let fleet_copy = fleetgit::fleet_dir().join(FILENAME);
    let (text, source) = if fleet_copy.is_file() {
        let text = std::fs::read_to_string(&fleet_copy)
            .map_err(|e| format!("无法读取角色目录 {}：{}", fleet_copy.display(), crate::util::os_error(&e, Some(&fleet_copy))))?;
        (text, fleet_copy.display().to_string())
    } else {
        (BUILTIN.to_string(), BUILTIN_SOURCE.to_string())
    };
    let raw = config::parse_text(&text).map_err(|e| format!("无法读取角色目录 {source}：{e}"))?;
    parse(&raw, &source)
}

/// 一级命令及其子命令（从命令树读取）。
pub fn command_tree() -> HashMap<String, BTreeSet<String>> {
    let spec: Value = serde_json::from_str(CLI_SPEC).expect("命令树是有效 JSON");
    let mut out = HashMap::new();
    if let Some(subs) = spec["tree"]["subcommands"].as_object() {
        for (name, node) in subs {
            let children = node["subcommands"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
            out.insert(name.clone(), children);
        }
    }
    out
}

/// 校验目录与代码一致，返回全部问题。
pub fn check(catalog: &Catalog, role_names: &[&str], commands: &HashMap<String, BTreeSet<String>>) -> Vec<String> {
    let catalog_roles: BTreeSet<&str> = catalog.roles.iter().map(|r| r.name.as_str()).collect();
    let code_roles: BTreeSet<&str> = role_names.iter().copied().collect();
    let mut errors: Vec<String> = code_roles.difference(&catalog_roles).map(|n| format!("目录缺少角色 {n}")).collect();
    errors.extend(catalog_roles.difference(&code_roles).map(|n| format!("目录中的角色 {n} 未在代码中定义")));
    let mut used: BTreeSet<&str> = BTreeSet::new();
    let mut owned: BTreeSet<String> = BTreeSet::new();
    for role in &catalog.roles {
        used.extend(role.components.iter().map(String::as_str));
        for name in &role.components {
            if catalog.component(name).is_none() {
                errors.push(format!("{}：组件 {name} 不存在", role.name));
            }
        }
        for target in &role.ssh {
            if target != "*" && target != "@workspace-source" && catalog.role(target).is_none() {
                errors.push(format!("{}：SSH 目标 {target} 不是角色、* 或 @workspace-source", role.name));
            }
        }
        for (field, value) in [("install", &role.install), ("remove", &role.remove)] {
            if !STATUS_LABELS.iter().any(|(k, _)| k == value) {
                errors.push(format!("{}：{field} 状态 {value} 无效", role.name));
            }
        }
    }
    let owners = catalog.roles.iter().map(|r| (r.name.as_str(), &r.commands)).chain(std::iter::once(("shared", &catalog.shared)));
    for (owner, names) in owners {
        for text in names {
            let (head, tail) = text.split_once(' ').unwrap_or((text, ""));
            let known = commands.get(head).is_some_and(|subs| tail.is_empty() || subs.contains(tail));
            if !known {
                errors.push(format!("{owner}：命令 {text} 不存在"));
            }
            owned.insert(head.to_string());
        }
    }
    let mut all: Vec<&String> = commands.keys().collect();
    all.sort();
    errors.extend(all.into_iter().filter(|n| !owned.contains(*n)).map(|n| format!("命令 {n} 没有归属角色")));
    for item in &catalog.components {
        if !used.contains(item.name.as_str()) {
            errors.push(format!("组件 {} 没有被任何角色使用", item.name));
        }
        // 扩展的处理器在读取 roles.d 时已核对过登记。
        if !HANDLERS.contains(&item.handler.as_str()) && crate::ext::split_handler(&item.handler).is_none() {
            errors.push(format!("{}：处理器 {} 未注册", item.name, if item.handler.is_empty() { "空" } else { &item.handler }));
        }
        for resource in item.resources.iter().chain(item.data.iter()) {
            let (kind, value) = resource.split_once(':').unwrap_or((resource, ""));
            if !resource.contains(':') || value.is_empty() || !RESOURCE_KINDS.contains(&kind) {
                errors.push(format!("{}：资源 {resource} 格式无效", item.name));
            }
        }
    }
    errors
}

pub fn describe(catalog: &Catalog, role: &RoleSpec) -> Value {
    let components: Vec<Value> = role
        .components
        .iter()
        .filter_map(|n| catalog.component(n))
        .map(|c| json!({"name": c.name, "label": c.label, "resources": c.resources, "data": c.data}))
        .collect();
    json!({
        "role": role.name, "commands": role.commands, "board": role.board, "components": components,
        "install": role.install, "remove": role.remove, "on_remove": role.on_remove,
    })
}

/// 按角色、命令、组件或资源双向查询。
pub fn query<'a>(catalog: &'a Catalog, term: &str) -> Vec<&'a RoleSpec> {
    if term.is_empty() {
        return catalog.roles.iter().collect();
    }
    if let Some(role) = catalog.role(term) {
        return vec![role];
    }
    let mut hits = Vec::new();
    for role in &catalog.roles {
        let comps: Vec<&Component> = role.components.iter().filter_map(|n| catalog.component(n)).collect();
        let mut words: Vec<&str> = Vec::new();
        words.extend(role.commands.iter().map(String::as_str));
        words.extend(role.board.iter().map(String::as_str));
        words.extend(role.components.iter().map(String::as_str));
        words.extend(comps.iter().map(|c| c.label.as_str()));
        for c in &comps {
            words.extend(c.resources.iter().chain(c.data.iter()).map(String::as_str));
        }
        if words.iter().any(|w| term == *w || term == w.split(' ').next().unwrap_or("") || w.contains(term)) {
            hits.push(role);
        }
    }
    hits
}

pub fn status_label(value: &str) -> &str {
    STATUS_LABELS.iter().find(|(k, _)| *k == value).map(|(_, v)| *v).unwrap_or(value)
}

pub fn render(catalog: &Catalog, roles: &[&RoleSpec]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for role in roles {
        let labels: Vec<&str> = role.components.iter().filter_map(|n| catalog.component(n)).map(|c| c.label.as_str()).collect();
        lines.push(format!("{}  安装：{}  卸载：{}", role.name, status_label(&role.install), status_label(&role.remove)));
        let commands = role.commands.join(" ");
        lines.push(format!("  命令：{}", if commands.is_empty() { "无" } else { &commands }));
        if !role.board.is_empty() {
            lines.push(format!("  看板：{}", role.board.join(" ")));
        }
        let joined = labels.join("、");
        lines.push(format!("  组件：{}", if joined.is_empty() { "无" } else { &joined }));
        lines.push(format!("  删除：{}", role.on_remove));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_parses_and_matches() {
        let raw = config::parse_text(BUILTIN).unwrap();
        let catalog = parse(&raw, "x").unwrap();
        assert!(catalog.role("member").is_some());
        assert!(matches("path:~/.config/hb", "path:~/.config/hb/node.toml"));
        assert!(matches("container:hf-*", "container:hf-chromium"));
        assert!(!matches("bin:hb", "path:hb"));
        assert!(fnmatch("a[!b]c", "axc") && !fnmatch("a[!b]c", "abc"));
        assert!(command_tree().contains_key("role"));
    }
}
