//! 设备角色变更弹层。
//!
//! 勾选一台设备的角色，预览后二次确认执行：空格勾选，Enter 预览并准备执行，再按 Enter 执行，移动光标取消待执行；
//! 执行中不能关闭。预览用 roles::preview；执行由子进程 `hb role change … --apply --confirm`（role_apply::execute：
//! 安装或移除组件、回读、写入声明并发布）完成，逐行回传日志。

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::{Value, json};

use super::app::{self, Cx, Layer, Stream};
use super::roles::{groups, role_label};
use super::ui::{self, put, sw};
use crate::config;
use crate::role_catalog::Catalog;
use crate::roles::{self, Device};

pub const KEYS: &str = "↑↓ 选择  空格 勾选  Enter 预览并确认  Esc 返回";

/// （增加的角色, 移除的角色）
type Delta = (Vec<String>, Vec<String>);

pub type OnClose = Box<dyn FnOnce(bool)>;

enum Msg {
    Log(String),
    Done { lines: Vec<String>, changed: bool, fresh: bool },
}

pub struct RoleChange {
    pub device: Device,
    pub label: String,
    catalog: Option<Arc<Catalog>>,
    pub wanted: BTreeSet<String>,
    pub armed: bool,
    pub running: bool,
    pub changed: bool,
    pub change_log: Vec<String>,
    pub role_names: Vec<String>,
    pub table: ui::Table,
    preview: ui::TextBox,
    run: Option<Stream<Msg>>,
    /// 扩展对当前增删集合的核对结果；没有登记扩展时不用。
    ext: Option<(Delta, Vec<String>)>,
    ext_bg: Option<(Delta, app::Bg<Vec<String>>)>,
    on_close: Option<OnClose>,
}

impl RoleChange {
    pub fn new(device: Device, label: String, catalog: Option<Arc<Catalog>>, on_close: OnClose) -> RoleChange {
        let groups = groups();
        let mut role_names: Vec<&roles::Role> =
            roles::all_roles().filter(|r| r.name != "member" && r.name != "ssh-target" && r.kinds.contains(&device.kind.as_str()) && groups.contains(&r.group)).collect();
        role_names.sort_by_key(|r| groups.iter().position(|g| *g == r.group).unwrap_or(0));
        let mut table = ui::Table::new(vec![]);
        table.zebra = true;
        let wanted = device.roles.iter().cloned().collect();
        let mut screen = RoleChange {
            device,
            label,
            catalog,
            wanted,
            armed: false,
            running: false,
            changed: false,
            change_log: Vec::new(),
            role_names: role_names.iter().map(|r| r.name.to_string()).collect(),
            table,
            preview: ui::TextBox::default(),
            run: None,
            ext: None,
            ext_bg: None,
            on_close: Some(on_close),
        };
        screen.render_rows();
        screen.show_preview();
        screen
    }

    fn change_text(&self, name: &str) -> &'static str {
        let on = self.wanted.contains(name);
        let was = self.device.roles.iter().any(|r| r == name);
        if on == was {
            ""
        } else if on {
            "将添加"
        } else {
            "将删除"
        }
    }

    fn render_rows(&mut self) {
        let rows: Vec<Vec<ui::Cell>> = self
            .role_names
            .iter()
            .map(|name| {
                let role = roles::role(name).unwrap();
                vec![
                    ui::cell(if self.wanted.contains(name) { "[x]" } else { "[ ]" }),
                    ui::cell(role.group),
                    ui::cell(role_label(name)),
                    ui::cell(name.clone()),
                    ui::cell(self.change_text(name)),
                    ui::cell(role.summary),
                ]
            })
            .collect();
        // 看板较窄时先保留角色 ID 和变更状态，再显示说明。
        let labels = ["", "分组", "角色", "角色 ID", "变化", "说明"];
        self.table.cols = labels
            .iter()
            .enumerate()
            .map(|(i, l)| ui::Column {
                label: l.to_string(),
                width: if *l == "变化" { sw("将添加") } else { rows.iter().map(|r| sw(&r[i].text)).max().unwrap_or(0).max(sw(l)) },
            })
            .collect();
        self.table.set_rows(rows);
    }

    fn delta(&self) -> (Vec<String>, Vec<String>) {
        let current: BTreeSet<String> = self.device.roles.iter().cloned().collect();
        (self.wanted.difference(&current).cloned().collect(), current.difference(&self.wanted).cloned().collect())
    }

    /// 正在等扩展核对当前的增删集合。
    fn asking(&self) -> bool {
        self.ext_bg.as_ref().is_some_and(|(d, _)| *d == self.delta())
    }

    /// (是否可执行, 是否有阻止项, 预览文字)；没有计划时第一项为 false。
    pub fn plan(&mut self) -> (bool, bool, String) {
        let (add, remove) = self.delta();
        if add.is_empty() && remove.is_empty() {
            return (false, false, "没有变更。空格勾选或取消角色，这里会显示预览。".into());
        }
        let Some(catalog) = &self.catalog else { return (false, false, "无法预览：角色目录未加载".into()) };
        let fleet = match config::load_fleet() {
            Ok(f) => f,
            Err(e) => return (false, false, format!("无法预览：{e}")),
        };
        let (devices, errors) = match roles::load_declared(&fleet) {
            Ok(d) => d,
            Err(e) => return (false, false, format!("无法预览：{e}")),
        };
        if !errors.is_empty() {
            return (false, false, format!("无法预览：{}", errors.join("；")));
        }
        if roles::find(&devices, &self.device.name).is_none() {
            return (false, false, format!("无法预览：'{}'", self.device.name));
        }
        match roles::preview(catalog, &fleet, &devices, &self.device.name, &add, &remove, None) {
            Ok(mut plan) => {
                // 扩展的核对可能要连接设备，放在后台线程，结果到了再刷新。
                if crate::ext::registered() {
                    let delta = self.delta();
                    match &self.ext {
                        Some((d, blockers)) if *d == delta => plan.blockers.extend(blockers.iter().cloned()),
                        _ if !self.asking() => {
                            let (catalog, plan) = (Arc::clone(catalog), plan.clone());
                            self.ext_bg = Some((delta, app::spawn(move || crate::ext::role_preflight("preview", &catalog, &plan))));
                        }
                        _ => {}
                    }
                }
                let text: Vec<String> = plan.render().lines().filter(|l| !l.starts_with("当前只是预览")).map(str::to_string).collect();
                (true, !plan.blockers.is_empty(), text.join("\n"))
            }
            // 查找失败的说明带 “KeyError: ” 前缀，显示时去掉。
            Err(e) => (false, false, format!("无法预览：{}", e.strip_prefix("KeyError: ").unwrap_or(&e))),
        }
    }

    pub fn show_preview(&mut self) {
        let text = if !self.change_log.is_empty() {
            let n = self.change_log.len();
            self.change_log[n.saturating_sub(7)..].join("\n")
        } else {
            let (ok, blocked, text) = self.plan();
            if ok {
                let hint = if self.asking() {
                    "正在向扩展核对，稍候…"
                } else if blocked {
                    "存在阻止项，不能执行"
                } else if self.armed {
                    "再按一次 Enter 执行，移动光标或 Esc 取消"
                } else {
                    "按 Enter 准备执行，当前未修改设备"
                };
                format!("{hint}\n{text}")
            } else {
                text
            }
        };
        self.preview.set(text);
    }

    pub fn toggle(&mut self) {
        if self.running || self.role_names.is_empty() {
            return;
        }
        let name = self.role_names[self.table.cursor].clone();
        if !self.wanted.remove(&name) {
            self.wanted.insert(name);
        }
        self.armed = false;
        self.change_log.clear();
        self.render_rows();
        self.show_preview();
    }

    pub fn confirm(&mut self) {
        if self.running {
            return;
        }
        self.change_log.clear();
        let (ok, blocked, _) = self.plan();
        if !ok || blocked || self.asking() {
            self.armed = false;
            self.show_preview();
        } else if !self.armed {
            self.armed = true;
            self.show_preview();
        } else {
            self.execute();
        }
    }

    fn execute(&mut self) {
        let (add, remove) = self.delta();
        self.armed = false;
        self.running = true;
        self.change_log = vec!["开始执行…（完成前不能关闭）".into()];
        self.show_preview();
        let args = json!({"name": self.device.name, "add": add, "remove": remove});
        self.run = Some(app::stream(move |tx| run_apply(&args, &tx)));
    }

    fn finish(&mut self, lines: Vec<String>, changed: bool, fresh: bool) {
        self.running = false;
        self.changed = self.changed || changed;
        self.ext = None;
        self.change_log.extend(lines);
        if fresh {
            let found = config::load_fleet().ok().and_then(|f| roles::load_declared(&f).ok()).and_then(|(d, _)| roles::find(&d, &self.device.name).cloned());
            if let Some(device) = found {
                self.wanted = device.roles.iter().cloned().collect();
                self.device = device;
                self.render_rows();
            }
        }
        self.show_preview();
    }

    fn close(&mut self, cx: &mut Cx) {
        if self.running {
            cx.warn("正在执行变更，完成后才能返回");
            return;
        }
        cx.pop();
        if let Some(f) = self.on_close.take() {
            f(self.changed);
        }
    }

    fn moved(&mut self, before: usize) {
        if self.table.cursor != before && self.armed {
            self.armed = false;
            self.show_preview();
        }
    }
}

/// 执行角色变更：`hb role change <设备> --add … --remove … --apply --confirm`（role_apply::execute），
/// 标准输出逐行作为日志回传；最后的“[人工] …”与结论行作为结果。
/// 执行前的核对不通过时（SSH 回执日志结构异常等），子命令以 `hb: 说明` 退出，标准错误作为结果显示。
fn run_apply(args: &Value, tx: &Sender<Msg>) {
    let fail = |text: String| {
        let _ = tx.send(Msg::Done { lines: vec![format!("已停止，声明未更新：{text}")], changed: false, fresh: false });
    };
    let name = args["name"].as_str().unwrap_or("").to_string();
    let list = |k: &str| -> Vec<String> { args[k].as_array().map(|a| a.iter().map(crate::pyos::py_str).collect()).unwrap_or_default() };
    let (add, remove) = (list("add"), list("remove"));
    let exe = crate::paths::hf_exe().unwrap_or_else(|_| "hb".into());
    let mut command = Command::new(&exe);
    command.args(["role", "change", &name]);
    if !add.is_empty() {
        command.arg("--add").args(&add);
    }
    if !remove.is_empty() {
        command.arg("--remove").args(&remove);
    }
    command.args(["--apply", "--confirm"]);
    let mut child = match command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return fail(format!("无法启动 {}：{e}", exe.display())),
    };
    let stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut text);
        text
    });
    let mut manual: Vec<String> = Vec::new();
    let mut verdict = String::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        if line.starts_with("[人工] ") {
            manual.push(line);
        } else if line == "完成，声明已更新" || line.starts_with("已停止，声明未更新：") {
            verdict = line;
        } else {
            let _ = tx.send(Msg::Log(line));
        }
    }
    let status = child.wait();
    let err = err_thread.join().unwrap_or_default();
    if verdict.is_empty() {
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("执行意外中断").trim();
        return fail(last.strip_prefix("hb: ").unwrap_or(last).to_string());
    }
    let changed = verdict == "完成，声明已更新" && status.is_ok_and(|s| s.success());
    let fresh = config::load_fleet().is_ok_and(|f| roles::load_declared(&f).is_ok_and(|(d, _)| roles::find(&d, &name).is_some()));
    let mut lines = vec![verdict];
    lines.extend(manual);
    let _ = tx.send(Msg::Done { lines, changed, fresh });
}

impl Layer for RoleChange {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rect = ui::centered(area, 96, 110, 92, 0);
        let inner = ui::frame(buf, rect);
        let mut y = inner.y;
        put(buf, inner.x, y, &format!("变更角色：{}", self.label), Style::default(), inner.width as usize);
        y += 1;
        put(buf, inner.x, y, KEYS, ui::dim(), inner.width as usize);
        y += 1;
        let preview_h = 9u16.min(inner.bottom().saturating_sub(y) / 2);
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(preview_h);
        self.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        let py = y + table_h;
        if preview_h > 1 {
            ui::rule(buf, inner.x, py, inner.width);
            self.preview.draw(buf, Rect { x: inner.x, y: py + 1, width: inner.width, height: preview_h - 1 }, Style::default());
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let before = self.table.cursor;
        match k.code {
            KeyCode::Esc => self.close(cx),
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Enter => self.confirm(),
            _ => {
                let handled = self.table.key(k);
                self.moved(before);
                return handled;
            }
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        // 鼠标点击只定位，不触发变更。
        if let Some(row) = self.table.row_at(x, y) {
            let before = self.table.cursor;
            self.table.move_to(row);
            self.moved(before);
        }
    }

    fn wheel(&mut self, down: bool) {
        let before = self.table.cursor;
        self.table.wheel(down);
        if self.table.cursor != before && self.armed {
            self.armed = false;
            self.show_preview();
        }
    }

    fn tick(&mut self, _cx: &mut Cx) {
        if let Some(found) = self.ext_bg.as_ref().and_then(|(_, bg)| bg.poll()) {
            let (delta, _) = self.ext_bg.take().unwrap();
            self.ext = Some((delta, found));
            self.show_preview();
        }
        let Some(run) = &self.run else { return };
        let msgs = run.drain();
        let mut finished = None;
        for msg in msgs {
            match msg {
                Msg::Log(line) => self.change_log.push(line),
                Msg::Done { lines, changed, fresh } => finished = Some((lines, changed, fresh)),
            }
        }
        if let Some((lines, changed, fresh)) = finished {
            self.run = None;
            self.finish(lines, changed, fresh);
        } else {
            self.show_preview();
        }
    }
}
