//! 挂载远程会话（`hb session-picker`）。
//!
//! 在本机 Herdr 会话中勾选要挂载的远程命名会话：机器为树枝，会话为叶子；空格勾选或折叠，
//! r 为光标所在的挂载选择线路（线路菜单见 routemenu.rs，含 p/P 测速与 e 逐段选路），Enter 或 a 保存。保存只提交配置与待办（mountjobs::save），
//! 本机挂载与配置分发由守护进程推进，进度每秒从 session-mounts.json 读取。

use std::collections::{BTreeMap, BTreeSet};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use serde_json::{Value, json};

use super::app::{self, Bg, Cx, Layer};
use super::routemenu;
use super::ui::{self, put};
use crate::config::{self, Fleet};
use crate::sessions;
use crate::sshconfig::Selection;

const KEYS: &str = "↑↓/jk 移动  空格 展开/勾选  r 线路与测速  Enter 保存  a 保存  Tab 结果  Esc 返回";

/// 树上的一行：机器（树枝）或远程会话（叶子）。
#[derive(Clone, Debug, PartialEq)]
enum Line {
    Machine(String),
    Mount(String),
}

type Discovered = Result<Vec<(String, Vec<sessions::Scanned>)>, String>;

pub struct Picker {
    session: String,
    fleet: Fleet,
    me: String,
    /// 节点/远程会话 → 状态文字（运行中、未运行、未读取到）。
    states: BTreeMap<String, String>,
    chosen: BTreeSet<String>,
    routes: BTreeMap<String, String>,
    /// 本页改过的线路（按首次修改的顺序），保存时只提交这些。
    route_edits: Vec<(String, String)>,
    collapsed: BTreeSet<String>,
    cursor: usize,
    top: usize,
    hint: String,
    save_message: String,
    status: ui::TextBox,
    status_focus: bool,
    busy: bool,
    discover: Option<Bg<Discovered>>,
    /// 保存中的后台任务，以及这次是否带了线路（带线路且成功时清空本页的线路修改）。
    saving: Option<(Bg<Result<Value, String>>, bool)>,
    route_pick: Option<(String, std::sync::mpsc::Receiver<String>)>,
    last_status: std::time::Instant,
    tree_area: Rect,
}

impl Picker {
    pub fn new(session: &str, fleet: Fleet) -> Picker {
        let me = config::load_node().name;
        let states: BTreeMap<String, String> =
            sessions::wanted(session, &fleet, &me).into_iter().map(|(label, _, _)| (label, "未读取到".to_string())).collect();
        let chosen = states.keys().cloned().collect();
        let routes = sessions::mount_routes(session, &fleet).into_iter().map(|(label, sel)| (label, sel.spec())).collect();
        let scan_fleet = fleet.clone();
        let scan_me = me.clone();
        let discover = Some(app::spawn(move || sessions::scan_sessions(&scan_fleet, &scan_me).map(|(found, _)| found)));
        let mut p = Picker {
            session: session.to_string(),
            fleet,
            me,
            states,
            chosen,
            routes,
            route_edits: Vec::new(),
            collapsed: BTreeSet::new(),
            cursor: 0,
            top: 0,
            hint: "正在读取远程 Herdr 会话…".into(),
            save_message: String::new(),
            status: ui::TextBox::default(),
            status_focus: false,
            busy: false,
            discover,
            saving: None,
            route_pick: None,
            last_status: std::time::Instant::now(),
            tree_area: Rect::default(),
        };
        p.refresh_status();
        p
    }

    fn lines(&self) -> Vec<Line> {
        let mut out = Vec::new();
        let mut machine = String::new();
        for label in self.states.keys() {
            let node = label.split('/').next().unwrap_or("").to_string();
            if node != machine {
                machine = node.clone();
                out.push(Line::Machine(node.clone()));
            }
            if !self.collapsed.contains(&node) {
                out.push(Line::Mount(label.clone()));
            }
        }
        out
    }

    fn machine_name(&self, node: &str) -> String {
        // 显示已登记设备时优先用别名（AGENTS.md），连接与配置仍用登记名。
        self.fleet.host_by_name(node).map(|n| n.display_name().to_string()).unwrap_or_else(|| node.to_string())
    }

    fn mount_text(&self, label: &str) -> (String, String, String) {
        let (node, name) = label.split_once('/').unwrap_or((label, ""));
        let alias = self.fleet.session_alias(node, name, &self.me);
        let shown = if alias.is_empty() { name.to_string() } else { format!("{alias} ({name})") };
        let mark = if self.chosen.contains(label) { "[x]" } else { "[ ]" };
        let spec = self.routes.get(label).cloned().unwrap_or_else(|| "auto".into());
        let route = if spec == "auto" {
            String::new()
        } else {
            Selection::parse(&spec).map(|s| s.label(&self.fleet)).unwrap_or(spec)
        };
        (format!("{mark} {shown}"), self.states.get(label).cloned().unwrap_or_default(), route)
    }

    fn show_sessions(&mut self, found: Vec<(String, Vec<sessions::Scanned>)>) {
        let current = self.lines().get(self.cursor).cloned();
        for (node, items) in found {
            if node.is_empty() {
                continue;
            }
            for s in items.into_iter().filter(|s| sessions::is_named_session(&s.name)) {
                self.states.insert(format!("{node}/{}", s.name), if s.running { "运行中" } else { "未运行" }.to_string());
            }
        }
        let lines = self.lines();
        self.cursor = current.and_then(|c| lines.iter().position(|l| *l == c)).unwrap_or(0);
        self.hint = if self.states.is_empty() { "没有可挂载的远程命名会话".into() } else { String::new() };
    }

    fn refresh_status(&mut self) {
        let notes = match mount_status(&self.session) {
            Ok(n) => n,
            Err(e) => vec![format!("读取保存结果失败：{e}")],
        };
        let text: Vec<String> = std::iter::once(self.save_message.clone()).chain(notes).filter(|l| !l.is_empty()).collect();
        self.status.set(text.join("\n"));
    }

    fn toggle(&mut self) {
        if self.busy {
            return;
        }
        match self.lines().get(self.cursor).cloned() {
            Some(Line::Machine(m)) => {
                if !self.collapsed.remove(&m) {
                    self.collapsed.insert(m);
                }
            }
            Some(Line::Mount(label)) => {
                if !self.chosen.remove(&label) {
                    self.chosen.insert(label);
                }
            }
            None => {}
        }
    }

    fn apply(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        let mounts: Vec<String> = self.chosen.iter().cloned().collect();
        let routes: serde_json::Map<String, Value> =
            self.route_edits.iter().filter(|(l, _)| mounts.contains(l)).map(|(k, v)| (k.clone(), json!(v))).collect();
        self.save_message = "正在保存…".into();
        self.refresh_status();
        let with_routes = !routes.is_empty();
        let session = self.session.clone();
        self.saving = Some((app::spawn(move || {
            let pairs: Vec<(String, String)> = routes.iter().map(|(k, v)| (k.clone(), crate::pyos::py_str(v))).collect();
            // fleet.toml 的写法超出 tomlkit.rs 的改写范围时由 save 报错。
            crate::mountjobs::save(&session, &mounts, false, if pairs.is_empty() { None } else { Some(&pairs) }).map(Value::String)
        }), with_routes));
    }

    /// 为光标所在的挂载选择线路；选定后按 a 保存（未勾选的会一并勾选）。
    fn route(&mut self, cx: &mut Cx) {
        let label = match self.lines().get(self.cursor) {
            Some(Line::Mount(l)) if !self.busy && !self.status_focus => l.clone(),
            _ => {
                cx.notify("先选中一个远程会话");
                return;
            }
        };
        let node = label.split('/').next().unwrap_or("").to_string();
        let Some(target) = self.fleet.host_by_name(&node).cloned() else {
            cx.warn(format!("{label} 所在机器未登记在舰队配置中"));
            return;
        };
        let saved = self.routes.get(&label).cloned().unwrap_or_else(|| "auto".into());
        // 选定的线路经通道交回（菜单关闭后在 tick 里应用）。
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let on_pick: routemenu::OnPick = Box::new(move |choice: String, _cx: &mut Cx| {
            let _ = tx.send(choice);
        });
        match routemenu::RouteMenu::new(&self.fleet, routemenu::Subject::Target(target), &format!("挂载 {label}"), "挂载线路", "回车选定", &saved, on_pick) {
            Ok(menu) => {
                self.route_pick = Some((label, rx));
                cx.push(menu);
            }
            Err(e) => cx.error(e),
        }
    }

    fn picked_route(&mut self, label: &str, choice: &str, cx: &mut Cx) {
        let spec = match Selection::parse(choice) {
            Ok(s) => s.spec(),
            Err(e) => {
                cx.error(e);
                return;
            }
        };
        if spec == "auto" {
            self.routes.remove(label);
        } else {
            self.routes.insert(label.to_string(), spec.clone());
        }
        match self.route_edits.iter_mut().find(|(l, _)| l == label) {
            Some(entry) => entry.1 = spec.clone(),
            None => self.route_edits.push((label.to_string(), spec.clone())),
        }
        self.chosen.insert(label.to_string());
        let shown = Selection::parse(&spec).map(|s| s.label(&self.fleet)).unwrap_or(spec);
        self.save_message = format!("{label} 线路改为 {shown}，按 a 保存");
        self.refresh_status();
    }
}

impl Layer for Picker {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let inner = ui::frame(buf, ui::centered(area, 95, 84, 90, 0));
        let mut x = put(buf, inner.x, inner.y, "挂载远程会话", ui::bold(), inner.width as usize);
        x = put(buf, x, inner.y, &format!("  到本机会话 {}", self.session), Style::default(), inner.right().saturating_sub(x) as usize);
        let _ = x;
        let mut y = inner.y + 1;
        for line in ui::wrap(KEYS, inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        let status_lines = ui::wrap(&self.status.text, inner.width as usize).len().min(9) as u16;
        let status_h = if self.status.text.is_empty() { 0 } else { status_lines };
        let hint_h = u16::from(!self.hint.is_empty());
        let tree_h = inner.bottom().saturating_sub(y).saturating_sub(status_h + hint_h);
        self.tree_area = Rect { x: inner.x, y, width: inner.width, height: tree_h };
        let lines = self.lines();
        if self.cursor >= lines.len() {
            self.cursor = lines.len().saturating_sub(1);
        }
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if tree_h > 0 && self.cursor >= self.top + tree_h as usize {
            self.top = self.cursor + 1 - tree_h as usize;
        }
        for (i, line) in lines.iter().enumerate().skip(self.top).take(tree_h as usize) {
            let ly = y + (i - self.top) as u16;
            let cursor = i == self.cursor && !self.status_focus;
            let rev = |s: Style| if cursor { s.add_modifier(ratatui::style::Modifier::REVERSED) } else { s };
            match line {
                Line::Machine(m) => {
                    let arrow = if self.collapsed.contains(m) { "▶" } else { "▼" };
                    let mut cx = put(buf, inner.x, ly, &format!("{arrow} "), rev(Style::default()), inner.width as usize);
                    cx = put(buf, cx, ly, &self.machine_name(m), rev(ui::bold()), inner.right().saturating_sub(cx) as usize);
                    let count = self.chosen.iter().filter(|l| l.split('/').next() == Some(m.as_str())).count();
                    if count > 0 {
                        put(buf, cx, ly, &format!("  已选 {count}"), rev(ui::dim()), inner.right().saturating_sub(cx) as usize);
                    }
                }
                Line::Mount(label) => {
                    let last = lines.get(i + 1).is_none_or(|n| matches!(n, Line::Machine(_)));
                    let guide = if last { "└── " } else { "├── " };
                    let gx = put(buf, inner.x, ly, guide, ui::dim(), inner.width as usize);
                    let (text, state, route) = self.mount_text(label);
                    let mut cx = put(buf, gx, ly, &text, rev(Style::default()), inner.right().saturating_sub(gx) as usize);
                    cx = put(buf, cx, ly, &format!("  {state}"), rev(ui::dim()), inner.right().saturating_sub(cx) as usize);
                    if !route.is_empty() {
                        put(buf, cx, ly, &format!("  {route}"), rev(ui::fg(Color::Cyan)), inner.right().saturating_sub(cx) as usize);
                    }
                }
            }
        }
        let mut y = y + tree_h;
        if hint_h == 1 {
            put(buf, inner.x, y, &self.hint, Style::default(), inner.width as usize);
            y += 1;
        }
        if status_h > 0 {
            self.status.draw(buf, Rect { x: inner.x, y, width: inner.width, height: status_h }, Style::default());
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => {
                if self.status_focus && k.code == KeyCode::Esc {
                    self.status_focus = false;
                } else if !self.busy {
                    cx.pop();
                }
            }
            KeyCode::Enter | KeyCode::Char('a') => self.apply(),
            KeyCode::Char('r') => self.route(cx),
            KeyCode::Tab | KeyCode::BackTab => self.status_focus = !self.status_focus,
            _ if self.status_focus => return self.status.key(k),
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(self.lines().len().saturating_sub(1)),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.lines().len().saturating_sub(1),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, _cx: &mut Cx) {
        let a = self.tree_area;
        if x < a.x || x >= a.right() || y < a.y || y >= a.bottom() {
            return;
        }
        let i = self.top + (y - a.y) as usize;
        if i < self.lines().len() {
            self.status_focus = false;
            self.cursor = i;
            // 单击只定位，双击切换（与表格一致）。
            if double {
                self.toggle();
            }
        }
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(result) = self.discover.as_ref().and_then(Bg::poll) {
            self.discover = None;
            match result {
                Ok(found) => self.show_sessions(found),
                Err(e) => self.hint = format!("读取远程会话失败：{e}"),
            }
        }
        if let Some(result) = self.saving.as_ref().and_then(|(bg, _)| bg.poll()) {
            let (_, with_routes) = self.saving.take().unwrap();
            self.busy = false;
            match result {
                Ok(_) => {
                    if with_routes {
                        self.route_edits.clear();
                    }
                    self.save_message.clear();
                }
                Err(e) => self.save_message = format!("保存挂载失败：{e}"),
            }
            self.refresh_status();
        }
        if let Some((label, rx)) = self.route_pick.take() {
            match rx.try_recv() {
                Ok(choice) => self.picked_route(&label, &choice, cx),
                Err(std::sync::mpsc::TryRecvError::Empty) => self.route_pick = Some((label, rx)),
                Err(_) => {}
            }
        }
        if self.last_status.elapsed() >= std::time::Duration::from_secs(1) {
            self.last_status = std::time::Instant::now();
            self.refresh_status();
        }
    }
}

// ---- 挂载待办的进度 ----

fn show(label: &str, result: &Value) -> String {
    if result.is_null() {
        return format!("{label}\u{3000}等待处理");
    }
    let mut status = if config::truthy(&result["ok"]) { "已完成".to_string() } else { "失败".to_string() };
    if result.get("retry_at").is_some() {
        status += "，等待自动重试";
    }
    let notes: Vec<String> = result.get("notes").and_then(Value::as_array).into_iter().flatten().map(crate::pyos::py_str).collect();
    let seconds = result.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
    let notes = notes.join("\n");
    format!("{label}\u{3000}{status}（{seconds:.2} 秒）{}", if notes.is_empty() { String::new() } else { format!("\u{3000}{notes}") })
}

fn nodes_of(round: &Value) -> Option<&serde_json::Map<String, Value>> {
    round.get("discover").filter(|d| !d.is_null()).and_then(|d| d.get("nodes")).and_then(Value::as_object)
}

/// 读取本机会话挂载待办的进度文字。
pub fn mount_status(session: &str) -> Result<Vec<String>, String> {
    let path = crate::paths::state_dir().join("session-mounts.json");
    let state: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(crate::util::os_error(&e, Some(&path))),
    };
    let Some(job) = state.get("sessions").and_then(|s| s.get(session)).filter(|j| !j.is_null()) else { return Ok(vec![]) };
    let head = job.get("head").and_then(Value::as_str).unwrap_or("");
    let save = job.get("save_seconds").and_then(Value::as_f64).unwrap_or(0.0);
    let mut lines = vec![format!("已保存 {}（{save:.2} 秒）", &head[..head.len().min(8)]), show("本机挂载", &job["mount"])];
    let round = job.get("round").and_then(|r| state.get("rounds").and_then(|rs| rs.get(crate::pyos::py_str(r).as_str())));
    let Some(round) = round.filter(|r| !r.is_null()) else {
        lines.push("GitHub 推送与节点应用\u{3000}等待分发".into());
        return Ok(lines);
    };
    let rhead = round.get("head").and_then(Value::as_str).unwrap_or("");
    if head != rhead {
        lines.push(format!("合并分发版本 {}", &rhead[..rhead.len().min(8)]));
    }
    lines.push(show("GitHub 推送", &round["push"]));
    match nodes_of(round) {
        None => lines.push(show("在线节点", &round["discover"])),
        Some(nodes) if nodes.is_empty() => lines.push("没有在线节点需要分发".into()),
        Some(nodes) => lines.extend(nodes.iter().map(|(m, r)| show(m, r))),
    }
    lines.push(show("本机配置", &round["apply"]));
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let r = json!({"ok": true, "notes": ["a"], "seconds": 1.5});
        assert_eq!(show("本机挂载", &r), "本机挂载\u{3000}已完成（1.50 秒）\u{3000}a");
        assert_eq!(show("x", &Value::Null), "x\u{3000}等待处理");
    }
}
