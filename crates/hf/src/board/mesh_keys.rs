//! 组网密钥页签：Tailscale 授权密钥与 EasyTier 网络密钥在前，各设备的 Tailscale 设备密钥
//! 按所属宿主机排成树。Enter（或 →）在授权密钥行打开管理弹层：默认打码显示、v 显示完整 key、y 复制、s 粘贴新 key 保存。

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use serde_json::{Map, Value};

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::mesh::Topo;
use super::ui::{self, put};
use crate::config::{self, Fleet};
use crate::pyos::py_str;
use crate::secret;

pub const KEYS: &str = "↑↓ 选择  Enter 查看或替换 Tailscale 授权密钥  y 复制行  Y 复制全部  空格 折叠  ← 上一级  Esc 返回";
const AUTHKEY_DAYS: i64 = 90;
const AUTH_LABEL: &str = "Tailscale 授权密钥";
const ET_LABEL: &str = "EasyTier 网络密钥";
/// 授权密钥与设备密钥状态的重读间隔。
const RELOAD: Duration = Duration::from_secs(300);

// ---- 数据 ----

fn py_int(value: &Value) -> Result<i64, String> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)).ok_or_else(|| "cannot convert float to integer".into()),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => s.trim().replace('_', "").parse().map_err(|_| format!("invalid literal for int() with base 10: {}", crate::pyos::py_repr(value))),
        _ => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type(value))),
    }
}

fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        _ => "str",
    }
}

fn py_float(value: &Value) -> Result<f64, String> {
    match value {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().replace('_', "").parse().map_err(|_| format!("could not convert string to float: {}", crate::pyos::py_repr(value))),
        _ => Err(format!("float() argument must be a string or a real number, not '{}'", py_type(value))),
    }
}

/// 已设置天数（不知道设置时间时为 None）。
fn days_since(at: Option<&Value>) -> Result<Option<i64>, String> {
    match at.filter(|v| config::truthy(v)) {
        None => Ok(None),
        Some(v) => Ok(Some(((crate::pyos::now() - py_float(v)?) / 86400.0).floor() as i64)),
    }
}

/// (已设置天数, 有效期天数)。
fn authkey_age(fleet: &Fleet, secrets: &Map<String, Value>) -> Result<(Option<i64>, i64), String> {
    let days = match fleet.raw.get("tailscale").filter(|v| config::truthy(v)).and_then(|t| t.get("authkey_days")) {
        Some(v) => py_int(v)?,
        None => AUTHKEY_DAYS,
    };
    Ok((days_since(secrets.get("tailscale-authkey.set_at"))?, days))
}

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

/// key[:n] + '…' + key[-m:]
fn mask(key: &str, head: usize, tail: usize) -> String {
    let c = chars(key);
    let h: String = c.iter().take(head).collect();
    let t: String = c[c.len().saturating_sub(tail)..].iter().collect();
    format!("{h}…{t}")
}

/// 授权密钥与 EasyTier 网络密钥的状态文字。
fn key_status() -> (String, String) {
    let work = || -> Result<(String, String), String> {
        let secrets = secret::load_secrets()?;
        let key = secrets.get("tailscale-authkey").map(py_str).unwrap_or_default();
        let fleet = config::load_fleet()?;
        let (used, days) = authkey_age(&fleet, &secrets)?;
        let auth = if key.is_empty() {
            "未设置（回车粘贴）".to_string()
        } else {
            let left = used.map(|u| format!("  已设置 {u} 天，剩余约 {} 天", days - u)).unwrap_or_default();
            format!("{}{left}", mask(&key, 14, 4))
        };
        let name = crate::easytier::SECRET_NAME;
        let value = secrets.get(name).filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
        let age = days_since(secrets.get(&format!("{name}.set_at")))?.map(|d| format!("  已设置 {d} 天")).unwrap_or_default();
        let et = if value.is_empty() { "未生成（首次部署 EasyTier 时生成）".to_string() } else { format!("{}{age}", mask(&value, 4, 4)) };
        Ok((auth, et))
    };
    work().unwrap_or_else(|e| {
        let text = format!("无法读取：{e}");
        (text.clone(), text)
    })
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// datetime.fromisoformat（Z 换成 +00:00）得到的时刻；只认带时区的写法（Tailscale 的 KeyExpiry 都带 Z）。
pub fn parse_iso(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    let num = |s: &str| -> Option<i64> { (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse().ok()).flatten() };
    if b.len() < 16 || !matches!(b[10], b'T' | b' ') {
        return None;
    }
    let (y, m, d) = (num(text.get(0..4)?)?, num(text.get(5..7)?)?, num(text.get(8..10)?)?);
    if b[4] != b'-' || b[7] != b'-' || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let rest = &text[11..];
    let split = rest.find(['Z', '+', '-'])?;
    let (clock, zone) = rest.split_at(split);
    let (hms, frac) = clock.split_once('.').map(|(a, f)| (a, Some(f))).unwrap_or((clock, None));
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
        return None;
    }
    let (h, mi) = (num(parts[0])?, num(parts[1])?);
    let s = if parts.len() == 3 { num(parts[2])? } else { 0 };
    let f = match frac {
        Some(f) => format!("0.{}", num(f).map(|_| f)?).parse::<f64>().ok()?,
        None => 0.0,
    };
    let offset = match zone {
        "Z" => 0,
        z => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (oh, om) = z[1..].split_once(':')?;
            sign * (num(oh)? * 3600 + num(om)? * 60)
        }
    };
    Some((days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + s - offset) as f64 + f)
}

/// 设备 DNS 短名与密钥到期状态，按剩余天数排序。
pub fn device_expiry_rows(warn_days: i64) -> Vec<(String, String)> {
    let argv = vec!["tailscale".to_string(), "status".into(), "--json".into()];
    let Some(out) = crate::hc::run(&argv, Duration::from_secs(10), None) else { return vec![] };
    if !out.status.success() {
        return vec![];
    }
    let Ok(data) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&out.stdout)) else { return vec![] };
    expiry_rows(&data, crate::pyos::now(), warn_days)
}

pub fn expiry_rows(data: &Value, now: f64, warn_days: i64) -> Vec<(String, String)> {
    let empty = Map::new();
    let me = data.get("Self").filter(|v| config::truthy(v)).and_then(Value::as_object).unwrap_or(&empty);
    let mut devices = vec![me];
    if let Some(Value::Object(peers)) = data.get("Peer").filter(|v| config::truthy(v)) {
        devices.extend(peers.values().filter_map(Value::as_object));
    }
    let mut out: Vec<(String, Option<i64>)> = Vec::new();
    for dev in devices {
        let dns = dev.get("DNSName").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
        let name = dns.split('.').next().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let left = dev
            .get("KeyExpiry")
            .filter(|v| config::truthy(v))
            .and_then(|e| parse_iso(&py_str(e)))
            .map(|at| ((at - now) / 86400.0).floor() as i64);
        out.push((name, left));
    }
    out.sort_by_key(|(_, left)| (left.is_none(), left.unwrap_or(0)));
    out.into_iter()
        .map(|(name, left)| {
            let text = match left {
                None => "密钥不过期".to_string(),
                Some(l) if l < 0 => format!("设备密钥已过期 {} 天（需要重新登录）", -l),
                Some(l) => format!("设备密钥 {l} 天后到期{}", if l <= warn_days { "（即将到期）" } else { "" }),
            };
            (name, text)
        })
        .collect()
}

#[derive(Clone, Default)]
struct Info {
    auth: String,
    easytier: String,
    devices: Vec<(String, String)>,
}

fn load_info() -> Info {
    let (auth, easytier) = key_status();
    Info { auth, easytier, devices: device_expiry_rows(30) }
}

// ---- 树 ----

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: String,
    pub depth: usize,
    pub text: String,
    pub detail: String,
    pub authkey: bool,
    pub expandable: bool,
}

/// 按显示宽度补齐。
fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(ui::sw(text))))
}

/// 先授权密钥与 EasyTier 网络密钥，再按宿主机排列设备密钥（父节点在前）。
fn build_rows(fleet: &Fleet, local: &str, info: &Info) -> Vec<Row> {
    let topo = Topo::new(fleet, local);
    let mut known: HashSet<String> = fleet.hosts().map(|h| h.name.clone()).collect();
    known.extend(topo.containers.iter().cloned());
    known.extend(topo.parents.iter().map(|(_, v)| v.clone()));
    known.insert(local.to_string());
    let mut statuses: Vec<(String, String)> = Vec::new();
    for (name, status) in &info.devices {
        if !known.contains(name) {
            continue;
        }
        match statuses.iter_mut().find(|(k, _)| k == name) {
            Some(e) => e.1 = status.clone(),
            None => statuses.push((name.clone(), status.clone())),
        }
    }
    let ordered = topo.ordered(&statuses.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>());
    let titles: Vec<String> = ordered.iter().map(|(n, _)| topo.title(n)).collect();
    let width = [AUTH_LABEL, ET_LABEL].iter().map(|s| ui::sw(s)).chain(titles.iter().map(|t| ui::sw(t))).max().unwrap_or(0);
    let mut rows = Vec::new();
    rows.push(Row {
        key: "authkey".into(),
        depth: 0,
        text: format!("{}  {}", pad(AUTH_LABEL, width), info.auth),
        detail: "回车管理授权密钥：显示、复制或替换。\n剩余天数按设置时间和配置估算。".into(),
        authkey: true,
        expandable: false,
    });
    let et = format!("{}  {}", pad(ET_LABEL, width), info.easytier);
    rows.push(Row {
        key: "easytier".into(),
        depth: 0,
        detail: format!("{et}\n首次部署 EasyTier 时自动生成，保存在舰队机密 easytier-secret。"),
        text: et,
        authkey: false,
        expandable: false,
    });
    let parents: HashSet<&str> = ordered.iter().filter_map(|(_, p)| p.as_deref()).collect();
    // 深度：父节点在前，按已放入的父行推算；子行插在父节点子树的末尾。
    let mut placed: Vec<(String, usize, usize)> = Vec::new(); // (名字, 行号, 深度)
    for ((name, parent), title) in ordered.iter().zip(&titles) {
        let status = statuses.iter().find(|(k, _)| k == name).map(|(_, s)| s.as_str());
        let text = match status {
            Some(s) => format!("{}  {s}", pad(title, width)),
            None => title.clone(),
        };
        let detail = match status {
            Some(s) => format!("{title}  Tailscale {s}\n设备密钥到期后需要重新登录。"),
            None => text.clone(),
        };
        let row = Row { key: format!("host:{name}"), depth: 0, text, detail, authkey: false, expandable: parents.contains(name.as_str()) };
        let (index, depth) = match parent.as_ref().and_then(|p| placed.iter().find(|(n, _, _)| n == p)) {
            Some((_, pi, pd)) => {
                let mut end = pi + 1;
                while end < rows.len() && rows[end].depth > *pd {
                    end += 1;
                }
                (end, pd + 1)
            }
            None => (rows.len(), 0),
        };
        for entry in placed.iter_mut() {
            if entry.1 >= index {
                entry.1 += 1;
            }
        }
        rows.insert(index, Row { depth, ..row });
        placed.push((name.clone(), index, depth));
    }
    rows
}

// ---- 页面 ----

pub struct MeshKeysPage {
    info: Option<Info>,
    rows: Vec<Row>,
    collapsed: HashSet<String>,
    cursor: usize,
    top: usize,
    info_job: Option<Bg<Info>>,
    rows_job: Option<Bg<Result<Vec<Row>, String>>>,
    loaded_at: Option<Instant>,
    /// 授权密钥弹层关闭后置位，下一轮 tick 重读状态。
    dirty: Rc<Cell<bool>>,
    tree_area: Rect,
    detail: ui::TextBox,
}

pub fn page() -> Box<dyn Page> {
    Box::new(MeshKeysPage {
        info: None,
        rows: vec![],
        collapsed: HashSet::new(),
        cursor: 0,
        top: 0,
        info_job: None,
        rows_job: None,
        loaded_at: None,
        dirty: Rc::new(Cell::new(false)),
        tree_area: Rect::default(),
        detail: Default::default(),
    })
}

impl MeshKeysPage {
    fn load_info(&mut self) {
        if self.info_job.is_none() {
            self.loaded_at = Some(Instant::now());
            self.info_job = Some(app::spawn(load_info));
        }
    }

    fn render(&mut self) {
        let Some(info) = self.info.clone() else { return };
        if self.rows_job.is_some() {
            return;
        }
        self.rows_job = Some(app::spawn(move || {
            let fleet = config::load_fleet()?;
            Ok(build_rows(&fleet, &config::load_node().name, &info))
        }));
    }

    /// 可见行（折叠的子树隐藏）：(行号)。
    fn visible(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut hide_below: Option<usize> = None;
        for (i, row) in self.rows.iter().enumerate() {
            if let Some(d) = hide_below {
                if row.depth > d {
                    continue;
                }
                hide_below = None;
            }
            out.push(i);
            if row.expandable && self.collapsed.contains(&row.key) {
                hide_below = Some(row.depth);
            }
        }
        out
    }

    fn current(&self) -> Option<&Row> {
        self.visible().get(self.cursor).map(|&i| &self.rows[i])
    }

    fn set_rows(&mut self, rows: Vec<Row>) {
        let key = self.current().map(|r| r.key.clone());
        self.rows = rows;
        let visible = self.visible();
        if let Some(key) = key {
            if let Some(pos) = visible.iter().position(|&i| self.rows[i].key == key) {
                self.cursor = pos;
            }
        }
        self.cursor = self.cursor.min(visible.len().saturating_sub(1));
        self.update_detail();
    }

    fn update_detail(&mut self) {
        let text = self.current().map(|r| r.detail.clone()).unwrap_or_default();
        self.detail.set(text);
    }

    fn move_to(&mut self, pos: usize) {
        let n = self.visible().len();
        if n == 0 {
            return;
        }
        self.cursor = pos.min(n - 1);
        self.update_detail();
    }

    fn open(&mut self, cx: &mut Cx) {
        if self.current().is_some_and(|r| r.authkey) {
            cx.push(AuthKey::new(self.dirty.clone()));
        }
    }

    /// ←：回到上一级。
    fn back(&mut self) {
        let visible = self.visible();
        let Some(&i) = visible.get(self.cursor) else { return };
        let depth = self.rows[i].depth;
        if depth == 0 {
            return;
        }
        if let Some(pos) = visible[..self.cursor].iter().rposition(|&j| self.rows[j].depth < depth) {
            self.move_to(pos);
        }
    }

    fn fold(&mut self) {
        let Some(row) = self.current().filter(|r| r.expandable).map(|r| r.key.clone()) else { return };
        if !self.collapsed.remove(&row) {
            self.collapsed.insert(row);
        }
        self.update_detail();
    }

    fn copy_all(&self, cx: &mut Cx) {
        let lines: Vec<String> = self.rows.iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.text)).collect();
        cx.copy(lines.join("\n"));
    }

    /// 每个可见行的前缀：引导线与折叠图标（顶层没有引导线，子行用 ├── └── │）。
    fn prefixes(&self, visible: &[usize]) -> Vec<String> {
        visible
            .iter()
            .map(|&i| {
                let row = &self.rows[i];
                let mut prefix = String::new();
                // 祖先各层：之后还有同级兄弟时画 │。
                for level in 1..row.depth {
                    let more = self.has_sibling_after(i, level);
                    prefix.push_str(if more { "│   " } else { "    " });
                }
                if row.depth > 0 {
                    prefix.push_str(if self.has_sibling_after(i, row.depth) { "├── " } else { "└── " });
                }
                if row.expandable {
                    prefix.push_str(if self.collapsed.contains(&row.key) { "▶ " } else { "▼ " });
                }
                prefix
            })
            .collect()
    }

    /// 第 i 行在 level 层的祖先（或自身）之后是否还有同级行。
    fn has_sibling_after(&self, i: usize, level: usize) -> bool {
        for row in &self.rows[i + 1..] {
            if row.depth < level {
                return false;
            }
            if row.depth == level {
                return true;
            }
        }
        false
    }
}

impl Layer for MeshKeysPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        if area.height < 4 {
            return;
        }
        let w = area.width.saturating_sub(2) as usize;
        let mut y = area.y;
        for line in ui::wrap(KEYS, w) {
            put(buf, area.x + 1, y, &line, ui::dim(), w);
            y += 1;
        }
        let detail = self.current().map(|r| r.detail.clone()).unwrap_or_default();
        let detail_h: u16 = if detail.trim().is_empty() { 0 } else { 5 };
        self.detail.set(detail);
        let tree_h = area.bottom().saturating_sub(y).saturating_sub(detail_h);
        self.tree_area = Rect { x: area.x, y, width: area.width, height: tree_h };
        let visible = self.visible();
        let h = tree_h as usize;
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if h > 0 && self.cursor >= self.top + h {
            self.top = self.cursor + 1 - h;
        }
        let prefixes = self.prefixes(&visible);
        for (pos, (&i, prefix)) in visible.iter().zip(&prefixes).enumerate().skip(self.top).take(h) {
            let row_y = y + (pos - self.top) as u16;
            let style = if pos == self.cursor { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            let x = put(buf, area.x, row_y, prefix, ui::dim(), area.width as usize);
            put(buf, x, row_y, &self.rows[i].text, style, area.right().saturating_sub(x) as usize);
        }
        if detail_h > 0 {
            let dy = area.bottom() - detail_h;
            ui::rule(buf, area.x, dy, area.width);
            self.detail.draw(buf, Rect { x: area.x, y: dy + 1, width: area.width, height: detail_h - 1 }, Style::default());
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        let n = self.visible().len();
        let page = (self.tree_area.height as usize).saturating_sub(1).max(1);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_to(self.cursor.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.move_to(self.cursor + 1),
            KeyCode::PageUp => self.move_to(self.cursor.saturating_sub(page)),
            KeyCode::PageDown => self.move_to(self.cursor + page),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(n.saturating_sub(1)),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.open(cx),
            KeyCode::Left | KeyCode::Char('h') => self.back(),
            KeyCode::Char(' ') => self.fold(),
            KeyCode::Char('y') => {
                if let Some(text) = self.current().map(|r| r.text.clone()).filter(|t| !t.is_empty()) {
                    cx.copy(text);
                }
            }
            KeyCode::Char('Y') => self.copy_all(cx),
            KeyCode::Char('r') => self.render(),
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        let a = self.tree_area;
        if y < a.y || y >= a.bottom() {
            return;
        }
        let pos = self.top + (y - a.y) as usize;
        if pos < self.visible().len() {
            self.move_to(pos);
            if double {
                self.open(cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        if down { self.move_to(self.cursor + 3) } else { self.move_to(self.cursor.saturating_sub(3)) }
    }

    fn tick(&mut self, cx: &mut Cx) {
        if self.dirty.replace(false) {
            self.load_info();
        }
        if let Some(info) = self.info_job.as_ref().and_then(Bg::poll) {
            self.info_job = None;
            self.info = Some(info);
            self.render();
        }
        if let Some(rows) = self.rows_job.as_ref().and_then(Bg::poll) {
            self.rows_job = None;
            match rows {
                Ok(rows) => self.set_rows(rows),
                Err(e) => cx.error(e),
            }
        }
    }
}

impl Page for MeshKeysPage {
    fn focus(&mut self, _cx: &mut Cx) {
        if self.loaded_at.is_none() {
            self.load_info();
        } else {
            self.render();
        }
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        if self.loaded_at.is_some_and(|t| t.elapsed() >= RELOAD) {
            self.load_info();
        } else {
            self.render();
        }
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

// ---- 弹层：管理 Tailscale 授权密钥 ----

const AK_KEYS: &str = "v 显示/隐藏完整 key  y 复制  s 粘贴新 key  Esc 返回";
const AK_PLACEHOLDER: &str = "粘贴新的 auth key 后回车保存（Tailscale 后台 → Settings → Keys → Generate auth key）；Esc 取消";

/// 查看（默认打码）、复制、替换 tailscale auth key。
pub struct AuthKey {
    revealed: bool,
    input: Option<ui::Input>,
    show: String,
    key: String,
    saving: Option<Bg<Result<(), String>>>,
    closed: Rc<Cell<bool>>,
}

/// 读取 key（失败时为空）与有效期。
fn read_key() -> (String, Option<(Option<i64>, i64)>) {
    let secrets = secret::load_secrets().ok();
    let key = secrets.as_ref().and_then(|s| s.get("tailscale-authkey")).map(py_str).unwrap_or_default();
    let age = secrets.as_ref().and_then(|s| config::load_fleet().ok().and_then(|f| authkey_age(&f, s).ok()));
    (key, age)
}

impl AuthKey {
    pub fn new(closed: Rc<Cell<bool>>) -> AuthKey {
        let mut me = AuthKey { revealed: false, input: None, show: String::new(), key: String::new(), saving: None, closed };
        me.refresh();
        me
    }

    fn refresh(&mut self) {
        let (key, age) = read_key();
        let text = if self.revealed {
            key.clone()
        } else if key.is_empty() {
            "未设置".into()
        } else {
            mask(&key, 14, 4)
        };
        let age = match age {
            Some((Some(used), days)) => format!("\n已设置 {used} 天，有效期 {days} 天，剩余约 {} 天", days - used),
            _ => String::new(),
        };
        self.key = key;
        self.show = format!("tailscale auth key：{text}{age}");
    }

    fn submit(&mut self, cx: &mut Cx) {
        let value = self.input.as_ref().map(|i| i.value.trim().to_string()).unwrap_or_default();
        if !value.starts_with("tskey-") {
            cx.warn("看起来不是 tailscale auth key（应以 tskey- 开头）");
            return;
        }
        self.input = None;
        self.saving = Some(app::spawn(move || {
            let mut data = secret::load_secrets()?;
            data.insert("tailscale-authkey".into(), Value::String(value));
            data.insert("tailscale-authkey.set_at".into(), Value::from(crate::pyos::now() as i64));
            secret::save_secrets(&data).map(|_| ())
        }));
    }

    fn close(&mut self, cx: &mut Cx) {
        self.closed.set(true);
        cx.pop();
    }
}

impl Layer for AuthKey {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let lines = self.show.split('\n').count() as u16;
        let height = 2 + 2 + lines + 1 + if self.input.is_some() { 4 } else { 0 };
        let inner = ui::frame(buf, ui::centered(area, 96, 90, 0, height));
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        let w = inner.width as usize;
        let mut y = inner.y;
        for line in self.show.split('\n') {
            put(buf, inner.x, y, line, Style::default(), w);
            y += 1;
        }
        if let Some(input) = &self.input {
            y += 1;
            // 密码框：只显示圆点。
            let masked = ui::Input { value: "•".repeat(input.value.chars().count()), cursor: input.cursor };
            masked.draw(buf, Rect { x: inner.x, y, width: inner.width, height: 3 }, AK_PLACEHOLDER);
            y += 3;
        }
        put(buf, inner.x, y, AK_KEYS, ui::dim(), w);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if let Some(input) = self.input.as_mut() {
            match k.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => self.submit(cx),
                _ => {
                    input.key(k);
                }
            }
            return true;
        }
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => self.close(cx),
            KeyCode::Char('v') => {
                self.revealed = !self.revealed;
                self.refresh();
            }
            KeyCode::Char('y') => {
                if !self.key.is_empty() {
                    cx.copy(self.key.clone());
                }
            }
            KeyCode::Char('s') => self.input = Some(ui::Input::default()),
            _ => return false,
        }
        true
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(done) = self.saving.as_ref().and_then(Bg::poll) {
            self.saving = None;
            match done {
                Ok(()) => {
                    self.refresh();
                    cx.notify("已保存新的 auth key（加密后同步到各节点）");
                }
                Err(e) => cx.error(e),
            }
        }
    }

    fn typing(&self) -> bool {
        self.input.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso_and_expiry() {
        assert_eq!(parse_iso("1970-01-02T00:00:00Z"), Some(86400.0));
        assert_eq!(parse_iso("2024-03-01T00:00:00.5Z"), Some(1709251200.5));
        assert_eq!(parse_iso("2024-03-01T08:00:00+08:00"), Some(1709251200.0));
        assert_eq!(parse_iso("2024-03-01T00:00:00"), None);
        let now = 1709251200.0; // 2024-03-01
        let data = json!({"Self": {"DNSName": "ctl-linux.ts.net.", "KeyExpiry": "2024-03-11T00:00:00Z"},
            "Peer": {"a": {"DNSName": "mac.ts.net.", "KeyExpiry": "2024-02-28T12:00:00Z"},
                     "b": {"DNSName": "vps.ts.net."}, "c": {"DNSName": ""},
                     "d": {"DNSName": "far.x.", "KeyExpiry": "2025-03-01T00:00:00Z"}}});
        assert_eq!(expiry_rows(&data, now, 30), vec![
            ("mac".to_string(), "设备密钥已过期 2 天（需要重新登录）".to_string()),
            ("ctl-linux".to_string(), "设备密钥 10 天后到期（即将到期）".to_string()),
            ("far".to_string(), "设备密钥 365 天后到期".to_string()),
            ("vps".to_string(), "密钥不过期".to_string()),
        ]);
    }

    #[test]
    fn rows_tree() {
        let text = "[nodes.ctl-linux]\nuser = \"a\"\n[nodes.box]\nparent = \"ctl-linux\"\n[nodes.mac]\nuser = \"a\"\n[node_aliases]\nctl-linux = \"ctl\"\n";
        let fleet = config::parse_fleet(config::parse_text(text).unwrap(), false).unwrap();
        let info = Info {
            auth: "A".into(),
            easytier: "E".into(),
            devices: vec![("box".into(), "设备密钥 3 天后到期（即将到期）".into()), ("mac".into(), "密钥不过期".into()), ("nope".into(), "x".into())],
        };
        let rows = build_rows(&fleet, "ctl-linux", &info);
        let got: Vec<(usize, &str, bool)> = rows.iter().map(|r| (r.depth, r.text.as_str(), r.expandable)).collect();
        assert_eq!(got, vec![
            (0, "Tailscale 授权密钥  A", false),
            (0, "EasyTier 网络密钥   E", false),
            (0, "ctl（本机）", true),
            (1, "box（容器）         设备密钥 3 天后到期（即将到期）", false),
            (0, "mac                 密钥不过期", false),
        ]);
        assert_eq!(rows[2].detail, "ctl（本机）");
        let mut page = MeshKeysPage {
            info: None, rows, collapsed: HashSet::new(), cursor: 2, top: 0, info_job: None, rows_job: None, loaded_at: None,
            dirty: Rc::new(Cell::new(false)), tree_area: Rect::default(), detail: Default::default(),
        };
        let vis = page.visible();
        assert_eq!(page.prefixes(&vis), vec!["", "", "▼ ", "└── ", ""]);
        page.fold();
        assert_eq!(page.visible().len(), 4);
        page.fold();
        page.move_to(3);
        page.back();
        assert_eq!(page.cursor, 2);
    }

    /// 用 Buffer 驱动看板：子页签、树的键盘流程、弹层与拖选（不读取真实机密与配置）。
    #[test]
    fn host_keyboard_and_drag() {
        use crate::board::app::Host;
        use crate::board::select::screen_text;
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};

        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-mesh-keys").then(|| {
                let text = "[nodes.ctl-linux]\nuser = \"a\"\n[nodes.box]\nparent = \"ctl-linux\"\n";
                let fleet = config::parse_fleet(config::parse_text(text).unwrap(), false).unwrap();
                let info = Info { auth: "tskey-x…1234".into(), easytier: "E".into(), devices: vec![("box".into(), "密钥不过期".into())] };
                let rows = build_rows(&fleet, "ctl-linux", &info);
                Box::new(MeshKeysPage {
                    info: None, rows, collapsed: HashSet::new(), cursor: 0, top: 0, info_job: None, rows_job: None,
                    loaded_at: Some(Instant::now()), dirty: Rc::new(Cell::new(false)), tree_area: Rect::default(), detail: Default::default(),
                }) as Box<dyn Page>
            })
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-mesh-keys");
        let mut cx = Cx::default();
        board.start("mesh-keys", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 120, 30));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains("组网密钥"), "{text}");
        assert!(text.contains("▼ ctl-linux（本机）") && text.contains("└── box（容器）"), "{text}");
        assert!(text.contains("回车管理授权密钥"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        // 拖选树行：只复制，不打开弹层
        let y = text.lines().position(|l| l.starts_with("Tailscale 授权密钥")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 0, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 12, y + 1);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 12, y + 1);
        assert!(host.layers.is_empty());
        let copied = host.sel.text(&host.screen);
        assert!(copied.starts_with("Tailscale 授权密钥"), "{copied:?}");
        // 空格只折叠可展开的行；在本机行折叠后容器隐藏
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Char(' '));
        assert!(draw(&mut host).contains("▶ ctl-linux（本机）"));
        assert!(!draw(&mut host).contains("box（容器）"));
        key(&mut host, KeyCode::Char(' '));
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Left);
        assert!(draw(&mut host).lines().any(|l| l.starts_with("ctl-linux（本机）")), "详情应显示宿主机");
        // Enter 只在授权密钥行打开弹层
        key(&mut host, KeyCode::Enter);
        assert!(host.layers.is_empty());
        key(&mut host, KeyCode::Home);
        key(&mut host, KeyCode::Esc);
        assert!(!draw(&mut host).contains("回车管理授权密钥"), "Esc 回到上一个页签");
    }
}
