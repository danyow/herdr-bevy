//! 流量页签：各 VPS 本计费周期的出入站用量和额度，以及上游订阅的额度；
//! Enter 重新读取当前行（上游行重新下载订阅），s 读取全部，y 复制行，Esc 返回。
//! 设备读取用 traffic::sample/save_state；上游订阅的下载用 clash_compose::airport_refresh。

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use serde_json::Value;

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::ui::{self, Cell, cell};
use super::usage::{self, Sheet, c, level_style, usage_style};
use crate::config::{self, Fleet, truthy};
use crate::monitor::{ago, human};
use crate::pyos::py_str;
use crate::traffic::{self, Usage};

pub const KEYS: &str = "↑↓ 选择  Enter 重新读取当前行  s 读取全部  y 复制行  Esc 返回";
/// 上游订阅行在 names 里的占位。
const AIRPORT: &str = "@airport";
const COLS: [(&str, usize); 8] =
    [("设备", 20), ("本期出站", 10), ("本期入站", 10), ("计费量", 10), ("额度", 9), ("已用比例", 9), ("重置日", 11), ("更新", 12)];
const GIB: f64 = 1073741824.0;
const EXPIRE_WARN_DAYS: f64 = 7.0;

#[derive(Clone)]
pub(super) struct Settings {
    pub(super) enabled: bool,
    pub(super) interval: i64,
    pub(super) warn: f64,
    pub(super) error: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { enabled: true, interval: 600, warn: 80.0, error: 95.0 }
    }
}

pub(super) fn settings(fleet: &Fleet) -> Settings {
    let raw = fleet.raw.get("traffic").and_then(Value::as_object).cloned().unwrap_or_default();
    let interval = match raw.get("interval") {
        Some(Value::Number(n)) if n.as_f64().unwrap_or(0.0) > 0.0 => n.as_f64().unwrap_or(600.0).trunc() as i64,
        _ => 600,
    };
    let (warn, error) = traffic::thresholds(fleet);
    Settings { enabled: raw.get("enabled") != Some(&Value::Bool(false)), interval: interval.max(60), warn, error }
}

#[derive(Clone, Default)]
pub(super) struct Airport {
    pub(super) name: String,
    upload: i128,
    download: i128,
    total: i128,
    expire: i128,
    fetched: f64,
    error: String,
}

impl Airport {
    fn named(name: &str, error: &str) -> Airport {
        Airport { name: name.into(), error: error.into(), ..Default::default() }
    }
    fn used(&self) -> i128 {
        self.upload + self.download
    }
    fn percent(&self) -> Option<f64> {
        (self.total != 0).then(|| self.used() as f64 * 100.0 / self.total as f64)
    }
    fn remaining(&self) -> Option<i128> {
        (self.total != 0).then(|| (self.total - self.used()).max(0))
    }
    fn expire_date(&self) -> String {
        if self.expire != 0 { crate::pyos::strftime_local("%Y-%m-%d", self.expire as f64) } else { String::new() }
    }
}

fn gib(value: i128) -> String {
    format!("{:.1} GiB", value as f64 / GIB)
}

/// clash-upstream-url → upstream
fn name_of(secret: &str) -> String {
    let name = secret.strip_prefix("clash-").unwrap_or(secret);
    let name = name.strip_suffix("-url").unwrap_or(name);
    if !name.is_empty() {
        name.into()
    } else if !secret.is_empty() {
        secret.into()
    } else {
        "上游".into()
    }
}

/// 非数字的字段忽略。
fn parse_userinfo(text: &str) -> Vec<(String, i128)> {
    let mut out: Vec<(String, i128)> = Vec::new();
    for part in text.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        if !key.is_empty() && !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(v) = value.parse::<i128>() {
                match out.iter_mut().find(|(k, _)| k == key) {
                    Some(slot) => slot.1 = v,
                    None => out.push((key.into(), v)),
                }
            }
        }
    }
    out
}

fn from_meta(name: &str, meta: &serde_json::Map<String, Value>) -> Airport {
    let info = meta.get("subscription-userinfo").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let fields = parse_userinfo(&info);
    let get = |k: &str| fields.iter().find(|(f, _)| f == k).map(|(_, v)| *v).unwrap_or(0);
    let fetched = match meta.get("fetched_at") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) if !s.is_empty() => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => *b as i64 as f64,
        _ => 0.0,
    };
    let mut row = Airport {
        name: name.into(),
        upload: get("upload"),
        download: get("download"),
        total: get("total"),
        expire: get("expire"),
        fetched,
        error: String::new(),
    };
    if !meta.is_empty() && fields.is_empty() {
        row.error = "订阅响应里没有流量信息（subscription-userinfo）".into();
    }
    row
}

/// 读缓存，不联网；没有登记 [clash_compose] 时为 None。
pub(super) fn load_airport(fleet: &Fleet) -> Option<Airport> {
    let secret = match crate::clash_compose::airport_secret(fleet.raw.get("clash_compose")) {
        Ok(None) => return None,
        Ok(Some(secret)) => secret,
        Err(e) => return Some(Airport::named("上游", &e)),
    };
    let name = name_of(&secret);
    let path = crate::clash_compose::upstream_meta_path();
    let text = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Airport::named(&name, "本机还没有下载过订阅（只在控制端下载）")),
        Err(e) => return Some(Airport::named(&name, &format!("读取订阅缓存失败：{}", crate::util::os_error(&e, Some(std::path::Path::new(&path)))))),
    };
    let meta = match String::from_utf8(text).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(Value::Object(m)) => m,
        Some(_) => Default::default(),
        None => return Some(Airport::named(&name, "读取订阅缓存失败：订阅缓存不是有效的 JSON")),
    };
    Some(from_meta(&name, &meta))
}

/// 已用比例按流量告警的阈值；到期前 7 天警告，过期报错。
pub(super) fn airport_findings(row: &Airport, config: &Settings, now: f64) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if row.fetched == 0.0 {
        return out;
    }
    if let Some(percent) = row.percent() {
        let text = format!("已用 {} / {}（{percent:.0}%）", gib(row.used()), gib(row.total));
        if percent >= config.error {
            out.push(("error", text));
        } else if percent >= config.warn {
            out.push(("warn", text));
        }
    }
    if row.expire != 0 {
        let days = (row.expire as f64 - now) / 86400.0;
        if days < 0.0 {
            out.push(("error", format!("订阅已于 {} 到期", row.expire_date())));
        } else if days < EXPIRE_WARN_DAYS {
            out.push(("warn", format!("订阅将于 {} 到期（剩 {days:.0} 天）", row.expire_date())));
        }
    }
    out
}

fn airport_summary(row: &Airport, now: f64) -> String {
    let mut parts = Vec::new();
    if row.fetched != 0.0 {
        parts.push(format!("上传 {}  下载 {}", gib(row.upload), gib(row.download)));
        parts.push(match row.percent() {
            Some(p) => format!("已用 {} / {}（{p:.0}%）", gib(row.used()), gib(row.total)),
            None => format!("已用 {}（无总额）", gib(row.used())),
        });
        if row.expire != 0 {
            parts.push(format!("到期 {}", row.expire_date()));
        }
        parts.push(format!("下载于 {}", ago(now - row.fetched)));
    }
    if !row.error.is_empty() {
        parts.push(row.error.clone());
    }
    parts.join("  ")
}

struct Data {
    fleet: Option<Fleet>,
    config: Settings,
    rows: Vec<(String, Usage)>,
    at: f64,
    error: String,
    feed: Option<Airport>,
}

fn state_at() -> f64 {
    let path = crate::paths::state_dir().join("traffic.json");
    let Some(Value::Object(data)) = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return 0.0 };
    match data.get("at") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => *b as i64 as f64,
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// (时间, 各设备的用量)。
pub(super) fn load_state() -> (f64, Vec<(String, Usage)>) {
    let rows = traffic::load_rows();
    let at = if rows.is_empty() && !traffic_rows_present() { 0.0 } else { state_at() };
    (at, rows)
}

fn load() -> Result<Data, String> {
    let fleet = config::load_fleet()?;
    let rows = traffic::load_rows();
    let at = if rows.is_empty() && !traffic_rows_present() { 0.0 } else { state_at() };
    let feed = load_airport(&fleet);
    Ok(Data { config: settings(&fleet), fleet: Some(fleet), rows, at, error: String::new(), feed })
}

/// traffic.json 读得出（rows 为空也算）。
fn traffic_rows_present() -> bool {
    let path = crate::paths::state_dir().join("traffic.json");
    matches!(std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()), Some(Value::Object(_)))
}

fn fmt_g(value: f64) -> String {
    crate::pyformat::format_g(value)
}

/// 按本组最大值缩放的 sparkline；全为 0 时显示最低档。
fn bar(values: &[f64]) -> String {
    let top = values.iter().cloned().fold(0.0f64, f64::max);
    let scaled: Vec<f64> = values.iter().map(|v| if top != 0.0 { v * 100.0 / top } else { 0.0 }).collect();
    usage::sparkline(&scaled, scaled.len())
}

/// 换算成整数：数字取整，字符串按整数解析。
fn py_int(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0).trunc(),
        Value::String(s) => s.trim().parse::<i64>().map(|i| i as f64).unwrap_or(0.0),
        Value::Bool(b) => *b as i64 as f64,
        _ => 0.0,
    }
}

fn right(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.into() } else { format!("{}{text}", " ".repeat(width - n)) }
}

pub struct TrafficPage {
    sheet: Sheet,
    names: Vec<String>,
    fleet: Option<Fleet>,
    config: Settings,
    rows: Vec<(String, Usage)>,
    at: f64,
    error: String,
    feed: Option<Airport>,
    busy: BTreeSet<String>,
    loading: Option<Bg<Result<Data, String>>>,
    again: bool,
    jobs: Vec<Bg<(Vec<String>, String)>>,
}

impl TrafficPage {
    pub fn new() -> TrafficPage {
        let mut sheet = Sheet::new(KEYS, &COLS, 12);
        // 出站、入站与重置日是普通字符串（超宽时以 … 截断），其余是 Rich Text。
        sheet.ellipsis = vec![1, 2, 6];
        TrafficPage {
            sheet,
            names: vec![],
            fleet: None,
            config: Settings::default(),
            rows: vec![],
            at: 0.0,
            error: String::new(),
            feed: None,
            busy: BTreeSet::new(),
            loading: None,
            again: false,
            jobs: vec![],
        }
    }

    fn reload(&mut self) {
        if self.loading.is_some() {
            self.again = true;
            return;
        }
        self.loading = Some(app::spawn(load));
    }

    fn status(&mut self) {
        let mut text = if !self.error.is_empty() {
            format!("读取失败：{}", self.error)
        } else if self.fleet.as_ref().is_some_and(|f| traffic::targets(f).is_empty()) {
            "没有设备登记 [role_params.<设备>.traffic]，登记后运行 hb traffic install <设备>".to_string()
        } else if !self.config.enabled {
            "定时读取已关闭（fleet.toml [traffic] enabled = false），仍可按 s 手动读取".to_string()
        } else if self.at == 0.0 {
            "还没有读取结果，控制端守护进程会定时读取，也可按 s 立即读取".to_string()
        } else {
            format!("最近读取：{}  每 {} 秒一次", ago(usage::now() - self.at), self.config.interval)
        };
        if !self.busy.is_empty() {
            text.push_str("  正在读取…");
        }
        let mut spans = vec![(text, ui::dim())];
        if self.at != 0.0 && self.error.is_empty() {
            spans.extend(usage::legend(
                "    已用比例：",
                [
                    ("green", "正常".into()),
                    ("yellow", format!("≥{}%", fmt_g(self.config.warn))),
                    ("bold red", format!("≥{}%", fmt_g(self.config.error))),
                ],
            ));
        }
        self.sheet.status = spans;
    }

    fn findings(&self, row: &Usage) -> Vec<(&'static str, String)> {
        traffic::findings(row, self.config.warn, self.config.error).unwrap_or_default()
    }

    fn render(&mut self) {
        self.names.clear();
        let Some(fleet) = self.fleet.clone() else {
            self.status();
            self.sheet.set_rows(vec![], vec![]);
            return;
        };
        let now = usage::now();
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        let mut details: Vec<String> = Vec::new();
        for name in traffic::targets(&fleet) {
            let title = fleet.host(&name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.clone());
            let heading = if title == name { title.clone() } else { format!("{title}（{name}）") };
            let row = self.rows.iter().find(|(k, _)| *k == format!("s{name}")).map(|(_, u)| u);
            self.names.push(name.clone());
            let found = row.map(|r| self.findings(r)).unwrap_or_default();
            let level = usage::level_of(found.iter().map(|(l, _)| *l));
            let label = ui::styled(title.clone(), level_style(level));
            let Some(row) = row.filter(|r| truthy(r.get("at"))) else {
                let note = if self.busy.contains(&name) {
                    "读取中…".to_string()
                } else {
                    row.filter(|r| truthy(r.get("error"))).map(|r| r.text("error")).unwrap_or_else(|| "还没有读取".into())
                };
                let mut cells = vec![label];
                cells.extend((0..6).map(|_| cell("")));
                cells.push(c(note.clone(), "dim"));
                rows.push(cells);
                details.push(format!("{heading}\n{note}"));
                continue;
            };
            let style = usage_style(level);
            let num = |k: &str| row.num(k).map(|n| n.f()).unwrap_or(0.0);
            let has_quota = truthy(row.get("quota"));
            let quota = if has_quota { cell(human(num("quota"))) } else { c("未设", "dim") };
            let percent = match row.percent().ok().flatten() {
                Some(p) => ui::styled(format!("{p:.0}%"), style),
                None => c("—", "dim"),
            };
            let when = if self.busy.contains(&name) {
                c("读取中…", "dim")
            } else if truthy(row.get("error")) {
                c(format!("失败 {}", ago(now - num("checked"))), "yellow")
            } else {
                c(ago(now - num("at")), "dim")
            };
            let counted = row.counted().map(|n| n.f()).unwrap_or(0.0);
            rows.push(vec![
                label,
                cell(human(num("tx"))),
                cell(human(num("rx"))),
                ui::styled(human(counted), if has_quota { style } else { Default::default() }),
                quota,
                percent,
                cell(row.reset_on().unwrap_or_default()),
                when,
            ]);
            details.push(self.detail(&heading, row, now));
        }
        if let Some(feed) = self.feed.clone() {
            self.airport_row(&mut rows, &mut details, &feed, now);
        }
        self.status();
        self.sheet.set_rows(rows, details);
    }

    fn airport_row(&mut self, rows: &mut Vec<Vec<Cell>>, details: &mut Vec<String>, feed: &Airport, now: f64) {
        self.names.push(AIRPORT.into());
        let found = airport_findings(feed, &self.config, now);
        let level = usage::level_of(found.iter().map(|(l, _)| *l));
        let label = ui::styled(format!("{}（上游）", feed.name), level_style(level));
        let mut detail = vec![format!("{}（上游订阅，控制端下载时读取响应头 subscription-userinfo，按 GiB 计）", feed.name)];
        detail.extend(found.iter().map(|(lv, t)| format!("[{}] {t}", usage::level_word(lv))));
        let when = if self.busy.contains(AIRPORT) {
            c("下载中…", "dim")
        } else if !feed.error.is_empty() {
            if feed.fetched != 0.0 { c("失败", "yellow") } else { c(feed.error.clone(), "dim") }
        } else {
            c(ago(now - feed.fetched), "dim")
        };
        if feed.fetched == 0.0 {
            let mut cells = vec![label];
            cells.extend((0..6).map(|_| cell("")));
            cells.push(when);
            rows.push(cells);
            detail.push(feed.error.clone());
            details.push(detail.join("\n"));
            return;
        }
        let style = usage_style(level);
        let percent = match feed.percent() {
            Some(p) => ui::styled(format!("{p:.0}%"), style),
            None => c("—", "dim"),
        };
        let total = if feed.total != 0 { cell(gib(feed.total)) } else { c("未知", "dim") };
        let expire = feed.expire_date();
        rows.push(vec![
            label,
            cell(gib(feed.upload)),
            cell(gib(feed.download)),
            ui::styled(gib(feed.used()), if feed.total != 0 { style } else { Default::default() }),
            total,
            percent,
            cell(if expire.is_empty() { "—".into() } else { expire }),
            when,
        ]);
        detail.push(airport_summary(feed, now));
        if let Some(rest) = feed.remaining() {
            detail.push(format!("剩余 {}", gib(rest)));
        }
        detail.push("“本期出站/入站”两列是订阅的上传/下载，“重置日”一列是订阅到期日期；Enter 重新下载订阅刷新额度".into());
        details.push(detail.join("\n"));
    }

    fn detail(&self, heading: &str, row: &Usage, now: f64) -> String {
        let num = |k: &str| row.num(k).map(|n| n.f()).unwrap_or(0.0);
        let mode = row.text("mode");
        let interface = row.text("interface");
        let mut lines = vec![format!(
            "{heading}  网卡 {}  本期 {} – {}  每月 {} 号重置  计费：{}",
            if truthy(row.get("interface")) { interface } else { "?".into() },
            row.text("period_start"),
            row.text("period_end"),
            row.text("reset_day"),
            traffic::mode_label(&mode).map(str::to_string).unwrap_or(mode.clone())
        )];
        if truthy(row.get("error")) {
            lines.push(format!("最近一次读取失败（{}）：{}，以下是上次成功的数据", ago(now - num("checked")), row.text("error")));
        }
        for (level, text) in self.findings(row) {
            lines.push(format!("[{}] {text}", usage::level_word(level)));
        }
        let counted = row.counted().map(|n| n.f()).unwrap_or(0.0);
        if truthy(row.get("quota")) {
            let remaining = (num("quota") - counted).max(0.0);
            lines.push(format!("计费 {} / 额度 {}  剩余 {}", human(counted), human(num("quota")), human(remaining)));
        }
        if row.seeded() {
            let collected = row.collected().map(|n| n.f()).unwrap_or(0.0);
            lines.push(format!(
                "本期已按服务商面板校准：起点 {}，之后自采 {}",
                human(num("seed")),
                human((collected - num("seed_base")).max(0.0))
            ));
        }
        if truthy(row.get("updated")) {
            lines.push(format!("设备上最后一次累计：{}", ago(now - num("updated"))));
        }
        let daily: Vec<Vec<Value>> = row.get("daily").as_array().into_iter().flatten().filter_map(|d| d.as_array().cloned()).collect();
        let start = daily.len().saturating_sub(traffic::RECENT_DAYS as usize);
        let daily = &daily[start..];
        if !daily.is_empty() {
            let col = |d: &Vec<Value>, i: usize| d.get(i).map(py_int).unwrap_or(0.0);
            let tx: Vec<f64> = daily.iter().map(|d| col(d, 2)).collect();
            let rx: Vec<f64> = daily.iter().map(|d| col(d, 1)).collect();
            lines.push(format!("最近 {} 天  出站 {}  入站 {}", daily.len(), bar(&tx), bar(&rx)));
            for d in daily.iter().rev() {
                let day = d.first().map(py_str).unwrap_or_default();
                lines.push(format!("  {day}  出站 {}  入站 {}", right(&human(col(d, 2)), 8), right(&human(col(d, 1)), 8)));
            }
        }
        lines.join("\n")
    }

    fn sample(&mut self, names: Vec<String>, cx: &mut Cx) {
        let mut names: Vec<String> = names.into_iter().filter(|n| !self.busy.contains(n)).collect();
        if let Some(i) = names.iter().position(|n| n == AIRPORT) {
            names.remove(i);
            self.airport_refresh();
        }
        let _ = cx;
        if names.is_empty() {
            return;
        }
        self.busy.extend(names.iter().cloned());
        self.render();
        let wanted = names.clone();
        self.jobs.push(app::spawn(move || {
            let error = (|| -> Result<(), String> {
                let fleet = config::load_fleet()?;
                let names: Vec<String> = wanted.iter().filter(|n| fleet.host(n).is_some()).cloned().collect();
                if names.is_empty() {
                    return Ok(());
                }
                let rows = traffic::sample(&fleet, &names).map_err(|e| e.text().to_string())?;
                traffic::save_state(rows, None).map_err(|e| e.text().to_string())?;
                Ok(())
            })();
            (wanted, error.err().unwrap_or_default())
        }));
    }

    /// 重新下载订阅：下载在后台进行，表格先标“下载中”。
    fn airport_refresh(&mut self) {
        self.busy.insert(AIRPORT.into());
        self.render();
        self.jobs.push(app::spawn(|| {
            let error = (|| -> Result<String, String> {
                let fleet = config::load_fleet()?;
                let secret = fleet.raw.get("clash_compose").and_then(|c| c.get("upstream_secret")).and_then(Value::as_str).unwrap_or("").to_string();
                Ok(match crate::clash_compose::airport_refresh(&fleet)? {
                    None => String::new(),
                    Some(meta) if meta.get("stale").is_some_and(truthy) => "下载失败，显示的是上次缓存".into(),
                    Some(meta) => from_meta(&name_of(&secret), &meta).error,
                })
            })()
            .unwrap_or_else(|e| e);
            (vec![AIRPORT.to_string()], error)
        }));
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(cells) = self.sheet.row_cells() else { return };
        cx.copy(cells.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  "));
        cx.notify("已复制当前行");
    }
}

impl Layer for TrafficPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.sheet.draw(buf, area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.sheet.table.key(k) {
            self.sheet.show_detail();
            return true;
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Enter => {
                if let Some(name) = self.names.get(self.sheet.table.cursor).cloned() {
                    self.sample(vec![name], cx);
                }
            }
            KeyCode::Char('s') => self.sample(self.names.clone(), cx),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        self.sheet.click(x, y);
    }

    fn wheel(&mut self, down: bool) {
        self.sheet.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(result) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match result {
                Ok(d) => {
                    self.fleet = d.fleet;
                    self.config = d.config;
                    self.rows = d.rows;
                    self.at = d.at;
                    self.error = d.error;
                    self.feed = d.feed;
                }
                Err(e) => {
                    // 读取失败：保留设置与上游行，清空设备。
                    self.fleet = None;
                    self.rows.clear();
                    self.at = 0.0;
                    self.error = e;
                }
            }
            self.render();
            if std::mem::take(&mut self.again) {
                self.reload();
            }
        }
        let mut done = Vec::new();
        self.jobs.retain(|job| match job.poll() {
            Some(result) => {
                done.push(result);
                false
            }
            None => true,
        });
        for (names, error) in done {
            for n in &names {
                self.busy.remove(n);
            }
            if !error.is_empty() {
                cx.error(error);
            }
            self.reload();
        }
    }
}

impl Page for TrafficPage {
    fn focus(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(TrafficPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airport_helpers() {
        assert_eq!(name_of("clash-skyfeed-url"), "skyfeed");
        assert_eq!(name_of(""), "上游");
        assert_eq!(name_of("clash--url"), "clash--url");
        let f = parse_userinfo("upload=1; download=2; total=x; expire=5");
        assert_eq!(f, vec![("upload".to_string(), 1), ("download".to_string(), 2), ("expire".to_string(), 5)]);
        assert_eq!(gib(1073741824), "1.0 GiB");
        assert_eq!(bar(&[0.0, 0.0]), "▁▁");
        assert_eq!(bar(&[1.0, 2.0]), "▄█");
    }
}
