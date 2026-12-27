//! 舰队配置模型。
//!
//! 读取宽松：未知或无效字段打印 `hb：忽略 …（可能需要升级 hb）` 后跳过，不让整份配置失效。
//! 这里校验的内容：defaults、fleet、nodes/ssh_hosts、服务、container_hosts、跳板、clash_import、
//! latency_probe、node_aliases、session_aliases；扩展拥有的段落由扩展自己解析，这里原样保留在 raw 中。
//! clash 段原样保留在 raw 中，由 clash.rs 解析和校验。

#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::agents::{self, Agent};
use crate::paths;

pub type Table = Map<String, Value>;

pub const SWITCHES: [&str; 4] = ["yolo", "restore", "hc_wrap", "extra_args"];
const RETIRED_SWITCHES: [&str; 1] = ["mirror"];
pub const JUMP_ENTRY: [&str; 4] = ["auto", "direct", "clash", "tailscale"];
pub const JUMP_EGRESS: [&str; 4] = ["system", "direct", "clash", "tailscale"];

const NODE_FIELDS: &[&str] = &[
    "hc_name", "host", "user", "platform", "tags", "can_control", "via", "agents", "ssh_key", "routes", "parent",
    "container", "container_user", "services", "ssh_port", "maintenance", "host_keys", "herdr_sessions",
    "host_authorized_keys", "ssh_reuse", "jump", "clash_import", "latency_probe", "form", "roles", "profile",
    "unconfirmed", "workspace", "secret_recipient", "github_keys", "owner", "work", "tailnet_gateway",
    "yolo", "restore", "hc_wrap", "extra_args", "mirror",
];
const SSH_HOST_FIELDS: &[&str] = &[
    "host", "user", "platform", "tags", "routes", "services", "host_keys", "jump", "clash_import", "latency_probe",
    "form", "roles", "profile", "unconfirmed", "workspace",
];
const SERVICE_FIELDS: &[&str] = &[
    "label", "port", "tailnet", "local_port", "path", "container", "docker_container", "systemd_unit", "lifecycle",
    "kind", "unlock", "terminal_port", "resolution_file", "resolution_unit",
];

pub fn switch_default(key: &str) -> Value {
    match key {
        "extra_args" => Value::Array(vec![]),
        _ => Value::Bool(true),
    }
}

/// 跳板的首跳和出站偏好（JumpPolicy）。
#[derive(Clone, Debug)]
pub struct JumpPolicy {
    pub entry: String,
    pub egress: String,
    pub relay_user: String,
    pub targets: Vec<(String, Vec<(String, String)>)>,
}

impl Default for JumpPolicy {
    fn default() -> Self {
        JumpPolicy { entry: "auto".into(), egress: "system".into(), relay_user: String::new(), targets: vec![] }
    }
}

impl JumpPolicy {
    fn modes(table: &Value, extra: &[&str]) -> Result<Vec<(String, String)>, String> {
        let table = table.as_object().filter(|t| t.keys().all(|k| k == "entry" || k == "egress" || extra.contains(&k.as_str())));
        let table = table.ok_or("策略包含未知字段或格式错误")?;
        let mut out = Vec::new();
        for (key, choices) in [("entry", &JUMP_ENTRY), ("egress", &JUMP_EGRESS)] {
            if let Some(value) = table.get(key) {
                match value.as_str() {
                    Some(v) if choices.contains(&v) => out.push((key.to_string(), v.to_string())),
                    _ => return Err(format!("{key} 应为 {}", choices.join(" / "))),
                }
            }
        }
        Ok(out)
    }

    pub fn parse(raw: &Value, host: &str, hosts: &[String]) -> Result<Self, String> {
        let defaults = Self::modes(raw, &["relay_user", "targets"])?;
        let user = raw.get("relay_user").cloned().unwrap_or(Value::String(String::new()));
        let user = match user.as_str() {
            Some(u) if u.is_empty() || valid_user(u) => u.to_string(),
            _ => return Err("relay_user 应为有效的 SSH 用户名".into()),
        };
        let empty = Value::Object(Map::new());
        let targets = raw.get("targets").unwrap_or(&empty).as_object().ok_or("targets 应为目标配置表")?;
        let mut overrides = Vec::new();
        for (name, prefs) in targets {
            if name == host || !hosts.contains(name) {
                return Err(format!("targets.{name} 应为另一台已登记主机的规范名"));
            }
            overrides.push((name.clone(), Self::modes(prefs, &[])?));
        }
        let mut policy = JumpPolicy { relay_user: user, targets: overrides, ..Default::default() };
        for (key, value) in defaults {
            if key == "entry" { policy.entry = value } else { policy.egress = value }
        }
        Ok(policy)
    }

    /// 依次采用本次选择、目的主机策略和跳板默认值。
    pub fn select(&self, target: &str, entry: Option<&str>, egress: Option<&str>) -> (String, String) {
        let overrides = self.targets.iter().find(|(n, _)| n == target).map(|(_, m)| m.as_slice()).unwrap_or(&[]);
        let pick = |key: &str, default: &str| {
            overrides.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_else(|| default.to_string())
        };
        (
            entry.map(str::to_string).unwrap_or_else(|| pick("entry", &self.entry)),
            egress.map(str::to_string).unwrap_or_else(|| pick("egress", &self.egress)),
        )
    }
}

fn valid_user(user: &str) -> bool {
    user.len() <= 64
        && user.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && user.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// 可以写进 ssh 配置和 ssh 命令行的登录用户名。比 `valid_user` 宽（允许域账号和邮箱形式），
/// 但不允许以 - 开头，也不允许空白、控制字符、引号和 shell 或 ssh 会展开的字符。
pub fn ssh_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 128
        && !user.starts_with('-')
        && user.chars().all(|c| c.is_alphanumeric() || "_.-@+\\".contains(c))
        && !user.ends_with('\\')
}

/// 主机名标签：字母数字开头结尾，中间可有连字符，最长 63。
pub fn host_label(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn docker_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn systemd_unit(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".service") else { return false };
    !stem.is_empty()
        && stem.len() <= 251
        && stem.as_bytes()[0].is_ascii_alphanumeric()
        && stem.chars().all(|c| c.is_ascii_alphanumeric() || "_.@-".contains(c))
}

#[derive(Clone, Debug)]
pub struct ClashImport {
    pub provider: String,
    pub path: String,
    pub port: i64,
    pub secret_file: String,
}

impl ClashImport {
    fn parse(raw: &Value) -> Result<Self, String> {
        let table = raw
            .as_object()
            .filter(|t| t.keys().all(|k| matches!(k.as_str(), "provider" | "path" | "port" | "secret_file")))
            .ok_or("需要 provider、path 和可选的 port、secret_file")?;
        let provider = table.get("provider").and_then(Value::as_str).unwrap_or("");
        if provider.is_empty() || provider.len() > 64 || !provider.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)) {
            return Err("provider 应为 Mihomo 中的文件提供者名称".into());
        }
        let port = match table.get("port") {
            None => 9090,
            Some(Value::Number(n)) if n.is_i64() && (1..=65535).contains(&n.as_i64().unwrap()) => n.as_i64().unwrap(),
            _ => return Err("port 应为有效的回环控制端口".into()),
        };
        let mut values = Vec::new();
        for name in ["path", "secret_file"] {
            let value = table.get(name).cloned().unwrap_or(Value::String(String::new()));
            let text = value.as_str().unwrap_or("");
            if name == "secret_file" && value.as_str() == Some("") {
                values.push(String::new());
                continue;
            }
            let file_name = std::path::Path::new(text).file_name().is_some();
            if value.as_str().is_none() || !(text.starts_with('/') || text.starts_with("~/")) || !file_name || text.chars().any(|c| (c as u32) < 32) {
                return Err(format!("{name} 应为设备上的绝对路径或 ~/ 路径"));
            }
            values.push(text.to_string());
        }
        Ok(ClashImport { provider: provider.into(), path: values[0].clone(), port, secret_file: values[1].clone() })
    }
}

#[derive(Clone, Debug, Default)]
pub struct LatencyProbe {
    pub target_key: String,
    pub jump_key: String,
}

impl LatencyProbe {
    pub fn parse(raw: &Value) -> Result<Self, String> {
        let table = raw
            .as_object()
            .filter(|t| t.keys().all(|k| k == "target_key" || k == "jump_key"))
            .ok_or("latency_probe 只接受 target_key 与 jump_key")?;
        let mut probe = LatencyProbe::default();
        for name in ["target_key", "jump_key"] {
            let value = match table.get(name) {
                None => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return Err(format!("latency_probe.{name} 应为公钥字符串")),
            };
            let value = if value.is_empty() {
                value
            } else {
                crate::latency_auth::public_key(&value, true).map_err(|e| format!("latency_probe.{name}：{e}"))?
            };
            if name == "target_key" { probe.target_key = value } else { probe.jump_key = value }
        }
        Ok(probe)
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub hc_name: String,
    pub host: String,
    pub user: String,
    pub platform: String,
    pub tags: Vec<String>,
    pub can_control: bool,
    pub via: String,
    pub raw: Table,
    pub alias: String,
    /// None 表示跳板配置无效，已禁用。
    pub jump: Option<JumpPolicy>,
    pub clash_import: Option<ClashImport>,
    pub latency_probe: Option<LatencyProbe>,
}

impl Node {
    pub fn hc(&self) -> &str {
        if self.hc_name.is_empty() { &self.name } else { &self.hc_name }
    }
    pub fn display_name(&self) -> &str {
        if self.alias.is_empty() { &self.name } else { &self.alias }
    }
    pub fn ssh_target(&self) -> String {
        let host = if self.host.is_empty() { &self.name } else { &self.host };
        if self.user.is_empty() { host.clone() } else { format!("{}@{host}", self.user) }
    }
}

#[derive(Clone, Debug)]
pub struct Fleet {
    pub raw: Table,
    pub agents: Vec<Agent>,
    pub nodes: Vec<Node>,
    pub ssh_hosts: Vec<Node>,
    pub container_hosts: Vec<(String, String)>,
    pub session_aliases: Vec<(String, String)>,
    /// 解析后的 [clash]；该段无效时为 None。
    pub clash: Option<crate::clash::ClashSettings>,
}

/// 切分 URL（简化自 urllib.parse.urlsplit，移植自 CPython 3.12.3，见 THIRD-PARTY-NOTICES.md）：返回 (scheme, netloc, query, fragment)；方括号不配对时报 Invalid IPv6 URL。
pub fn urlsplit(url: &str) -> Result<(String, String, String, String), String> {
    let url: String = url
        .trim_start_matches(|c: char| (c as u32) <= 0x20)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        let head = &rest[..i];
        if i > 0
            && head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && head.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            scheme = head.to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
        rest = &after[end..];
        if netloc.contains('[') != netloc.contains(']') {
            return Err("Invalid IPv6 URL".into());
        }
    }
    let (rest, fragment) = match rest.split_once('#') {
        Some((a, b)) => (a, b.to_string()),
        None => (rest, String::new()),
    };
    let query = rest.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default();
    Ok((scheme, netloc, query, fragment))
}

/// 不含查询参数和片段的 HTTP(S) 根地址。
pub fn clean_http_url(raw: &Value, field: &str) -> Result<String, String> {
    let text = raw.as_str().map(str::trim).unwrap_or("");
    if text.is_empty() {
        return Err(format!("{field} 应为非空 HTTP(S) 地址"));
    }
    let url = text.trim_end_matches('/').to_string();
    let (scheme, netloc, query, fragment) = urlsplit(&url)?;
    if !matches!(scheme.as_str(), "http" | "https") || netloc.is_empty() || !query.is_empty() || !fragment.is_empty() {
        return Err(format!("{field} 应为不含查询参数的 HTTP(S) 地址"));
    }
    Ok(url)
}

impl Fleet {
    pub fn node(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// SSH 与桌面入口可用的主机（nodes 在前，ssh_hosts 在后）。
    pub fn hosts(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().chain(self.ssh_hosts.iter())
    }

    fn host_mut(&mut self, name: &str) -> Option<&mut Node> {
        self.nodes.iter_mut().chain(self.ssh_hosts.iter_mut()).find(|n| n.name == name)
    }

    pub fn host(&self, name: &str) -> Option<&Node> {
        self.hosts().find(|n| n.name == name)
    }

    /// 用原名或别名找到主机（别名不分大小写）。
    pub fn host_by_name(&self, name: &str) -> Option<&Node> {
        self.host(name).or_else(|| {
            let folded = name.to_lowercase();
            self.hosts().find(|n| !n.alias.is_empty() && n.alias.to_lowercase() == folded)
        })
    }

    pub fn node_by_hc(&self, hc_name: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.hc() == hc_name)
    }

    /// [fleet].config_source 的原值，没有设置时为空。需要实际配置源的地方用 `fleetgit::config_source`。
    pub fn config_source(&self) -> String {
        match self.raw.get("fleet") {
            Some(Value::Object(t)) => match t.get("config_source") {
                None => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) => String::new(),
                Some(v) => v.to_string(),
            },
            _ => String::new(),
        }
    }

    /// 开关按 默认 → [defaults] → [agents.X] → [nodes.N] → [nodes.N.agents.X] 逐层覆盖。
    /// yolo、restore、hc_wrap 只认 true 与 false：写成 "false" 之类的字符串时按关闭处理。
    pub fn setting(&self, key: &str, node: Option<&str>, agent: Option<&str>) -> Value {
        let mut layers: Vec<Option<&Value>> = vec![self.raw.get("defaults")];
        if let Some(agent) = agent {
            layers.push(self.raw.get("agents").and_then(|a| a.get(agent)));
        }
        let node_raw = node.and_then(|n| self.node(n)).map(|n| Value::Object(n.raw.clone()));
        if let Some(raw) = &node_raw {
            layers.push(Some(raw));
            if let Some(agent) = agent {
                layers.push(raw.get("agents").and_then(|a| a.get(agent)));
            }
        }
        let mut value = switch_default(key);
        for layer in layers.into_iter().flatten() {
            if let Some(v) = layer.get(key) {
                value = if key == "extra_args" || v.is_boolean() { v.clone() } else { Value::Bool(false) };
            }
        }
        value
    }

    /// 比 [defaults] 更具体的层里写了这个开关、而且取值与 wanted 不同的位置。
    pub fn overrides(&self, key: &str, wanted: bool) -> Vec<String> {
        let tables = |v: Option<&Value>| v.and_then(Value::as_object).cloned().unwrap_or_default();
        let mut layers: Vec<(String, Value)> = tables(self.raw.get("agents")).into_iter().map(|(a, v)| (format!("agents.{a}"), v)).collect();
        for (n, node) in tables(self.raw.get("nodes")) {
            layers.extend(tables(node.get("agents")).into_iter().map(|(a, v)| (format!("nodes.{n}.agents.{a}"), v)));
            layers.push((format!("nodes.{n}"), node));
        }
        layers.sort_by(|a, b| a.0.cmp(&b.0));
        layers.into_iter().filter(|(_, v)| v.get(key).is_some_and(|v| v.as_bool().unwrap_or(false) != wanted)).map(|(at, _)| format!("{at}.{key}")).collect()
    }

    pub fn session_alias(&self, node: &str, session: &str, local_node: &str) -> String {
        let owner = if node.is_empty() { local_node } else { node };
        let key = if owner.is_empty() { session.to_string() } else { format!("{owner}/{session}") };
        self.session_aliases.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    pub fn agent(&self, name: &str) -> Option<&Agent> {
        agents::find(&self.agents, name)
    }
}

/// 值是否为真：null、false、0、空字符串、空列表与空对象为假。
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

/// TOML → JSON（保持表的顺序）；日期时间按 TOML 文本保存。
pub fn toml_to_json(value: toml::Value) -> Value {
    match value {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect()),
    }
}

struct Warnings {
    strict: bool,
    errors: Vec<String>,
}

impl Warnings {
    fn unknown(&mut self, message: String) {
        if self.strict {
            self.errors.push(message);
        } else {
            ignored(&message);
        }
    }
}

/// 报告配置里被忽略的一处问题；正在暂存警告时先存起来。扩展解析自己的段落时也用它。
pub fn ignored(message: &str) {
    let line = format!("hb：忽略 {message}（可能需要升级 hb）");
    match HELD.lock().ok().as_mut().and_then(|h| h.as_mut()) {
        Some(held) => held.push(line),
        None => eprintln!("{line}"),
    }
}

/// 暂存读取配置时的“忽略”警告：同一条命令可能再次读取配置并打印同样的警告。
static HELD: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

/// 之后读取配置的警告先暂存，直到 release_warnings。
pub fn hold_warnings() {
    if let Ok(mut held) = HELD.lock() {
        held.get_or_insert_with(Vec::new);
    }
}

/// 运行 f 时丢弃它读取配置产生的警告，之后恢复原来的暂存状态（含已暂存的警告）。
pub fn quietly<T>(f: impl FnOnce() -> T) -> T {
    let saved = HELD.lock().ok().and_then(|mut h| h.replace(Vec::new()));
    let out = f();
    if let Ok(mut held) = HELD.lock() {
        *held = saved;
    }
    out
}

/// 停止暂存；print 为真时把暂存的警告打印到 stderr，否则丢弃。
pub fn release_warnings(print: bool) {
    let lines = HELD.lock().ok().and_then(|mut h| h.take()).unwrap_or_default();
    if print {
        for line in lines {
            eprintln!("{line}");
        }
    }
}

fn sorted_keys<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    let mut keys: Vec<&String> = keys.collect();
    keys.sort();
    keys.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
}

/// 线路的 `priority`（整数）和 `requires_role`（已知角色名）写错时报出来，否则会被悄悄当成没写。
fn validate_route_fields(table: &Table, section: &str, name: &str, w: &mut Warnings) {
    let Some(routes) = table.get("routes").and_then(Value::as_array) else { return };
    for (i, route) in routes.iter().enumerate() {
        let Some(route) = route.as_object() else { continue };
        let at = format!("{section}.{name}.routes[{}]", i + 1);
        if route.get("priority").is_some_and(|v| !(v.is_i64() || v.is_u64())) {
            w.unknown(format!("{at}: priority 应为整数"));
        }
        match route.get("requires_role") {
            None => {}
            Some(Value::String(role)) if crate::roles::role(role).is_some() => {}
            Some(Value::String(role)) => w.unknown(format!("{at}: requires_role 是未知角色 {role}")),
            Some(_) => w.unknown(format!("{at}: requires_role 应为角色名")),
        }
    }
}

fn read_hosts(raw: &Table, section: &str, fields: &[&str], w: &mut Warnings) -> Vec<Node> {
    let mut hosts = Vec::new();
    let Some(entries) = raw.get(section) else { return hosts };
    let Some(entries) = entries.as_object() else {
        w.unknown(format!("{section}: 应为配置表"));
        return hosts;
    };
    for (name, n) in entries {
        let Some(table) = n.as_object() else {
            w.unknown(format!("{section}.{name}: 应为主机配置表"));
            continue;
        };
        let unknown: Vec<&String> = table.keys().filter(|k| !fields.contains(&k.as_str())).collect();
        if !unknown.is_empty() {
            w.unknown(format!("{section}.{name}: 未知字段 {}", sorted_keys(unknown.into_iter())));
        }
        // 不合格的登录用户名在读取时就去掉，后面不会再有机会进入 ssh 配置或命令行。
        let mut table = table.clone();
        for field in ["user", "container_user"] {
            if table.get(field).and_then(Value::as_str).is_some_and(|u| !u.is_empty() && !ssh_user(u)) {
                w.unknown(format!("{section}.{name}.{field}: 不是有效的登录用户名"));
                table.remove(field);
            }
        }
        let table = &table;
        validate_route_fields(table, section, name, w);
        let tags = match table.get("tags") {
            Some(Value::Array(a)) => a.iter().map(|t| text(Some(t))).collect(),
            Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
            _ => vec![],
        };
        hosts.push(Node {
            name: name.clone(),
            hc_name: text(table.get("hc_name")),
            host: text(table.get("host")),
            user: text(table.get("user")),
            platform: text(table.get("platform")),
            tags,
            can_control: section == "nodes" && table.get("can_control").is_none_or(truthy),
            via: text(table.get("via")),
            raw: table.clone(),
            alias: String::new(),
            jump: Some(JumpPolicy::default()),
            clash_import: None,
            latency_probe: None,
        });
    }
    hosts
}

fn validate_services(fleet: &Fleet, w: &mut Warnings) {
    for host in fleet.hosts() {
        let Some(entries) = host.raw.get("services") else { continue };
        let Some(entries) = entries.as_object() else {
            w.unknown(format!("{}.services: 应为服务配置表", host.name));
            continue;
        };
        let h = &host.name;
        for (name, service) in entries {
            if !host_label(name) {
                w.unknown(format!("{h}.services: 服务名 '{name}' 无效"));
                continue;
            }
            let Some(s) = service.as_object() else {
                w.unknown(format!("{h}.services.{name}: 应为配置表"));
                continue;
            };
            let extra: Vec<&String> = s.keys().filter(|k| !SERVICE_FIELDS.contains(&k.as_str())).collect();
            if !extra.is_empty() {
                w.unknown(format!("{h}.services.{name}: 未知字段 {}", sorted_keys(extra.into_iter())));
                continue;
            }
            let port_ok = |v: Option<&Value>| v.and_then(Value::as_i64).is_some_and(|p| (1..=65535).contains(&p)) && v.is_some_and(Value::is_i64);
            if !port_ok(s.get("port")) {
                w.unknown(format!("{h}.services.{name}: port 应为 1-65535 的整数"));
            }
            if s.get("local_port").is_some() && !port_ok(s.get("local_port")) {
                w.unknown(format!("{h}.services.{name}: local_port 应为 1-65535 的整数"));
            }
            let lifecycle = s.get("lifecycle").cloned().unwrap_or(Value::String(String::new()));
            let docker = s.get("docker_container").cloned().unwrap_or(Value::String(String::new()));
            if truthy(&lifecycle) && !matches!(lifecycle.as_str(), Some("always") | Some("on_demand")) {
                w.unknown(format!("{h}.services.{name}: lifecycle 应为 always 或 on_demand"));
            }
            let unit = s.get("systemd_unit").cloned().unwrap_or(Value::String(String::new()));
            if truthy(&docker) && truthy(&unit) {
                w.unknown(format!("{h}.services.{name}: docker_container 和 systemd_unit 只能选一个"));
            } else if truthy(&unit) && !unit.as_str().is_some_and(systemd_unit) {
                w.unknown(format!("{h}.services.{name}: systemd_unit 应为 xxx.service 形式的单元名"));
            } else if truthy(&lifecycle) && !truthy(&unit) && !docker.as_str().is_some_and(docker_name) {
                w.unknown(format!("{h}.services.{name}: lifecycle 需要有效的 docker_container 或 systemd_unit"));
            }
            let kind = s.get("kind").cloned().unwrap_or(Value::String("web".into()));
            if !matches!(kind.as_str(), Some("web") | Some("rdp")) {
                w.unknown(format!("{h}.services.{name}: kind 应为 web 或 rdp"));
            }
            // 网页终端独立授权，端口不能和桌面端口相同。
            if let Some(terminal_port) = s.get("terminal_port")
                && (kind.as_str() != Some("web") || !port_ok(Some(terminal_port)) || s.get("port") == Some(terminal_port))
            {
                w.unknown(format!("{h}.services.{name}: terminal_port 只适用于网页服务，应为与 port 不同的 1-65535 的整数"));
            }
            // 服务端固定尺寸：两项都填写后才生效，逐项校验，方便用 hb config set 依次登记。
            let web = kind.as_str() == Some("web");
            if let Some(file) = s.get("resolution_file")
                && (!web || !file.as_str().is_some_and(|f| !f.is_empty()))
            {
                w.unknown(format!("{h}.services.{name}: resolution_file 只适用于网页服务，应为非空路径"));
            }
            if let Some(unit) = s.get("resolution_unit")
                && (!web || !unit.as_str().is_some_and(systemd_unit))
            {
                w.unknown(format!("{h}.services.{name}: resolution_unit 只适用于网页服务，应为 xxx.service 形式的单元名"));
            }
            let unlock = s.get("unlock").cloned().unwrap_or(Value::Bool(false));
            if !unlock.is_boolean() || (unlock == Value::Bool(true) && kind.as_str() != Some("rdp")) {
                w.unknown(format!("{h}.services.{name}: unlock 只适用于 kind = \"rdp\"，且应为布尔值"));
            }
            if kind.as_str() == Some("rdp")
                && (s.get("tailnet").is_some_and(truthy) || truthy(&lifecycle) || s.get("path").is_some_and(truthy))
            {
                w.unknown(format!("{h}.services.{name}: kind = \"rdp\" 不支持 tailnet、path 和 lifecycle"));
            }
        }
    }
}

fn valid_session_name(name: &str) -> bool {
    name == "default"
        || (name != "." && name != ".." && !name.is_empty() && name.len() <= 64
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))
}

/// parse_fleet：strict 为 true 时收集错误而不是打印警告。
pub fn parse_fleet(raw: Table, strict: bool) -> Result<Fleet, String> {
    let mut w = Warnings { strict, errors: vec![] };
    if let Some(Value::Object(defaults)) = raw.get("defaults") {
        for key in defaults.keys() {
            if !SWITCHES.contains(&key.as_str()) && !RETIRED_SWITCHES.contains(&key.as_str()) {
                w.unknown(format!("defaults: 未知字段 {key}"));
            }
        }
    }
    let mut switches = |at: String, table: Option<&Value>| {
        for key in ["yolo", "restore", "hc_wrap"] {
            if table.and_then(|t| t.get(key)).is_some_and(|v| !v.is_boolean()) {
                w.unknown(format!("{at}: {key} 应为 true 或 false"));
            }
        }
    };
    switches("defaults".into(), raw.get("defaults"));
    for (agent, table) in raw.get("agents").and_then(Value::as_object).into_iter().flatten() {
        switches(format!("agents.{agent}"), Some(table));
    }
    for (node, table) in raw.get("nodes").and_then(Value::as_object).into_iter().flatten() {
        switches(format!("nodes.{node}"), Some(table));
        for (agent, table) in table.get("agents").and_then(Value::as_object).into_iter().flatten() {
            switches(format!("nodes.{node}.agents.{agent}"), Some(table));
        }
    }
    match raw.get("fleet") {
        None => {}
        Some(Value::Object(table)) => {
            let unknown: Vec<&String> = table.keys().filter(|k| *k != "source" && *k != "config_source").collect();
            if !unknown.is_empty() {
                w.unknown(format!("fleet: 未知字段 {}", sorted_keys(unknown.into_iter())));
            }
            match table.get("config_source") {
                None => {}
                Some(Value::String(s)) if !s.trim().is_empty() => {}
                _ => w.unknown("fleet.config_source: 应为非空的 Git 地址".into()),
            }
        }
        Some(_) => w.unknown("fleet: 应为配置表".into()),
    }
    // 扩展登记：段内的错误与未知字段同样在写入时报错、读取时警告；扩展拥有的节点字段视为已知。
    for problem in hf_ext_sdk::registry::Registry::parse(raw.get("ext")).problems {
        w.unknown(problem);
    }
    let owned = crate::ext::node_fields(&raw);
    let node_fields: Vec<&str> = NODE_FIELDS.iter().copied().chain(owned.iter().map(String::as_str)).collect();
    let nodes = read_hosts(&raw, "nodes", &node_fields, &mut w);
    let mut names: Vec<String> = nodes.iter().map(|n| n.name.to_lowercase()).collect();
    let mut ssh_hosts = Vec::new();
    for host in read_hosts(&raw, "ssh_hosts", SSH_HOST_FIELDS, &mut w) {
        if !host_label(&host.name) || names.contains(&host.name.to_lowercase()) {
            w.unknown(format!("ssh_hosts.{}: 名称无效或已登记", host.name));
            continue;
        }
        names.push(host.name.to_lowercase());
        ssh_hosts.push(host);
    }
    let agent_overrides = raw.get("agents").cloned();
    let agents = agents::build(agent_overrides.as_ref())?;
    let mut fleet = Fleet {
        raw,
        agents,
        nodes,
        ssh_hosts,
        container_hosts: vec![],
        session_aliases: vec![],
        clash: None,
    };
    // Clash 设置在服务校验之前集中解析，无效时整段忽略。
    match crate::clash::parse_settings(fleet.raw.get("clash")) {
        Ok(settings) => fleet.clash = Some(settings),
        Err(e) => w.unknown(format!("clash: {e}")),
    }
    validate_services(&fleet, &mut w);
    match fleet.raw.get("container_hosts").cloned() {
        None => {}
        Some(Value::Object(placements)) => {
            for (container, host) in placements {
                match host.as_str() {
                    Some(h) if !container.trim().is_empty() && !h.trim().is_empty() => {
                        fleet.container_hosts.push((container, h.to_string()))
                    }
                    _ => w.unknown(format!("container_hosts.{container}: 容器名与宿主机名应为非空字符串")),
                }
            }
        }
        Some(_) => w.unknown("container_hosts: 应为容器到宿主机的配置表".into()),
    }
    let host_names: Vec<String> = fleet.hosts().map(|n| n.name.clone()).collect();
    for name in &host_names {
        let raw = fleet.host(name).unwrap().raw.clone();
        if let Some(jump) = raw.get("jump") {
            let parsed = JumpPolicy::parse(jump, name, &host_names);
            if let Err(e) = &parsed {
                w.unknown(format!("{name}.jump: {e}"));
            }
            fleet.host_mut(name).unwrap().jump = parsed.ok();
        }
        if let Some(value) = raw.get("clash_import") {
            match ClashImport::parse(value) {
                Ok(v) => fleet.host_mut(name).unwrap().clash_import = Some(v),
                Err(e) => w.unknown(format!("{name}.clash_import: {e}")),
            }
        }
        if let Some(value) = raw.get("latency_probe") {
            match LatencyProbe::parse(value) {
                Ok(v) => fleet.host_mut(name).unwrap().latency_probe = Some(v),
                Err(e) => w.unknown(format!("{name}.latency_probe: {e}")),
            }
        }
    }
    match fleet.raw.get("node_aliases").cloned() {
        None => {}
        Some(Value::Object(aliases)) => {
            for (name, alias) in aliases {
                let ok = host_names.contains(&name)
                    && alias.as_str().is_some_and(|a| host_label(a) && !names.contains(&a.to_lowercase()));
                if !ok {
                    w.unknown(format!("node_aliases.{name}: 主机不存在，或别名无效或重复"));
                    continue;
                }
                let alias = alias.as_str().unwrap().to_string();
                names.push(alias.to_lowercase());
                fleet.host_mut(&name).unwrap().alias = alias;
            }
        }
        Some(_) => {
            w.unknown("node_aliases: 应为配置表".into());
            return finish(fleet, w);
        }
    }
    match fleet.raw.get("session_aliases").cloned() {
        None => {}
        Some(Value::Object(entries)) => {
            for (key, alias) in entries {
                let (node, session) = key.split_once('/').unwrap_or(("", ""));
                let ok = key.contains('/')
                    && fleet.node(node).is_some()
                    && valid_session_name(session)
                    && alias.as_str().is_some_and(|a| {
                        !a.trim().is_empty() && a.trim().chars().count() <= 64 && !a.chars().any(|c| (c as u32) < 32)
                    });
                if !ok {
                    w.unknown(format!("session_aliases.{key}: 需为 已登记节点/会话名，且别名非空且不超过 64 字符"));
                    continue;
                }
                fleet.session_aliases.push((key, alias.as_str().unwrap().trim().to_string()));
            }
        }
        Some(_) => w.unknown("session_aliases: 应为配置表".into()),
    }
    finish(fleet, w)
}

fn finish(fleet: Fleet, w: Warnings) -> Result<Fleet, String> {
    match w.errors.into_iter().next() {
        Some(error) => Err(error),
        None => Ok(fleet),
    }
}

pub fn parse_text(text: &str) -> Result<Table, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.message().to_string())?;
    match toml_to_json(toml::Value::Table(table)) {
        Value::Object(map) => Ok(map),
        _ => unreachable!(),
    }
}

/// load_fleet：没有配置文件时视为空配置。
pub fn load_fleet() -> Result<Fleet, String> {
    let raw = match fs::read_to_string(paths::fleet_file()) {
        Ok(text) => parse_text(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(crate::util::os_error(&e, Some(&paths::fleet_file()))),
    };
    // 叠加的角色文件出错时忽略那个文件并警告；不能这样做的场合各自调用 role_overlay::strict。
    let mut w = Warnings { strict: false, errors: vec![] };
    for problem in crate::role_overlay::warnings() {
        w.unknown(problem);
    }
    parse_fleet(raw, false)
}

pub struct LocalNode {
    pub name: String,
    pub controller: bool,
}

pub fn node_file() -> PathBuf {
    paths::config_dir().join("node.toml")
}

/// load_node：HB_NODE > node.toml 的 name > tailscale 主机名 > 系统主机名。
pub fn load_node() -> LocalNode {
    let raw = fs::read_to_string(node_file()).ok().and_then(|t| parse_text(&t).ok()).unwrap_or_default();
    let name = std::env::var("HB_NODE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| raw.get("name").filter(|v| truthy(v)).map(|v| text(Some(v))))
        .unwrap_or_else(default_node_name);
    LocalNode { name, controller: raw.get("controller").is_some_and(truthy) }
}

/// 优先使用 tailscale 主机名，这样同一台机器在各处叫同一个名字。
pub fn default_node_name() -> String {
    let output = std::process::Command::new("tailscale")
        .args(["status", "--self", "--json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    if let Some(o) = output.ok().filter(|o| o.status.success()) {
        if let Ok(data) = serde_json::from_slice::<Value>(&o.stdout) {
            let me = &data["Self"];
            let dns = me["DNSName"].as_str().unwrap_or("").split('.').next().unwrap_or("").to_string();
            let host = if dns.is_empty() { me["HostName"].as_str().unwrap_or("").to_string() } else { dns };
            if !host.is_empty() {
                return host.to_lowercase();
            }
        }
    }
    let host = fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_default();
    host.split('.').next().unwrap_or("").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_users_that_reach_ssh_as_options_or_config() {
        for ok in ["alice", "a.b-c_1", "CORP\\alice", "alice@corp.example", "用户"] {
            assert!(ssh_user(ok), "{ok}");
        }
        for bad in ["", "-oProxyCommand=x", "a\n    ProxyCommand x", "a b", "a;b", "$(x)", "%r", "a\"", "a\u{1b}"] {
            assert!(!ssh_user(bad), "{bad}");
        }
        let text = "[nodes.box]\nuser = \"a\\n    ProxyCommand x\"\n";
        let fleet = parse_fleet(parse_text(text).unwrap(), false).unwrap();
        assert!(fleet.nodes[0].user.is_empty() && fleet.nodes[0].raw.get("user").is_none());
        assert!(parse_fleet(parse_text(text).unwrap(), true).is_err());
    }
}
