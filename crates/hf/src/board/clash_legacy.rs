//! 订阅页按 o 打开的「旧覆盖层」子页。
//!
//! 以设备为主展示 [clash.devices]：状态经 `hb clash status --json` 读取；差异、隔离验证、应用、回退、场景与
//! 各机器现状分别经 `hb clash preview/verify/apply/rollback/scene/inspect` 执行。
//! Esc 关闭子页回到订阅页。

use std::cell::RefCell;
use std::rc::Rc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use serde_json::{Map, Value};

use super::app::{self, Bg, Cx, Layer};
use super::network::{Confirm, TextScreen, run_hf};
use super::ui::{self, cell, put};

pub const KEYS: &str = "r 刷新  Enter 详情  i 各机器现状  v 差异  t 验证  a 应用  R 回退  m 场景  y 复制行  Esc 返回";
const HEADER: &str = "旧覆盖层（本机渲染、apply/回退/场景）  Esc 返回订阅页";

enum Job {
    Status(Result<Value, String>),
    Op { title: String, result: Result<String, String> },
}

struct State {
    devices: Vec<Value>,
    snapshot: Value,
    loaded: bool,
    busy: bool,
    status: String,
    error: bool,
    table: ui::Table,
    job: Option<Bg<Job>>,
    inspect: Option<Bg<Result<String, String>>>,
}

fn s(v: &Value, key: &str) -> String {
    v.get(key).map(crate::pyos::py_str).unwrap_or_default()
}

fn problems(row: &Value) -> Vec<String> {
    row.get("problems").and_then(Value::as_array).map(|a| a.iter().map(crate::pyos::py_str).collect()).unwrap_or_default()
}

fn prefix(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

impl State {
    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = text.into();
        self.error = error;
    }

    fn selected(&self) -> Option<&Value> {
        if self.table.rows.is_empty() {
            return None;
        }
        self.devices.get(self.table.cursor)
    }

    fn reload(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.set_status("正在读取 Clash、Tailscale 和版本状态…", false);
        self.job = Some(app::spawn(|| {
            Job::Status(run_hf(&["clash", "status", "--json"], false).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string())))
        }));
    }

    fn render_status(&mut self, value: Value) {
        let selected = self.selected().map(|r| s(r, "name")).unwrap_or_default();
        self.devices = value.get("devices").and_then(Value::as_array).cloned().unwrap_or_default();
        let rows = self
            .devices
            .iter()
            .map(|row| {
                let p = problems(row);
                let state = if p.is_empty() { "正常".to_string() } else { p.join("；") };
                let profile = s(row, "profile");
                let version = prefix(&s(row, "version"), 8);
                vec![
                    cell(s(row, "alias")),
                    cell(if profile.is_empty() { "-".into() } else { profile }),
                    cell(s(row, "mode")),
                    cell(if row.get("network_ok").is_some_and(crate::config::truthy) { "可用" } else { "异常" }),
                    cell(if version.is_empty() { "-".into() } else { version }),
                    cell(state),
                ]
            })
            .collect();
        self.table.set_rows(rows);
        self.snapshot = value;
        if let Some(i) = self.devices.iter().position(|r| s(r, "name") == selected) {
            self.table.move_to(i);
        }
        if !self.devices.is_empty() {
            let head = prefix(&s(&self.snapshot, "head"), 8);
            let n = self.devices.len();
            self.set_status(format!("配置版本 {} · {n} 台设备", if head.is_empty() { "-".into() } else { head }), false);
            self.show_detail();
        } else {
            self.set_status(
                "这台舰队还没有受管的 Clash 设备。\n这一页用来统一管理内网域名、Tailnet 放行和 fake-IP 例外。\n接入：hb clash import <profile> <配置文件>，再在 fleet.toml 登记 [clash.devices.<设备>]。",
                false,
            );
        }
    }

    fn show_detail(&mut self) {
        let Some(row) = self.selected().cloned() else { return };
        let empty = Map::new();
        let networks = self.snapshot.get("networks").and_then(Value::as_object).unwrap_or(&empty);
        let subs = self.snapshot.get("subscriptions").and_then(Value::as_object).unwrap_or(&empty);
        let or = |t: String| if t.is_empty() { "-".to_string() } else { t };
        let unit = s(&row, "process_unit");
        let mode = row.get("process_mode").map(crate::pyos::py_str).unwrap_or_else(|| "api".into());
        let nets: Vec<String> = networks.iter().map(|(name, item)| format!("{name}={}", s(item, "detail"))).collect();
        let sub: Vec<String> = subs.iter().map(|(name, item)| format!("{name}→{}", s(item, "profile"))).collect();
        let p = problems(&row);
        let paths = row.get("paths").cloned().unwrap_or(Value::Null);
        let lines = [
            format!("{} · {} · {}", s(&row, "alias"), s(&row, "adapter"), s(&row, "mode")),
            format!(
                "profile {} · selector {} · 自动 {}",
                or(s(&row, "profile")),
                or(s(&row, "selector")),
                if row.get("auto").is_some_and(crate::config::truthy) { "开" } else { "关" }
            ),
            format!("进程 {mode}{}", if unit.is_empty() { String::new() } else { format!(" · {unit}") }),
            format!("配置 {}", s(&paths, "config_file")),
            format!("当前哈希 {} · 期望哈希 {}", or(prefix(&s(&row, "current_digest"), 16)), or(prefix(&s(&row, "expected_digest"), 16))),
            format!("网络 {}", if nets.is_empty() { "未登记".into() } else { nets.join("；") }),
            format!("订阅 {}", if sub.is_empty() { "未登记".into() } else { sub.join("；") }),
            format!("问题 {}", if p.is_empty() { "无".into() } else { p.join("；") }),
        ];
        self.set_status(lines.join("\n"), false);
    }

    fn target(&mut self) -> Option<Value> {
        let row = self.selected().cloned();
        if row.is_none() {
            self.set_status("请先把光标移到设备行", true);
        }
        row
    }

    fn perform(&mut self, pending: String, title: &str, args: Vec<String>, report_ok: bool) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.set_status(pending, false);
        let title = title.to_string();
        self.job = Some(app::spawn(move || {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            Job::Op { title, result: run_hf(&refs, report_ok) }
        }));
    }

    fn poll(&mut self, cx: &mut Cx) {
        if let Some(done) = self.inspect.as_ref().and_then(Bg::poll) {
            self.inspect = None;
            match done {
                Ok(text) => cx.push(TextScreen::new("各机器 Clash 现状（只读）", text)),
                Err(e) => cx.error(e),
            }
        }
        let Some(job) = self.job.as_ref().and_then(Bg::poll) else { return };
        self.job = None;
        self.busy = false;
        match job {
            Job::Status(Ok(value)) => self.render_status(value),
            Job::Status(Err(e)) => self.set_status(format!("读取失败：{e}"), true),
            Job::Op { title, result: Ok(text) } => {
                self.set_status("操作完成", false);
                cx.push(TextScreen::new(title, text));
                // 操作结束后再刷新，避免忙碌标记吞掉这次状态更新。
                self.reload();
            }
            Job::Op { result: Err(e), .. } => self.set_status(format!("操作失败：{e}"), true),
        }
    }
}

pub struct LegacyLayer {
    st: Rc<RefCell<State>>,
}

impl LegacyLayer {
    pub fn new() -> LegacyLayer {
        let mut table = ui::Table::new(ui::columns(&[("设备", 20), ("Profile", 16), ("模式", 9), ("网络资源", 14), ("版本", 10), ("状态", 34)]));
        table.zebra = true;
        table.crop = true;
        LegacyLayer {
            st: Rc::new(RefCell::new(State {
                devices: Vec::new(),
                snapshot: Value::Null,
                loaded: false,
                busy: false,
                status: String::new(),
                error: false,
                table,
                job: None,
                inspect: None,
            })),
        }
    }

    fn confirm(&self, cx: &mut Cx, title: String, lines: &[&str], pending: String, result_title: &'static str, action: &'static str, name: String) {
        let st = self.st.clone();
        cx.push(Confirm::new(
            title,
            lines.iter().map(|l| l.to_string()).collect(),
            Box::new(move |_cx: &mut Cx| {
                st.borrow_mut().perform(pending, result_title, vec!["clash".into(), action.into(), name], true);
            }),
        ));
    }
}

impl Default for LegacyLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl Layer for LegacyLayer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let mut st = self.st.borrow_mut();
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 5 {
            return;
        }
        let mut y = inner.y;
        put(buf, inner.x, y, HEADER, Style::default(), inner.width as usize);
        y += 1;
        for line in ui::wrap(KEYS, inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        let style = if st.error { ui::fg(Color::Red) } else { Style::default() };
        let status = st.status.clone();
        if !status.is_empty() {
            for line in ui::wrap(&status, inner.width as usize) {
                if y + 2 >= inner.bottom() {
                    break;
                }
                put(buf, inner.x, y, &line, style, inner.width as usize);
                y += 1;
            }
        }
        st.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: inner.bottom().saturating_sub(y) });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        {
            let mut st = self.st.borrow_mut();
            if st.table.key(k) {
                st.show_detail();
                return true;
            }
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return true;
        }
        let mut st = self.st.borrow_mut();
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Char('r') => st.reload(),
            KeyCode::Enter => st.show_detail(),
            KeyCode::Char('i') => {
                cx.notify("正在读取各机器的 Clash…");
                st.inspect = Some(app::spawn(|| run_hf(&["clash", "inspect"], false)));
            }
            KeyCode::Char('y') => {
                if let Some(row) = st.target() {
                    let mut safe = Map::new();
                    for key in ["name", "alias", "adapter", "mode", "profile", "version", "problems"] {
                        safe.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
                    }
                    cx.copy(crate::pyjson::dumps(&Value::Object(safe)));
                }
            }
            KeyCode::Char('v') => {
                if let Some(row) = st.target() {
                    let (alias, name) = (s(&row, "alias"), s(&row, "name"));
                    st.perform(format!("正在生成 {alias} 的差异…"), "Clash 配置差异", vec!["clash".into(), "preview".into(), name], false);
                }
            }
            KeyCode::Char('t') => {
                if let Some(row) = st.target() {
                    let (alias, name) = (s(&row, "alias"), s(&row, "name"));
                    st.perform(format!("正在隔离验证 {alias}…"), "Clash 隔离验证", vec!["clash".into(), "verify".into(), name], true);
                }
            }
            KeyCode::Char('a') => {
                if let Some(row) = st.target() {
                    if s(&row, "mode") != "managed" {
                        st.set_status("该设备当前为只读模式", true);
                        return true;
                    }
                    let (alias, name) = (s(&row, "alias"), s(&row, "name"));
                    drop(st);
                    self.confirm(
                        cx,
                        format!("应用 {alias} 的已提交 Clash 配置？"),
                        &["先运行隔离 Mihomo 验证，再原子替换并回读。", "验证或回读失败会自动恢复上一份配置。"],
                        format!("正在验证并应用 {alias}…"),
                        "Clash 应用结果",
                        "apply",
                        name,
                    );
                }
            }
            KeyCode::Char('R') => {
                if let Some(row) = st.target() {
                    let (alias, name) = (s(&row, "alias"), s(&row, "name"));
                    drop(st);
                    self.confirm(
                        cx,
                        format!("恢复 {alias} 应用前的配置？"),
                        &["备份只在目标设备本地保存，不包含明文凭据。"],
                        format!("正在回退 {alias}…"),
                        "Clash 回退结果",
                        "rollback",
                        name,
                    );
                }
            }
            KeyCode::Char('m') => {
                if let Some(row) = st.target() {
                    let (alias, name) = (s(&row, "alias"), s(&row, "name"));
                    drop(st);
                    self.confirm(
                        cx,
                        format!("重新判断 {alias} 的网络场景？"),
                        &["只切换预置 selector；证据不足时保持原选择。"],
                        format!("正在按网络证据切换 {alias} 场景…"),
                        "Clash 场景结果",
                        "scene",
                        name,
                    );
                }
            }
            _ => {}
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        if let Some(i) = st.table.row_at(x, y) {
            st.table.move_to(i);
            st.show_detail();
        }
    }

    fn wheel(&mut self, down: bool) {
        let mut st = self.st.borrow_mut();
        st.table.wheel(down);
        st.show_detail();
    }

    fn tick(&mut self, cx: &mut Cx) {
        let mut st = self.st.borrow_mut();
        if !st.loaded {
            st.loaded = true;
            st.reload();
        }
        st.poll(cx);
    }
}
