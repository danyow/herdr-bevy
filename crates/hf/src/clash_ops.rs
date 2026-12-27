//! `hb clash import/preview/verify/refresh`。
//!
//! 读写 age 加密的 profile 时调用 age 命令行；YAML 读取用 yaml_load，写出用 yaml_dump。
//! verify 不带 `--static` 时的隔离验证与 `--live` 的 DNS 验收、探针在 clash_live；refresh 经 pyhttp 下载订阅。
//! 无法识别的下载结果（pyhttp 返回 Unsupported）、YAML 读出本程序值模型之外的结果、
//! profile 名无效、读文件失败等，都在任何写入之前输出 `hb: 说明` 并退出 1。

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::args::{Arg, Exit, Matches, Parser};
use crate::clash::{self, ClashDevice, ClashSettings};
use crate::config::{self, Fleet, truthy};
use crate::{fleetgit, pyip, pyos, secret, util, yaml_dump, yaml_load};

/// 子路径的错误，都输出 `hb: 说明` 并退出 1。
/// Error 是一般失败（调用方可能改用旧缓存等办法继续）；
/// Fatal 不参与这类兜底，原样向上报告。
pub(crate) enum Fail {
    Error(String),
    Fatal(String),
}

impl Fail {
    pub(crate) fn text(self) -> String {
        match self {
            Fail::Error(e) | Fail::Fatal(e) => e,
        }
    }
}

impl From<String> for Fail {
    fn from(e: String) -> Self {
        Fail::Error(e)
    }
}

pub(crate) type R<T> = Result<T, Fail>;

// ---- 验证报告 ----

#[derive(Default)]
pub(crate) struct Report {
    pub ok: bool,
    pub lines: Vec<String>,
}

impl Report {
    pub fn new() -> Self {
        Report { ok: true, lines: vec![] }
    }
    pub fn add(&mut self, ok: bool, text: &str) {
        self.lines.push(format!("{}{text}", if ok { "正常 " } else { "错误 " }));
        self.ok = self.ok && ok;
    }
    pub fn extend(&mut self, other: Report) {
        self.lines.extend(other.lines);
        self.ok = self.ok && other.ok;
    }
    pub fn message(&self) -> String {
        self.lines.join("\n")
    }
}

// ---- JSON 值的小工具 ----

/// 取出可逐项遍历的内容：列表逐项、字符串逐字符、对象取键；其余类型报错。
pub(crate) fn py_iter(value: &Value) -> R<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
        other => Err(Fail::Error(format!("'{}' object is not iterable", py_type(other)))),
    }
}

pub(crate) fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// 保序去重（1、1.0 与 true 视为相同）。
pub(crate) fn dedupe(items: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        if !out.iter().any(|v| py_eq(v, &item)) {
            out.push(item);
        }
    }
    out
}

/// 比较两个值（数字按大小比较，不分整数、浮点与布尔）。
pub(crate) fn py_eq(a: &Value, b: &Value) -> bool {
    let num = |v: &Value| match v {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn strs(items: &[String]) -> Vec<Value> {
    items.iter().map(|s| Value::String(s.clone())).collect()
}

fn matches_domain(host: &str, root: &str) -> bool {
    let host = clash::casefold(host);
    let host = host.trim_end_matches('.');
    host == root || host.ends_with(&format!(".{root}"))
}

/// <配置仓库>/<profiles_dir>/<name>（profiles_dir 为绝对路径时直接用它）。
pub(crate) fn profile_file(config: &ClashSettings, name: &str) -> String {
    let base = pyos::pure_path(&fleetgit::fleet_dir().to_string_lossy());
    let dir = if config.profiles_dir.starts_with('/') { config.profiles_dir.clone() } else { format!("{base}/{}", config.profiles_dir) };
    pyos::pure_path(&format!("{dir}/{name}"))
}

pub(crate) fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    (1..=64).contains(&n)
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// 解析 YAML 文本。wrap 是出错时加的前缀，说明是哪份 YAML（如“订阅 YAML 无效：”）。
pub(crate) fn yaml_load(text: &str, wrap: &str) -> R<Value> {
    yaml_load::load(text).map_err(|e| yaml_fail(e, wrap))
}

pub(crate) fn yaml_fail(e: yaml_load::Error, wrap: &str) -> Fail {
    match e {
        yaml_load::Error::Yaml(s) => Fail::Error(format!("{wrap}{s}")),
        yaml_load::Error::Unsupported(s) => Fail::Fatal(s),
    }
}

/// 核对名字是否合法。
fn check_name(name: &str, what: &str) -> R<()> {
    if valid_name(name) { Ok(()) } else { Err(Fail::Fatal(format!("{what} 应为 1-64 位字母、数字、点、下划线或连字符"))) }
}

/// 读取文本；失败时返回说明。
pub(crate) fn read_text(path: &str, privileged: bool) -> R<String> {
    // 提权读取失败是 Fail::Error，其余（系统错误、不是 UTF-8）是 Fail::Fatal。
    clash::read_text_msg(path, privileged).map_err(|e| if e.starts_with("无法读取需要提权的配置：") { Fail::Error(e) } else { Fail::Fatal(e) })
}

// ---- profile 与覆盖层 ----

/// age 密文优先，明文只用于迁移检查（第二项为 true）。
pub(crate) fn load_profile(config: &ClashSettings, profile: &str) -> R<(Value, bool)> {
    check_name(profile, "profile")?;
    let encrypted = profile_file(config, &format!("{profile}.yaml.age"));
    let plain = profile_file(config, &format!("{profile}.yaml"));
    let (text, insecure) = if pyos::exists(&encrypted) {
        let raw = read_text(&encrypted, false)?;
        (clash::universal_newlines(secret::decrypt_text(&raw)?), false)
    } else if pyos::exists(&plain) {
        (read_text(&plain, false)?, true)
    } else {
        return Err(Fail::Error(format!("profile {profile} 尚未导入：{encrypted}")));
    };
    let data = yaml_load(&text, &format!("profile {profile} 的 YAML 无效："))?;
    if !data.is_object() {
        return Err(Fail::Error(format!("profile {profile} 应为完整 Clash 配置")));
    }
    Ok((data, insecure))
}

pub(crate) fn validate_base_profile(data: &Map<String, Value>) -> R<()> {
    if !data.get("dns").is_some_and(Value::is_object) {
        return Err(Fail::Error("订阅 profile 缺少有效的 dns 配置".into()));
    }
    if data.get("rules").is_some_and(|v| !v.is_array()) {
        return Err(Fail::Error("订阅 profile 的 rules 应为数组".into()));
    }
    if data.get("proxies").is_some_and(|v| !v.is_array()) {
        return Err(Fail::Error("订阅 profile 的 proxies 应为数组".into()));
    }
    Ok(())
}

pub(crate) fn managed_hosts(config: &ClashSettings) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    for net in config.networks.iter().filter(|n| n.kind == "app_connector") {
        for root in &net.domains {
            if !roots.contains(root) {
                roots.push(root.clone());
            }
        }
    }
    roots
}

pub(crate) fn managed_rules(config: &ClashSettings) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();
    let mut push = |rule: String| {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    };
    for network in &config.networks {
        if network.kind == "direct" {
            for pattern in &network.patterns {
                push(format!("DOMAIN-WILDCARD,{pattern},DIRECT"));
            }
        }
        if network.kind == "app_connector" {
            for domain in &network.domains {
                push(format!("DOMAIN-SUFFIX,{domain},DIRECT"));
            }
        }
        if network.kind == "tailnet" || network.kind == "tailnet_subnet" {
            for cidr in &network.cidrs {
                let kind = if cidr.contains(':') { "IP-CIDR6" } else { "IP-CIDR" };
                push(format!("{kind},{cidr},DIRECT,no-resolve"));
            }
        }
    }
    rules
}

pub(crate) fn managed_filters(config: &ClashSettings) -> Vec<String> {
    let mut filters = vec!["+.hf".to_string()];
    for network in config.networks.iter().filter(|n| n.kind == "app_connector") {
        for domain in &network.domains {
            let item = format!("+.{domain}");
            if !filters.contains(&item) {
                filters.push(item);
            }
        }
    }
    filters
}

fn object_mut<'a>(map: &'a mut Map<String, Value>, key: &str, error: &str) -> R<&'a mut Map<String, Value>> {
    if !map.contains_key(key) {
        map.insert(key.into(), Value::Object(Map::new()));
    }
    map.get_mut(key).and_then(Value::as_object_mut).ok_or_else(|| Fail::Error(error.into()))
}

/// 把稳定覆盖层合并到订阅快照。
pub(crate) fn render(base: &Value, config: &ClashSettings) -> R<Value> {
    let mut result = base.clone();
    let root = result.as_object_mut().ok_or_else(|| Fail::Error("当前 Clash 配置不是完整配置表".into()))?;
    {
        let dns = object_mut(root, "dns", "profile.dns 应为配置表")?;
        dns.insert("use-hosts".into(), Value::Bool(true));
        let current = dns.get("fake-ip-filter").cloned().unwrap_or(Value::Array(vec![]));
        let Value::Array(current) = current else { return Err(Fail::Error("profile.dns.fake-ip-filter 应为数组".into())) };
        let merged = dedupe([current, strs(&managed_filters(config))].concat());
        dns.insert("fake-ip-filter".into(), Value::Array(merged));
    }
    let hosts = root.get("hosts").cloned().unwrap_or(Value::Object(Map::new()));
    let Value::Object(hosts) = hosts else { return Err(Fail::Error("profile.hosts 应为配置表".into())) };
    let roots = managed_hosts(config);
    let kept: Map<String, Value> = hosts.into_iter().filter(|(name, _)| !roots.iter().any(|r| matches_domain(name, r))).collect();
    root.insert("hosts".into(), Value::Object(kept));

    let rules = root.get("rules").cloned().unwrap_or(Value::Array(vec![]));
    let Value::Array(rules) = rules else { return Err(Fail::Error("profile.rules 应为数组".into())) };
    let additions = managed_rules(config);
    let mut merged = strs(&additions);
    merged.extend(rules.iter().map(pyos::py_str).filter(|r| !additions.contains(r)).map(Value::String));
    root.insert("rules".into(), Value::Array(dedupe(merged)));

    let excluded: Vec<String> = config.networks.iter().filter(|n| n.bypass_tun).flat_map(|n| n.cidrs.clone()).collect();
    if !excluded.is_empty() {
        let tun = object_mut(root, "tun", "profile.tun 应为配置表")?;
        let existing = tun.get("route-exclude-address").cloned().unwrap_or(Value::Array(vec![]));
        let Value::Array(existing) = existing else { return Err(Fail::Error("profile.tun.route-exclude-address 应为数组".into())) };
        tun.insert("route-exclude-address".into(), Value::Array(dedupe([existing, strs(&excluded)].concat())));
    }
    let dns = root.get_mut("dns").and_then(Value::as_object_mut).expect("dns");
    let policy = object_mut(dns, "nameserver-policy", "profile.dns.nameserver-policy 应为配置表")?;
    for network in &config.networks {
        if network.kind != "app_connector" || network.nameserver.is_empty() {
            continue;
        }
        for domain in &network.domains {
            policy.insert(format!("+.{domain}"), Value::String(network.nameserver.clone()));
        }
    }
    Ok(result)
}

/// 解析 fake-ip-range：字符串按网段文本，整数按地址。
fn fake_network(value: &Value) -> Option<pyip::Net> {
    match value {
        Value::String(s) => pyip::network(s),
        Value::Number(n) if !n.is_f64() => {
            let v = n.as_u64()?;
            if v <= u32::MAX as u64 {
                Some(pyip::Net { v6: false, addr: v as u128, prefix: 32 })
            } else {
                Some(pyip::Net { v6: true, addr: v as u128, prefix: 128 })
            }
        }
        _ => None,
    }
}

/// 覆盖层结构、fake-IP 安全条件和地址冲突。
pub(crate) fn static_verify(data: &Value, config: &ClashSettings) -> R<Report> {
    let mut report = Report::new();
    let dns = data.get("dns").and_then(Value::as_object);
    report.add(dns.is_some(), "DNS 配置存在");
    let Some(dns) = dns else { return Ok(report) };
    let mode = dns.get("fake-ip-filter-mode").cloned().unwrap_or(Value::String("blacklist".into()));
    report.add(mode == Value::String("blacklist".into()), "fake-IP 使用 blacklist 模式");
    let filters: Vec<String> = match dns.get("fake-ip-filter") {
        Some(v) => py_iter(v)?.iter().filter_map(|i| i.as_str().map(String::from)).collect(),
        None => vec![],
    };
    for pattern in managed_filters(config) {
        report.add(filters.contains(&pattern), &format!("fake-IP 例外 {pattern}"));
    }
    let empty = Map::new();
    let hosts = data.get("hosts").and_then(Value::as_object).unwrap_or(&empty);
    // 按配置顺序核对。
    let roots = managed_hosts(config);
    for root in &roots {
        let conflicts = hosts.keys().any(|name| matches_domain(name, root));
        report.add(!conflicts, &format!("内网域名不再写入静态 hosts：{root}"));
    }
    let rules: Vec<String> = match data.get("rules") {
        Some(Value::Array(items)) => items.iter().map(pyos::py_str).collect(),
        _ => vec![],
    };
    let expected = managed_rules(config);
    report.add(rules.len() >= expected.len() && rules[..expected.len()] == expected[..], "舰队放行规则位于订阅规则之前");
    let tun = data.get("tun").and_then(Value::as_object).unwrap_or(&empty);
    let excluded: Vec<String> = match tun.get("route-exclude-address") {
        Some(v) => py_iter(v)?.iter().map(pyos::py_str).collect(),
        None => vec![],
    };
    for network in config.networks.iter().filter(|n| n.bypass_tun) {
        for cidr in &network.cidrs {
            report.add(excluded.contains(cidr), &format!("TUN 排除 {cidr}"));
        }
    }
    let fake_range = dns.get("fake-ip-range").cloned().unwrap_or(Value::String("198.18.0.1/16".into()));
    match fake_network(&fake_range) {
        Some(fake) => {
            for network in &config.networks {
                for cidr in &network.cidrs {
                    let net = pyip::network(cidr).ok_or_else(|| Fail::Error(format!("无效网段 {cidr}")))?;
                    report.add(!net.overlaps(&fake), &format!("受管网段 {cidr} 不与 fake-IP 重叠"));
                }
            }
        }
        None => report.add(false, "fake-ip-range 无效"),
    }
    Ok(report)
}

pub(crate) fn load_candidate(device: &ClashDevice, config: &ClashSettings) -> R<(Value, bool)> {
    let (base, insecure) = if !device.profile.is_empty() {
        load_profile(config, &device.profile)?
    } else {
        let path = path_of(device, "config_file");
        let text = read_text(&path, device.service_mode)?;
        (yaml_load(&text, "当前 Clash 配置的 YAML 无效：")?, false)
    };
    if !base.is_object() {
        return Err(Fail::Error("当前 Clash 配置不是完整配置表".into()));
    }
    Ok((render(&base, config)?, insecure))
}

fn path_of(device: &ClashDevice, key: &str) -> String {
    clash::adapter_paths(device).into_iter().find(|(k, _)| *k == key).map(|(_, v)| v).unwrap_or_default()
}

fn excerpt(value: &Value, config: &ClashSettings) -> R<Vec<String>> {
    let empty = Value::Object(Map::new());
    let dns = value.get("dns").filter(|v| v.is_object()).unwrap_or(&empty);
    let tun = value.get("tun").filter(|v| v.is_object()).unwrap_or(&empty);
    let filters = match dns.get("fake-ip-filter") {
        Some(v) => py_iter(v)?,
        None => vec![],
    };
    let mut hosts: Vec<String> = match value.get("hosts").filter(|v| truthy(v)) {
        Some(v) => py_iter(v)?.iter().map(pyos::py_str).collect(),
        None => vec![],
    };
    hosts.sort();
    let excluded = match tun.get("route-exclude-address") {
        Some(v) => py_iter(v)?,
        None => vec![],
    };
    let join = |items: &[Value], sep: &str| items.iter().map(pyos::py_str).collect::<Vec<_>>().join(sep);
    Ok(vec![
        format!("fake-ip-filter: {}", join(&filters, ", ")),
        format!("hosts: {}", hosts.join(", ")),
        format!("rules: {}", managed_rules(config).join(" | ")),
        format!("tun 排除: {}", join(&excluded, ", ")),
    ])
}

/// difflib.unified_diff(before, after, '当前', '候选', lineterm='')：四行摘要的前缀各不相同，
/// 只会逐行对应，相同的行是上下文，不同的连续行合成一段 replace。
fn unified_diff(before: &[String], after: &[String]) -> Vec<String> {
    if before == after {
        return vec![];
    }
    let n = before.len();
    let mut out = vec!["--- 当前".to_string(), "+++ 候选".to_string(), format!("@@ -1,{n} +1,{n} @@")];
    let mut i = 0;
    while i < n {
        if before[i] == after[i] {
            out.push(format!(" {}", before[i]));
            i += 1;
            continue;
        }
        let start = i;
        while i < n && before[i] != after[i] {
            i += 1;
        }
        out.extend(before[start..i].iter().map(|l| format!("-{l}")));
        out.extend(after[start..i].iter().map(|l| format!("+{l}")));
    }
    out
}

// ---- 子命令 ----

fn device<'a>(config: &'a ClashSettings, name: &str) -> R<&'a ClashDevice> {
    config.device(name).ok_or_else(|| Fail::Error(format!("没有登记 Clash 设备 {name}")))
}

fn preview(config: &ClashSettings, name: &str) -> R<String> {
    let device = device(config, name)?;
    let (candidate, insecure) = load_candidate(device, config)?;
    let report = static_verify(&candidate, config)?;
    let mut rows = vec![
        format!("设备 {name}"),
        format!("apapter {}", device.adapter),
        format!("模式 {}", device.mode),
        format!("profile {}", if device.profile.is_empty() { "当前客户端配置" } else { &device.profile }),
        format!("候选 SHA256 {}", clash::digest(&candidate)),
        if insecure { "profile 来源 明文（仅迁移）".into() } else { "profile 来源 age 密文".into() },
    ];
    rows.extend(report.lines);
    let current_path = path_of(device, "config_file");
    let exists = clash::exists_312(&current_path).map_err(|_| Fail::Fatal(format!("无法检查 {current_path} 是否存在")))?;
    if device.profile.is_empty() && exists {
        let text = read_text(&current_path, false)?;
        // 只取受管字段做比较，别名共用对象不影响结果。
        let current = yaml_load::load_shared(&text).map_err(|e| yaml_fail(e, "当前 Clash 配置的 YAML 无效："))?;
        if !current.is_object() {
            return Err(Fail::Error(format!("'{}' object has no attribute 'get'", py_type(&current))));
        }
        rows.extend(unified_diff(&excerpt(&current, config)?, &excerpt(&candidate, config)?));
    }
    Ok(rows.join("\n"))
}

fn verify_static(config: &ClashSettings, name: &str) -> R<(Report, Value)> {
    let device = device(config, name)?;
    let (candidate, insecure) = load_candidate(device, config)?;
    let mut report = static_verify(&candidate, config)?;
    if insecure {
        report.add(false, "profile 仍是明文，请用 hb clash import 转为 age 密文");
    }
    let data = clash::tailscale_status();
    let mut resources = Report::new();
    for (name, row) in clash::network_status(config, &data) {
        let detail = row.get("detail").map(pyos::py_str).unwrap_or_default();
        resources.add(row.get("online").is_some_and(truthy), &format!("{name}：{detail}"));
    }
    report.extend(resources);
    Ok((report, candidate))
}

/// 只写入加密 profile（先写成 YAML，再用 age 加密）。
pub(crate) fn save_profile(config: &ClashSettings, profile: &str, data: &Value) -> R<String> {
    let text = yaml_dump::safe_dump(data, 80);
    let encrypted = secret::encrypt_text(&text, &secret::recipients()?)?;
    check_name(profile, "profile")?;
    let path = profile_file(config, &format!("{profile}.yaml.age"));
    let parent = pyos::dirname(&path);
    fs::create_dir_all(&parent).map_err(|e| util::os_error(&e, Some(Path::new(&parent))))?;
    util::atomic_write(Path::new(&path), encrypted.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
    Ok(path)
}

fn import(config: &ClashSettings, profile: &str, source: &str) -> R<String> {
    let path = pyos::pure_path(&pyos::expanduser(source));
    let bytes = fs::read(&path).map_err(|e| Fail::Error(format!("无法读取 profile 源文件：{}", util::os_error(&e, Some(Path::new(&path))))))?;
    // 内容不是 UTF-8 时报错。
    let text = clash::universal_newlines(String::from_utf8(bytes).map_err(|e| Fail::Fatal(yaml_load::utf8_error_text(e.as_bytes())))?);
    let data = yaml_load(&text, "无法读取 profile 源文件：")?;
    let Value::Object(map) = &data else { return Err(Fail::Error("profile 源文件应为完整 Clash 配置".into())) };
    validate_base_profile(map)?;
    let path = save_profile(config, profile, &data)?;
    Ok(format!("已导入加密 profile：{path}"))
}

/// urlsplit 的 hostname/username/password 检查：只接受无内嵌凭据的 HTTPS 地址。
fn check_https(url: &str) -> R<()> {
    // 只支持 ASCII 地址。
    if !url.is_ascii() {
        return Err(Fail::Fatal("订阅地址含非 ASCII 字符，无法下载".into()));
    }
    let parts = crate::pyurl::urlsplit(url).map_err(|e| Fail::Fatal(format!("订阅地址无效：{e}")))?;
    let (userinfo, hostinfo) = match parts.netloc.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, parts.netloc.as_str()),
    };
    let hostname = match hostinfo.split_once('[') {
        Some((_, b)) => b.split(']').next().unwrap_or(""),
        None => hostinfo.split(':').next().unwrap_or(""),
    };
    let (user, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((a, b)) => (a, b),
            None => (u, ""),
        },
        None => ("", ""),
    };
    if parts.scheme != "https" || hostname.is_empty() || !user.is_empty() || !password.is_empty() {
        return Err(Fail::Error("订阅地址必须是无内嵌凭据的 HTTPS 地址".into()));
    }
    if userinfo.is_some() {
        // 形如 https://@host 的空用户信息：直接拒绝。
        return Err(Fail::Fatal("订阅地址必须是无内嵌凭据的 HTTPS 地址（含空的用户信息）".into()));
    }
    Ok(())
}

/// pyhttp 无法处理的情形（带凭据或非 HTTP 的代理、无法识别的响应等）的说明。
pub(crate) const DOWNLOAD_UNSUPPORTED: &str = "订阅下载遇到本程序无法处理的情形（带凭据或非 HTTP 的代理、无法识别的 HTTP 响应等），未做任何改动";

/// HTTPS 下载私密订阅，错误只报异常类型名；
/// 返回正文与响应头。结果无法处理时报 DOWNLOAD_UNSUPPORTED。
pub(crate) fn download(url: &str, user_agent: &str, limit: usize) -> R<(Vec<u8>, crate::pyhttp::Response)> {
    use crate::pyhttp::{Error, Request, urlopen};
    check_https(url)?;
    let fail = |e: Error| match e {
        Error::Unsupported => Fail::Fatal(DOWNLOAD_UNSUPPORTED.into()),
        e => Fail::Error(format!("订阅下载失败：{}", e.type_name())),
    };
    let mut response = urlopen(&Request::get(url, &[("User-Agent", user_agent)], 30.0)).map_err(fail)?;
    let scheme = crate::pyurl::urlsplit(&response.url).map_err(|e| Fail::Fatal(format!("订阅重定向到了无效地址：{e}")))?.scheme;
    if scheme != "https" {
        return Err(Fail::Error("订阅重定向到了非 HTTPS 地址".into()));
    }
    let data = response.read(limit + 1).map_err(fail)?;
    if data.len() > limit {
        return Err(Fail::Error("订阅超过 8 MiB 上限".into()));
    }
    Ok((data, response))
}

/// 解析 YAML 字节（按 BOM 选 UTF-16 或 UTF-8）；wrap 同 yaml_load。
pub(crate) fn yaml_load_bytes(data: &[u8], wrap: &str) -> R<Value> {
    yaml_load::load_bytes(data).map_err(|e| yaml_fail(e, wrap))
}

const MAX_SUBSCRIPTION: usize = 8 * 1024 * 1024;

/// 下载订阅、校验并生成加密快照（不自动应用）。
fn refresh(config: &ClashSettings, target: &str) -> R<Out> {
    let Some(sub) = config.subscriptions.iter().find(|s| s.name == target || s.profile == target) else {
        return Ok(Out { code: 2, stdout: String::new(), stderr: format!("没有登记订阅或 profile {target}") });
    };
    // 同名订阅优先于按 profile 匹配。
    let sub = config.subscriptions.iter().find(|s| s.name == target).unwrap_or(sub);
    let secrets = secret::load_secrets()?;
    let url = match secrets.get(&sub.secret) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        // 机密必须是字符串。
        Some(v) if truthy(v) => return Err(Fail::Fatal(format!("订阅机密 {} 不是字符串", sub.secret))),
        _ => return Err(Fail::Error(format!("缺少订阅机密 {}：hb secret set {}", sub.secret, sub.secret))),
    };
    let (raw, _) = download(&url, "herdr-bevy/clash", MAX_SUBSCRIPTION)?;
    let base = yaml_load_bytes(&raw, "订阅 YAML 无效：")?;
    let Value::Object(map) = &base else { return Err(Fail::Error("订阅内容应为完整的 Clash 配置".into())) };
    validate_base_profile(map)?;
    let candidate = render(&base, config)?;
    let report = static_verify(&candidate, config)?;
    if !report.ok {
        return Err(Fail::Error(report.message()));
    }
    let path = save_profile(config, &sub.profile, &base)?;
    let digest = clash::digest(&candidate);
    let record = serde_json::json!({
        "profile": sub.profile,
        "subscription": sub.name,
        "refreshed_at": pyos::now(),
        "digest": digest,
        "path": path,
    });
    let file = clash::clash_state(&format!("subscriptions/{}.json", sub.name));
    let text = crate::pyjson::dumps_indent(&record, 2) + "\n";
    util::atomic_write(&file, text.as_bytes(), 0o600).map_err(|e| Fail::Error(util::os_error(&e, None)))?;
    let short: String = digest.chars().take(12).collect();
    Ok(out(0, format!("已刷新 {} → profile {} · {short}", sub.name, sub.profile)))
}

fn parser(action: &str) -> Parser {
    let (prog, args) = match action {
        "import" => ("hb clash import", vec![Arg::positional("target", "").metavar("profile"), Arg::positional("source", "").metavar("配置文件")]),
        "refresh" => ("hb clash refresh", vec![Arg::positional("target", "").metavar("订阅或 profile")]),
        "preview" => ("hb clash preview", vec![Arg::positional("target", "").metavar("设备")]),
        _ => (
            "hb clash verify",
            vec![
                Arg::positional("target", "").metavar("设备"),
                Arg::flag(&["--static"], "static", "只做静态与资源检查，不启动临时内核"),
                Arg::flag(&["--live"], "live", "额外执行登记的业务探针"),
            ],
        ),
    };
    Parser { prog, description: "", args }
}

/// 显示别名换成登记名，不在舰队中的设备原样返回。
pub(crate) fn device_name(fleet: &Fleet, name: &str) -> String {
    fleet.host_by_name(name).map(|h| h.name.clone()).unwrap_or_else(|| name.to_string())
}

/// 执行结果：退出码、标准输出与标准错误（全部算完再输出）。
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn out(code: i32, stdout: String) -> Out {
    Out { code, stdout, stderr: String::new() }
}

fn run(action: &str, m: &Matches, fleet: &Fleet, config: &ClashSettings) -> R<Out> {
    let target = m.value("target").unwrap_or("").to_string();
    match action {
        "refresh" => refresh(config, &target),
        "import" => Ok(out(0, import(config, &device_name(fleet, &target), m.value("source").unwrap_or(""))?)),
        "preview" => Ok(out(0, preview(config, &device_name(fleet, &target))?)),
        _ => {
            let name = device_name(fleet, &target);
            let (mut report, candidate) = verify_static(config, &name)?;
            if !m.flag("static") {
                report.extend(crate::clash_live::isolated_verify(device(config, &name)?, &candidate)?);
            }
            if m.flag("live") {
                crate::clash_live::live_checks(device(config, &name)?, config, fleet, &mut report)?;
            }
            Ok(out(if report.ok { 0 } else { 1 }, report.message()))
        }
    }
}

/// 处理 import、refresh、preview、verify；args 是动作之后的参数。
pub fn main(action: &str, args: &[OsString]) -> i32 {
    let m = match parser(action).parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let loaded = clash::load().map_err(Fail::Fatal);
    match loaded.and_then(|(fleet, config)| run(action, &m, &fleet, &config)) {
        Ok(result) => {
            config::release_warnings(true);
            if !result.stderr.is_empty() {
                eprintln!("{}", result.stderr);
            }
            if result.code != 2 || !result.stdout.is_empty() {
                println!("{}", result.stdout);
            }
            result.code
        }
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {}", e.text());
            1
        }
    }
}
