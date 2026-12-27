//! 「网络 › 订阅」页签（含二维码页与目标设备选择）。
//!
//! 顶部是订阅来源摘要，中间是设备表，底部是选中设备的详情；操作键写在第一行，没有按钮。
//! 读取（订阅来源、设备订阅列表、自建节点数、各设备客户端现状）在本进程内执行；
//! 合成发布（要下载上游订阅）与合成核对经 `hb clash publish/compose` 执行，
//! 自建节点、导入与订阅链接由提供订阅的扩展执行（扩展点 subscription），没有这样的扩展时不显示手机订阅一行；o 打开旧覆盖层子页（见 clash_legacy.rs）。

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Map, Value, json};

use super::app::{self, Bg, Cx, Layer, Page};
use super::ui::{self, cell, put};
use crate::clash_compose as cc;
use crate::clash_ops::Fail as CcFail;
use crate::config::{self, Fleet, truthy};

pub const KEYS: &str = "↑↓ 选择  a 合成发布  i 导入到设备  v 二维码  c 复制链接  t 验证  o 旧覆盖层  r 刷新  Esc 返回";
/// 读取要经 SSH 探测每台设备，看板的定时刷新只在上次读取超过这个间隔后才重读。
const REFRESH_SECONDS: u64 = 60;
pub const RAW_ROW: &str = "__mobile_subscription__";

pub fn client_label(client: &str) -> &str {
    match client {
        "verge" => "Verge",
        "flclash" => "FlClash",
        "mobile" => "手机",
        other => other,
    }
}

// ---- 数据 ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceRow {
    pub key: String,
    pub label: String,
    pub client: String,
    pub composed: bool,
    /// [clash.devices] 中的模式，空表示不在旧覆盖层。
    pub legacy: String,
    pub url: String,
    pub updated: i64,
    pub current: String,
    pub current_fleet: bool,
    pub imported: bool,
    pub error: String,
    pub networks: Vec<String>,
}

impl DeviceRow {
    fn new(key: &str, label: &str, client: &str, composed: bool, legacy: &str) -> DeviceRow {
        DeviceRow { key: key.into(), label: label.into(), client: client.into(), composed, legacy: legacy.into(), ..Default::default() }
    }

    pub fn state(&self) -> String {
        if self.key == RAW_ROW {
            return "小火箭/应急".into();
        }
        if !self.error.is_empty() {
            return self.error.clone();
        }
        let text = if !self.composed {
            if self.legacy == "managed" { "旧覆盖层" } else { "只读" }
        } else if self.url.is_empty() {
            "未发布"
        } else if self.client == "mobile" {
            "已发布，扫码导入"
        } else if self.current_fleet {
            "正常"
        } else if self.imported {
            "已导入，未启用"
        } else {
            "未导入"
        };
        text.into()
    }

    pub fn cells(&self, now: f64) -> Vec<String> {
        vec![
            self.label.clone(),
            client_label(&self.client).to_string(),
            if self.current.is_empty() { "-".into() } else { self.current.clone() },
            ago(self.updated, now),
            self.state(),
        ]
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub source: String,
    pub head: String,
    pub self_nodes: usize,
    pub airport: String,
    pub rules: String,
    pub rows: Vec<DeviceRow>,
    pub problems: Vec<String>,
}

impl Snapshot {
    pub fn summary(&self) -> Vec<String> {
        let or = |s: &str| if s.is_empty() { "-".to_string() } else { s.to_string() };
        let mut lines = vec![
            format!("订阅源 {} · 自建节点 {} · 上游 {}", or(&self.source), self.self_nodes, or(&self.airport)),
            format!("规则 {} · 配置版本 {}", or(&self.rules), or(&self.head)),
        ];
        lines.extend(self.problems.iter().map(|p| format!("问题 {p}")));
        lines
    }
}

/// 秒数取整，按天、小时、分钟。
pub fn ago(stamp: i64, now: f64) -> String {
    if stamp == 0 {
        return "-".into();
    }
    let seconds = ((now - stamp as f64) as i64).max(0);
    for (size, unit) in [(86400, "天"), (3600, "小时"), (60, "分钟")] {
        if seconds >= size {
            return format!("{} {unit}前", seconds.div_euclid(size));
        }
    }
    "刚刚".into()
}

/// 换算成整数：整数、浮点（截断）与十进制字符串（允许首尾空白、正负号与数字间的下划线）。
fn py_int_text(text: &str) -> Option<i64> {
    let t = text.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    if !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    digits.replace('_', "").parse::<i64>().ok().map(|n| sign * n)
}

fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => py_int_text(s),
        _ => None,
    }
}

fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => {
            let t = s.trim();
            if t.contains('_') {
                return None;
            }
            t.parse::<f64>().ok()
        }
        _ => None,
    }
}

/// 保留 N 位小数（四舍六入五成双，按二进制精确值）。
fn fixed(x: f64, digits: usize) -> String {
    format!("{x:.digits$}")
}

/// 订阅响应头 subscription-userinfo 的已用、总额与到期。
pub fn airport(meta: &Map<String, Value>, now: f64) -> String {
    let info = meta.get("subscription-userinfo").map(crate::pyos::py_str).unwrap_or_default();
    let mut fields: Vec<(String, String)> = Vec::new();
    for part in info.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            match fields.iter_mut().find(|(key, _)| key == k) {
                Some(slot) => slot.1 = v.to_string(),
                None => fields.push((k.to_string(), v.to_string())),
            }
        }
    }
    let get = |k: &str| fields.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
    let num = |k: &str| match get(k) {
        None => Some(0i64),
        Some(v) => py_int_text(v),
    };
    let (Some(up), Some(down), Some(total)) = (num("upload"), num("download"), num("total")) else { return String::new() };
    let used = (up + down) as f64 / 1073741824.0;
    let total = total as f64 / 1073741824.0;
    let expire = match get("expire") {
        Some(v) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => match v.parse::<i64>() {
            Ok(n) => crate::pyos::strftime_local("%Y-%m-%d", n as f64),
            Err(_) => "未知".into(),
        },
        _ => "未知".into(),
    };
    let fetched_at = meta.get("fetched_at").and_then(py_float).unwrap_or(0.0);
    let fetched = ago(fetched_at.trunc() as i64, now);
    format!("已用 {}/{} GiB，到期 {expire}，{fetched}下载", fixed(used, 1), fixed(total, 0))
}

fn upstream_meta() -> Map<String, Value> {
    let (_, meta_path) = cc::upstream_paths();
    match std::fs::read(&meta_path).ok().and_then(|b| String::from_utf8(b).ok()).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn cc_error(fail: CcFail) -> String {
    fail.text()
}

/// 读设备上客户端的当前 profile 与是否已导入设备专属订阅。
fn profile(fleet: &Fleet, name: &str) -> Result<Map<String, Value>, String> {
    let err = |text: &str| {
        let mut m = Map::new();
        m.insert("error".into(), json!(text));
        m
    };
    let Some(node) = fleet.host_by_name(name) else { return Ok(err("不在舰队中")) };
    // 设备上执行只读的 `hb internal clash-profile`；缺 hb 时只提示，不安装。
    let out = match crate::devcall::run_installed(fleet, node, "clash-profile", None, Duration::from_secs(25)) {
        Ok(Some(out)) => out,
        Err(e) if e == crate::devcall::OUTDATED => return Ok(err(&e)),
        _ => return Ok(err("读取客户端失败")),
    };
    if !out.status.success() {
        return Ok(err("读取客户端失败"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let last = crate::devcall::strip(&text).lines().last().unwrap_or("").to_string();
    match serde_json::from_str::<Value>(&last) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Ok(err("客户端状态无法解析")),
    }
}

/// 已解析的 [clash]；该段无效时重新解析并报出原因。
fn clash_settings(fleet: &Fleet) -> Result<crate::clash::ClashSettings, String> {
    if let Some(c) = &fleet.clash {
        return Ok(c.clone());
    }
    crate::clash::parse_settings(fleet.raw.get("clash"))
}

/// 读取全部状态；单台设备失败只记在该行，不影响其他行。
pub fn snapshot() -> Result<Snapshot, String> {
    config::hold_warnings();
    let fleet = config::load_fleet();
    config::release_warnings(false);
    let fleet = fleet?;
    let mut shot = Snapshot::default();
    let compose = match cc::parse(fleet.raw.get("clash_compose")) {
        Ok(c) => Some(c),
        Err(e) => {
            shot.problems.push(cc_error(e));
            None
        }
    };
    let config = clash_settings(&fleet)?;
    // 没有扩展提供自建节点时为 None，不显示手机订阅一行。
    let input = json!({"op": "source", "source": compose.as_ref().map(|c| c.self_source.as_str()).unwrap_or("")});
    let (provided, source) = match crate::ext::subscription(input) {
        None => (false, None),
        Some(answer) => match answer.and_then(|name| crate::devcall::host(&fleet, &name)) {
            Ok(node) => {
                shot.source = node.display_name().to_string();
                (true, Some(node.name.clone()))
            }
            Err(e) => {
                shot.problems.push(e);
                (true, None)
            }
        },
    };
    let mut rows: Vec<DeviceRow> = Vec::new();
    if let Some(c) = &compose {
        for device in &c.devices {
            let node = fleet.host_by_name(&device.name);
            let legacy = config.devices.iter().find(|d| d.name == device.name);
            let networks = cc::device_config(&config, c, device).networks.iter().map(|n| format!("{}({})", n.name, n.kind)).collect();
            let mut row = DeviceRow::new(
                &device.name,
                node.map(|n| n.display_name()).unwrap_or(&device.name),
                &device.client,
                true,
                legacy.map(|l| l.mode.as_str()).unwrap_or(""),
            );
            row.networks = networks;
            rows.push(row);
        }
    }
    for legacy in &config.devices {
        if !rows.iter().any(|r| r.key == legacy.name) {
            let node = fleet.host_by_name(&legacy.name);
            rows.push(DeviceRow::new(&legacy.name, node.map(|n| n.display_name()).unwrap_or(&legacy.name), "verge", false, &legacy.mode));
        }
    }
    if provided {
        rows.push(DeviceRow::new(RAW_ROW, "手机订阅", "统一", false, ""));
    }

    let probes: Vec<String> =
        rows.iter().filter(|r| r.composed && r.client != "mobile" && fleet.host_by_name(&r.key).is_some()).map(|r| r.key.clone()).collect();
    let fleet_ref = &fleet;
    let (listing, nodes, profiles) = std::thread::scope(|s| {
        let listing = s.spawn(|| -> Option<Result<Map<String, Value>, String>> {
            let text = crate::ext::subscription(json!({"op": "list", "source": source?}))?;
            Some(text.and_then(|t| match serde_json::from_str::<Value>(&t) {
                Ok(Value::Object(m)) => Ok(m),
                _ => Err("扩展返回的设备订阅列表格式无效".into()),
            }))
        });
        let nodes = s.spawn(|| -> Option<Result<usize, String>> {
            let c = compose.as_ref()?;
            Some(cc::self_nodes(fleet_ref, c).map(|v| v.len()).map_err(cc_error))
        });
        let jobs: Vec<_> = probes.iter().map(|key| (key.clone(), s.spawn(move || profile(fleet_ref, key)))).collect();
        let profiles: Vec<(String, Result<Map<String, Value>, String>)> =
            jobs.into_iter().map(|(k, j)| (k, j.join().unwrap_or_else(|_| Err("读取客户端失败".into())))).collect();
        (listing.join().unwrap_or(None), nodes.join().unwrap_or(None), profiles)
    });
    let mut published = Map::new();
    match listing {
        Some(Ok(m)) => published = m,
        Some(Err(e)) => shot.problems.push(e),
        None => {}
    }
    match nodes {
        Some(Ok(n)) => shot.self_nodes = n,
        Some(Err(e)) => shot.problems.push(e),
        None => {}
    }
    for (key, info) in profiles {
        let info = info?;
        let row = rows.iter_mut().find(|r| r.key == key).unwrap();
        let text = |k: &str| info.get(k).map(crate::pyos::py_str).unwrap_or_default();
        row.error = text("error");
        let current = info.get("current").filter(|v| truthy(v)).map(crate::pyos::py_str).unwrap_or_default();
        row.current = if !current.is_empty() {
            current
        } else if info.get("client") == Some(&json!("FlClash")) {
            "未知".into()
        } else {
            String::new()
        };
        row.current_fleet = info.get("current_fleet").is_some_and(truthy);
        row.imported = info.get("fleet").is_some_and(truthy);
    }
    for row in rows.iter_mut() {
        let empty = Value::Object(Map::new());
        let item = published.get(&row.key).filter(|v| truthy(v)).unwrap_or(&empty);
        row.url = item.get("url").map(crate::pyos::py_str).unwrap_or_default();
        row.updated = item.get("updated").filter(|v| truthy(v)).and_then(py_int).unwrap_or(0);
    }
    let meta = upstream_meta();
    shot.airport = if meta.is_empty() { "尚未下载（a 发布时下载）".into() } else { airport(&meta, crate::pyos::now()) };
    if let Some(c) = &compose {
        let lists: Vec<&str> = c.rules_direct.iter().chain(c.rules_proxy.iter()).map(String::as_str).collect();
        shot.rules = format!("{} {}", c.rules_repo, lists.join("、"));
    }
    let dir = crate::fleetgit::fleet_dir().to_string_lossy().into_owned();
    let argv: Vec<String> = ["git", "-C", &dir, "rev-parse", "--short", "HEAD"].iter().map(|s| s.to_string()).collect();
    shot.head = match crate::hc::run(&argv, Duration::from_secs(5), None) {
        Some(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    };
    shot.rows = rows;
    Ok(shot)
}

/// 选中设备的详情；订阅链接默认打码，c 才复制完整链接。
pub fn detail(row: &DeviceRow, now: f64) -> Vec<String> {
    if row.key == RAW_ROW {
        return vec![
            "手机订阅（统一，只有自建节点，没有分流规则）：给小火箭等不支持 Clash 规则的客户端和应急使用".into(),
            "v 二维码  c 复制链接  i 导入到选定设备".into(),
        ];
    }
    let mut first = format!("{} · {}", row.label, client_label(&row.client));
    if !row.current.is_empty() {
        first += &format!(" · 客户端当前 {}", row.current);
    }
    let mut lines = vec![first];
    if row.composed {
        let mut line = format!("订阅 {}", if row.url.is_empty() { "未发布".to_string() } else { cc::mask(&row.url) });
        if row.updated != 0 {
            line += &format!(" · 发布于 {}", ago(row.updated, now));
        }
        if !row.url.is_empty() {
            line += "（c 复制完整链接）";
        }
        lines.push(line);
        lines.push(format!("受管网络 {}", if row.networks.is_empty() { "无".to_string() } else { row.networks.join("、") }));
    }
    if !row.legacy.is_empty() {
        lines.push(format!("旧覆盖层 {}：o 打开旧覆盖层管理（差异、应用、回退、场景）", row.legacy));
    }
    if !row.error.is_empty() {
        lines.push(format!("问题 {}", row.error));
    }
    lines
}

// ---- 经 hb 子命令执行的操作 ----

/// 运行当前的 hb。
/// `report_ok`：退出码 1 且标准错误为空、标准输出有内容时仍视为成功（核对与验证不通过时只打印报告）。
pub fn run_hf(args: &[&str], report_ok: bool) -> Result<String, String> {
    let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?;
    let out = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| crate::util::os_error(&e, None))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let code = out.status.code().unwrap_or(-1);
    let text = stdout.strip_suffix('\n').unwrap_or(&stdout).to_string();
    if code == 0 || (report_ok && code == 1 && stderr.trim().is_empty() && !text.is_empty()) {
        return Ok(text);
    }
    Err(error_text(&stderr, code))
}

/// 子进程的错误说明：`hb: 说明` 去掉前缀；其余取最后一个非空行，并去掉错误类型名。
pub fn error_text(stderr: &str, code: i32) -> String {
    let trimmed = stderr.trim_end();
    if let Some(i) = trimmed.find("hb: ") {
        if !trimmed.contains("Traceback (most recent call last)") {
            return trimmed[i + 4..].to_string();
        }
    }
    let last = trimmed.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let text = last.split_once(": ").filter(|(kind, _)| kind.ends_with("Error") && !kind.contains(' ')).map(|(_, t)| t).unwrap_or(last);
    if text.is_empty() { format!("hb 退出码 {code}") } else { text.to_string() }
}

fn load_fleet() -> Result<Fleet, String> {
    config::hold_warnings();
    let fleet = config::load_fleet();
    config::release_warnings(false);
    fleet
}

/// 由扩展执行一次订阅操作。
fn by_extension(input: Value) -> Result<String, String> {
    crate::ext::subscription(input).unwrap_or_else(|| Err("没有扩展提供订阅".into()))
}

fn raw_url() -> Result<String, String> {
    by_extension(json!({"op": "url"}))
}

fn import_raw(target: &str) -> Result<String, String> {
    by_extension(json!({"op": "import", "target": target}))
}

fn import_composed(key: &str, url: &str) -> Result<String, String> {
    by_extension(json!({"op": "import-raw", "target": key, "url": url, "name": cc::PROFILE_NAME}))
}

// ---- 页面 ----

enum Done {
    Published(String),
    Imported(String),
    RawImported(String),
    Link { url: String, copy: bool, label: String },
    Verified { label: String, text: String },
}

struct State {
    loaded: bool,
    busy: bool,
    reading: bool,
    again: bool,
    last_loaded: Option<Instant>,
    shot: Snapshot,
    table: ui::Table,
    loading: String,
    result: String,
    load: Option<Bg<Result<Snapshot, String>>>,
    op: Option<Bg<Result<Done, String>>>,
    /// 最近一次绘制的时刻：页签不在屏幕上时不再打开二维码页。
    drawn: Option<Instant>,
    /// 已显示过一次读取结果（之前不显示摘要）。
    shown: bool,
}

pub struct NetworkPage {
    st: Rc<RefCell<State>>,
}

fn table() -> ui::Table {
    let mut t = ui::Table::new(ui::columns(&[("设备", 18), ("客户端", 8), ("当前订阅", 16), ("发布", 10), ("状态", 30)]));
    t.zebra = true;
    t.crop = true;
    t
}

impl State {
    fn selected(&self) -> Option<&DeviceRow> {
        if self.table.rows.is_empty() {
            return None;
        }
        self.shot.rows.get(self.table.cursor)
    }

    fn reload(&mut self) {
        if self.reading {
            self.again = true;
            return;
        }
        self.reading = true;
        self.loading = if self.last_loaded.is_some() { "正在刷新订阅来源和各设备的客户端…" } else { "正在读取订阅来源和各设备的客户端…" }.into();
        self.load = Some(app::spawn(snapshot));
    }

    fn show_snapshot(&mut self, shot: Snapshot) {
        let keep = self.selected().map(|r| r.key.clone()).unwrap_or_default();
        let now = crate::pyos::now();
        self.table.set_rows(shot.rows.iter().map(|r| r.cells(now).into_iter().map(cell).collect()).collect());
        if let Some(i) = shot.rows.iter().position(|r| r.key == keep) {
            self.table.move_to(i);
        }
        self.shot = shot;
        self.shown = true;
    }

    fn perform(&mut self, pending: String, task: impl FnOnce() -> Result<Done, String> + Send + 'static) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.result = pending;
        self.op = Some(app::spawn(task));
    }

    fn composed(&mut self) -> Option<DeviceRow> {
        match self.selected() {
            Some(row) if row.composed => Some(row.clone()),
            _ => {
                self.result = "这一行不是合成订阅设备；旧覆盖层设备按 o 管理，手机订阅只能 v/c/i".into();
                None
            }
        }
    }

    fn poll(&mut self, cx: &mut Cx, shared: &Rc<RefCell<State>>) {
        if let Some(done) = self.load.as_ref().and_then(Bg::poll) {
            self.load = None;
            self.reading = false;
            self.last_loaded = Some(Instant::now());
            self.loading.clear();
            match done {
                Ok(shot) => self.show_snapshot(shot),
                Err(e) => self.result = e,
            }
            if self.again {
                self.again = false;
                self.reload();
            }
        }
        if let Some(done) = self.op.as_ref().and_then(Bg::poll) {
            self.op = None;
            self.busy = false;
            match done {
                Err(e) => self.result = e,
                Ok(done) => {
                    self.result.clear();
                    match done {
                        Done::Published(label) => {
                            self.result = format!("{label} 已发布");
                            self.reload();
                        }
                        Done::Imported(text) => {
                            self.result = format!("{text}；在客户端里启用「{}」", cc::PROFILE_NAME);
                            self.reload();
                        }
                        Done::RawImported(text) => self.result = text,
                        Done::Link { url, copy, label } => {
                            let visible = self.drawn.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
                            if visible {
                                if copy {
                                    cx.copy(url);
                                    self.result = format!("已复制 {label} 的订阅链接");
                                } else {
                                    cx.push(QrLayer::new(url));
                                }
                            }
                        }
                        Done::Verified { label, text } => cx.push(TextScreen::new(format!("{label} 合成核对"), text)),
                    }
                }
            }
        }
        let _ = shared;
    }
}

impl NetworkPage {
    pub fn new() -> NetworkPage {
        NetworkPage {
            st: Rc::new(RefCell::new(State {
                loaded: false,
                busy: false,
                reading: false,
                again: false,
                last_loaded: None,
                shot: Snapshot::default(),
                table: table(),
                loading: String::new(),
                result: String::new(),
                load: None,
                op: None,
                drawn: None,
                shown: false,
            })),
        }
    }

    fn publish(&self, cx: &mut Cx) {
        let row = {
            let mut st = self.st.borrow_mut();
            match st.composed() {
                Some(row) if !st.busy => row,
                _ => return,
            }
        };
        let lines = vec![
            format!("为 {} 合成并发布完整配置：上游订阅 + 自建节点 + 规则名单 + 受管网络。", row.label),
            "核对不通过不会发布；链接首次分配后保持不变，客户端按 12 小时自动更新。".to_string(),
        ];
        let st = self.st.clone();
        cx.push(Confirm::new(
            "合成发布",
            lines,
            Box::new(move |_cx: &mut Cx| {
                let (key, label) = (row.key.clone(), row.label.clone());
                st.borrow_mut().perform(format!("正在为 {label} 合成并发布…"), move || {
                    run_hf(&["clash", "publish", &key, "--refresh"], false).map(|_| Done::Published(label))
                });
            }),
        ));
    }

    fn import_device(&self, cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        let Some(row) = st.selected().cloned() else { return };
        if st.busy {
            return;
        }
        if row.key == RAW_ROW {
            drop(st);
            self.import_raw(cx);
            return;
        }
        if !row.composed || row.client == "mobile" {
            st.result = if row.composed { "手机请按 v 扫码导入；旧覆盖层设备不导入合成订阅" } else { "这一行不能导入" }.into();
            return;
        }
        if row.url.is_empty() {
            st.result = "还没有发布，先按 a 合成发布".into();
            return;
        }
        let (key, url) = (row.key.clone(), row.url.clone());
        st.perform(format!("正在交给 {} 的客户端导入…", row.label), move || import_composed(&key, &url).map(Done::Imported));
    }

    fn import_raw(&self, cx: &mut Cx) {
        let targets = (|| -> Result<Vec<(String, String)>, String> {
            let fleet = load_fleet()?;
            let source = by_extension(json!({"op": "source"}))?;
            Ok(fleet
                .hosts()
                .filter(|item| {
                    item.clash_import.is_some()
                        || (item.name != source
                            && fleet.node(&item.name).is_some()
                            && !item.raw.get("parent").is_some_and(truthy)
                            && !item.tags.iter().any(|t| t == "vps"))
                })
                .map(|item| (item.display_name().to_string(), item.name.clone()))
                .collect())
        })();
        let targets = match targets {
            Ok(t) => t,
            Err(e) => {
                self.st.borrow_mut().result = e;
                return;
            }
        };
        let st = self.st.clone();
        let labels: Vec<(String, String)> = targets.clone();
        cx.push(ImportPicker::new(
            targets,
            Box::new(move |name: String, _cx: &mut Cx| {
                let display = labels.iter().find(|(_, n)| *n == name).map(|(d, _)| d.clone()).unwrap_or(name.clone());
                st.borrow_mut().perform(format!("正在向 {display} 导入手机订阅…"), move || import_raw(&name).map(Done::RawImported));
            }),
        ));
    }

    fn link(&self, copy: bool) {
        let mut st = self.st.borrow_mut();
        let Some(row) = st.selected().cloned() else { return };
        let label = row.label.clone();
        if row.key == RAW_ROW {
            st.perform("正在读取订阅链接…".into(), move || raw_url().map(|url| Done::Link { url, copy, label }));
        } else if row.composed && !row.url.is_empty() {
            let url = row.url.clone();
            st.perform("正在读取订阅链接…".into(), move || Ok(Done::Link { url, copy, label }));
        } else {
            st.result = if row.composed { "还没有发布，先按 a 合成发布" } else { "这一行没有订阅链接" }.into();
        }
    }

    fn verify(&self) {
        let mut st = self.st.borrow_mut();
        let Some(row) = st.composed() else { return };
        let (key, label) = (row.key.clone(), row.label.clone());
        st.perform(format!("正在合成 {label} 并核对…"), move || {
            run_hf(&["clash", "compose", &key], true).map(|text| Done::Verified { label, text })
        });
    }

    fn copy_row(&self, cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        let Some(row) = st.selected().cloned() else { return };
        cx.copy(row.cells(crate::pyos::now()).join("  "));
        st.result = "已复制当前行".into();
    }
}

impl Default for NetworkPage {
    fn default() -> Self {
        Self::new()
    }
}

fn lines_at(buf: &mut Buffer, area: Rect, y: &mut u16, text: &str, style: Style) {
    for line in ui::wrap(text, area.width as usize) {
        if *y >= area.bottom() {
            return;
        }
        put(buf, area.x, *y, &line, style, area.width as usize);
        *y += 1;
    }
}

impl Layer for NetworkPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let mut st = self.st.borrow_mut();
        st.drawn = Some(Instant::now());
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 6 {
            return;
        }
        let mut y = inner.y;
        lines_at(buf, inner, &mut y, KEYS, ui::dim());
        let summary = if st.shown { st.shot.summary().join("\n") } else { String::new() };
        if !summary.is_empty() {
            lines_at(buf, inner, &mut y, &summary, Style::default());
        }
        if !st.loading.is_empty() {
            let text = st.loading.clone();
            lines_at(buf, inner, &mut y, &text, ui::dim());
        }
        if !st.result.is_empty() {
            let text = st.result.clone();
            lines_at(buf, inner, &mut y, &text, ui::fg(Color::Yellow));
        }
        let now = crate::pyos::now();
        let detail = st.selected().map(|r| detail(r, now).join("\n")).unwrap_or_default();
        let detail_lines = if detail.is_empty() { 0 } else { ui::wrap(&detail, inner.width as usize).len() as u16 };
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(detail_lines).max(2);
        st.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h.min(inner.bottom().saturating_sub(y)) });
        let mut dy = y + table_h;
        if !detail.is_empty() {
            lines_at(buf, inner, &mut dy, &detail, Style::default());
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.st.borrow_mut().table.key(k) {
            return true;
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Char('a') => self.publish(cx),
            KeyCode::Char('i') => self.import_device(cx),
            KeyCode::Char('v') => self.link(false),
            KeyCode::Char('c') => self.link(true),
            KeyCode::Char('t') => self.verify(),
            KeyCode::Char('o') => cx.push(super::clash_legacy::LegacyLayer::new()),
            KeyCode::Char('r') => self.st.borrow_mut().reload(),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Esc => cx.acts.push(app::Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        if let Some(i) = st.table.row_at(x, y) {
            st.table.move_to(i);
        }
    }

    fn wheel(&mut self, down: bool) {
        self.st.borrow_mut().table.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        let shared = self.st.clone();
        self.st.borrow_mut().poll(cx, &shared);
    }
}

impl Page for NetworkPage {
    fn focus(&mut self, _cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        if !st.loaded {
            st.loaded = true;
            st.reload();
        }
    }

    /// 看板定时刷新：读取中或距上次读取不足间隔时跳过。
    fn refresh(&mut self, _cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        let stale = st.last_loaded.is_none_or(|t| t.elapsed() >= Duration::from_secs(REFRESH_SECONDS));
        if st.loaded && !st.reading && stale {
            st.reload();
        }
    }

    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(NetworkPage::new())
}

// ---- 弹层：确认 ----

pub type OnOk = Box<dyn FnOnce(&mut Cx)>;

/// 纯键盘确认页：Enter 确认，Esc 返回。
pub struct Confirm {
    title: String,
    lines: Vec<String>,
    on_ok: Option<OnOk>,
}

impl Confirm {
    pub fn new(title: impl Into<String>, lines: Vec<String>, on_ok: OnOk) -> Confirm {
        Confirm { title: title.into(), lines, on_ok: Some(on_ok) }
    }
}

impl Layer for Confirm {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let width = ((area.width as u32 * 96 / 100) as u16).min(78);
        let text_w = width.saturating_sub(8) as usize;
        let body: Vec<String> = self.lines.iter().flat_map(|l| ui::wrap(l, text_w)).collect();
        let title = ui::wrap(&self.title, text_w);
        let height = (title.len() + 1 + body.len()) as u16 + 4;
        let rect = ui::centered(area, 96, 78, 0, height.min(area.height * 9 / 10));
        let inner = ui::frame(buf, rect);
        let inner = Rect { x: inner.x + 1, y: inner.y + 1, width: inner.width.saturating_sub(2), height: inner.height.saturating_sub(2) };
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, Style::default(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, "Enter 确认  Esc 返回", ui::dim(), inner.width as usize);
        y += 1;
        for line in &body {
            if y >= inner.bottom() {
                break;
            }
            put(buf, inner.x, y, line, Style::default(), inner.width as usize);
            y += 1;
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter => {
                cx.pop();
                if let Some(f) = self.on_ok.take() {
                    f(cx);
                }
            }
            KeyCode::Esc => cx.pop(),
            _ => {}
        }
        true
    }
}

// ---- 弹层：整页文字 ----

/// 可滚动、可拖选的差异或验证结果：Esc、q、Enter 返回。
pub struct TextScreen {
    title: String,
    body: ui::TextBox,
}

impl TextScreen {
    pub fn new(title: impl Into<String>, text: impl Into<String>) -> TextScreen {
        let mut body = ui::TextBox::default();
        body.set(text);
        TextScreen { title: title.into(), body }
    }
}

impl Layer for TextScreen {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 2, y: area.y + 1, width: area.width.saturating_sub(4), height: area.height.saturating_sub(2) };
        if inner.height < 2 {
            return;
        }
        put(buf, inner.x, inner.y, &format!("{}  PgUp/PgDn 翻阅  Esc 返回", self.title), ui::dim(), inner.width as usize);
        self.body.draw(buf, Rect { y: inner.y + 1, height: inner.height - 1, ..inner }, Style::default());
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                cx.pop();
                true
            }
            _ => self.body.key(k),
        }
    }

    fn wheel(&mut self, down: bool) {
        self.body.wheel(down);
    }
}

// ---- 弹层：二维码 ----

/// 显式打开时显示二维码和可拖选的订阅链接；c 复制链接，Esc 或 q 返回。
pub struct QrLayer {
    url: String,
    matrix: Result<Vec<Vec<bool>>, String>,
    top: u16,
    height: u16,
    view: u16,
}

impl QrLayer {
    pub fn new(url: String) -> QrLayer {
        let matrix = crate::qr::matrix(&url);
        QrLayer { url, matrix, top: 0, height: 0, view: 0 }
    }

    fn scroll(&mut self, delta: i32) {
        let max = self.height.saturating_sub(self.view) as i32;
        self.top = (self.top as i32 + delta).clamp(0, max.max(0)) as u16;
    }
}

impl Layer for QrLayer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let help = "扫描订阅  c 复制链接  Esc 返回";
        let url_lines = ui::wrap(&self.url, area.width as usize);
        let rows: Vec<Vec<(char, Style)>> = match &self.matrix {
            Ok(matrix) => {
                let black = Color::Rgb(0, 0, 0);
                let white = Color::Rgb(255, 255, 255);
                let color = |v: bool| if v { black } else { white };
                let blank = vec![false; matrix.first().map(Vec::len).unwrap_or(0)];
                (0..matrix.len())
                    .step_by(2)
                    .map(|r| {
                        let top = &matrix[r];
                        let bottom = matrix.get(r + 1).unwrap_or(&blank);
                        top.iter()
                            .zip(bottom)
                            .map(|(&u, &l)| (if u == l { ' ' } else { '▀' }, Style::default().fg(color(u)).bg(color(l))))
                            .collect()
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        let mut lines: Vec<(Vec<(char, Style)>, bool)> = Vec::new();
        lines.push((help.chars().map(|c| (c, ui::dim())).collect(), false));
        if let Err(e) = &self.matrix {
            lines.push((e.chars().map(|c| (c, Style::default())).collect(), false));
        }
        for row in rows {
            lines.push((row, true));
        }
        for line in &url_lines {
            lines.push((line.chars().map(|c| (c, Style::default())).collect(), false));
        }
        self.height = lines.len() as u16;
        self.view = area.height;
        self.scroll(0);
        for (i, (line, qr)) in lines.iter().enumerate().skip(self.top as usize).take(area.height as usize) {
            let y = area.y + (i as u16 - self.top);
            let width: usize = line.iter().map(|(c, _)| ui::cw(*c)).sum();
            let x0 = area.x + (area.width.saturating_sub(width as u16)) / 2;
            let mut x = x0;
            for (c, style) in line {
                let w = ui::cw(*c) as u16;
                if x + w > area.right() {
                    break;
                }
                let mut tmp = [0u8; 4];
                buf[(x, y)].set_symbol(c.encode_utf8(&mut tmp)).set_style(*style);
                if *qr {
                    buf[(x, y)].modifier = Modifier::empty();
                }
                x += w.max(1);
            }
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => cx.pop(),
            KeyCode::Char('c') => cx.copy(self.url.clone()),
            KeyCode::Up => self.scroll(-1),
            KeyCode::Down => self.scroll(1),
            KeyCode::PageUp => self.scroll(-(self.view as i32 - 1).max(1)),
            KeyCode::PageDown => self.scroll((self.view as i32 - 1).max(1)),
            KeyCode::Home => self.top = 0,
            KeyCode::End => self.scroll(i32::MAX / 2),
            _ => return false,
        }
        true
    }

    fn wheel(&mut self, down: bool) {
        self.scroll(if down { 3 } else { -3 });
    }
}

// ---- 弹层：选择导入的目标设备 ----

pub type OnPick = Box<dyn FnOnce(String, &mut Cx)>;

/// 选择一台设备，再明确按 Enter 发起导入；鼠标只定位和拖选，不触发导入。
pub struct ImportPicker {
    devices: Vec<(String, String)>,
    cursor: usize,
    top: usize,
    on_pick: Option<OnPick>,
    list: Rect,
}

impl ImportPicker {
    pub fn new(devices: Vec<(String, String)>, on_pick: OnPick) -> ImportPicker {
        ImportPicker { devices, cursor: 0, top: 0, on_pick: Some(on_pick), list: Rect::default() }
    }
}

impl Layer for ImportPicker {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rows = self.devices.len().min(14) as u16;
        let rect = ui::centered(area, 96, 58, 0, rows + 4);
        let inner = ui::frame(buf, rect);
        put(buf, inner.x, inner.y, "导入到 Clash", Style::default(), inner.width as usize);
        put(buf, inner.x, inner.y + 1, "↑↓ 选择设备  Enter 导入  Esc 取消", ui::dim(), inner.width as usize);
        self.list = Rect { x: inner.x, y: inner.y + 2, width: inner.width, height: inner.height.saturating_sub(2) };
        let h = self.list.height as usize;
        if h == 0 {
            return;
        }
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + h {
            self.top = self.cursor + 1 - h;
        }
        for (i, (label, _)) in self.devices.iter().enumerate().skip(self.top).take(h) {
            let y = self.list.y + (i - self.top) as u16;
            let style = if i == self.cursor { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            if i == self.cursor {
                ui::clear(buf, Rect { y, height: 1, ..self.list }, style);
            }
            put(buf, self.list.x, y, label, style, self.list.width as usize);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let n = self.devices.len();
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(n.saturating_sub(1)),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = n.saturating_sub(1),
            KeyCode::Enter => {
                if let Some((_, name)) = self.devices.get(self.cursor).cloned() {
                    cx.pop();
                    if let Some(f) = self.on_pick.take() {
                        f(name, cx);
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        let l = self.list;
        if x >= l.x && x < l.right() && y >= l.y && y < l.bottom() {
            let i = self.top + (y - l.y) as usize;
            if i < self.devices.len() {
                self.cursor = i;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_text() {
        let mut row = DeviceRow::new("mac", "Mac", "verge", true, "");
        assert_eq!(row.state(), "未发布");
        row.url = "https://sub.example/sub/d/ABCDEFGHIJ".into();
        row.imported = true;
        assert_eq!(row.state(), "已导入，未启用");
        row.updated = 100;
        assert_eq!(row.cells(100.0 + 7200.0), vec!["Mac", "Verge", "-", "2 小时前", "已导入，未启用"]);
        assert_eq!(detail(&row, 160.0)[1], "订阅 https://sub.example/sub/d/ABCD… · 发布于 1 分钟前（c 复制完整链接）");
        assert_eq!(ago(0, 1.0), "-");
        assert_eq!(ago(10, 20.0), "刚刚");
        let meta: Map<String, Value> =
            serde_json::from_value(json!({"subscription-userinfo": "upload=1073741824; download=536870912; total=10737418240", "fetched_at": 0})).unwrap();
        assert_eq!(airport(&meta, 50.0), "已用 1.5/10 GiB，到期 未知，-下载");
        assert_eq!(error_text("hb: 合成失败：\n错误 x\n", 1), "合成失败：\n错误 x");
        assert_eq!(error_text("Traceback (most recent call last):\n  x\nValueError: bad\n", 1), "bad");
    }

    #[test]
    fn host_keyboard_and_drag() {
        use crate::board::app::Host;
        use crate::board::select::screen_text;
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};

        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-subscriptions").then(|| {
                let page = NetworkPage::new();
                {
                    let mut st = page.st.borrow_mut();
                    st.loaded = true;
                    let mut shot = Snapshot { source: "订阅机".into(), ..Default::default() };
                    let mut row = DeviceRow::new("mac", "Mac", "verge", true, "managed");
                    row.url = "https://sub.example/sub/d/ABCDEFGHIJ".into();
                    shot.rows = vec![row, DeviceRow::new(RAW_ROW, "手机订阅", "统一", false, "")];
                    st.show_snapshot(shot);
                }
                Box::new(page) as Box<dyn Page>
            })
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-subscriptions");
        let mut cx = Cx::default();
        board.start("subscriptions", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 120, 30));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains(KEYS), "{text}");
        assert!(text.contains("订阅源 订阅机 · 自建节点 0 · 上游 -"), "{text}");
        assert!(text.contains("旧覆盖层 managed：o 打开旧覆盖层管理"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        // a 打开确认页，Esc 取消
        key(&mut host, KeyCode::Char('a'));
        assert!(draw(&mut host).contains("Enter 确认  Esc 返回"));
        key(&mut host, KeyCode::Esc);
        assert!(host.layers.is_empty());
        // 手机订阅行：i 打开设备选择（不在舰队时显示错误），v/c 无链接时提示
        key(&mut host, KeyCode::Down);
        assert!(draw(&mut host).contains("手机订阅（统一，只有自建节点"));
        // 拖选：只复制，不触发操作
        let text = draw(&mut host);
        let y = text.lines().position(|l| l.contains(" Mac ")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 20, y);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 20, y);
        assert!(host.layers.is_empty());
        assert!(host.sel.text(&host.screen).contains("Mac"));
        // 打开旧覆盖层子页，Esc 返回
        host.sel.clear();
        key(&mut host, KeyCode::Up);
        key(&mut host, KeyCode::Char('c'));
        key(&mut host, KeyCode::Char('o'));
        assert!(draw(&mut host).contains("旧覆盖层（本机渲染、apply/回退/场景）  Esc 返回订阅页"));
        key(&mut host, KeyCode::Esc);
        assert!(host.layers.is_empty());
    }
}
