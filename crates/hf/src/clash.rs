//! `hb clash`：Clash 网络配置。
//!
//! 本文件：[clash] 段的解析与校验（供 config.rs 打印“hb：忽略 clash: …”与 hb role 核对）、
//! `hb clash`/`hb clash status` 的帮助与用法错误、`status`（含 `--json`、`--check`）；
//! import、preview、verify、refresh 在 clash_ops.rs，compose、publish 在 clash_compose.rs，inspect、apply、rollback、scene
//! 在 clash_live.rs，gateways 在 tailnet_gateway.rs。YAML 按 yaml_load.rs 读取。
//! [clash] 无效、YAML 读出本程序值模型之外的结果时
//! 输出 `hb: 说明` 并退出 1；子命令前出现的选项按 argparse 由顶层汇总报错（args.rs 的 split_subcommand）。

#![allow(dead_code)] // 设置模型的部分字段只在部分子命令中使用。

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Fleet, truthy};
use crate::{fleetgit, hc, paths, pyip, pyjson, pyos, util, yaml_load};

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$").unwrap());
static DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)*[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)$").unwrap()
});
static SECRET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").unwrap());
static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9@_.-]{0,127}$").unwrap());
static WILDCARD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-z0-9*?-]+(?:\.[a-z0-9*?-]+)+)$").unwrap());
const TAILNET_V4: &str = "100.64.0.0/10";
const TAILNET_V6: &str = "fd7a:115c:a1e0::/48";

#[derive(Clone, Debug)]
pub struct ClashDevice {
    pub name: String,
    pub adapter: String,
    pub mode: String,
    pub profile: String,
    pub auto: bool,
    pub guard: bool,
    pub config_file: String,
    pub profiles_file: String,
    pub runtime_file: String,
    pub controller_socket: String,
    pub controller: String,
    pub secret: String,
    pub core: String,
    pub service_mode: bool,
    pub process_mode: String,
    pub process_unit: String,
    pub selector: String,
    pub home_option: String,
    pub office_option: String,
    pub office_ssids: Vec<String>,
    pub office_dns_suffixes: Vec<String>,
    pub office_gateways: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ClashSubscription {
    pub name: String,
    pub profile: String,
    pub secret: String,
    pub interval_hours: i64,
}

#[derive(Clone, Debug)]
pub struct ClashNetwork {
    pub name: String,
    pub kind: String,
    pub domains: Vec<String>,
    pub cidrs: Vec<String>,
    pub patterns: Vec<String>,
    pub provider_id: String,
    pub provider_name: String,
    pub nameserver: String,
    pub bypass_tun: bool,
}

#[derive(Clone, Debug)]
pub struct ClashProbe {
    pub name: String,
    pub network: String,
    pub kind: String,
    pub target: String,
    pub port: i64,
    pub timeout: f64,
}

#[derive(Clone, Debug)]
pub struct ClashSettings {
    pub enabled: bool,
    pub profiles_dir: String,
    pub devices: Vec<ClashDevice>,
    pub subscriptions: Vec<ClashSubscription>,
    pub networks: Vec<ClashNetwork>,
    pub probes: Vec<ClashProbe>,
}

impl Default for ClashSettings {
    fn default() -> Self {
        ClashSettings {
            enabled: false,
            profiles_dir: "clash/profiles".into(),
            devices: vec![],
            subscriptions: vec![],
            networks: vec![],
            probes: vec![],
        }
    }
}

impl ClashDevice {
    /// ClashDevice(name)：全部取默认值。
    pub fn named(name: &str) -> ClashDevice {
        ClashDevice {
            name: name.into(),
            adapter: "clash-verge".into(),
            mode: "read_only".into(),
            profile: String::new(),
            auto: false,
            guard: false,
            config_file: String::new(),
            profiles_file: String::new(),
            runtime_file: String::new(),
            controller_socket: String::new(),
            controller: String::new(),
            secret: String::new(),
            core: String::new(),
            service_mode: false,
            process_mode: "api".into(),
            process_unit: String::new(),
            selector: String::new(),
            home_option: "home".into(),
            office_option: "office".into(),
            office_ssids: vec![],
            office_dns_suffixes: vec![],
            office_gateways: vec![],
        }
    }
}

impl ClashSettings {
    pub fn device(&self, name: &str) -> Option<&ClashDevice> {
        self.devices.iter().find(|d| d.name == name)
    }
}

type Table = Map<String, Value>;

fn reject_unknown(table: &Table, allowed: &[&str], place: &str) -> Result<(), String> {
    let mut unknown: Vec<&String> = table.keys().filter(|k| !allowed.contains(&k.as_str())).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort();
    Err(format!("{place} 存在未知字段 {}", unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")))
}

fn name(value: Option<&Value>, place: &str) -> Result<String, String> {
    match value {
        Some(Value::String(s)) if NAME.is_match(s) => Ok(s.clone()),
        _ => Err(format!("{place} 应为 1-64 位字母、数字、点、下划线或连字符")),
    }
}

/// 非空（empty 时可空）且不含控制字符的字符串，返回去掉首尾空白的结果。
fn string(value: Option<&Value>, place: &str, empty: bool) -> Result<String, String> {
    match value {
        Some(Value::String(s)) if (empty || !s.trim().is_empty()) && !s.chars().any(|c| (c as u32) < 32) => Ok(s.trim().to_string()),
        _ => Err(format!("{place} 应为有效的非空字符串")),
    }
}

fn strings(value: Option<&Value>, place: &str) -> Result<Vec<String>, String> {
    let items = match value {
        None => return Ok(vec![]),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("{place} 应为字符串数组")),
    };
    let mut rows: Vec<String> = Vec::new();
    for item in items {
        let text = string(Some(item), place, false)?;
        if !rows.contains(&text) {
            rows.push(text);
        }
    }
    Ok(rows)
}

fn path(value: Option<&Value>, place: &str) -> Result<String, String> {
    let text = match value {
        None => return Ok(String::new()),
        Some(Value::String(s)) if s.is_empty() => return Ok(String::new()),
        other => string(other, place, true)?,
    };
    if text.is_empty() {
        return Ok(text);
    }
    if !(text.starts_with('/') || text.starts_with("~/")) || pyos::basename(&pyos::pure_path(&text)).is_empty() {
        return Err(format!("{place} 应为绝对路径或以 ~/ 开头"));
    }
    Ok(text)
}

fn port(value: Option<&Value>, place: &str) -> Result<i64, String> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(0),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => return Ok(0),
        _ => {}
    }
    match value.and_then(Value::as_i64) {
        Some(p) if value.is_some_and(Value::is_i64) && (1..=65535).contains(&p) => Ok(p),
        _ => Err(format!("{place} 应为 1-65535 的整数")),
    }
}

pub(crate) fn casefold(text: &str) -> String {
    text.to_lowercase().replace('ß', "ss")
}

fn domain(value: &str) -> Result<String, String> {
    let root = casefold(value.trim());
    let root = root.trim_end_matches('.');
    let root = root.strip_prefix("*.").or_else(|| root.strip_prefix('.')).or_else(|| root.strip_prefix("+.")).unwrap_or(root);
    if !DOMAIN.is_match(root) {
        return Err(format!("域名无效：{value}"));
    }
    Ok(root.to_string())
}

fn cidr(value: &str) -> Result<String, String> {
    pyip::network(value).map(|n| n.text()).ok_or_else(|| format!("网段无效：{value}"))
}

fn wildcard(value: &str) -> Result<String, String> {
    let pattern = casefold(value.trim());
    let pattern = pattern.trim_end_matches('.');
    if !WILDCARD.is_match(pattern) || !pattern.contains('.') {
        return Err(format!("通配域名无效：{value}"));
    }
    Ok(pattern.to_string())
}

fn boolean(raw: &Table, key: &str, default: bool) -> Option<bool> {
    match raw.get(key) {
        None => Some(default),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => None,
    }
}

fn parse_device(dev: &str, raw: &Value) -> Result<ClashDevice, String> {
    let Some(raw) = raw.as_object() else { return Err(format!("devices.{dev} 应为配置表")) };
    let place = format!("devices.{dev}");
    reject_unknown(
        raw,
        &[
            "adapter", "mode", "profile", "auto", "guard", "config_file", "profiles_file", "runtime_file", "controller_socket", "controller",
            "secret", "core", "service_mode", "selector", "process_mode", "process_unit", "home_option", "office_option", "office_ssids",
            "office_dns_suffixes", "office_gateways",
        ],
        &place,
    )?;
    let default_text = |key: &str, default: &str| raw.get(key).cloned().unwrap_or(Value::String(default.into()));
    let adapter = string(Some(&default_text("adapter", "clash-verge")), &format!("{place}.adapter"), false)?;
    if adapter != "clash-verge" && adapter != "unsupported" {
        return Err(format!("{place}.adapter 首版只支持 clash-verge 或 unsupported"));
    }
    let mode = match raw.get("mode") {
        None => "read_only".to_string(),
        Some(Value::String(s)) if s == "managed" || s == "read_only" => s.clone(),
        Some(_) => return Err(format!("{place}.mode 应为 managed 或 read_only")),
    };
    let guard = boolean(raw, "guard", false).ok_or_else(|| format!("{place}.guard 应为布尔值"))?;
    let (Some(auto), Some(service_mode)) = (boolean(raw, "auto", false), boolean(raw, "service_mode", false)) else {
        return Err(format!("{place}.auto 与 service_mode 应为布尔值"));
    };
    let process_mode = match raw.get("process_mode") {
        None => (if service_mode { "systemd-system" } else { "api" }).to_string(),
        Some(Value::String(s)) if ["api", "systemd-user", "systemd-system"].contains(&s.as_str()) => s.clone(),
        Some(_) => return Err(format!("{place}.process_mode 应为 api、systemd-user 或 systemd-system")),
    };
    let mut process_unit = string(Some(&default_text("process_unit", "")), &format!("{place}.process_unit"), true)?;
    if process_mode != "api" && process_unit.is_empty() {
        process_unit = (if process_mode == "systemd-system" { "clash-verge-service.service" } else { "clash-verge.service" }).into();
    }
    if !process_unit.is_empty() && !UNIT.is_match(&process_unit) {
        return Err(format!("{place}.process_unit 不是有效的 systemd 单元名"));
    }
    let profile = if raw.get("profile").is_some_and(truthy) { name(raw.get("profile"), &format!("{place}.profile"))? } else { String::new() };
    let selector = if raw.get("selector").is_some_and(truthy) { name(raw.get("selector"), &format!("{place}.selector"))? } else { String::new() };
    let suffixes = strings(raw.get("office_dns_suffixes"), &format!("{place}.office_dns_suffixes"))?
        .iter()
        .map(|s| domain(s))
        .collect::<Result<Vec<_>, _>>()?;
    let config_file = path(raw.get("config_file"), &format!("{place}.config_file"))?;
    let profiles_file = path(raw.get("profiles_file"), &format!("{place}.profiles_file"))?;
    let runtime_file = path(raw.get("runtime_file"), &format!("{place}.runtime_file"))?;
    let controller_socket = path(raw.get("controller_socket"), &format!("{place}.controller_socket"))?;
    let controller = string(Some(&default_text("controller", "")), &format!("{place}.controller"), true)?;
    let secret = string(Some(&default_text("secret", "")), &format!("{place}.secret"), true)?;
    let core = path(raw.get("core"), &format!("{place}.core"))?;
    let home_option = string(Some(&default_text("home_option", "home")), &format!("{place}.home_option"), false)?;
    let office_option = string(Some(&default_text("office_option", "office")), &format!("{place}.office_option"), false)?;
    let office_ssids = strings(raw.get("office_ssids"), &format!("{place}.office_ssids"))?;
    let office_gateways = strings(raw.get("office_gateways"), &format!("{place}.office_gateways"))?;
    Ok(ClashDevice {
        name: dev.to_string(),
        adapter,
        mode,
        profile,
        auto,
        guard,
        config_file,
        profiles_file,
        runtime_file,
        controller_socket,
        controller,
        secret,
        core,
        service_mode,
        process_mode,
        process_unit,
        selector,
        home_option,
        office_option,
        office_ssids,
        office_dns_suffixes: suffixes,
        office_gateways,
    })
}

fn parse_subscription(sub: &str, raw: &Value) -> Result<ClashSubscription, String> {
    let Some(raw) = raw.as_object() else { return Err(format!("subscriptions.{sub} 应为配置表")) };
    reject_unknown(raw, &["profile", "secret", "interval_hours"], &format!("subscriptions.{sub}"))?;
    let interval = match raw.get("interval_hours") {
        None => 24,
        Some(v) if v.is_i64() && (1..=720).contains(&v.as_i64().unwrap()) => v.as_i64().unwrap(),
        Some(_) => return Err(format!("subscriptions.{sub}.interval_hours 应为 1-720 的整数")),
    };
    let secret = string(raw.get("secret"), &format!("subscriptions.{sub}.secret"), false)?;
    if !SECRET.is_match(&secret) {
        return Err(format!("subscriptions.{sub}.secret 不是有效的机密名称"));
    }
    let profile = name(raw.get("profile"), &format!("subscriptions.{sub}.profile"))?;
    Ok(ClashSubscription { name: sub.to_string(), profile, secret, interval_hours: interval })
}

pub fn parse_network(net: &str, raw: &Value) -> Result<ClashNetwork, String> {
    let Some(raw) = raw.as_object() else { return Err(format!("networks.{net} 应为配置表")) };
    let place = format!("networks.{net}");
    reject_unknown(raw, &["type", "domains", "cidrs", "patterns", "provider_id", "provider_name", "nameserver", "bypass_tun"], &place)?;
    let kind = match raw.get("type") {
        Some(Value::String(s)) if ["app_connector", "tailnet", "tailnet_subnet", "direct"].contains(&s.as_str()) => s.clone(),
        _ => return Err(format!("{place}.type 应为 app_connector、tailnet、tailnet_subnet 或 direct")),
    };
    let domains = strings(raw.get("domains"), &format!("{place}.domains"))?.iter().map(|s| domain(s)).collect::<Result<Vec<_>, _>>()?;
    let mut cidrs = strings(raw.get("cidrs"), &format!("{place}.cidrs"))?.iter().map(|s| cidr(s)).collect::<Result<Vec<_>, _>>()?;
    let patterns = strings(raw.get("patterns"), &format!("{place}.patterns"))?.iter().map(|s| wildcard(s)).collect::<Result<Vec<_>, _>>()?;
    if !patterns.is_empty() && kind != "direct" {
        return Err(format!("{place}.patterns 只用于 direct 类型"));
    }
    if kind == "direct" && (patterns.is_empty() || !domains.is_empty() || !cidrs.is_empty()) {
        return Err(format!("{place} 的 direct 只接受 patterns，且至少需要一项"));
    }
    if kind == "app_connector" && domains.is_empty() {
        return Err(format!("{place} 的 app_connector 至少需要一个域名"));
    }
    if kind == "tailnet" && cidrs.is_empty() {
        cidrs = vec![TAILNET_V4.into(), TAILNET_V6.into()];
    }
    if kind == "tailnet_subnet" && cidrs.is_empty() {
        return Err(format!("{place} 的 tailnet_subnet 至少需要一个网段"));
    }
    let empty = Value::String(String::new());
    let provider_id = string(Some(raw.get("provider_id").unwrap_or(&empty)), &format!("{place}.provider_id"), true)?;
    let provider_name = string(Some(raw.get("provider_name").unwrap_or(&empty)), &format!("{place}.provider_name"), true)?;
    if (kind == "app_connector" || kind == "tailnet_subnet") && provider_id.is_empty() && provider_name.is_empty() {
        return Err(format!("{place} 需要 provider_id 或 provider_name"));
    }
    let bypass_tun = boolean(raw, "bypass_tun", true).ok_or_else(|| format!("{place}.bypass_tun 应为布尔值"))?;
    let nameserver = string(Some(raw.get("nameserver").unwrap_or(&empty)), &format!("{place}.nameserver"), true)?;
    Ok(ClashNetwork { name: net.to_string(), kind, domains, cidrs, patterns, provider_id, provider_name, nameserver, bypass_tun })
}

/// 检查探针地址的 scheme、主机名、用户名和密码。
fn http_target_ok(url: &str) -> Result<bool, String> {
    let mut rest = url;
    let mut scheme = String::new();
    if let Some(i) = url.find(':') {
        let head = &url[..i];
        let first = head.chars().next();
        if i > 0
            && first.is_some_and(|c| c.is_ascii_alphabetic())
            && head.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            scheme = head.to_lowercase();
            rest = &url[i + 1..];
        }
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        if netloc.contains('[') != netloc.contains(']') {
            return Err("Invalid IPv6 URL".into());
        }
        if netloc.contains('[') {
            let host_port = netloc.rsplit_once('@').map(|(_, h)| h).unwrap_or(netloc);
            match host_port.split_once('[') {
                Some((before, bracketed)) => {
                    if !before.is_empty() {
                        return Err("Invalid IPv6 URL".into());
                    }
                    let (host, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                    if !port.is_empty() && !port.starts_with(':') {
                        return Err("Invalid IPv6 URL".into());
                    }
                    if host.starts_with('v') {
                        static FUTURE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^v[a-fA-F0-9]+\.(?s:.)+$").unwrap());
                        if !FUTURE.is_match(host) {
                            return Err("IPvFuture address is invalid".into());
                        }
                    } else {
                        match pyip::address(host) {
                            None => return Err(format!("{} does not appear to be an IPv4 or IPv6 address", pyos::py_repr(&Value::String(host.into())))),
                            Some((false, _)) => return Err("An IPv4 address cannot be in brackets".into()),
                            _ => {}
                        }
                    }
                }
                None => unreachable!(),
            }
        }
    }
    let has_user = netloc.contains('@');
    let hostinfo = netloc.rsplit_once('@').map(|(_, h)| h).unwrap_or(netloc);
    let hostname = match hostinfo.split_once('[') {
        Some((_, bracketed)) => bracketed.split_once(']').map(|(h, _)| h).unwrap_or(bracketed),
        None => hostinfo.split_once(':').map(|(h, _)| h).unwrap_or(hostinfo),
    };
    Ok((scheme == "http" || scheme == "https") && !hostname.is_empty() && !has_user)
}

fn parse_probe(probe: &str, raw: &Value, networks: &[ClashNetwork]) -> Result<ClashProbe, String> {
    let Some(raw) = raw.as_object() else { return Err(format!("probes.{probe} 应为配置表")) };
    let place = format!("probes.{probe}");
    reject_unknown(raw, &["network", "type", "target", "port", "timeout"], &place)?;
    let network = name(raw.get("network"), &format!("{place}.network"))?;
    if !networks.iter().any(|n| n.name == network) {
        return Err(format!("{place}.network 没有对应的网络资源"));
    }
    let kind = match raw.get("type") {
        Some(Value::String(s)) if ["http", "https", "tcp", "dns"].contains(&s.as_str()) => s.clone(),
        _ => return Err(format!("{place}.type 应为 http、https、tcp 或 dns")),
    };
    let target = string(raw.get("target"), &format!("{place}.target"), false)?;
    if (kind == "http" || kind == "https") && !http_target_ok(&target)? {
        return Err(format!("{place}.target 应为完整的 HTTP(S) 地址"));
    }
    let port = port(raw.get("port"), &format!("{place}.port"))?;
    let timeout = match raw.get("timeout") {
        None => 10.0,
        Some(Value::Bool(b)) => (*b as i64) as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(_) => -1.0,
    };
    if !(timeout > 0.0 && timeout <= 120.0) {
        return Err(format!("{place}.timeout 应为 0-120 秒"));
    }
    Ok(ClashProbe { name: probe.to_string(), network, kind, target, port, timeout })
}

/// 解析并校验 [clash]；整节缺省时返回未启用的默认设置。
pub fn parse_settings(raw: Option<&Value>) -> Result<ClashSettings, String> {
    let Some(raw) = raw else { return Ok(ClashSettings::default()) };
    let Some(raw) = raw.as_object() else { return Err("应为配置表".into()) };
    reject_unknown(raw, &["enabled", "profiles_dir", "devices", "subscriptions", "networks", "probes"], "clash")?;
    let enabled = boolean(raw, "enabled", true).ok_or("enabled 应为布尔值")?;
    let profiles_dir = string(Some(&raw.get("profiles_dir").cloned().unwrap_or(Value::String("clash/profiles".into()))), "clash.profiles_dir", false)?;
    if profiles_dir.starts_with('/') || profiles_dir.split('/').any(|p| p == "..") {
        return Err("clash.profiles_dir 应为配置仓库内的相对目录".into());
    }
    let empty = Value::Object(Map::new());
    let tables: Vec<&Value> = ["devices", "subscriptions", "networks", "probes"].iter().map(|k| raw.get(*k).unwrap_or(&empty)).collect();
    for (label, value) in ["devices", "subscriptions", "networks", "probes"].iter().zip(&tables) {
        if !value.is_object() {
            return Err(format!("{label} 应为配置表"));
        }
    }
    let items = |i: usize| tables[i].as_object().unwrap().iter();
    let devices = items(0).map(|(k, v)| parse_device(k, v)).collect::<Result<Vec<_>, _>>()?;
    let subscriptions = items(1).map(|(k, v)| parse_subscription(k, v)).collect::<Result<Vec<_>, _>>()?;
    let networks = items(2).map(|(k, v)| parse_network(k, v)).collect::<Result<Vec<_>, _>>()?;
    let probes = items(3).map(|(k, v)| parse_probe(k, v, &networks)).collect::<Result<Vec<_>, _>>()?;
    Ok(ClashSettings { enabled, profiles_dir, devices, subscriptions, networks, probes })
}

// ---- 状态 ----

fn state_dir() -> String {
    pyos::pure_path(&paths::state_dir().to_string_lossy())
}

pub(crate) fn clash_state(rest: &str) -> PathBuf {
    PathBuf::from(format!("{}/clash/{rest}", state_dir()))
}

/// 读不到、不是 JSON 或不是对象时为空表。
pub(crate) fn load_json(path: &Path) -> Map<String, Value> {
    fs::read(path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

pub(crate) fn device_state_pub(name: &str) -> Map<String, Value> {
    device_state(name)
}

fn device_state(name: &str) -> Map<String, Value> {
    load_json(&clash_state(&format!("devices/{name}.json")))
}

fn expand(text: &str) -> String {
    pyos::pure_path(&pyos::expanduser(&pyos::pure_path(text)))
}

/// 补全 Clash Verge 的常见路径，显式配置优先。
pub(crate) fn adapter_paths(device: &ClashDevice) -> Vec<(&'static str, String)> {
    let home = pyos::pure_path(&paths::home().to_string_lossy());
    let base = if cfg!(target_os = "macos") {
        format!("{home}/Library/Application Support/io.github.clash-verge-rev.clash-verge-rev")
    } else {
        let data = std::env::var("XDG_DATA_HOME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| format!("{home}/.local/share"));
        pyos::pure_path(&format!("{data}/io.github.clash-verge-rev.clash-verge-rev"))
    };
    let (mut runtime, mut sock, mut core) = (String::new(), String::new(), String::new());
    if cfg!(target_os = "linux") {
        let uid = unsafe { libc::getuid() };
        runtime = format!("/var/lib/clash-verge-service/users/{uid}/runtime/config.yaml");
        sock = format!("/run/clash-verge-service/users/{uid}/verge-mihomo.sock");
        core = "/var/lib/clash-verge-service/cores/verge-mihomo".into();
    }
    let pick = |explicit: &str, fallback: String| if explicit.is_empty() { fallback } else { expand(explicit) };
    vec![
        ("config_file", pick(&device.config_file, format!("{base}/clash-verge.yaml"))),
        ("profiles_file", pick(&device.profiles_file, format!("{base}/profiles.yaml"))),
        ("runtime_file", pick(&device.runtime_file, runtime)),
        ("controller_socket", pick(&device.controller_socket, sock)),
        ("core", pick(&device.core, core)),
    ]
}

pub(crate) fn apply_targets(device: &ClashDevice) -> Vec<(&'static str, String)> {
    let paths = adapter_paths(device);
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    for (label, key) in [("config", "config_file"), ("runtime", "runtime_file")] {
        let path = paths.iter().find(|(k, _)| *k == key).unwrap().1.clone();
        if !path.is_empty() && !rows.iter().any(|(_, p)| *p == path) {
            rows.push((label, path));
        }
    }
    rows
}

/// 路径是否存在：只把 ENOENT、ENOTDIR、EBADF、ELOOP 当作不存在，其余错误返回 Err。
pub(crate) fn exists_312(path: &str) -> Result<bool, ()> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(e) => match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) | Some(libc::EBADF) | Some(libc::ELOOP) => Ok(false),
            _ => Err(()),
        },
    }
}

/// 文本模式读取的通用换行：\r\n 与单独的 \r 都换成 \n。
pub(crate) fn universal_newlines(text: String) -> String {
    if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n") } else { text }
}

pub(crate) fn read_text(path: &str, privileged: bool) -> Result<String, ()> {
    let bytes = if privileged {
        let argv: Vec<String> = ["sudo", "-n", "cat", "--", path].iter().map(|s| s.to_string()).collect();
        match hc::run(&argv, Duration::from_secs(10), None) {
            Some(out) if out.status.success() => out.stdout,
            _ => return Err(()),
        }
    } else {
        fs::read(path).map_err(|_| ())?
    };
    String::from_utf8(bytes).map(universal_newlines).map_err(|_| ())
}

/// 读取文本；失败时返回说明（提权读取失败、系统错误或不是 UTF-8）。
pub(crate) fn read_text_msg(path: &str, privileged: bool) -> Result<String, String> {
    let bytes = if privileged {
        let argv: Vec<String> = ["sudo", "-n", "cat", "--", path].iter().map(|s| s.to_string()).collect();
        match hc::run(&argv, Duration::from_secs(10), None) {
            Some(out) if out.status.success() => out.stdout,
            _ => return Err(format!("无法读取需要提权的配置：{path}")),
        }
    } else {
        fs::read(path).map_err(|e| util::os_error(&e, Some(Path::new(path))))?
    };
    match String::from_utf8(bytes) {
        Ok(text) => Ok(universal_newlines(text)),
        Err(e) => Err(yaml_load::utf8_error_text(e.as_bytes())),
    }
}

/// 键排序、紧凑分隔的 JSON 的 SHA-256。
pub(crate) fn digest(value: &Value) -> String {
    let hash = Sha256::digest(pyjson::dumps_sorted_compact(value).as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// 一台设备逐个目标配置的读取结果；Abort 表示读取失败，不再核对这台设备余下的目标。
enum Step {
    Target { text: String, digest: String },
    Abort,
}

/// 读取并解析各设备的目标配置。YAML 无效时中止这台设备的核对；
/// 读出本程序值模型之外的结果时返回 Err(说明)。
fn read_targets(device: &ClashDevice) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (label, target) in apply_targets(device) {
        match exists_312(&target) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(()) => {
                steps.push(Step::Abort);
                break;
            }
        }
        let Ok(text) = read_text(&target, device.service_mode && label == "runtime") else {
            steps.push(Step::Abort);
            break;
        };
        // 摘要只读取值，多处别名共用同一对象不影响结果。
        let value = match yaml_load::load_shared(&text) {
            Ok(v) => v,
            Err(yaml_load::Error::Yaml(_)) => {
                steps.push(Step::Abort);
                break;
            }
            Err(yaml_load::Error::Unsupported(e)) => return Err(e),
        };
        let digest = if value.is_object() { digest(&value) } else { String::new() };
        steps.push(Step::Target { text, digest });
    }
    Ok(steps)
}

fn chmod(path: &Path, mode: u32) -> std::io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// 同一内容只留一份，最多保留 5 份。
fn save_drift_backup(name: &str, text: &str, current: &str) -> std::io::Result<()> {
    let directory = clash_state(&format!("drift/{name}"));
    fs::create_dir_all(&directory)?;
    chmod(&directory, 0o700)?;
    let path = directory.join(format!("{}.yaml", &current[..16]));
    if !exists_312(&path.to_string_lossy()).map_err(|_| std::io::Error::from_raw_os_error(libc::EACCES))? {
        util::atomic_write(&path, text.as_bytes(), 0o600)?;
    }
    let mut names: Vec<String> = fs::read_dir(&directory)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".yaml"))
        .collect();
    names.sort();
    names.reverse();
    for old in names.iter().skip(5) {
        match fs::remove_file(directory.join(old)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

fn rotation_status(name: &str) -> Value {
    let directory = clash_state(&format!("backups/{name}"));
    let mut entries: Vec<String> = fs::read_dir(&directory)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && directory.join(n).is_dir())
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    entries.reverse();
    let backups: Vec<Value> = entries
        .iter()
        .take(5)
        .map(|n| {
            let path = directory.join(n);
            let time = fs::metadata(&path).map(|m| pyos::mtime_of(&m)).unwrap_or(0.0);
            json!({"path": format!("{}/{n}", directory.to_string_lossy()), "time": time})
        })
        .collect();
    json!({"backups": backups, "last": Value::Object(device_state(name))})
}

fn run(argv: &[&str], seconds: u64) -> Option<std::process::Output> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    hc::run(&argv, Duration::from_secs(seconds), None)
}

fn stdout_ok(output: Option<std::process::Output>) -> String {
    match output {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}

pub(crate) fn tailscale_status() -> Value {
    match serde_json::from_str::<Value>(&stdout_ok(run(&["tailscale", "status", "--json"], 10))) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!({}),
    }
}

fn str_of(value: Option<&Value>) -> String {
    value.map(pyos::py_str).unwrap_or_else(|| "None".into())
}

fn peer_matches(peer: &Map<String, Value>, network: &ClashNetwork) -> bool {
    if !network.provider_id.is_empty() {
        let id = [peer.get("ID"), peer.get("StableID")].into_iter().flatten().find(|v| truthy(v)).map(pyos::py_str).unwrap_or_default();
        return id == network.provider_id;
    }
    let dns = peer.get("DNSName").filter(|v| truthy(v)).map(pyos::py_str).unwrap_or_default();
    let short = dns.split('.').next().unwrap_or("");
    !network.provider_name.is_empty()
        && (network.provider_name == short || peer.get("HostName").and_then(Value::as_str) == Some(network.provider_name.as_str()))
}

fn app_connector_routes(provider: &str) -> (String, usize) {
    let mut text = stdout_ok(run(&["tailscale", "appc-routes", "--all"], 5));
    if !provider.is_empty() && (text.is_empty() || text.contains("not a connector")) {
        text = match hc::find_tool("hc") {
            None => String::new(),
            Some(hc) => {
                let hc = hc.to_string_lossy().into_owned();
                stdout_ok(run(&[&hc, "exec", "--on", provider, "--timeout", "12", "sh", "-c", "tailscale appc-routes --all"], 27))
            }
        };
    }
    static ADDR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b|\b(?:[0-9a-fA-F]{0,4}:){2,}[0-9a-fA-F:]*\b").unwrap());
    let mut seen: Vec<&str> = ADDR.find_iter(&text).map(|m| m.as_str()).collect();
    seen.sort();
    seen.dedup();
    let count = seen.len();
    (text, count)
}

fn policy_routes(text: &str) -> bool {
    static ROUTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}/\d{1,2}\b|\b[0-9a-fA-F:]*:[0-9a-fA-F:]*/\d{1,3}\b").unwrap());
    text.split_once("Routes from Policy").is_some_and(|(_, tail)| ROUTE.is_match(tail))
}

fn route_interface(cidr: &str) -> String {
    let Some(net) = pyip::network(cidr) else { return String::new() };
    let probe = pyip::addr_text(net.v6, net.addr + if net.num_addresses_gt1() { 1 } else { 0 });
    let family = if cidr.contains(':') { "-6" } else { "-4" };
    let out = stdout_ok(run(&["ip", family, "route", "get", &probe], 4));
    let fields: Vec<&str> = out.split_whitespace().collect();
    match fields.iter().position(|f| *f == "dev") {
        Some(i) if i + 1 < fields.len() => fields[i + 1].to_string(),
        _ => String::new(),
    }
}

fn local_networks() -> Vec<(String, pyip::Net)> {
    let Ok(Value::Array(interfaces)) = serde_json::from_str::<Value>(&stdout_ok(run(&["ip", "-j", "address", "show"], 4))) else {
        return vec![];
    };
    let mut rows = Vec::new();
    for interface in interfaces.iter().filter_map(Value::as_object) {
        let name = interface.get("ifname").filter(|v| truthy(v)).map(pyos::py_str).unwrap_or_default();
        if name.is_empty() || name == "lo" || name == "tailscale0" || name == "Meta" {
            continue;
        }
        let Some(Value::Array(addresses)) = interface.get("addr_info").filter(|v| truthy(v)) else { continue };
        for address in addresses.iter().filter_map(Value::as_object) {
            let (Some(local), Some(prefix)) = (address.get("local").filter(|v| truthy(v)), address.get("prefixlen")) else { continue };
            if prefix.is_null() {
                continue;
            }
            if let Some(net) = pyip::network(&format!("{}/{}", pyos::py_str(local), pyos::py_str(prefix))) {
                rows.push((name.clone(), net));
            }
        }
    }
    rows
}

/// 汇总 Tailnet 资源是否在线、是否公布预期网段。
pub(crate) fn network_status(config: &ClashSettings, data: &Value) -> Map<String, Value> {
    let empty = Map::new();
    let peers: Vec<&Map<String, Value>> = match data.get("Peer").filter(|v| truthy(v)) {
        Some(Value::Object(m)) => m.values().filter_map(Value::as_object).collect(),
        _ => vec![],
    };
    let locals = local_networks();
    let mut appc: Vec<(String, (String, usize))> = Vec::new();
    let mut rows = Map::new();
    for network in &config.networks {
        let row = match network.kind.as_str() {
            "tailnet" => {
                let me = data.get("Self").and_then(Value::as_object).unwrap_or(&empty);
                let online = data.get("BackendState").and_then(Value::as_str) == Some("Running") && me.get("TailscaleIPs").is_some_and(truthy);
                json!({"online": online, "kind": network.kind,
                       "detail": if online { "Tailscale 已运行" } else { "Tailscale 未运行或没有 Tailnet 地址" }})
            }
            "direct" => json!({"online": true, "kind": network.kind, "detail": format!("直连规则：{}", network.patterns.join(", "))}),
            "app_connector" => {
                let matched: Vec<&&Map<String, Value>> = peers.iter().filter(|p| peer_matches(p, network)).collect();
                let peer_online = matched.iter().any(|p| p.get("Online").is_some_and(truthy));
                if !appc.iter().any(|(k, _)| *k == network.provider_name) {
                    let result = app_connector_routes(&network.provider_name);
                    appc.push((network.provider_name.clone(), result));
                }
                let (text, count) = &appc.iter().find(|(k, _)| *k == network.provider_name).unwrap().1;
                let loaded = *count > 0 && (policy_routes(text) || network.domains.iter().all(|d| text.contains(d.as_str())));
                let detail = if !peer_online {
                    (if matched.is_empty() { "找不到 Connector 稳定身份" } else { "Connector 节点离线" }).to_string()
                } else if !loaded {
                    "Connector 在线，但管理端尚未登记并学到域名路由".to_string()
                } else {
                    format!("Connector 在线，已学到 {count} 条路由")
                };
                json!({"online": peer_online && loaded, "kind": network.kind, "detail": detail,
                       "domains_loaded": loaded, "route_count": count})
            }
            _ => {
                let matched: Vec<&&Map<String, Value>> = peers.iter().filter(|p| peer_matches(p, network)).collect();
                let mut advertised: Vec<String> = Vec::new();
                for peer in &matched {
                    match peer.get("PrimaryRoutes").filter(|v| truthy(v)) {
                        Some(Value::Array(items)) => advertised.extend(items.iter().map(pyos::py_str)),
                        Some(Value::String(s)) => advertised.extend(s.chars().map(String::from)),
                        Some(Value::Object(m)) => advertised.extend(m.keys().cloned()),
                        _ => {}
                    }
                }
                let missing: Vec<String> = network.cidrs.iter().filter(|c| !advertised.contains(c)).cloned().collect();
                let mut conflicts: Vec<String> = Vec::new();
                for c in &network.cidrs {
                    let Some(net) = pyip::network(c) else { continue };
                    for (iface, local) in &locals {
                        if net.overlaps(local) {
                            conflicts.push(format!("{c} 与 {iface}:{}", local.text()));
                        }
                    }
                }
                let mut routes = Map::new();
                for c in &network.cidrs {
                    routes.insert(c.clone(), Value::String(route_interface(c)));
                }
                let route_bad: Vec<String> = routes.iter().filter(|(_, v)| v.as_str() != Some("tailscale0")).map(|(k, _)| k.clone()).collect();
                let online = !matched.is_empty()
                    && matched.iter().all(|p| p.get("Online").is_some_and(truthy))
                    && missing.is_empty()
                    && conflicts.is_empty()
                    && route_bad.is_empty();
                let detail = if !conflicts.is_empty() {
                    format!("本地网段冲突：{}", conflicts.join(", "))
                } else if !missing.is_empty() {
                    format!("缺少网段 {}", missing.join(", "))
                } else if !route_bad.is_empty() {
                    format!("实际路由未经过 tailscale0：{}", route_bad.join(", "))
                } else if matched.is_empty() {
                    "提供者离线或身份不匹配".to_string()
                } else {
                    "Tailscale 路由与实际网卡一致".to_string()
                };
                json!({"online": online, "kind": network.kind, "detail": detail,
                       "missing": missing, "conflicts": conflicts, "routes": routes})
            }
        };
        rows.insert(network.name.clone(), row);
    }
    rows
}

/// 看板和 CLI 共用的只读状态。reads 是预先读好的各设备目标配置。
fn status(fleet: &Fleet, config: &ClashSettings, reads: Vec<Vec<Step>>) -> Value {
    let me = config::load_node().name;
    let tail = tailscale_status();
    let resources = network_status(config, &tail);
    let network_ok = resources.values().all(|r| r.get("online").is_some_and(truthy));
    let mut devices = Vec::new();
    let profiles = format!("{}/{}", pyos::pure_path(&fleetgit::fleet_dir().to_string_lossy()), config.profiles_dir);
    for (device, steps) in config.devices.iter().zip(reads) {
        let name = &device.name;
        let state = device_state(name);
        let encrypted = !device.profile.is_empty() && pyos::exists(&pyos::pure_path(&format!("{profiles}/{}.yaml.age", device.profile)));
        let plain = !device.profile.is_empty() && pyos::exists(&pyos::pure_path(&format!("{profiles}/{}.yaml", device.profile)));
        let configured = encrypted || plain;
        let expected = state.get("digest").cloned();
        let mut current = String::new();
        let mut drift = false;
        let mut digests: Vec<String> = Vec::new();
        let mut aborted = false;
        for step in steps {
            match step {
                Step::Abort => {
                    aborted = true;
                    break;
                }
                Step::Target { text, digest } => {
                    current = digest;
                    if !current.is_empty() {
                        digests.push(current.clone());
                    }
                    if expected.as_ref().is_some_and(truthy) && !current.is_empty() && Some(&Value::String(current.clone())) != expected.as_ref() {
                        drift = true;
                        if save_drift_backup(name, &text, &current).is_err() {
                            aborted = true;
                            break;
                        }
                    }
                }
            }
        }
        if !aborted {
            digests.sort();
            digests.dedup();
            if digests.len() > 1 {
                drift = true;
            }
        }
        let mut problems: Vec<&str> = Vec::new();
        if *name != me {
            problems.push("首版只自动管理当前控制端");
        }
        if device.mode != "managed" {
            problems.push("只读模式");
        }
        if !configured && !device.profile.is_empty() {
            problems.push("profile 尚未导入");
        }
        if plain && !encrypted {
            problems.push("profile 仍是明文，需重新导入");
        }
        if drift {
            problems.push("配置漂移，已保存状态等待确认");
        }
        if !network_ok {
            problems.push("部分 Tailnet 资源不可用");
        }
        let alias = fleet.host_by_name(name).map(|h| h.display_name().to_string()).unwrap_or_else(|| name.clone());
        let paths: Map<String, Value> = adapter_paths(device).into_iter().map(|(k, v)| (k.to_string(), Value::String(v))).collect();
        devices.push(json!({
            "name": name,
            "alias": alias,
            "adapter": device.adapter,
            "mode": device.mode,
            "process_mode": device.process_mode,
            "process_unit": device.process_unit,
            "profile": device.profile,
            "configured": configured,
            "auto": device.auto,
            "selector": device.selector,
            "current_digest": current,
            "expected_digest": state.get("digest").cloned().unwrap_or(Value::String(String::new())),
            "drift": drift,
            "applied_at": state.get("applied_at").cloned().unwrap_or(Value::Null),
            "version": state.get("version").cloned().unwrap_or(Value::String(String::new())),
            "network_ok": network_ok,
            "problems": problems,
            "paths": paths,
            "history": rotation_status(name),
        }));
    }
    let head = if fleetgit::is_repo() { fleetgit::head() } else { String::new() };
    let mut subscriptions = Map::new();
    for item in &config.subscriptions {
        let state = load_json(&clash_state(&format!("subscriptions/{}.json", item.name)));
        subscriptions.insert(item.name.clone(), json!({"profile": item.profile, "interval_hours": item.interval_hours, "state": state}));
    }
    json!({"enabled": config.enabled, "head": head, "devices": devices, "networks": resources, "subscriptions": subscriptions})
}

fn status_text(data: &Value) -> String {
    let mut lines = vec![format!("Clash 网络配置：{}", if data["enabled"] == Value::Bool(true) { "已启用" } else { "未启用" })];
    for row in data["devices"].as_array().into_iter().flatten() {
        let problems: Vec<String> = row["problems"].as_array().into_iter().flatten().map(pyos::py_str).collect();
        let state = if problems.is_empty() { "正常".to_string() } else { problems.join("；") };
        let version = if truthy(&row["version"]) { pyos::py_str(&row["version"]).chars().take(8).collect() } else { "-".to_string() };
        let profile = if truthy(&row["profile"]) { pyos::py_str(&row["profile"]) } else { "无 profile".into() };
        lines.push(format!(
            "{} · {} · {} · {profile} · 版本 {version} · {state}",
            str_of(row.get("alias")),
            str_of(row.get("adapter")),
            str_of(row.get("mode"))
        ));
    }
    for (name, row) in data["networks"].as_object().into_iter().flatten() {
        let online = if truthy(&row["online"]) { "可用" } else { "不可用" };
        lines.push(format!("资源 {name} · {} · {online} · {}", str_of(row.get("kind")), str_of(row.get("detail"))));
    }
    for (name, row) in data["subscriptions"].as_object().into_iter().flatten() {
        let refreshed = row["state"].get("refreshed_at").is_some_and(truthy);
        lines.push(format!(
            "订阅 {name} · profile {} · {} · 间隔 {} 小时",
            str_of(row.get("profile")),
            if refreshed { "已刷新" } else { "尚未刷新" },
            str_of(row.get("interval_hours"))
        ));
    }
    lines.join("\n")
}

// ---- 命令行 ----

const ACTIONS: [&str; 12] = ["status", "inspect", "import", "refresh", "preview", "compose", "publish", "gateways", "verify", "apply", "rollback", "scene"];
const USAGE: &str = "usage: hb clash [-h]\n                {status,inspect,import,refresh,preview,compose,publish,gateways,verify,apply,rollback,scene}\n                ...";
const HELP: &str = "usage: hb clash [-h]\n                {status,inspect,import,refresh,preview,compose,publish,gateways,verify,apply,rollback,scene}\n                ...\n\npositional arguments:\n  {status,inspect,import,refresh,preview,compose,publish,gateways,verify,apply,rollback,scene}\n    status              查看设备、订阅和 Tailnet 资源状态\n    inspect             只读查看各设备上 Clash 的安装和运行现状\n    import              把完整 Clash 配置导入为加密 profile\n    refresh             刷新已登记订阅并生成加密快照\n    preview             查看受管字段和验证结果\n    compose             按设备合成完整配置：上游订阅、自建节点、规则名单与受管网络\n    publish             合成并发布设备专属订阅，可直接导入该设备的 Clash\n    gateways            查看局域网 Tailnet 网关的登记地址与当前地址；--refresh 处理有变化的网关\n    verify              隔离验证候选配置和 Tailnet 资源\n    apply               应用已提交的加密 profile\n    rollback            恢复应用前备份\n    scene               按当前网络证据切换预置 selector\n\noptions:\n  -h, --help            show this help message and exit\n";

/// 长选项按 argparse 的唯一前缀匹配；匹配不到时返回 None。
pub(crate) fn long_option(word: &str, options: &[&'static str]) -> Option<&'static str> {
    if word.len() <= 2 || !word.starts_with("--") || word.contains('=') {
        return None;
    }
    if let Some(exact) = options.iter().find(|o| **o == word) {
        return Some(exact);
    }
    let hits: Vec<&&str> = options.iter().filter(|o| o.starts_with(word)).collect();
    if hits.len() == 1 { Some(hits[0]) } else { None }
}

/// 读取舰队配置与 [clash] 设置（警告先暂存，由调用方在输出前 release_warnings）。
/// 舰队配置读不出时返回其报错；[clash] 无效时重新解析一遍，返回一行说明。
pub(crate) fn load() -> Result<(Fleet, ClashSettings), String> {
    config::hold_warnings();
    let fleet = config::load_fleet()?;
    match fleet.clash.clone() {
        Some(settings) => Ok((fleet, settings)),
        None => {
            let e = config::quietly(|| parse_settings(fleet.raw.get("clash"))).err().unwrap_or_default();
            Err(format!("[clash] 配置无效：{e}"))
        }
    }
}

fn status_main(args: &[OsString]) -> i32 {
    let parser = crate::args::Parser {
        prog: "hb clash status",
        description: "",
        args: vec![crate::args::Arg::flag(&["--json"], "json", ""), crate::args::Arg::flag(&["--check"], "check", "")],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(crate::args::Exit::Code(code)) => return code,
    };
    let (as_json, check) = (m.flag("json"), m.flag("check"));
    let (fleet, settings) = match load() {
        Ok(v) => v,
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let mut reads = Vec::new();
    for device in &settings.devices {
        match read_targets(device) {
            Ok(steps) => reads.push(steps),
            Err(e) => {
                config::release_warnings(true);
                eprintln!("hb: {e}");
                return 1;
            }
        }
    }
    config::release_warnings(true);
    let data = status(&fleet, &settings, reads);
    if as_json {
        println!("{}", pyjson::dumps_indent(&data, 2));
    } else {
        println!("{}", status_text(&data));
    }
    let healthy = data["devices"].as_array().into_iter().flatten().all(|d| d["problems"].as_array().is_none_or(Vec::is_empty));
    if check && !healthy { 1 } else { 0 }
}

const HELPS: [&str; 12] = [
    "查看设备、订阅和 Tailnet 资源状态",
    "只读查看各设备上 Clash 的安装和运行现状",
    "把完整 Clash 配置导入为加密 profile",
    "刷新已登记订阅并生成加密快照",
    "查看受管字段和验证结果",
    "按设备合成完整配置：上游订阅、自建节点、规则名单与受管网络",
    "合成并发布设备专属订阅，可直接导入该设备的 Clash",
    "查看局域网 Tailnet 网关的登记地址与当前地址；--refresh 处理有变化的网关",
    "隔离验证候选配置和 Tailnet 资源",
    "应用已提交的加密 profile",
    "恢复应用前备份",
    "按当前网络证据切换预置 selector",
];

/// `hb clash` 这一级的 argparse 解析器（子命令名之前出现选项时，由 split_subcommand 按 argparse 处理）。
fn top() -> crate::args::Parser {
    crate::args::Parser { prog: "hb clash", description: "", args: vec![crate::args::Arg::subcommand("action", &ACTIONS).subhelp(&HELPS)] }
}

pub fn main(args: &[OsString], all: &[OsString]) -> i32 {
    let argv: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let Some(first) = argv.first() else {
        eprintln!("{USAGE}\nhb clash: error: the following arguments are required: action");
        return 2;
    };
    if first == "-h" || long_option(first, &["--help"]).is_some() {
        print!("{HELP}");
        return 0;
    }
    if first.starts_with('-') {
        // 子命令名之前的选项：-h 立即打印帮助，无法识别的暂存，由子命令的 parse 汇总报错。
        return match top().split_subcommand(args) {
            Ok(i) => main(&args[i..], all),
            Err(crate::args::Exit::Code(code)) => code,
        };
    }
    if !ACTIONS.contains(&first.as_str()) {
        let choices = ACTIONS.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
        eprintln!("{USAGE}\nhb clash: error: argument action: invalid choice: '{first}' (choose from {choices})");
        return 2;
    }
    match first.as_str() {
        "status" => status_main(&args[1..]),
        "import" | "refresh" | "preview" | "verify" => crate::clash_ops::main(first, &args[1..]),
        "compose" | "publish" => crate::clash_compose::main(first, &args[1..]),
        "inspect" | "apply" | "rollback" | "scene" => crate::clash_live::main(first, &args[1..]),
        _ => crate::tailnet_gateway::gateways_main(&args[1..], all),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_like_python() {
        let raw = json!({"networks": {"t": {"type": "tailnet"}, "c": {"type": "app_connector", "domains": ["*.Corp.Example."], "provider_name": "x"}},
                         "devices": {"d": {"service_mode": true}}});
        let s = parse_settings(Some(&raw)).unwrap();
        assert!(s.enabled);
        assert_eq!(s.networks[0].cidrs, vec![TAILNET_V4, TAILNET_V6]);
        assert_eq!(s.networks[1].domains, vec!["corp.example"]);
        assert_eq!(s.devices[0].process_unit, "clash-verge-service.service");
        let bad = json!({"devices": {"d": {"bogus": 1, "alpha": 2}}});
        assert_eq!(parse_settings(Some(&bad)).unwrap_err(), "devices.d 存在未知字段 alpha, bogus");
        assert_eq!(http_target_ok("https://a.example/x"), Ok(true));
        assert_eq!(http_target_ok("https://u@a.example/x"), Ok(false));
        assert_eq!(http_target_ok("ftp://a"), Ok(false));
        assert_eq!(http_target_ok("https://[1.2.3.4]/"), Err("An IPv4 address cannot be in brackets".into()));
        assert_eq!(long_option("--js", &["--help", "--json", "--check"]), Some("--json"));
    }
}
