//! `hb clash compose/publish`：上游订阅 + 舰队自建节点 + 规则名单 + 受管网络。
//!
//! 由本模块执行：读 6 小时内的上游订阅缓存（过期或 `--refresh` 时经 pyhttp 下载，失败退回旧缓存）、
//! 经扩展点 subscription 读取自建节点集（没有扩展提供时为空）、用 gh 读规则名单（失败时退回缓存）、合成与核对、摘要、
//! `--write` 写文件、`--isolated`（clash_live 的隔离验证），以及 publish 由提供订阅的扩展发布与 `--import`。
//! 无法识别的下载结果、YAML 读出本程序值模型之外的结果、类型不符的写法
//! （缓存元数据类型异常、机密不是字符串等）都输出 `hb: 说明` 并退出 1（Fail::Fatal，不退回旧缓存）。

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Matches, Parser};
use crate::clash::{self, ClashNetwork, ClashSettings};
use crate::clash_ops::{self, Fail, R, Report, dedupe, py_eq, py_iter};
use crate::config::{self, Fleet, Node, truthy};
use crate::{devcall, hc, paths, pyip, pyjson, pyos, util, yaml_dump};

const CLIENTS: [&str; 3] = ["verge", "flclash", "mobile"];
const BUILTIN: [&str; 5] = ["DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE"];
const RULE_TYPES: [&str; 7] = ["DOMAIN", "DOMAIN-SUFFIX", "DOMAIN-KEYWORD", "DOMAIN-WILDCARD", "IP-CIDR", "IP-CIDR6", "PROCESS-NAME"];
const DIRECT_PROVIDER: &str = "hf-personal-direct";
const PROXY_PROVIDER: &str = "hf-personal-proxy";
const CLIENT_KEYS: [&str; 7] = ["external-controller", "external-controller-unix", "external-controller-tls", "secret", "external-ui", "external-ui-name", "external-ui-url"];
const MAGIC_SUFFIX: &str = "ts.net";
const MAGIC_FILTER: &str = "+.ts.net";
const MAGIC_DNS: &str = "udp://100.100.100.100:53";
const UPSTREAM_TTL: f64 = 6.0 * 3600.0;
pub(crate) const PROFILE_NAME: &str = "hb 舰队";
const TAILNET_CIDRS: [&str; 2] = ["IP-CIDR,100.64.0.0/10", "IP-CIDR6,fd7a:115c:a1e0::/48"];
const TAILNET_GROUP: &str = "🔗 舰队内网";
const TAILNET_HEALTH_URL: &str = "http://100.100.100.100/";

static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[a-z0-9*](?:[a-z0-9*-]{0,61}[a-z0-9*])?\.)*[a-z0-9*](?:[a-z0-9*-]{0,61}[a-z0-9*])?)$").unwrap()
});
static PROCESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[A-Za-z0-9][A-Za-z0-9 ._+-]{0,127})$").unwrap());
static KEYWORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-z0-9-]{2,63})$").unwrap());

pub(crate) struct ComposeDevice {
    pub name: String,
    pub client: String,
    pub tailnet_via: Vec<String>,
}

pub(crate) struct Compose {
    pub upstream_secret: String,
    pub user_agent: String,
    pub proxy_group: String,
    pub self_group: String,
    pub self_source: String,
    /// 自建公网出口先经这个上游策略组再连接；空为直连。
    pub self_via: String,
    /// 合成时跳过的自建节点，用于已停用但仍登记在订阅源里的出口。
    pub self_skip: Vec<String>,
    pub rules_repo: String,
    pub rules_direct: Vec<String>,
    pub rules_proxy: Vec<String>,
    pub exclude_networks: Vec<String>,
    pub networks: Vec<ClashNetwork>,
    pub devices: Vec<ComposeDevice>,
}

fn err<T>(text: impl Into<String>) -> R<T> {
    Err(Fail::Error(text.into()))
}

fn strings(raw: &Map<String, Value>, key: &str) -> R<Vec<String>> {
    let empty = Value::Array(vec![]);
    match raw.get(key).unwrap_or(&empty) {
        Value::Array(items) if items.iter().all(|i| i.as_str().is_some_and(|s| !s.is_empty())) => {
            Ok(items.iter().map(|i| i.as_str().unwrap().to_string()).collect())
        }
        _ => err(format!("clash_compose.{key} 应为非空字符串数组")),
    }
}

/// 未知字段直接报告。
pub(crate) fn parse(raw: Option<&Value>) -> R<Compose> {
    let Some(Value::Object(raw)) = raw else { return err("舰队配置缺少 [clash_compose]") };
    const ALLOWED: [&str; 13] = ["upstream_secret", "user_agent", "proxy_group", "self_group", "self_source", "self_via", "self_skip", "rules_repo", "rules_direct", "rules_proxy", "exclude_networks", "networks", "devices"];
    let mut extra: Vec<&String> = raw.keys().filter(|k| !ALLOWED.contains(&k.as_str())).collect();
    if !extra.is_empty() {
        extra.sort();
        return err(format!("[clash_compose] 包含未知字段：{}", extra.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、")));
    }
    let empty = Value::Object(Map::new());
    let (Some(networks_raw), Some(devices_raw)) = (raw.get("networks").unwrap_or(&empty).as_object(), raw.get("devices").unwrap_or(&empty).as_object()) else {
        return err("clash_compose.networks 与 devices 应为配置表");
    };
    let mut networks = Vec::new();
    for (name, value) in networks_raw {
        networks.push(clash::parse_network(name, value).map_err(|e| Fail::Error(format!("clash_compose.{e}")))?);
    }
    let mut devices = Vec::new();
    for (name, value) in devices_raw {
        let Some(value) = value.as_object().filter(|v| v.keys().all(|k| k == "client" || k == "tailnet_via")) else {
            return err(format!("clash_compose.devices.{name} 只接受 client 与 tailnet_via"));
        };
        let client = value.get("client").cloned().unwrap_or(Value::String("verge".into()));
        let Some(client) = client.as_str().filter(|c| CLIENTS.contains(c)).map(String::from) else {
            return err(format!("clash_compose.devices.{name}.client 应为 {}", CLIENTS.join("、")));
        };
        let via = if value.contains_key("tailnet_via") { strings(value, "tailnet_via")? } else { vec![] };
        if !via.is_empty() && client != "mobile" {
            return err(format!("clash_compose.devices.{name}.tailnet_via 只用于 client = \"mobile\""));
        }
        devices.push(ComposeDevice { name: name.clone(), client, tailnet_via: via });
    }
    let mut text = Vec::new();
    for (key, default) in [("upstream_secret", ""), ("user_agent", "clash-verge/v2.2.0"), ("proxy_group", "🔰 节点选择"), ("self_group", "🏠 自建"), ("self_source", ""), ("rules_repo", ""), ("self_via", "")] {
        match raw.get(key) {
            None => text.push(default.to_string()),
            Some(Value::String(s)) => text.push(s.clone()),
            Some(_) => return err(format!("clash_compose.{key} 应为字符串")),
        }
    }
    if text[0].is_empty() {
        return err("clash_compose.upstream_secret 未设置");
    }
    let rules_direct = strings(raw, "rules_direct")?;
    let rules_proxy = strings(raw, "rules_proxy")?;
    let exclude_networks = strings(raw, "exclude_networks")?;
    Ok(Compose {
        upstream_secret: text[0].clone(),
        user_agent: text[1].clone(),
        proxy_group: text[2].clone(),
        self_group: text[3].clone(),
        self_source: text[4].clone(),
        rules_repo: text[5].clone(),
        self_via: text[6].clone(),
        self_skip: strings(raw, "self_skip")?,
        rules_direct,
        rules_proxy,
        exclude_networks,
        networks,
        devices,
    })
}

// ---- 规则名单 ----

fn valid_rule(entry: &str) -> bool {
    let parts: Vec<&str> = entry.split(',').collect();
    let kind = parts[0];
    if !RULE_TYPES.contains(&kind) || !(2..=3).contains(&parts.len()) {
        return false;
    }
    if parts.len() == 3 && (parts[2] != "no-resolve" || !(kind == "IP-CIDR" || kind == "IP-CIDR6")) {
        return false;
    }
    let value = parts[1];
    if kind == "IP-CIDR" || kind == "IP-CIDR6" {
        return match pyip::network(value) {
            Some(net) => net.v6 == (kind == "IP-CIDR6"),
            None => false,
        };
    }
    if kind == "PROCESS-NAME" {
        return PROCESS.is_match(value);
    }
    if kind == "DOMAIN-KEYWORD" {
        return KEYWORD.is_match(value);
    }
    DOMAIN.is_match(value) && (!value.contains('*') || kind == "DOMAIN-WILDCARD")
}

/// 核对已读入的名单，Err 是说明。
fn parse_rule_list(data: &Value, place: &str) -> Result<Vec<String>, String> {
    let payload = data.get("payload").filter(|_| data.is_object());
    let Some(Value::Array(payload)) = payload.filter(|p| truthy(p)) else { return Err(format!("{place} 缺少 payload")) };
    let bad: Vec<String> = payload.iter().filter(|i| !i.as_str().is_some_and(valid_rule)).map(pyos::py_str).collect();
    if !bad.is_empty() {
        return Err(format!("{place} 含不支持的条目：{}", bad.iter().take(3).cloned().collect::<Vec<_>>().join("、")));
    }
    let items: Vec<String> = payload.iter().map(pyos::py_str).collect();
    let mut seen = items.clone();
    seen.sort();
    seen.dedup();
    if seen.len() != items.len() {
        return Err(format!("{place} 有重复条目"));
    }
    Ok(items)
}

fn rules_cache(repo: &str, path: &str) -> String {
    format!("{}/clash/compose/rules/{}/{}", pyos::pure_path(&paths::state_dir().to_string_lossy()), repo.replace('/', "__"), path.replace('/', "__"))
}

fn utf8_text(bytes: Vec<u8>) -> R<String> {
    String::from_utf8(bytes).map(clash::universal_newlines).map_err(|e| Fail::Error(crate::yaml_load::utf8_error_text(e.as_bytes())))
}

/// 用 gh 读取私有规则仓库并写缓存；gh 失败时退回上次校验通过的缓存。
/// gh 的输出或缓存不是 UTF-8 时报错。
fn fetch_rule_list(repo: &str, path: &str) -> R<Vec<String>> {
    let argv: Vec<String> = ["gh", "api", &format!("repos/{repo}/contents/{path}"), "-H", "Accept: application/vnd.github.raw"].iter().map(|s| s.to_string()).collect();
    let place = format!("{repo}/{path}");
    if let Some(out) = hc::run(&argv, Duration::from_secs(30), None).filter(|o| o.status.success()) {
        let text = utf8_text(out.stdout)?;
        let value = clash_ops::yaml_load(&text, &format!("{place} 不是有效的 YAML："))?;
        let rules = parse_rule_list(&value, &place).map_err(Fail::Error)?;
        let cache = rules_cache(repo, path);
        let parent = pyos::dirname(&cache);
        fs::create_dir_all(&parent).map_err(|e| Fail::Error(util::os_error(&e, Some(Path::new(&parent)))))?;
        util::atomic_write(Path::new(&cache), text.as_bytes(), 0o600).map_err(|e| Fail::Error(util::os_error(&e, None)))?;
        return Ok(rules);
    }
    let cache = rules_cache(repo, path);
    if Path::new(&cache).is_file() {
        let text = utf8_text(fs::read(&cache).map_err(|e| Fail::Error(util::os_error(&e, Some(Path::new(&cache)))))?)?;
        let place = format!("{place}（缓存）");
        let value = clash_ops::yaml_load(&text, &format!("{place} 不是有效的 YAML："))?;
        return parse_rule_list(&value, &place).map_err(Fail::Error);
    }
    err(format!("读取 {repo}/{path} 失败，且没有缓存；确认 gh 已登录"))
}

// ---- 上游订阅 ----

pub(crate) fn upstream_paths() -> (String, String) {
    let folder = format!("{}/clash/compose", pyos::pure_path(&paths::state_dir().to_string_lossy()));
    (format!("{folder}/upstream.yaml"), format!("{folder}/upstream.json"))
}

/// 上游订阅额度：[clash_compose] 为假值时 None；有效时返回 upstream_secret；
/// 无效时返回报错文字。
pub(crate) fn airport_secret(raw: Option<&Value>) -> Result<Option<String>, String> {
    if !raw.is_some_and(truthy) {
        return Ok(None);
    }
    match parse(raw) {
        Ok(_) => Ok(Some(raw.and_then(|r| r.get("upstream_secret")).and_then(Value::as_str).unwrap_or("").to_string())),
        Err(e) => Err(e.text()),
    }
}

/// 重新下载上游订阅以刷新额度，返回新的元数据（没有登记 [clash_compose] 时为 None）。
/// 下载失败且有旧缓存时元数据带 stale；Err 为报错说明。
pub(crate) fn airport_refresh(fleet: &Fleet) -> Result<Option<Map<String, Value>>, String> {
    let raw = fleet.raw.get("clash_compose");
    if !raw.is_some_and(truthy) {
        return Ok(None);
    }
    let compose = parse(raw).map_err(Fail::text)?;
    let result = load_upstream(&compose, true);
    flush_pending();
    match result {
        Ok((_, meta)) => Ok(Some(meta)),
        Err(e) => Err(e.text()),
    }
}

/// 刷新上游订阅的下载部分：没有登记 [clash_compose] 时 None；否则 (upstream_secret, 新的元数据或失败说明)。
/// [clash_compose] 无效与 Fail::Fatal 作为 Err 返回。
pub(crate) fn airport_download(fleet: &Fleet) -> R<Option<(String, Result<Map<String, Value>, String>)>> {
    let raw = fleet.raw.get("clash_compose");
    if !raw.is_some_and(truthy) {
        return Ok(None);
    }
    let compose = parse(raw)?;
    let result = load_upstream(&compose, true);
    flush_pending();
    match result {
        Ok((_, meta)) => Ok(Some((compose.upstream_secret, Ok(meta)))),
        Err(Fail::Error(e)) => Ok(Some((compose.upstream_secret, Err(e)))),
        Err(fatal) => Err(fatal),
    }
}

/// 上游订阅缓存的元数据文件。
pub(crate) fn upstream_meta_path() -> String {
    upstream_paths().1
}

fn parse_upstream(value: Value) -> R<Value> {
    let ok = value.as_object().is_some_and(|m| m.get("proxies").is_some_and(Value::is_array) && m.get("rules").is_some_and(Value::is_array));
    if !ok {
        return err("订阅应为带 proxies 与 rules 的完整 Clash 配置（不是 base64 链接列表）");
    }
    clash_ops::validate_base_profile(value.as_object().unwrap())?;
    Ok(value)
}

/// 换算成浮点数：数字、布尔与能解析的字符串（含 inf、nan 与数字间的下划线）；其余返回 Fail::Fatal。
pub(crate) fn py_float(value: &Value) -> R<f64> {
    let type_error = |t: &str| Fail::Fatal(format!("float() argument must be a string or a real number, not '{t}'"));
    match value {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => {
            let t = s.trim_matches(|c: char| c.is_whitespace());
            let bad = || Fail::Fatal(format!("could not convert string to float: {}", pyos::py_repr(value)));
            // 下划线只能夹在两个数字之间。
            let chars: Vec<char> = t.chars().collect();
            let underscores_ok = chars.iter().enumerate().all(|(i, c)| {
                *c != '_' || (i > 0 && chars[i - 1].is_ascii_digit() && chars.get(i + 1).is_some_and(char::is_ascii_digit))
            });
            if t.is_empty() || !underscores_ok || !t.is_ascii() {
                return Err(bad());
            }
            t.replace('_', "").parse::<f64>().map_err(|_| bad())
        }
        Value::Null => Err(type_error("NoneType")),
        Value::Array(_) => Err(type_error("list")),
        Value::Object(_) => Err(type_error("dict")),
    }
}

/// 下载后待写入的上游缓存（upstream.yaml 与 upstream.json 的内容）：在命令结束前（成功或报错）写入。
static PENDING: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

fn flush_pending() {
    let Some((data, meta)) = PENDING.lock().unwrap().take() else { return };
    let (data_path, meta_path) = upstream_paths();
    let _ = util::atomic_write(Path::new(&data_path), data.as_bytes(), 0o600);
    let _ = util::atomic_write(Path::new(&meta_path), meta.as_bytes(), 0o600);
}

/// 读出并核对缓存的上游订阅：按字节读 YAML（由 BOM 判断编码）。
fn cached_upstream(data_path: &str) -> R<Value> {
    let bytes = fs::read(data_path).map_err(|e| Fail::Fatal(util::os_error(&e, Some(Path::new(data_path)))))?;
    parse_upstream(clash_ops::yaml_load_bytes(&bytes, "订阅 YAML 无效：")?)
}

const MAX_UPSTREAM: usize = 8 * 1024 * 1024;

/// 6 小时内复用本地缓存，否则下载；下载或解析失败（Fail::Error）时退回旧缓存并标记 stale。
fn load_upstream(settings: &Compose, refresh: bool) -> R<(Value, Map<String, Value>)> {
    let (data_path, meta_path) = upstream_paths();
    let meta = match fs::read(&meta_path).ok().and_then(|b| String::from_utf8(b).ok()).map(|t| serde_json::from_str::<Value>(&t)) {
        Some(Ok(Value::Object(m))) => m,
        Some(Ok(other)) => return Err(Fail::Fatal(format!("'{}' object has no attribute 'get'", clash_ops::py_type(&other)))),
        _ => Map::new(),
    };
    let fetched = py_float(meta.get("fetched_at").unwrap_or(&json!(0)))?;
    let fresh = Path::new(&data_path).is_file() && pyos::now() - fetched < UPSTREAM_TTL;
    if !refresh && fresh {
        return Ok((cached_upstream(&data_path)?, meta));
    }
    let secrets = crate::secret::load_secrets()?;
    let url = match secrets.get(&settings.upstream_secret) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(v) if truthy(v) => return Err(Fail::Fatal(format!("订阅机密 {} 不是字符串", settings.upstream_secret))),
        _ => return err(format!("缺少订阅机密 {0}：hb secret set {0}", settings.upstream_secret)),
    };
    let fetched = clash_ops::download(&url, &settings.user_agent, MAX_UPSTREAM)
        .and_then(|(data, response)| clash_ops::yaml_load_bytes(&data, "订阅 YAML 无效：").and_then(parse_upstream).map(|v| (data, response, v)));
    match fetched {
        Ok((data, response, value)) => {
            let mut fresh_meta = Map::new();
            fresh_meta.insert("fetched_at".into(), json!(pyos::now()));
            for key in ["subscription-userinfo", "profile-update-interval"] {
                if let Some(v) = response.header(key).filter(|v| !v.is_empty()) {
                    fresh_meta.insert(key.into(), json!(v));
                }
            }
            let meta_text = pyjson::dumps(&Value::Object(fresh_meta.clone())) + "\n";
            *PENDING.lock().unwrap() = Some((String::from_utf8_lossy(&data).into_owned(), meta_text));
            Ok((value, fresh_meta))
        }
        Err(Fail::Error(e)) => {
            if !Path::new(&data_path).is_file() {
                return Err(Fail::Error(e));
            }
            let mut stale = meta;
            stale.insert("stale".into(), json!(true));
            Ok((cached_upstream(&data_path)?, stale))
        }
        Err(e) => Err(e),
    }
}

// ---- 舰队数据 ----

/// 由提供自建节点的扩展执行一次订阅操作；没有扩展提供时返回 None。source 为空表示用扩展自己的设置。
pub(crate) fn ext_subscription(compose: &Compose, op: &str, more: Value) -> Option<R<String>> {
    let mut input = json!({"op": op, "source": compose.self_source});
    input.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap_or_default());
    crate::ext::subscription(input).map(|r| r.map_err(Fail::Error))
}

/// 订阅入口所在的设备；没有扩展提供或设置无效时为 None。
fn source_node<'a>(fleet: &'a Fleet, compose: &Compose) -> Option<&'a Node> {
    fleet.host_by_name(&ext_subscription(compose, "source", json!({}))?.ok()?)
}

/// 扩展提供的自建节点；没有扩展提供时为空，只用上游订阅合成。
pub(crate) fn self_nodes(fleet: &Fleet, compose: &Compose) -> R<Vec<Value>> {
    let Some(text) = ext_subscription(compose, "provider", json!({})) else { return Ok(vec![]) };
    parse_nodes(&text?, || source_node(fleet, compose).map_or_else(|| "扩展".into(), |n| n.name.clone()))
}

fn parse_nodes(text: &str, from: impl FnOnce() -> String) -> R<Vec<Value>> {
    let data: Value = serde_json::from_str(text).map_err(|e| Fail::Error(pyjson::loads_error(text, &e)))?;
    match data.get("proxies").filter(|_| data.is_object()) {
        Some(Value::Array(items)) if items.iter().all(|i| i.as_object().is_some_and(|m| m.get("name").is_some_and(truthy))) => Ok(items.clone()),
        _ => err(format!("{} 的自建节点集格式无效", from())),
    }
}

/// IPv4 地址是否为公网地址，按特殊用途地址表判断（移植自 CPython 3.12.3，见 THIRD-PARTY-NOTICES.md）。
fn v4_global(addr: u32) -> bool {
    const PRIVATE: [(u32, u32); 14] = [
        (0x00000000, 8),
        (0x0a000000, 8),
        (0x7f000000, 8),
        (0xa9fe0000, 16),
        (0xac100000, 12),
        (0xc0000000, 24),
        (0xc00000aa, 31),
        (0xc0000200, 24),
        (0xc0a80000, 16),
        (0xc6120000, 15),
        (0xc6336400, 24),
        (0xcb007100, 24),
        (0xf0000000, 4),
        (0xffffffff, 32),
    ];
    let inside = |net: u32, prefix: u32| addr & (u32::MAX << (32 - prefix)) == net;
    let private = PRIVATE.iter().any(|(n, p)| inside(*n, *p)) && addr != 0xc0000009 && addr != 0xc000000a;
    !inside(0x64400000, 10) && !private
}

fn global_v4(value: &str, found: &mut Vec<String>) {
    if let Some(ip) = pyip::parse_v4(value) {
        let text = pyip::addr_text(false, ip as u128);
        if v4_global(ip) && !found.contains(&text) {
            found.push(text);
        }
    }
}

fn route_hosts(node: &Node) -> Vec<String> {
    match node.raw.get("routes") {
        Some(Value::Array(routes)) => routes.iter().filter_map(Value::as_object).map(|r| r.get("host").map(pyos::py_str).unwrap_or_default()).collect(),
        _ => vec![],
    }
}

fn fleet_addresses(fleet: &Fleet, self_nodes: &[Value]) -> Vec<String> {
    let mut found = Vec::new();
    let mut candidates: Vec<String> = self_nodes.iter().map(|i| i.get("server").map(pyos::py_str).unwrap_or_default()).collect();
    for node in fleet.hosts() {
        candidates.extend(route_hosts(node));
    }
    for value in candidates {
        global_v4(&value, &mut found);
    }
    found
}

fn source_addresses(node: &Node) -> Vec<String> {
    let mut found = Vec::new();
    for value in route_hosts(node) {
        global_v4(&value, &mut found);
    }
    found
}

// ---- 合成 ----

pub(crate) fn device_config(config: &ClashSettings, compose: &Compose, device: &ComposeDevice) -> ClashSettings {
    let mut networks: Vec<ClashNetwork> = config.networks.clone();
    for net in &compose.networks {
        match networks.iter_mut().find(|n| n.name == net.name) {
            Some(slot) => *slot = net.clone(),
            None => networks.push(net.clone()),
        }
    }
    networks.retain(|n| !compose.exclude_networks.contains(&n.name));
    if device.client == "mobile" {
        networks.retain(|n| !["tailnet", "tailnet_subnet", "app_connector"].contains(&n.kind.as_str()));
    }
    ClashSettings { networks, ..config.clone() }
}

fn rule_target(rule: &str) -> String {
    let mut parts: Vec<&str> = rule.split(',').map(str::trim).collect();
    if parts[0] == "MATCH" {
        return parts.get(1).unwrap_or(&"").to_string();
    }
    if matches!(*parts.last().unwrap(), "no-resolve" | "src") {
        parts.pop();
    }
    if parts.len() >= 3 { parts.last().unwrap().to_string() } else { String::new() }
}

/// 自建节点的服务器是否在公网：内网 IPv4（如 mesh-exit 的 EasyTier 地址）不需要中转，域名按公网处理。
fn public_server(node: &Value) -> bool {
    let server = node.get("server").map(pyos::py_str).unwrap_or_default();
    pyip::parse_v4(&server).is_none_or(v4_global)
}

/// 校验 self_via：只接受订阅自带的自动选择组。手选组会被加入自建组，拿来中转会绕成环。
fn check_self_via(groups: &[Value], via: &str) -> R<()> {
    let Some(group) = groups.iter().find(|g| name_of(g).as_deref() == Some(via)) else {
        return err(format!("clash_compose.self_via 指定的策略组 {via} 不在上游订阅里"));
    };
    if !matches!(group.get("type").and_then(Value::as_str), Some("url-test" | "fallback" | "load-balance")) {
        return err(format!("clash_compose.self_via 应为自动选择组（url-test、fallback 或 load-balance）：{via}"));
    }
    Ok(())
}

fn name_of(item: &Value) -> Option<String> {
    item.as_object().map(|m| m.get("name").map(pyos::py_str).unwrap_or_else(|| "None".into()))
}

fn list_or_empty(value: Option<&Value>) -> R<Vec<Value>> {
    match value.filter(|v| truthy(v)) {
        None => Ok(vec![]),
        Some(v) => py_iter(v),
    }
}

/// gateways 是局域网 Tailnet 网关（tailnet_gateway.proxies），只用于设了 tailnet_via 的手机档。
#[allow(clippy::too_many_arguments)]
fn compose(upstream: &Value, self_nodes: &[Value], direct: &[String], proxy: &[String], settings: &Compose, config: &ClashSettings, device: &ComposeDevice, addresses: &[String], tun_bypass: &[String], gateways: &[Value]) -> R<Value> {
    let mut result = upstream.clone();
    let root = result.as_object_mut().expect("upstream");
    for key in CLIENT_KEYS {
        root.shift_remove(key);
    }
    let mut proxies = list_or_empty(root.get("proxies"))?;
    let mut taken: Vec<String> = proxies.iter().filter_map(name_of).collect();
    let mut groups = list_or_empty(root.get("proxy-groups"))?;
    taken.extend(groups.iter().filter_map(name_of));
    let self_nodes: Vec<&Value> = self_nodes.iter().filter(|n| !name_of(n).is_some_and(|name| settings.self_skip.contains(&name))).collect();
    let via = settings.self_via.as_str();
    if !via.is_empty() && !self_nodes.is_empty() {
        check_self_via(&groups, via)?;
    }
    let mut own: Vec<Value> = Vec::new();
    let mut renamed: Vec<(String, String)> = Vec::new();
    for node in self_nodes {
        let mut item = (*node).clone();
        let mut name = pyos::py_str(&item["name"]);
        let original = name.clone();
        while taken.contains(&name) {
            name = format!("{name}·HB");
        }
        match renamed.iter_mut().find(|(o, _)| *o == original) {
            Some(slot) => slot.1 = name.clone(),
            None => renamed.push((original, name.clone())),
        }
        item.as_object_mut().unwrap().insert("name".into(), Value::String(name.clone()));
        if !via.is_empty() && public_server(&item) {
            item.as_object_mut().unwrap().insert("dialer-proxy".into(), json!(via));
        }
        taken.push(name.clone());
        own.push(Value::String(name));
        proxies.push(item);
    }
    root.insert("proxies".into(), Value::Array(proxies));
    if !own.is_empty() {
        let self_name = settings.self_group.clone();
        if taken.contains(&self_name) {
            return err(format!("订阅里已有名为 {self_name} 的节点或策略组"));
        }
        for group in groups.iter_mut() {
            let Some(group) = group.as_object_mut() else {
                return err("策略组应为配置表");
            };
            if group.get("type").and_then(Value::as_str) != Some("select") {
                continue;
            }
            let Some(Value::Array(members)) = group.get_mut("proxies") else { continue };
            if members.iter().all(|m| BUILTIN.contains(&pyos::py_str(m).as_str())) {
                continue;
            }
            for extra in [self_name.as_str(), "DIRECT"] {
                let extra = Value::String(extra.to_string());
                if !members.iter().any(|m| py_eq(m, &extra)) {
                    members.push(extra);
                }
            }
        }
        let at = if groups.is_empty() { 0 } else { 1 };
        groups.insert(at, json!({"name": self_name, "type": "select", "proxies": own}));
    }
    let mut via_rules: Vec<String> = Vec::new();
    if !device.tailnet_via.is_empty() {
        let lookup = |name: &str| renamed.iter().find(|(o, _)| o == name).map(|(_, n)| n.clone());
        let missing: Vec<&str> = device.tailnet_via.iter().filter(|n| lookup(n).is_none()).map(String::as_str).collect();
        if !missing.is_empty() {
            return err(format!("tailnet_via 中的 {} 不在自建节点集中，或已列入 self_skip", missing.join("、")));
        }
        if taken.iter().any(|t| t == TAILNET_GROUP) {
            return err(format!("订阅里已有名为 {TAILNET_GROUP} 的节点或策略组"));
        }
        let members: Vec<Value> = device.tailnet_via.iter().map(|n| Value::String(lookup(n).unwrap())).collect();
        let mut local: Vec<Value> = Vec::new();
        for gateway in gateways {
            // 局域网网关只进舰队内网组：出站只放行 Tailnet，当普通代理用会全部失败。
            let mut item = gateway.clone();
            let mut name = pyos::py_str(&item["name"]);
            while taken.contains(&name) {
                name = format!("{name}·HB");
            }
            item.as_object_mut().unwrap().insert("name".into(), Value::String(name.clone()));
            taken.push(name.clone());
            local.push(Value::String(name));
            root.get_mut("proxies").and_then(Value::as_array_mut).unwrap().push(item);
        }
        let self_name = Value::String(settings.self_group.clone());
        let position = groups.iter().position(|g| g.get("name").is_some_and(|n| py_eq(n, &self_name))).map(|i| i + 1).unwrap_or(groups.len());
        let group = if !local.is_empty() {
            // 测速选择：同一局域网时网关延迟最低被选中；离开后网关测不通，自动退回公网出口。
            let mut all = local.clone();
            all.extend(members);
            json!({"name": TAILNET_GROUP, "type": "url-test", "proxies": all, "url": TAILNET_HEALTH_URL, "interval": 60,
                   "tolerance": 50, "timeout": 5000, "lazy": false})
        } else {
            // 选择型：第一项为默认出口，直连出口不通时手机上可改选经中转的那条。
            json!({"name": TAILNET_GROUP, "type": "select", "proxies": members})
        };
        groups.insert(position, group);
        via_rules = TAILNET_CIDRS.iter().map(|c| format!("{c},{TAILNET_GROUP},no-resolve")).collect();
        via_rules.push(format!("DOMAIN-SUFFIX,{MAGIC_SUFFIX},{TAILNET_GROUP}"));
    }
    root.insert("proxy-groups".into(), Value::Array(groups));

    let device_settings = device_config(config, settings, device);
    let mut rendered = clash_ops::render(&result, &device_settings)?;
    let managed = clash_ops::managed_rules(&device_settings);
    let out = rendered.as_object_mut().unwrap();
    let rest: Vec<Value> = out["rules"].as_array().unwrap()[managed.len()..].to_vec();
    let mut extra: Vec<String> = Vec::new();
    {
        let dns = out.get_mut("dns").and_then(Value::as_object_mut).unwrap();
        if device_settings.networks.iter().any(|n| n.kind == "tailnet") {
            let mut filters = list_or_empty(dns.get("fake-ip-filter").or(Some(&json!([]))))?;
            filters.push(json!(MAGIC_FILTER));
            dns.insert("fake-ip-filter".into(), Value::Array(dedupe(filters)));
            let policy = dns.get_mut("nameserver-policy").and_then(Value::as_object_mut).unwrap();
            if !policy.contains_key(MAGIC_FILTER) {
                policy.insert(MAGIC_FILTER.into(), json!(MAGIC_DNS));
            }
            extra.push(format!("DOMAIN-SUFFIX,{MAGIC_SUFFIX},DIRECT"));
        }
        if device.client != "verge" {
            let policy = dns.get_mut("nameserver-policy").and_then(Value::as_object_mut).unwrap();
            for (_, value) in policy.iter_mut() {
                if let Some(s) = value.as_str().filter(|s| s.contains('#')) {
                    *value = Value::String(s.split('#').next().unwrap().to_string());
                }
            }
        }
    }
    extra.extend(addresses.iter().map(|a| format!("IP-CIDR,{a}/32,DIRECT,no-resolve")));
    let mut providers = match out.get("rule-providers").filter(|v| truthy(v)) {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        // 不是配置表时报错。
        Some(_) => return Err(Fail::Fatal("订阅的 rule-providers 应为配置表".into())),
    };
    if !direct.is_empty() {
        providers.insert(DIRECT_PROVIDER.into(), json!({"type": "inline", "behavior": "classical", "payload": direct}));
        extra.push(format!("RULE-SET,{DIRECT_PROVIDER},DIRECT"));
    }
    if !proxy.is_empty() {
        providers.insert(PROXY_PROVIDER.into(), json!({"type": "inline", "behavior": "classical", "payload": proxy}));
        extra.push(format!("RULE-SET,{PROXY_PROVIDER},{}", settings.proxy_group));
    }
    if !providers.is_empty() {
        out.insert("rule-providers".into(), Value::Object(providers));
    }
    let mut rules: Vec<Value> = managed.iter().map(|r| json!(r)).collect();
    rules.extend(via_rules.iter().map(|r| json!(r)));
    rules.extend(extra.iter().filter(|r| !managed.contains(r)).map(|r| json!(r)));
    rules.extend(rest);
    out.insert("rules".into(), Value::Array(dedupe(rules)));
    if !via_rules.is_empty() {
        // MagicDNS 名字在手机上解析不了：保持 fake-IP，让规则按域名命中，交给出口节点在 tailnet 内解析。
        let dns = out.get_mut("dns").and_then(Value::as_object_mut).unwrap();
        let filters: Vec<Value> = list_or_empty(dns.get("fake-ip-filter"))?
            .iter()
            .map(pyos::py_str)
            .filter(|f| f != MAGIC_FILTER && f != MAGIC_SUFFIX)
            .map(Value::String)
            .collect();
        dns.insert("fake-ip-filter".into(), Value::Array(filters));
        if let Some(policy) = dns.get_mut("nameserver-policy").and_then(Value::as_object_mut) {
            policy.shift_remove(MAGIC_FILTER);
        }
    }
    if device.client != "mobile" && !tun_bypass.is_empty() {
        if !out.contains_key("tun") {
            out.insert("tun".into(), json!({}));
        }
        let Some(tun) = out.get_mut("tun").and_then(Value::as_object_mut) else { return err("profile.tun 应为配置表") };
        let mut existing: Vec<Value> = list_or_empty(tun.get("route-exclude-address"))?.iter().map(|v| json!(pyos::py_str(v))).collect();
        existing.extend(tun_bypass.iter().map(|a| json!(format!("{a}/32"))));
        tun.insert("route-exclude-address".into(), Value::Array(dedupe(existing)));
    }
    Ok(rendered)
}

fn check(data: &Value, config: &ClashSettings, settings: &Compose, device: &ComposeDevice) -> R<Report> {
    let mut report = clash_ops::static_verify(data, &device_config(config, settings, device))?;
    let proxies: Vec<String> = list_or_empty(data.get("proxies"))?.iter().filter_map(name_of).collect();
    let mut groups: Vec<(String, Value)> = Vec::new();
    for item in list_or_empty(data.get("proxy-groups"))? {
        if let Some(name) = name_of(&item) {
            match groups.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = item,
                None => groups.push((name, item)),
            }
        }
    }
    let mut unique = proxies.clone();
    unique.sort();
    unique.dedup();
    report.add(unique.len() == proxies.len(), "节点名称不重复");
    let known = |name: &str| proxies.iter().any(|p| p == name) || groups.iter().any(|(g, _)| g == name) || BUILTIN.contains(&name);
    let mut missing: Vec<String> = Vec::new();
    for (_, group) in &groups {
        for member in list_or_empty(group.get("proxies"))? {
            let m = pyos::py_str(&member);
            if !known(&m) && !missing.contains(&m) {
                missing.push(m);
            }
        }
    }
    missing.sort();
    let more = |items: &[String]| if items.is_empty() { String::new() } else { format!("（缺 {}）", items.iter().take(3).cloned().collect::<Vec<_>>().join("、")) };
    report.add(missing.is_empty(), &format!("策略组成员都存在{}", more(&missing)));
    let rules: Vec<String> = list_or_empty(data.get("rules"))?.iter().map(pyos::py_str).collect();
    let mut targets: Vec<String> = Vec::new();
    for rule in &rules {
        let t = rule_target(rule);
        if !t.is_empty() && !known(&t) && !targets.contains(&t) {
            targets.push(t);
        }
    }
    targets.sort();
    report.add(targets.is_empty(), &format!("规则目标都存在{}", more(&targets)));
    report.add(rules.last().is_some_and(|r| r.starts_with("MATCH,")), "最后一条是 MATCH 兜底");
    let providers: Vec<String> = list_or_empty(data.get("rule-providers"))?.iter().map(pyos::py_str).collect();
    let used_ok = rules.iter().filter(|r| r.starts_with("RULE-SET,")).all(|r| providers.contains(&r.split(',').nth(1).unwrap_or("").to_string()));
    report.add(used_ok, "引用的规则集都已定义");
    if !device.tailnet_via.is_empty() {
        let managed = clash_ops::managed_rules(&device_config(config, settings, device)).len();
        let want = TAILNET_CIDRS.len() + 1;
        let head: Vec<&String> = rules.iter().skip(managed).take(want).collect();
        let ok = head.len() == want
            && head.iter().all(|r| r.ends_with(&format!(",{TAILNET_GROUP},no-resolve")) || **r == format!("DOMAIN-SUFFIX,{MAGIC_SUFFIX},{TAILNET_GROUP}"));
        report.add(ok, &format!("舰队内网规则紧跟受管规则，经 {}", device.tailnet_via.join("、")));
    }
    Ok(report)
}

struct Built {
    data: Value,
    report: Report,
    meta: Map<String, Value>,
    counts: [usize; 9],
    device: usize,
}

fn build(fleet: &Fleet, settings: &Compose, config: &ClashSettings, name: &str, refresh: bool) -> R<Built> {
    let name = clash_ops::device_name(fleet, name);
    let Some(index) = settings.devices.iter().position(|d| d.name == name) else {
        return err(format!("[clash_compose.devices] 没有登记 {name}"));
    };
    let device = &settings.devices[index];
    let (upstream, meta) = load_upstream(settings, refresh)?;
    let mut self_nodes = self_nodes(fleet, settings)?;
    if device.client != "mobile" {
        // 内网出口排在自建组末尾，不改变默认选择。
        self_nodes.extend(crate::mesh_exit::proxies(fleet, &device.name).map_err(Fail::Error)?);
    }
    let repo = &settings.rules_repo;
    let mut lists: Vec<Vec<String>> = Vec::new();
    for path in settings.rules_direct.iter().chain(settings.rules_proxy.iter()) {
        lists.push(fetch_rule_list(repo, path)?);
    }
    let split = settings.rules_direct.len();
    let direct: Vec<String> = lists[..split].concat();
    let proxy: Vec<String> = lists[split..].concat();
    let addresses = fleet_addresses(fleet, &self_nodes);
    let uniq = |items: &[String]| {
        let mut out: Vec<String> = Vec::new();
        for i in items {
            if !out.contains(i) {
                out.push(i.clone());
            }
        }
        out
    };
    let gateways = if device.tailnet_via.is_empty() { vec![] } else { gateway_proxies(fleet)? };
    let data = compose(&upstream, &self_nodes, &uniq(&direct), &uniq(&proxy), settings, config, device, &addresses, &source_node(fleet, settings).map(source_addresses).unwrap_or_default(), &gateways)?;
    let report = check(&data, config, settings, device)?;
    let managed = clash_ops::managed_rules(&device_config(config, settings, device));
    let len = |v: Option<&Value>| v.filter(|v| truthy(v)).map(|v| py_iter(v).map(|i| i.len()).unwrap_or(0)).unwrap_or(0);
    let counts = [
        len(upstream.get("proxies")),
        self_nodes.len(),
        len(data.get("proxy-groups")),
        managed.len(),
        addresses.len(),
        direct.len(),
        proxy.len(),
        len(upstream.get("rules")),
        len(data.get("rules")),
    ];
    Ok(Built { data, report, meta, counts, device: index })
}

/// int(x)：整数或去掉首尾空白后的十进制字符串（允许正负号与数字间单个下划线）。
fn py_int(value: &Value) -> Option<i128> {
    match value {
        Value::Number(n) if !n.is_f64() => n.as_i64().map(i128::from),
        Value::String(s) => {
            let t = s.trim();
            let (sign, digits) = match t.strip_prefix('-') {
                Some(d) => (-1, d),
                None => (1, t.strip_prefix('+').unwrap_or(t)),
            };
            if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
                return None;
            }
            digits.replace('_', "").parse::<i128>().ok().map(|v| sign * v)
        }
        _ => None,
    }
}

fn summary(built: &Built, config: &ClashSettings, settings: &Compose) -> R<Vec<String>> {
    let device = &settings.devices[built.device];
    let c = &built.counts;
    let networks = device_config(config, settings, device).networks;
    let empty = Value::Object(Map::new());
    let tun_root = built.data.get("tun").filter(|v| truthy(v)).unwrap_or(&empty);
    let tun = list_or_empty(tun_root.get("route-exclude-address"))?;
    let proxy_part = if c[6] > 0 { format!(" → 个人代理 {} 条", c[6]) } else { String::new() };
    let nets = networks.iter().map(|n| format!("{}({})", n.name, n.kind)).collect::<Vec<_>>().join("、");
    let tuns = tun.iter().map(pyos::py_str).collect::<Vec<_>>().join("、");
    let mut lines = vec![
        format!("设备 {}（{}）", device.name, device.client),
        format!("节点：上游 {} 个，自建 {} 个；策略组 {} 个", c[0], c[1], c[2]),
        format!("规则：受管 {} 条 → 舰队主机直连 {} 条 → 个人直连 {} 条{proxy_part} → 订阅原有 {} 条，共 {} 条", c[3], c[4], c[5], c[7], c[8]),
        format!("受管网络：{}", if nets.is_empty() { "无".into() } else { nets }),
        format!("舰队内网：{}", tailnet_summary(built, device)),
        format!("TUN 排除：{}", if tuns.is_empty() { "无".into() } else { tuns }),
    ];
    let info = built.meta.get("subscription-userinfo").cloned().unwrap_or(json!(""));
    if truthy(&info) {
        let Value::String(info) = info else { return Err(Fail::Fatal("订阅缓存元数据的 subscription-userinfo 不是字符串".into())) };
        let mut fields: Vec<(String, Value)> = Vec::new();
        for part in info.split(';').filter(|p| p.contains('=')) {
            let (k, v) = part.trim().split_once('=').unwrap_or(("", ""));
            match fields.iter_mut().find(|(n, _)| n == k) {
                Some(slot) => slot.1 = json!(v),
                None => fields.push((k.to_string(), json!(v))),
            }
        }
        let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let zero = json!(0);
        let parsed = (|| {
            let used = (py_int(&get("upload").unwrap_or(zero.clone()))? + py_int(&get("download").unwrap_or(zero.clone()))?) as f64 / 1073741824.0;
            let total = py_int(&get("total").unwrap_or(zero.clone()))? as f64 / 1073741824.0;
            let expire = match get("expire").filter(|v| truthy(v)) {
                Some(v) => pyos::strftime_local("%Y-%m-%d", py_int(&v)? as f64),
                None => "未知".into(),
            };
            Some(format!("上游流量：已用 {used:.1} / {total:.0} GiB，到期 {expire}"))
        })();
        if let Some(line) = parsed {
            lines.push(line);
        }
    }
    if built.meta.get("stale").is_some_and(truthy) {
        lines.push("注意：订阅下载失败，使用的是上次缓存".into());
    }
    lines.extend(built.report.lines.iter().cloned());
    Ok(lines)
}

/// tailnet_gateway.proxies：带密码的订阅节点；缺少机密的网关跳过。
fn gateway_proxies(fleet: &Fleet) -> R<Vec<Value>> {
    let items = crate::tailnet_gateway::gateways(fleet).map_err(Fail::Error)?;
    if items.is_empty() {
        return Ok(vec![]);
    }
    let data = crate::secret::load_secrets().map_err(Fail::Error)?;
    let mut out = Vec::new();
    for item in items {
        let Some(password) = data.get(&crate::tailnet_gateway::secret_name(&item.node)).filter(|v| truthy(v)) else { continue };
        let label = fleet.host(&item.node).map(|h| h.display_name().to_string()).unwrap_or_else(|| item.node.clone());
        out.push(json!({"name": format!("{label}·局域网"), "type": "ss", "server": item.address, "port": item.port,
                        "cipher": crate::tailnet_gateway::CIPHER, "password": password, "udp": true}));
    }
    Ok(out)
}

/// clash_compose.tailnet_summary
fn tailnet_summary(built: &Built, device: &ComposeDevice) -> String {
    if device.tailnet_via.is_empty() {
        return "不经代理".into();
    }
    let empty = json!({});
    let groups = built.data.get("proxy-groups").and_then(Value::as_array);
    let group = groups.into_iter().flatten().find(|g| g.get("name").and_then(Value::as_str) == Some(TAILNET_GROUP)).unwrap_or(&empty);
    let remote = device.tailnet_via.join("、");
    let local: Vec<String> = group
        .get("proxies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(pyos::py_str)
        .filter(|n| n.ends_with("·局域网") || n.contains("·局域网·"))
        .collect();
    if group.get("type").and_then(Value::as_str) == Some("url-test") && !local.is_empty() {
        return format!("测速自动选择，局域网网关 {}，公网出口 {remote}", local.join("、"));
    }
    format!("经 {remote}")
}

pub(crate) fn mask(url: &str) -> String {
    let (head, token) = url.rsplit_once('/').unwrap_or(("", url));
    format!("{head}/{}…", token.chars().take(4).collect::<String>())
}

fn publish(fleet: &Fleet, settings: &Compose, config: &ClashSettings, m: &Matches) -> R<(String, String)> {
    publish_target(fleet, settings, config, m.value("target").unwrap_or(""), m.flag("refresh"), m.flag("rotate"), m.flag("url"))
}

/// clash_compose.publish 与 dispatch 的摘要输出：返回（要打印的文字，订阅地址）。
fn publish_target(fleet: &Fleet, settings: &Compose, config: &ClashSettings, target: &str, refresh: bool, rotate: bool, show_url: bool) -> R<(String, String)> {
    let built = build(fleet, settings, config, target, refresh)?;
    if !built.report.ok {
        return err(format!("合成结果未通过核对，没有发布：\n{}", built.report.message()));
    }
    let device = &settings.devices[built.device].name;
    let done = |url: String| -> R<(String, String)> {
        let mut lines: Vec<String> = summary(&built, config, settings)?.into_iter().take(6).collect();
        lines.push(format!("已发布：{}", if show_url { url.clone() } else { mask(&url) }));
        Ok((lines.join("\n"), url))
    };
    if rotate {
        ext_subscription(settings, "remove", json!({"name": device})).unwrap_or_else(no_publisher)?;
    }
    let text = yaml_dump::safe_dump(&built.data, 1000);
    let url = ext_subscription(settings, "put", json!({"name": device, "text": text})).unwrap_or_else(no_publisher)?.trim().to_string();
    if !url.starts_with("https://") && !url.starts_with("http://") || url.contains(char::is_whitespace) {
        return err("扩展没有返回订阅地址，没有发布");
    }
    done(url)
}

fn no_publisher() -> R<String> {
    err("没有扩展提供订阅发布；可用 hb clash compose <设备> --write 文件 写出完整配置")
}

fn parser(action: &str) -> Parser {
    let target = Arg::positional("target", "").metavar("设备");
    let refresh = Arg::flag(&["--refresh"], "refresh", "忽略 6 小时内的订阅缓存，重新下载");
    let (prog, args) = if action == "publish" {
        (
            "hb clash publish",
            vec![
                target,
                refresh,
                Arg::flag(&["--url"], "url", "显示完整订阅链接（链接即凭据）"),
                Arg::flag(&["--rotate"], "rotate", "更换订阅令牌：旧地址随即失效，手机需重新导入"),
                Arg::flag(&["--import"], "import_to", "发布后交给该设备的 Clash Verge/FlClash 导入为「hb 舰队」"),
            ],
        )
    } else {
        (
            "hb clash compose",
            vec![
                target,
                refresh,
                Arg::option(&["--write"], "write", "把完整配置写到文件（0600，含节点凭据）").metavar("路径"),
                Arg::flag(&["--isolated"], "isolated", "再用本机内核做一次隔离启动校验"),
            ],
        )
    };
    Parser { prog, description: "", args }
}

/// compose 的输出：摘要先打印，写文件失败时摘要已经输出。
fn compose_main(fleet: &Fleet, settings: &Compose, config: &ClashSettings, m: &Matches) -> R<i32> {
    let built = build(fleet, settings, config, m.value("target").unwrap_or(""), m.flag("refresh"))?;
    let lines = summary(&built, config, settings)?;
    // --isolated：先验证（可能报错），再与摘要一起输出。
    let isolated = if m.flag("isolated") {
        let name = &settings.devices[built.device].name;
        let device = config.device(name).or(config.devices.first()).cloned().unwrap_or_else(|| clash::ClashDevice::named(name));
        Some(crate::clash_live::isolated_verify(&device, &built.data)?)
    } else {
        None
    };
    config::release_warnings(true);
    println!("{}", lines.join("\n"));
    let mut ok = built.report.ok;
    if let Some(report) = isolated {
        println!("{}", report.message());
        ok = ok && report.ok;
    }
    if let Some(write) = m.value("write").filter(|w| !w.is_empty()) {
        let path = pyos::pure_path(&pyos::expanduser(write));
        let parent = pyos::dirname(&path);
        let written = fs::create_dir_all(if parent.is_empty() { "." } else { &parent })
            .and_then(|_| util::atomic_write(Path::new(&path), yaml_dump::safe_dump(&built.data, 1000).as_bytes(), 0o600));
        if let Err(e) = written {
            eprintln!("hb: {}", util::os_error(&e, None));
            return Ok(1);
        }
        println!("已写入 {path}");
    }
    Ok(if ok { 0 } else { 1 })
}

/// 处理 compose、publish；args 是动作之后的参数。
pub fn main(action: &str, args: &[OsString]) -> i32 {
    let m = match parser(action).parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let (fleet, config) = match clash::load() {
        Ok(found) => found,
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let result = parse(fleet.raw.get("clash_compose")).and_then(|settings| {
        if action == "publish" {
            let target = m.value("target").unwrap_or("");
            publish(&fleet, &settings, &config, &m).and_then(|(text, url)| {
                config::release_warnings(true);
                println!("{text}");
                if !m.flag("import_to") {
                    return Ok(0);
                }
                let node = devcall::host(&fleet, target)?;
                let input = json!({"target": node.name, "url": url, "name": PROFILE_NAME});
                println!("{}", ext_subscription(&settings, "import-raw", input).unwrap_or_else(no_publisher)?);
                Ok(0)
            })
        } else {
            compose_main(&fleet, &settings, &config, &m)
        }
    });
    flush_pending();
    match result {
        Ok(code) => code,
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {}", e.text());
            1
        }
    }
}

// ---- 上游订阅的定时刷新 ----

/// 响应头是否读到了字段；非 ASCII 的数字（如上标、带圈数字）时返回整数转换的报错。
fn userinfo_fields(text: &str) -> Result<bool, String> {
    let mut found = false;
    for part in text.split(';') {
        let part = crate::devcall::strip(part);
        let Some((key, value)) = part.split_once('=') else { continue };
        let (key, value) = (crate::devcall::strip(key), crate::devcall::strip(value));
        if key.is_empty() || value.is_empty() {
            continue;
        }
        if value.chars().all(|c| c.is_ascii_digit()) {
            found = true;
        } else if value.chars().all(char::is_numeric) {
            return Err(format!("invalid literal for int() with base 10: {}", pyos::py_repr(&json!(value))));
        }
    }
    Ok(found)
}

/// 上游订阅缓存过期时重新下载一次（额度随之更新）；返回要记成警告的失败说明。
/// Err 只在缓存元数据的 fetched_at 无法转成浮点数时出现。
pub(crate) fn airport_tick(fleet: &Fleet, moment: f64) -> R<Option<String>> {
    let raw = fleet.raw.get("clash_compose");
    if !raw.is_some_and(truthy) {
        return Ok(None);
    }
    let compose = match parse(raw) {
        Ok(c) => c,
        Err(e) => return Ok(Some(e.text())),
    };
    // 读不到或读不懂缓存时视为从未下载。
    let (_, meta_path) = upstream_paths();
    let fetched = match fs::read(&meta_path).ok().map(String::from_utf8) {
        Some(Ok(text)) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(meta)) => match meta.get("fetched_at").filter(|v| truthy(v)) {
                None => 0.0,
                Some(v) => py_float(v)?,
            },
            _ => 0.0,
        },
        _ => 0.0,
    };
    if moment - fetched < UPSTREAM_TTL {
        return Ok(None);
    }
    let result = load_upstream(&compose, true);
    flush_pending();
    match result {
        Ok((_, meta)) => {
            if meta.get("stale").is_some_and(truthy) {
                return Ok(Some("下载失败，显示的是上次缓存".into()));
            }
            let info = meta.get("subscription-userinfo").filter(|v| truthy(v)).map(pyos::py_str).unwrap_or_default();
            match userinfo_fields(&info) {
                Err(e) => Ok(Some(e)),
                Ok(false) if !meta.is_empty() => Ok(Some("订阅响应里没有流量信息（subscription-userinfo）".into())),
                Ok(_) => Ok(None),
            }
        }
        Err(e) => Ok(Some(e.text())),
    }
}

/// 重新发布一台设备的订阅。
/// 外层 Err 表示 [clash] 无效；
/// 内层 Err 是这台设备发布失败的说明。
pub(crate) fn republish(fleet: &Fleet, name: &str) -> Result<R<()>, String> {
    let settings = match parse(fleet.raw.get("clash_compose")) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    let config = match &fleet.clash {
        Some(c) => c.clone(),
        None if !fleet.raw.contains_key("clash") => ClashSettings::default(),
        None => {
            let name = clash_ops::device_name(fleet, name);
            if !settings.devices.iter().any(|d| d.name == name) {
                return Ok(err(format!("[clash_compose.devices] 没有登记 {name}")));
            }
            // 重新解析设置（strict 参数并不放宽校验）。
            clash::parse_settings(fleet.raw.get("clash"))?
        }
    };
    let result = publish_target(fleet, &settings, &config, name, false, false, false).map(|_| ());
    flush_pending();
    Ok(result)
}

/// 设了 tailnet_via 的设备（网关地址变化后要重新发布），按设备名排序。
pub(crate) fn tailnet_via_devices(fleet: &Fleet) -> R<Vec<String>> {
    let settings = parse(fleet.raw.get("clash_compose"))?;
    let mut names: Vec<String> = settings.devices.iter().filter(|d| !d.tailnet_via.is_empty()).map(|d| d.name.clone()).collect();
    names.sort();
    Ok(names)
}

/// 手机设备订阅（client = "mobile"）：(设备名, tailnet_via)，按配置顺序；看板机器页的外部设备分组使用。
pub fn mobile_devices(fleet: &crate::config::Fleet) -> Result<Vec<(String, Vec<String>)>, String> {
    let settings = parse(fleet.raw.get("clash_compose")).map_err(|_| "clash_compose 配置无效".to_string())?;
    Ok(settings.devices.into_iter().filter(|d| d.client == "mobile").map(|d| (d.name, d.tailnet_via)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_with(via: &str, client: &str) -> R<Value> {
        build_skipping(via, client, &[], &[])
    }

    fn build_skipping(via: &str, client: &str, skip: &[&str], tailnet_via: &[&str]) -> R<Value> {
        let settings = parse(Some(&json!({"upstream_secret": "x", "self_via": via, "self_skip": skip})))?;
        let device = ComposeDevice { name: "pc".into(), client: client.into(), tailnet_via: tailnet_via.iter().map(|s| s.to_string()).collect() };
        let upstream = json!({
            "proxies": [{"name": "us1", "type": "ss", "server": "a.example", "port": 1}],
            "proxy-groups": [{"name": "🔰 节点选择", "type": "select", "proxies": ["auto-us", "us1"]}, {"name": "auto-us", "type": "url-test", "proxies": ["us1"]}],
            "rules": ["MATCH,🔰 节点选择"],
        });
        let own = [
            json!({"name": "vps", "type": "ss", "server": "99.1.2.3", "port": 2}),
            json!({"name": "host", "type": "ss", "server": "b.example", "port": 2}),
            json!({"name": "mac·内网", "type": "ss", "server": "10.144.0.4", "port": 3}),
        ];
        compose(&upstream, &own, &[], &[], &settings, &ClashSettings::default(), &device, &[], &[], &[])
    }

    fn dialers(data: &Value) -> Vec<Option<&str>> {
        data["proxies"].as_array().unwrap().iter().map(|p| p.get("dialer-proxy").and_then(Value::as_str)).collect()
    }

    #[test]
    fn public_self_nodes_dial_through_airport() {
        // 只有公网自建出口经上游，上游节点与内网出口不变。
        for client in ["verge", "mobile"] {
            let data = build_with("auto-us", client).unwrap_or_else(|e| panic!("{}", e.text()));
            assert_eq!(dialers(&data), [None, Some("auto-us"), Some("auto-us"), None], "{client}");
        }
        // 未设置时保持直连。
        let data = build_with("", "verge").unwrap_or_else(|e| panic!("{}", e.text()));
        assert_eq!(dialers(&data), [None, None, None, None]);
        // 组不存在，或是会包含自建组的手选组时拒绝。
        for via in ["missing", "🔰 节点选择"] {
            assert!(build_with(via, "verge").is_err(), "{via}");
        }
    }

    #[test]
    fn skipped_self_nodes_are_left_out() {
        let data = build_skipping("auto-us", "mobile", &["host"], &["vps"]).unwrap_or_else(|e| panic!("{}", e.text()));
        let names: Vec<&str> = data["proxies"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["us1", "vps", "mac·内网"]);
        let own = data["proxy-groups"].as_array().unwrap().iter().find(|g| g["name"] == "🏠 自建").unwrap();
        assert_eq!(own["proxies"], json!(["vps", "mac·内网"]));
        // 手机的舰队内网出口不能指向被跳过的节点。
        assert!(build_skipping("auto-us", "mobile", &["vps"], &["vps"]).is_err());
    }
}
