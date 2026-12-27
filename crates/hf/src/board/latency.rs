//! 线路页签：可拖选的延迟矩阵、设备对的路径详情与容器线路、筛选、
//! 准备与扫描（含精测）、Esc 中断。
//!
//! - 矩阵、详情、就绪度、状态摘要与扫描都用 `latency` 模块（与 `hb latency status/scan` 相同的实现）。
//! - 准备（安装延迟探测授权，latency_prepare::prepare）与容器线路测量（container_probe）也在本程序中执行，进度逐行传回。
//!
//! 所有文字（操作键、状态、错误、矩阵与表格）都画在屏幕上，可以拖选复制；鼠标单击只定位，双击等同 Enter。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::{self, Cx, Layer, Page};
use super::ui::{self, put};
use crate::config::{self, Fleet};
use crate::container_probe::{self, ContainerResult};
use crate::latency::{self as lat, Cancel, PathResult, Snapshot};
use crate::latency_worker::PathSpec;

const KEYS_MATRIX: &str = "方向键 选择  Enter 路径详情  f 筛选  a/A 准备  s/S 扫描  Esc 返回";
const KEYS_DETAIL: &str = "方向键 选择  p 精测当前路径  P 精测全部路径  Esc 返回矩阵";
const KEYS_DETAIL_BOXES: &str = "方向键 选择  p 精测当前路径  P 精测全部路径  最后一行再按 ↓ 进入容器表  Esc 返回矩阵";
const CONTAINER_TITLE: &str = "容器 · 仅本机发起，测的是挂载实际使用的连接 · 方向键进入  p 测当前线路  P 测全部";
const LOAD_ERROR: &str = "读取连接延迟失败：";
const FILTERS: [(&str, &str); 5] =
    [("all", "全部设备"), ("ready", "仅已准备设备"), ("success", "仅已有成功结果"), ("failure", "仅失败或未测"), ("stale", "仅旧数据")];
const DETAIL_COLS: [&str; 13] = ["路径", "稳定性", "冷启动", "P50", "P95", "P99", "抖动", "超时", "重传", "下行", "状态", "更新时间", "错误"];
const BOX_COLS: [&str; 10] = ["容器", "线路", "到宿主机", "进容器", "合计", "P50", "P95", "抖动", "更新时间", "原因"];

fn short_word(status: &str) -> Option<&'static str> {
    Some(match status {
        "partial" => "部分",
        "no_path" => "无路径",
        "unauthorized" => "未授权",
        "offline" => "离线",
        _ => return None,
    })
}

fn word(status: &str, default: &str) -> String {
    short_word(status).or_else(|| lat::status_word(status)).unwrap_or(default).to_string()
}

fn ms(value: Option<f64>) -> String {
    value.map(|v| format!("{v:.0}ms")).unwrap_or_else(|| "—".into())
}

fn percent(value: Option<f64>) -> String {
    value.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "—".into())
}

fn rate(value: Option<f64>) -> String {
    match value {
        None => "—".into(),
        Some(v) if v >= 1024.0 => format!("{:.1}MB/s", v / 1024.0),
        Some(v) => format!("{v:.0}KB/s"),
    }
}

fn stamp(ts: f64) -> String {
    crate::pyos::strftime_local("%m-%d %H:%M", ts)
}

fn now() -> f64 {
    crate::pyos::now()
}

/// 格子里的线路缩写。
fn path_short(path: &PathSpec) -> String {
    let short = |name: &str| -> String {
        match name {
            "direct" => "直".into(),
            "clash" => "C".into(),
            "tailscale" => "TS".into(),
            "system" => "系".into(),
            "wireguard" => "WG".into(),
            other => other.chars().take(3).collect(),
        }
    };
    if path.jump.is_empty() { short(&path.local_route) } else { format!("{}-{}", short(&path.first_hop), short(&path.second_hop)) }
}

#[derive(Clone, Debug, Default)]
struct Ready {
    ready: bool,
    status: String,
    reason: String,
}

fn readiness_of(fleet: &Fleet, sources: &[String]) -> BTreeMap<String, Ready> {
    let local = lat::local_device_name(fleet);
    sources
        .iter()
        .map(|s| {
            let (ready, status, reason) = lat::source_ready(fleet, s, &local);
            (s.clone(), Ready { ready, status: status.into(), reason })
        })
        .collect()
}

/// 后台读出的线路页输入；不触发任何探测。
struct ViewState {
    fleet: Fleet,
    snapshot: Snapshot,
    readiness: BTreeMap<String, Ready>,
    stale: bool,
    outdated: Vec<String>,
}

fn load_view_state() -> Result<ViewState, String> {
    let fleet = config::load_fleet()?;
    let (snapshot, stale, outdated) = {
        let topology = lat::Topology::new(&fleet);
        let cache = lat::load_cache(&fleet);
        let stale = cache.as_ref().is_some_and(|c| c.stale);
        let previous = cache.filter(|c| c.compatible).map(|c| c.snapshot);
        let snapshot = topology.merge_snapshot(previous, None)?;
        (snapshot, stale, lat::outdated_receivers(&fleet, &topology.local))
    };
    let readiness = readiness_of(&fleet, &snapshot.sources);
    Ok(ViewState { fleet, snapshot, readiness, stale, outdated })
}

struct Prepared {
    summary: String,
    sources: bool,
    targets: bool,
    partial: bool,
}

/// 先只读预检远端工具，再生成源密钥、写入探测公钥并发布、下发接收端授权；进度逐行传回。
fn run_prepare(sources: &[String], tx: &Sender<Msg>) -> Result<Prepared, String> {
    let fleet = config::load_fleet()?;
    // fleet.toml 的写法超出 tomlkit.rs 的改写范围时在任何副作用之前报错。
    let context = lat::prepare_context(&fleet, sources, true)?;
    let progress = Mutex::new(tx.clone());
    let sink = |line: &str| {
        let _ = progress.lock().unwrap().send(Msg::Progress(line.to_string()));
    };
    let outcome = crate::latency_prepare::prepare(&fleet, sources, &context, &sink);
    let fresh = config::load_fleet()?;
    Ok(Prepared {
        summary: outcome.summary(&fresh),
        sources: !outcome.succeeded_sources.is_empty(),
        targets: !outcome.succeeded_targets.is_empty(),
        partial: outcome.partial(),
    })
}

// ---- 后台消息 ----

enum Msg {
    Loaded(u64, Result<ViewState, String>),
    Progress(String),
    Result(PathResult),
    Source(String, String, String),
    Readiness(Fleet),
    SetError(String),
    /// 准备或扫描结束：错误（为空表示成功）与成功时的状态文字。
    JobDone { error: String, status: String },
    Box(ContainerResult),
    BoxDone { error: String },
}

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Matrix,
    Detail,
    Boxes,
}

/// 单元格光标的矩阵表格：列宽按内容自动取，光标列总在可见范围内。
#[derive(Default)]
struct Grid {
    header: Vec<String>,
    rows: Vec<Vec<ui::Cell>>,
    row: usize,
    col: usize,
    top: usize,
    left: usize,
    area: Rect,
    widths: Vec<usize>,
}

impl Grid {
    fn widths(&self) -> Vec<usize> {
        (0..self.header.len())
            .map(|c| self.rows.iter().filter_map(|r| r.get(c)).map(|x| ui::sw(&x.text)).chain([ui::sw(&self.header[c])]).max().unwrap_or(0))
            .collect()
    }

    fn move_to(&mut self, row: usize, col: usize) {
        self.row = row.min(self.rows.len().saturating_sub(1));
        self.col = col.min(self.header.len().saturating_sub(1));
    }

    fn body(&self) -> usize {
        (self.area.height as usize).saturating_sub(1).max(1)
    }

    fn key(&mut self, k: &KeyEvent) -> bool {
        let page = self.body().saturating_sub(1).max(1);
        match k.code {
            KeyCode::Up => self.move_to(self.row.saturating_sub(1), self.col),
            KeyCode::Down => self.move_to(self.row + 1, self.col),
            KeyCode::Left => self.move_to(self.row, self.col.saturating_sub(1)),
            KeyCode::Right => self.move_to(self.row, self.col + 1),
            KeyCode::PageUp => self.move_to(self.row.saturating_sub(page), self.col),
            KeyCode::PageDown => self.move_to(self.row + page, self.col),
            KeyCode::Home => self.move_to(0, self.col),
            KeyCode::End => self.move_to(self.rows.len().saturating_sub(1), self.col),
            _ => return false,
        }
        true
    }

    fn cell_at(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let a = self.area;
        if x < a.x || x >= a.right() || y <= a.y || y >= a.bottom() {
            return None;
        }
        let row = self.top + (y - a.y - 1) as usize;
        if row >= self.rows.len() {
            return None;
        }
        let mut cx = a.x;
        for c in self.left..self.widths.len() {
            let w = self.widths[c] as u16 + 2;
            if x >= cx && x < cx + w {
                return Some((row, c));
            }
            cx += w;
        }
        None
    }

    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        ui::clear(buf, area, Style::default());
        if area.height == 0 || self.header.is_empty() {
            return;
        }
        self.widths = self.widths();
        let h = self.body();
        if self.row < self.top {
            self.top = self.row;
        } else if self.row >= self.top + h {
            self.top = self.row + 1 - h;
        }
        if self.col < self.left {
            self.left = self.col;
        }
        while self.left < self.col && self.widths[self.left..=self.col].iter().map(|w| w + 2).sum::<usize>() > area.width as usize {
            self.left += 1;
        }
        let mut x = area.x;
        for c in self.left..self.header.len() {
            let w = self.widths[c];
            x = put(buf, x, area.y, &format!(" {} ", ui::fit(&self.header[c], w)), ui::bold(), area.right().saturating_sub(x) as usize);
        }
        for (i, row) in self.rows.iter().enumerate().skip(self.top).take(h) {
            let y = area.y + 1 + (i - self.top) as u16;
            let base = if i % 2 == 1 { Style::default().bg(Color::Indexed(235)) } else { Style::default() };
            let mut x = area.x;
            for c in self.left..self.header.len() {
                let w = self.widths[c];
                let cell = row.get(c).cloned().unwrap_or_default();
                let mut style = base.patch(cell.style);
                if i == self.row && c == self.col {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                x = put(buf, x, y, &format!(" {} ", ui::fit(&cell.text, w)), style, area.right().saturating_sub(x) as usize);
            }
        }
    }
}

fn auto_table(headers: &[&str], rows: Vec<Vec<ui::Cell>>, old: &ui::Table) -> ui::Table {
    let cols = headers
        .iter()
        .enumerate()
        .map(|(c, h)| ui::Column {
            label: h.to_string(),
            width: rows.iter().filter_map(|r| r.get(c)).map(|x| ui::sw(&x.text)).chain([ui::sw(h)]).max().unwrap_or(0),
        })
        .collect();
    let mut table = ui::Table::new(cols);
    table.zebra = true;
    table.cursor = old.cursor;
    table.top = old.top;
    table.hscroll = old.hscroll;
    table.area = old.area;
    table.set_rows(rows);
    table
}

struct BoxItem {
    name: String,
    spec: String,
    label: String,
}

pub struct St {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    fleet: Option<Fleet>,
    snapshot: Option<Snapshot>,
    readiness: BTreeMap<String, Ready>,
    loaded: bool,
    loading: bool,
    reload_again: bool,
    epoch: u64,
    stale: bool,
    outdated: Vec<String>,
    filter: &'static str,
    detail_mode: bool,
    detail_source: String,
    detail_target: String,
    busy: bool,
    cancel: Option<Arc<Cancel>>,
    box_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    box_cancelled: bool,
    status_text: String,
    error_text: String,
    focus: Focus,
    grid: Grid,
    detail: ui::Table,
    boxes: ui::Table,
    box_items: Vec<BoxItem>,
    box_results: BTreeMap<String, ContainerResult>,
}

type Shared = Rc<RefCell<St>>;

impl St {
    fn new() -> St {
        let (tx, rx) = channel();
        St {
            tx,
            rx,
            fleet: None,
            snapshot: None,
            readiness: BTreeMap::new(),
            loaded: false,
            loading: false,
            reload_again: false,
            epoch: 0,
            stale: false,
            outdated: Vec::new(),
            filter: "all",
            detail_mode: false,
            detail_source: String::new(),
            detail_target: String::new(),
            busy: false,
            cancel: None,
            box_cancel: None,
            box_cancelled: false,
            status_text: String::new(),
            error_text: String::new(),
            focus: Focus::Matrix,
            grid: Grid::default(),
            detail: ui::Table::new(Vec::new()),
            boxes: ui::Table::new(Vec::new()),
            box_items: Vec::new(),
            box_results: BTreeMap::new(),
        }
    }

    fn local(&self) -> String {
        self.fleet.as_ref().map(lat::local_device_name).unwrap_or_default()
    }

    fn name(&self, source: &str) -> String {
        match &self.fleet {
            Some(f) => lat::display_name(f, source, &lat::local_device_name(f)),
            None => source.to_string(),
        }
    }

    // ---- 读取 ----

    fn reload(&mut self) {
        if self.loading {
            self.reload_again = true;
            return;
        }
        self.loading = true;
        let epoch = self.epoch;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Loaded(epoch, load_view_state()));
        });
    }

    fn apply_state(&mut self, epoch: u64, state: Result<ViewState, String>) {
        self.loading = false;
        if self.reload_again {
            self.reload_again = false;
            self.reload();
        }
        if self.busy || epoch != self.epoch {
            return;
        }
        let state = match state {
            Ok(s) => s,
            Err(e) => {
                self.error_text = format!("{LOAD_ERROR}{e}");
                return;
            }
        };
        if self.error_text.starts_with(LOAD_ERROR) {
            self.error_text.clear();
        }
        self.fleet = Some(state.fleet);
        self.snapshot = Some(state.snapshot);
        self.readiness = state.readiness;
        self.stale = state.stale;
        self.outdated = state.outdated;
        self.loaded = true;
        self.render_matrix();
    }

    fn poll(&mut self, cx: &mut Cx) {
        let msgs: Vec<Msg> = self.rx.try_iter().collect();
        for msg in msgs {
            match msg {
                Msg::Loaded(epoch, state) => self.apply_state(epoch, state),
                Msg::Progress(line) => self.status_text = line,
                Msg::Result(result) => {
                    if let Some(s) = self.snapshot.as_mut() {
                        s.with_result(result);
                    }
                    if self.detail_mode { self.render_detail() } else { self.render_matrix() }
                }
                Msg::Source(source, status, reason) => {
                    if let Some(s) = self.snapshot.as_mut() {
                        s.scanning.remove(&source);
                    }
                    if status != "normal" {
                        // 扫描开始的 scanning 不是错误，只更新行标签。
                        if status != "scanning" {
                            let text = if reason.is_empty() { status.clone() } else { reason.clone() };
                            self.error_text = format!("{}：{text}", self.name(&source));
                        }
                        self.readiness.insert(source, Ready { ready: false, status, reason });
                    }
                    self.render_matrix();
                }
                Msg::Readiness(fleet) => {
                    let sources = self.snapshot.as_ref().map(|s| s.sources.clone()).unwrap_or_default();
                    self.readiness = readiness_of(&fleet, &sources);
                    self.fleet = Some(fleet);
                }
                Msg::SetError(text) => self.error_text = text,
                Msg::JobDone { error, status } => {
                    if !error.is_empty() {
                        self.error_text = error;
                    }
                    self.busy = false;
                    self.epoch += 1;
                    self.cancel = None;
                    self.status_text = if self.error_text.is_empty() { status } else { String::new() };
                    self.render_matrix();
                    if self.detail_mode {
                        self.render_detail();
                    }
                }
                Msg::Box(result) => {
                    self.box_results.insert(container_probe::result_key(&result.container, &result.spec), result);
                    self.render_boxes();
                }
                Msg::BoxDone { error } => {
                    if !error.is_empty() {
                        self.error_text = error;
                    }
                    self.busy = false;
                    self.box_cancel = None;
                    self.status_text = if self.box_cancelled { "容器测量已中断".into() } else { String::new() };
                    self.box_cancelled = false;
                    self.render_boxes();
                }
            }
        }
        let _ = cx;
    }

    // ---- 矩阵 ----

    fn filtered_sources(&self) -> Vec<String> {
        let Some(snap) = &self.snapshot else { return Vec::new() };
        let sources = snap.sources.clone();
        let any = |source: &str, f: &dyn Fn(&lat::Cell) -> bool| snap.targets.iter().any(|t| f(&snap.cell(source, t)));
        match self.filter {
            "ready" => sources.into_iter().filter(|s| self.readiness.get(s).is_some_and(|r| r.ready)).collect(),
            "success" => sources.into_iter().filter(|s| any(s, &|c| c.best.is_some())).collect(),
            "failure" => sources
                .into_iter()
                .filter(|s| any(s, &|c| ["failed", "partial", "unmeasured", "offline", "unauthorized"].contains(&c.status)))
                .collect(),
            "stale" => {
                let threshold = now() - lat::STALE_SECONDS;
                sources.into_iter().filter(|s| any(s, &|c| c.best.as_ref().is_some_and(|b| b.updated_at < threshold))).collect()
            }
            _ => sources,
        }
    }

    fn selected_pair(&self) -> (String, String) {
        let Some(snap) = &self.snapshot else { return (String::new(), String::new()) };
        let sources = self.filtered_sources();
        let source = sources.get(self.grid.row).cloned().unwrap_or_default();
        let target = if self.grid.col > 0 { snap.targets.get(self.grid.col - 1).cloned().unwrap_or_default() } else { String::new() };
        (source, target)
    }

    fn row_label(&self, fleet: &Fleet, source: &str) -> String {
        let mut label = lat::display_name(fleet, source, &lat::local_device_name(fleet));
        let state = self.readiness.get(source).cloned().unwrap_or_default();
        if !state.ready {
            label.push_str(&format!(" · {}", word(&state.status, "待准备")));
        }
        label
    }

    fn cell_text(&self, snap: &Snapshot, source: &str, target: &str) -> ui::Cell {
        if source == target {
            return ui::styled("—", ui::dim());
        }
        let color = |status: &str, scanning: bool| -> Style {
            match status {
                "failed" | "offline" => ui::fg(Color::Red),
                "unauthorized" => ui::fg(Color::Yellow),
                "installing" if !scanning => ui::fg(Color::Cyan),
                "scanning" if scanning => ui::fg(Color::Cyan),
                _ => ui::dim(),
            }
        };
        let cell = snap.cell(source, target);
        let state = self.readiness.get(source).cloned().unwrap_or_default();
        if !state.ready && cell.best.is_none() {
            let status = if self.readiness.contains_key(source) { state.status.as_str() } else { "unmeasured" };
            return ui::styled(word(status, "未测"), color(status, false));
        }
        let Some(best) = cell.best.as_ref().filter(|b| b.stable() || b.cold_start_ms.is_some()) else {
            let label = lat::status_word(cell.status).unwrap_or("—").to_string();
            return ui::styled(short_word(cell.status).map(String::from).unwrap_or(label), color(cell.status, true));
        };
        let short = snap.paths.iter().find(|p| p.id() == best.path_id).map(path_short).unwrap_or_default();
        let stale = now() - best.updated_at > lat::STALE_SECONDS;
        let suffix = if stale {
            "旧"
        } else if cell.status == "scanning" {
            "扫描"
        } else {
            ""
        };
        let loss = best.loss_percent().unwrap_or(0.0);
        let lossy = loss >= 0.5;
        let style = if lossy && loss >= 20.0 {
            ui::fg(Color::Red)
        } else if lossy || stale || !best.stable() {
            ui::fg(Color::Yellow)
        } else {
            Style::default()
        };
        ui::styled(format!("{} {short}{suffix}", best.metric_label()), style)
    }

    fn render_matrix(&mut self) {
        let (Some(fleet), Some(snap)) = (&self.fleet, &self.snapshot) else { return };
        let selected = if snap.sources.is_empty() { (String::new(), String::new()) } else { self.selected_pair() };
        let local = lat::local_device_name(fleet);
        let mut header = vec!["发起 \\ 目标".to_string()];
        header.extend(snap.targets.iter().map(|t| {
            let name = lat::display_name(fleet, t, &local);
            name.strip_suffix("（本机）").map(str::to_string).unwrap_or(name)
        }));
        let sources = self.filtered_sources();
        let rows: Vec<Vec<ui::Cell>> = sources
            .iter()
            .map(|s| {
                let mut row = vec![ui::cell(self.row_label(fleet, s))];
                row.extend(snap.targets.iter().map(|t| self.cell_text(snap, s, t)));
                row
            })
            .collect();
        let row = sources.iter().position(|s| *s == selected.0).unwrap_or(0);
        // 按目标所在列恢复光标（第 0 列是行名，所以加一）。
        let col = snap.targets.iter().position(|t| *t == selected.1).map(|i| i + 1).unwrap_or(0);
        self.grid.header = header;
        self.grid.rows = rows;
        if !sources.is_empty() && !snap.targets.is_empty() {
            self.grid.move_to(row, col);
        } else {
            self.grid.move_to(self.grid.row, self.grid.col);
        }
    }

    fn status_lines(&self) -> String {
        if !self.loaded {
            return "读取连接延迟缓存…".into();
        }
        let Some(snap) = &self.snapshot else { return String::new() };
        let when = if snap.updated_at != 0.0 { crate::pyos::strftime_local("%H:%M", snap.updated_at) } else { "—".into() };
        let stale = if self.stale { " · 旧数据" } else { "" };
        let missing = self.readiness.values().filter(|r| !r.ready).count();
        let hint = if missing > 0 && !self.busy { format!(" · {missing} 台待授权（按 a/A 安装）") } else { String::new() };
        let mut text = format!(
            "连接延迟 · 快照 {when} · 已完成 {}/{} · {} 个源设备正在扫描{stale}{hint}",
            snap.completed(),
            snap.total(),
            snap.scanning.len()
        );
        let categories = lat::failure_categories(snap);
        if !categories.is_empty() {
            text.push_str("\n失败类别：");
            text.push_str(&categories.iter().map(|(k, n)| format!("{} {n}", lat::category_word(k))).collect::<Vec<_>>().join(" · "));
        }
        if !self.outdated.is_empty() && !self.busy {
            text.push_str(&format!("\n{} 台接收端授权是旧入口，冷启动含远端程序启动时间（按 A 重新准备全部）", self.outdated.len()));
        }
        if !self.status_text.is_empty() {
            text.push('\n');
            text.push_str(&self.status_text);
        }
        text
    }

    // ---- 详情 ----

    fn show_matrix(&mut self) {
        self.detail_mode = false;
        self.focus = Focus::Matrix;
        self.render_matrix();
    }

    fn show_detail(&mut self, source: String, target: String) {
        if source.is_empty() || target.is_empty() || source == target {
            self.error_text = "请选择一个非同一设备的单元格".into();
            return;
        }
        self.detail_mode = true;
        self.detail_source = source;
        self.detail_target = target;
        self.detail = ui::Table::new(Vec::new());
        self.render_detail();
        self.load_boxes();
        self.focus = Focus::Detail;
    }

    fn detail_paths(&self) -> Vec<PathSpec> {
        self.snapshot.as_ref().map(|s| s.paths_for(&self.detail_source, &self.detail_target).into_iter().cloned().collect()).unwrap_or_default()
    }

    fn render_detail(&mut self) {
        let (Some(fleet), Some(snap)) = (&self.fleet, &self.snapshot) else { return };
        let local = lat::local_device_name(fleet);
        let dash = || ui::cell("—");
        let rows: Vec<Vec<ui::Cell>> = self
            .detail_paths()
            .iter()
            .map(|path| {
                let label = ui::cell(lat::path_label(fleet, path, &local));
                let blank = |status: &str, reason: &str| {
                    let mut row = vec![label.clone()];
                    row.extend((0..9).map(|_| dash()));
                    row.extend([ui::cell(lat::status_word(status).unwrap_or("")), dash(), ui::cell(reason)]);
                    row
                };
                if !path.available {
                    return blank("no_path", &path.reason);
                }
                let Some(r) = snap.get(&path.id()) else { return blank("unmeasured", "") };
                vec![
                    label.clone(),
                    ui::cell(r.stability_label()),
                    ui::cell(ms(r.cold_start_ms)),
                    ui::cell(ms(r.p50_ms)),
                    ui::cell(ms(r.p95_ms)),
                    ui::cell(ms(r.p99_ms)),
                    ui::cell(ms(r.jitter_ms)),
                    ui::cell(percent(r.timeout_percent)),
                    ui::cell(r.retransmits.map(|v| v.to_string()).unwrap_or_else(|| "—".into())),
                    ui::cell(rate(r.throughput_kbps)),
                    ui::cell(lat::status_word(&r.status).map(String::from).unwrap_or_else(|| r.status.clone())),
                    ui::cell(stamp(r.updated_at)),
                    ui::cell(r.error.clone()),
                ]
            })
            .collect();
        self.detail = auto_table(&DETAIL_COLS, rows, &self.detail);
    }

    /// 本机 → 宿主机的详情下方列出宿主机上的容器及各条候选线路。
    fn load_boxes(&mut self) {
        let mut items = Vec::new();
        if let Some(fleet) = &self.fleet {
            let local = lat::local_device_name(fleet);
            if self.detail_source == local {
                let state = crate::routes::State::load();
                for node in container_probe::containers_of(fleet, &self.detail_target) {
                    for (selection, label) in container_probe::candidates(fleet, node, &local, &state) {
                        items.push(BoxItem { name: node.name.clone(), spec: selection.spec(), label });
                    }
                }
            }
            self.box_results = if items.is_empty() { BTreeMap::new() } else { container_probe::load_results(fleet).into_iter().collect() };
        }
        self.box_items = items;
        self.boxes = ui::Table::new(Vec::new());
        self.render_boxes();
    }

    fn render_boxes(&mut self) {
        let Some(fleet) = &self.fleet else { return };
        let local = lat::local_device_name(fleet);
        let rows: Vec<Vec<ui::Cell>> = self
            .box_items
            .iter()
            .map(|item| {
                let key = container_probe::result_key(&item.name, &item.spec);
                let name = ui::cell(lat::display_name(fleet, &item.name, &local));
                let Some(r) = self.box_results.get(&key) else {
                    let mut row = vec![name, ui::cell(item.label.clone())];
                    row.extend((0..7).map(|_| ui::cell("—")));
                    row.push(ui::cell("未测"));
                    return row;
                };
                let mut reason = if !r.successful() {
                    r.error.clone()
                } else if !r.host_error.is_empty() && r.host_cold_ms.is_none() {
                    format!("宿主机段：{}", r.host_error)
                } else {
                    String::new()
                };
                if !r.successful() && !r.category.is_empty() {
                    reason = format!("{} · {reason}", lat::category_word(&r.category));
                }
                let host = if r.via_host { ms(r.host_cold_ms) } else { "不经宿主机".into() };
                vec![
                    name,
                    ui::cell(item.label.clone()),
                    ui::cell(host),
                    ui::cell(ms(r.enter_ms())),
                    ui::cell(ms(r.total_cold_ms)),
                    ui::cell(ms(r.p50_ms)),
                    ui::cell(ms(r.p95_ms)),
                    ui::cell(ms(r.jitter_ms)),
                    ui::cell(stamp(r.updated_at)),
                    ui::cell(reason),
                ]
            })
            .collect();
        self.boxes = auto_table(&BOX_COLS, rows, &self.boxes);
    }

    // ---- 操作 ----

    fn begin_job(&mut self) {
        self.busy = true;
        self.epoch += 1;
    }

    fn escape(&mut self, cx: &mut Cx) {
        if self.busy {
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            if let Some(flag) = &self.box_cancel {
                self.box_cancelled = true;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.status_text = "正在中断扫描…".into();
        } else if self.detail_mode {
            self.show_matrix();
        } else {
            cx.acts.push(app::Act::PrevTab);
        }
    }

    fn sources_all(&self) -> Vec<String> {
        self.snapshot.as_ref().map(|s| s.sources.clone()).unwrap_or_default()
    }

    fn start_prepare(&mut self, sources: Vec<String>) {
        if self.busy || sources.is_empty() {
            return;
        }
        self.begin_job();
        self.error_text.clear();
        self.status_text = "正在安装延迟探测授权…".into();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (error, status) = match prepare_job(&sources, &tx) {
                Ok(p) => {
                    let error = if !p.sources || !p.targets {
                        if p.summary.is_empty() { "延迟探测授权安装失败".into() } else { p.summary.clone() }
                    } else if p.partial {
                        p.summary.clone()
                    } else {
                        String::new()
                    };
                    (error, p.summary)
                }
                Err(e) => (e, String::new()),
            };
            let _ = tx.send(Msg::JobDone { error, status });
        });
    }

    fn start_scan(&mut self, sources: Vec<String>, paths: Option<Vec<String>>, detailed: bool, prepare_it: bool) {
        if self.busy || sources.is_empty() {
            return;
        }
        self.begin_job();
        self.error_text.clear();
        self.status_text = if prepare_it { "正在准备并扫描…" } else { "正在扫描…" }.into();
        let cancel = Arc::new(Cancel::default());
        self.cancel = Some(cancel.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let error = match scan_job(&sources, paths.as_deref(), detailed, prepare_it, &cancel, &tx) {
                Ok(()) => String::new(),
                Err(e) => e,
            };
            let _ = tx.send(Msg::JobDone { error, status: String::new() });
        });
    }

    fn start_boxes(&mut self, items: Vec<(String, String)>) {
        if self.busy || items.is_empty() {
            return;
        }
        self.busy = true;
        self.error_text.clear();
        self.status_text = format!("正在测量容器线路（{} 条，Esc 在当前线路结束后停止）…", items.len());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.box_cancel = Some(cancel.clone());
        self.box_cancelled = false;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            // 依次测量，每条结果立即写入缓存；Esc 在当前线路结束后停止。
            let outcome = (|| -> Result<(), String> {
                let fleet = config::load_fleet()?;
                let me = config::load_node().name;
                let state = crate::routes::State::load();
                for (name, spec) in &items {
                    if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let Some(container) = fleet.host_by_name(name) else { continue };
                    let Some((selection, label)) = container_probe::candidates(&fleet, container, &me, &state).into_iter().find(|(sel, _)| sel.spec() == *spec) else { continue };
                    let candidate = crate::mountroutes::Candidate { selection, label };
                    for result in container_probe::probe_many(&fleet, &[(container, candidate)], &mut |_| {}) {
                        let _ = tx.send(Msg::Box(result));
                    }
                }
                Ok(())
            })();
            let _ = tx.send(Msg::BoxDone { error: outcome.err().unwrap_or_default() });
        });
    }

    fn request_prepare(&mut self, sources: Vec<String>, cx: &mut Cx, shared: &Shared) {
        if self.busy || sources.is_empty() {
            return;
        }
        let Some(fleet) = &self.fleet else { return };
        let lines = lat::prepare_plan(fleet, &sources);
        let labels = sources.iter().map(|s| self.name(s)).collect::<Vec<_>>().join("、");
        cx.push(Confirm::new(format!("安装 {labels} 的延迟探测授权？"), lines, Then::Prepare(sources), shared.clone()));
    }

    fn request_scan(&mut self, sources: Vec<String>, paths: Option<Vec<String>>, detailed: bool, cx: &mut Cx, shared: &Shared) {
        if self.busy || sources.is_empty() {
            return;
        }
        let missing: Vec<String> = sources.iter().filter(|s| !self.readiness.get(*s).is_some_and(|r| r.ready)).cloned().collect();
        if !missing.is_empty() {
            let Some(fleet) = &self.fleet else { return };
            let lines = lat::prepare_plan(fleet, &missing);
            let labels = missing.iter().map(|s| self.name(s)).collect::<Vec<_>>().join("、");
            cx.push(Confirm::new(format!("准备 {labels} 的延迟探测？"), lines, Then::Scan { sources, paths, detailed }, shared.clone()));
            return;
        }
        self.start_scan(sources, paths, detailed, false);
    }

    fn detail_current(&mut self, cx: &mut Cx, shared: &Shared) {
        if !self.detail_mode {
            self.error_text = "按 Enter 进入设备对详情后再精测当前路径".into();
            return;
        }
        if self.focus == Focus::Boxes {
            if let Some(item) = self.box_items.get(self.boxes.cursor) {
                let items = vec![(item.name.clone(), item.spec.clone())];
                self.start_boxes(items);
            }
            return;
        }
        let paths = self.detail_paths();
        let Some(path) = paths.get(self.detail.cursor).filter(|p| p.available) else { return };
        let ids = vec![path.id()];
        self.request_scan(vec![self.detail_source.clone()], Some(ids), true, cx, shared);
    }

    fn detail_pair(&mut self, cx: &mut Cx, shared: &Shared) {
        if !self.detail_mode {
            self.error_text = "按 Enter 进入设备对详情后再精测全部路径".into();
            return;
        }
        if self.focus == Focus::Boxes {
            let items = self.box_items.iter().map(|i| (i.name.clone(), i.spec.clone())).collect();
            self.start_boxes(items);
            return;
        }
        let ids: Vec<String> = self.detail_paths().iter().filter(|p| p.available).map(PathSpec::id).collect();
        self.request_scan(vec![self.detail_source.clone()], Some(ids), true, cx, shared);
    }
}

fn prepare_job(sources: &[String], tx: &Sender<Msg>) -> Result<Prepared, String> {
    let prepared = run_prepare(sources, tx)?;
    let fleet = config::load_fleet()?;
    let _ = tx.send(Msg::Readiness(fleet));
    Ok(prepared)
}

fn scan_job(sources: &[String], paths: Option<&[String]>, detailed: bool, prepare_it: bool, cancel: &Cancel, tx: &Sender<Msg>) -> Result<(), String> {
    let mut fleet = config::load_fleet()?;
    if prepare_it {
        let prepared = run_prepare(sources, tx)?;
        fleet = config::load_fleet()?;
        let _ = tx.send(Msg::Readiness(fleet.clone()));
        if !prepared.sources || !prepared.targets {
            return Err(if prepared.summary.is_empty() { "探测准备失败".into() } else { prepared.summary });
        }
        if prepared.partial {
            let _ = tx.send(Msg::SetError(prepared.summary));
        }
    }
    let results = Mutex::new(tx.clone());
    let sources_tx = Mutex::new(tx.clone());
    let on_result = |r: &PathResult| {
        let _ = results.lock().unwrap().send(Msg::Result(r.clone()));
    };
    let on_source = |s: &str, status: &str, reason: &str| {
        let _ = sources_tx.lock().unwrap().send(Msg::Source(s.into(), status.into(), reason.into()));
    };
    lat::board_scan(&fleet, sources, paths, detailed, cancel, &on_result, &on_source).map(|_| ())
}

// ---- 弹层 ----

enum Then {
    Prepare(Vec<String>),
    Scan { sources: Vec<String>, paths: Option<Vec<String>>, detailed: bool },
}

/// 准备流程的纯文字确认页：Enter 确认，Esc 返回。
struct Confirm {
    title: String,
    body: ui::TextBox,
    then: Option<Then>,
    st: Shared,
}

impl Confirm {
    fn new(title: String, lines: Vec<String>, then: Then, st: Shared) -> Confirm {
        let mut body = ui::TextBox::default();
        body.set(lines.join("\n"));
        Confirm { title, body, then: Some(then), st }
    }
}

impl Layer for Confirm {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let width = (area.width * 96 / 100).min(88);
        let inner_w = width.saturating_sub(4) as usize;
        let body_h = ui::wrap(&self.body.text, inner_w).len() as u16;
        let rect = ui::centered(area, 96, 88, 0, body_h + 6);
        let inner = ui::frame(buf, rect);
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        put(buf, inner.x, inner.y, &self.title, Style::default(), inner.width as usize);
        put(buf, inner.x, inner.y + 1, "Enter 确认  Esc 返回", ui::dim(), inner.width as usize);
        self.body.draw(buf, Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner }, Style::default());
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter => {
                cx.pop();
                if let Some(then) = self.then.take() {
                    let mut st = self.st.borrow_mut();
                    match then {
                        Then::Prepare(sources) => st.start_prepare(sources),
                        Then::Scan { sources, paths, detailed } => st.start_scan(sources, paths, detailed, true),
                    }
                }
            }
            KeyCode::Esc => cx.pop(),
            _ => return self.body.key(k),
        }
        true
    }

    fn wheel(&mut self, down: bool) {
        self.body.wheel(down);
    }
}

/// 筛选：可拖选的一列表格，方向键选择，Enter 确认，Esc 返回。
struct Filter {
    table: ui::Table,
    st: Shared,
}

impl Filter {
    fn new(st: Shared) -> Filter {
        let width = FILTERS.iter().map(|(_, l)| ui::sw(l)).chain([ui::sw("筛选")]).max().unwrap_or(0);
        let mut table = ui::Table::new(vec![ui::Column { label: "筛选".into(), width }]);
        table.set_rows(FILTERS.iter().map(|(_, l)| vec![ui::cell(*l)]).collect());
        Filter { table, st }
    }

    fn pick(&mut self, cx: &mut Cx) {
        cx.pop();
        let mut st = self.st.borrow_mut();
        st.filter = FILTERS[self.table.cursor.min(FILTERS.len() - 1)].0;
        st.render_matrix();
    }
}

impl Layer for Filter {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rect = ui::centered(area, 90, 64, 0, 12);
        let inner = ui::frame(buf, rect);
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        put(buf, inner.x, inner.y, "方向键选择  Enter 确认  Esc 返回", ui::dim(), inner.width as usize);
        self.table.draw(buf, Rect { y: inner.y + 1, height: 7.min(inner.height.saturating_sub(1)), ..inner });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Enter => self.pick(cx),
            _ => return self.table.key(k),
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.table.row_at(x, y) {
            self.table.move_to(i);
            if double {
                self.pick(cx);
            }
        }
    }
}

// ---- 页面 ----

pub struct LatencyPage {
    st: Shared,
    box_title_y: Option<u16>,
}

pub fn page() -> Box<dyn Page> {
    Box::new(LatencyPage { st: Rc::new(RefCell::new(St::new())), box_title_y: None })
}

impl Layer for LatencyPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let mut st = self.st.borrow_mut();
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 6 {
            return;
        }
        let w = inner.width as usize;
        let keys = if !st.detail_mode {
            KEYS_MATRIX
        } else if st.box_items.is_empty() {
            KEYS_DETAIL
        } else {
            KEYS_DETAIL_BOXES
        };
        let mut y = inner.y;
        for line in ui::wrap(keys, w) {
            put(buf, inner.x, y, &line, ui::dim(), w);
            y += 1;
        }
        for line in ui::wrap(&st.status_lines(), w) {
            put(buf, inner.x, y, &line, Style::default(), w);
            y += 1;
        }
        let error = st.error_text.clone();
        for line in ui::wrap(&error, w) {
            put(buf, inner.x, y, &line, ui::fg(Color::Red), w);
            y += 1;
        }
        let rest = Rect { x: inner.x, y, width: inner.width, height: inner.bottom().saturating_sub(y) };
        self.box_title_y = None;
        if !st.detail_mode {
            st.grid.draw(buf, rest);
            return;
        }
        if st.box_items.is_empty() {
            st.detail.draw(buf, rest);
            return;
        }
        let box_h = ((st.box_items.len() + 1) as u16).min(12).min(rest.height.saturating_sub(3));
        let detail_h = rest.height.saturating_sub(box_h + 1);
        st.detail.draw(buf, Rect { height: detail_h, ..rest });
        let ty = rest.y + detail_h;
        put(buf, inner.x, ty, CONTAINER_TITLE, ui::dim(), w);
        self.box_title_y = Some(ty);
        st.boxes.draw(buf, Rect { y: ty + 1, height: box_h, ..rest });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let shared = self.st.clone();
        let mut st = self.st.borrow_mut();
        if k.code == KeyCode::Esc {
            st.escape(cx);
            return true;
        }
        // 方向键与翻页：交给当前焦点的表格；详情表最后一行再按 ↓ 进入容器表，容器表第一行按 ↑ 回到详情表。
        match st.focus {
            Focus::Matrix => {
                if st.grid.key(k) {
                    return true;
                }
            }
            Focus::Detail => {
                if k.code == KeyCode::Down && st.detail.cursor + 1 >= st.detail.rows.len() {
                    if !st.box_items.is_empty() {
                        st.focus = Focus::Boxes;
                        st.boxes.move_to(0);
                    }
                    return true;
                }
                if st.detail.key(k) {
                    return true;
                }
            }
            Focus::Boxes => {
                if k.code == KeyCode::Up && st.boxes.cursor == 0 {
                    st.focus = Focus::Detail;
                    return true;
                }
                if st.boxes.key(k) {
                    return true;
                }
            }
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Enter => {
                if !st.busy && !st.detail_mode && st.focus == Focus::Matrix {
                    let (source, target) = st.selected_pair();
                    st.show_detail(source, target);
                }
            }
            KeyCode::Char('f') => {
                drop(st);
                cx.push(Filter::new(shared));
            }
            KeyCode::Char('a') => {
                let (source, _) = st.selected_pair();
                let sources = if source.is_empty() { vec![] } else { vec![source] };
                st.request_prepare(sources, cx, &shared);
            }
            KeyCode::Char('A') => {
                let sources = st.sources_all();
                st.request_prepare(sources, cx, &shared);
            }
            KeyCode::Char('s') => {
                let (source, _) = st.selected_pair();
                let sources = if source.is_empty() { vec![] } else { vec![source] };
                st.request_scan(sources, None, false, cx, &shared);
            }
            KeyCode::Char('S') => {
                let sources = st.sources_all();
                st.request_scan(sources, None, false, cx, &shared);
            }
            KeyCode::Char('p') => st.detail_current(cx, &shared),
            KeyCode::Char('P') => st.detail_pair(cx, &shared),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        let open = {
            let mut st = self.st.borrow_mut();
            if !st.detail_mode {
                match st.grid.cell_at(x, y) {
                    Some((row, col)) => {
                        st.grid.move_to(row, col);
                        st.focus = Focus::Matrix;
                        double
                    }
                    None => false,
                }
            } else {
                if let Some(i) = st.detail.row_at(x, y) {
                    st.detail.move_to(i);
                    st.focus = Focus::Detail;
                } else if let Some(i) = st.boxes.row_at(x, y) {
                    st.boxes.move_to(i);
                    st.focus = Focus::Boxes;
                }
                false
            }
        };
        if open {
            self.key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), cx);
        }
    }

    fn wheel(&mut self, down: bool) {
        let mut st = self.st.borrow_mut();
        match st.focus {
            Focus::Matrix => {
                let (row, col) = (st.grid.row, st.grid.col);
                st.grid.move_to(if down { row + 3 } else { row.saturating_sub(3) }, col);
            }
            Focus::Detail => st.detail.wheel(down),
            Focus::Boxes => st.boxes.wheel(down),
        }
    }

    fn tick(&mut self, cx: &mut Cx) {
        self.st.borrow_mut().poll(cx);
    }
}

impl Page for LatencyPage {
    fn focus(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload();
    }

    fn refresh(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload();
    }

    fn keys(&self) -> String {
        let st = self.st.borrow();
        if !st.detail_mode {
            KEYS_MATRIX.into()
        } else if st.box_items.is_empty() {
            KEYS_DETAIL.into()
        } else {
            KEYS_DETAIL_BOXES.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(ms(Some(1500.5)), "1500ms");
        assert_eq!(rate(Some(2048.0)), "2.0MB/s");
        assert_eq!(rate(Some(10.4)), "10KB/s");
        assert_eq!(percent(None), "—");
        assert_eq!(word("offline", "未测"), "离线");
        assert_eq!(word("scanning", "未测"), "扫描中");
        assert_eq!(word("bogus", "待准备"), "待准备");
        let path = PathSpec { local_route: "wireguard".into(), ..Default::default() };
        assert_eq!(path_short(&path), "WG");
        let path = PathSpec { jump: "j".into(), first_hop: "tailscale".into(), second_hop: "office-net".into(), ..Default::default() };
        assert_eq!(path_short(&path), "TS-off");
    }

    #[test]
    fn grid_scrolls_to_cursor() {
        let mut grid = Grid { header: (0..6).map(|i| format!("col{i}")).collect(), ..Default::default() };
        grid.rows = vec![(0..6).map(|i| ui::cell(format!("value-{i}"))).collect(); 3];
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 5));
        grid.move_to(1, 5);
        grid.draw(&mut buf, Rect::new(0, 0, 30, 5));
        assert!(grid.left > 0);
        assert_eq!(grid.cell_at(1, 2).map(|(r, _)| r), Some(1));
    }
}
