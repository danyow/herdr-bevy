//! 会话页的表单弹层。

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::app::{Cx, Layer};
use super::choices::{self as forms, Choices, Event};
use super::ui::{self, put};
use crate::config::Fleet;
use crate::sessions::is_named_session;

fn boxed(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width * 96 / 100).max(20).min(area.width);
    let h = height.min(area.height * 92 / 100).max(5).min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn input_box(buf: &mut Buffer, x: u16, y: u16, width: u16, input: &ui::Input, placeholder: &str, focused: bool) {
    input.draw(buf, Rect { x, y, width, height: 3 }, placeholder);
    if !focused {
        // 没有焦点时不显示光标块：重画一遍文字。
        let shown = if input.value.is_empty() { placeholder } else { input.value.as_str() };
        let style = if input.value.is_empty() { ui::dim() } else { Style::default() };
        put(buf, x + 2, y + 1, shown, style, width.saturating_sub(2) as usize);
    }
}

// ---- 挂载到哪个本机窗口 ----

pub type OnWindow = Box<dyn FnOnce((String, bool), &mut Cx)>;

pub struct MountTarget {
    menu: Choices,
    creating: bool,
    input: ui::Input,
    on_done: Option<OnWindow>,
}

impl MountTarget {
    pub fn new(target_label: &str, windows: &[String], current: Option<&str>, fleet: &Fleet, me: &str, on_done: OnWindow) -> MountTarget {
        let mut items = vec![forms::header(format!("挂载远程会话 {target_label} 到本机窗口"))];
        let mut seen: Vec<String> = Vec::new();
        let shown = |win: &str| {
            let alias = fleet.session_alias("", win, me);
            if alias.is_empty() { win.to_string() } else { format!("{alias} ({win})") }
        };
        if let Some(cur) = current.filter(|c| !c.is_empty()) {
            seen.push(cur.to_string());
            items.push(forms::button(format!("win:{cur}"), format!("挂载到当前窗口：{}", shown(cur))));
        }
        for win in windows {
            if seen.contains(win) {
                continue;
            }
            seen.push(win.clone());
            items.push(forms::button(format!("win:{win}"), format!("挂载到本机窗口：{}", shown(win))));
        }
        items.push(forms::button("__new__", "+ 新建本机窗口并直接挂载…"));
        items.push(forms::button("cancel", "取消"));
        MountTarget { menu: Choices::new(items), creating: false, input: ui::Input::default(), on_done: Some(on_done) }
    }

    fn hint(&self) -> &'static str {
        if self.creating { "输入新窗口名后按 Enter 挂载  Esc 返回窗口列表" } else { "↑↓ 选择  Enter 确认  Esc 取消" }
    }
}

impl Layer for MountTarget {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let h = self.menu.height(84) + 2 + if self.creating { 4 } else { 0 } + 4;
        let inner = ui::frame(buf, boxed(area, 92, h));
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(1), x: inner.x + 1, width: inner.width.saturating_sub(2) };
        put(buf, inner.x, inner.y, self.hint(), ui::dim(), inner.width as usize);
        self.menu.focused = !self.creating;
        let mh = self.menu.height(inner.width);
        self.menu.draw(buf, Rect { y: inner.y + 2, height: mh, ..inner });
        if self.creating {
            input_box(buf, inner.x, inner.y + 3 + mh, inner.width, &self.input, "输入新本机窗口名（字母/数字/._-，如 work），回车确认", true);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.creating {
            match k.code {
                KeyCode::Esc => self.creating = false,
                KeyCode::Enter => {
                    let name = self.input.value.trim().to_string();
                    if name != "default" && !is_named_session(&name) {
                        cx.warn("窗口名仅支持字母、数字和 . _ -（1-64 字符）");
                        return true;
                    }
                    cx.pop();
                    if let Some(f) = self.on_done.take() {
                        f((name, true), cx);
                    }
                }
                _ => {
                    self.input.key(k);
                }
            }
            return true;
        }
        match k.code {
            KeyCode::Esc => {
                cx.pop();
                true
            }
            _ => match self.menu.key(k) {
                Some(Some(Event::Pressed(key))) => {
                    if key == "cancel" {
                        cx.pop();
                    } else if key == "__new__" {
                        self.creating = true;
                        self.input.set("");
                    } else if let Some(win) = key.strip_prefix("win:") {
                        cx.pop();
                        if let Some(f) = self.on_done.take() {
                            f((win.to_string(), false), cx);
                        }
                    }
                    true
                }
                Some(_) => true,
                None => false,
            },
        }
    }

    fn typing(&self) -> bool {
        self.creating
    }

    fn click(&mut self, _x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        if let Some(i) = self.menu.row_at(y) {
            self.menu.cursor = i;
        }
    }
}

// ---- 重命名（显示别名） ----

pub type OnText = Box<dyn FnOnce(String, &mut Cx)>;

pub struct Rename {
    canonical: String,
    input: ui::Input,
    on_done: Option<OnText>,
}

impl Rename {
    pub fn new(canonical: &str, current_alias: &str, on_done: OnText) -> Rename {
        let mut input = ui::Input::default();
        input.set(current_alias);
        Rename { canonical: canonical.to_string(), input, on_done: Some(on_done) }
    }
}

impl Layer for Rename {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner = ui::frame(buf, boxed(area, 84, 9));
        let inner = Rect { y: inner.y + 1, x: inner.x + 1, width: inner.width.saturating_sub(2), height: inner.height.saturating_sub(1) };
        put(buf, inner.x, inner.y, &format!("重命名会话（显示别名）：{}", self.canonical), Style::default(), inner.width as usize);
        put(buf, inner.x, inner.y + 2, "Enter 保存  留空恢复原名  Esc 取消（仅改 hb 显示名，不改远端原名）", ui::dim(), inner.width as usize);
        input_box(buf, inner.x, inner.y + 3, inner.width, &self.input, "输入显示别名；留空恢复原名", true);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Enter => {
                let alias = self.input.value.trim().to_string();
                if !alias.is_empty() && (alias.chars().count() > 64 || alias.chars().any(|c| (c as u32) < 32)) {
                    cx.warn("别名不能超过 64 字符，且不能包含控制字符");
                    return true;
                }
                cx.pop();
                if let Some(f) = self.on_done.take() {
                    f(alias, cx);
                }
            }
            _ => {
                self.input.key(k);
            }
        }
        true
    }

    fn typing(&self) -> bool {
        true
    }
}

// ---- 新建会话 ----

pub type OnCreate = Box<dyn FnOnce((String, String, String), &mut Cx)>;

#[derive(PartialEq, Clone, Copy)]
enum Field {
    Env,
    Name,
    Mount,
}

pub struct CreateSession {
    environments: Vec<(String, String)>,
    selected: String,
    windows: Vec<String>,
    env: Choices,
    name: ui::Input,
    mount: ui::Input,
    focus: Field,
    on_done: Option<OnCreate>,
}

impl CreateSession {
    pub fn new(environments: Vec<(String, String)>, default_node: &str, windows: Vec<String>, current: Option<&str>, on_done: OnCreate) -> CreateSession {
        let mut mount = ui::Input::default();
        mount.set(current.unwrap_or(""));
        let mut c = CreateSession {
            environments,
            selected: default_node.to_string(),
            windows,
            env: Choices::new(vec![]),
            name: ui::Input::default(),
            mount,
            focus: Field::Name,
            on_done: Some(on_done),
        };
        c.env = Choices::new(c.env_items());
        c.env.select_key(&format!("env:{}", c.selected));
        c
    }

    fn env_items(&self) -> Vec<forms::Choice> {
        let mut items = vec![forms::header("目标环境（选中后按 Enter 或 Tab 填会话名）")];
        for (id, title) in &self.environments {
            let mark = if *id == self.selected { "● " } else { "○ " };
            items.push(forms::button(format!("env:{id}"), format!("{mark}{title}")));
        }
        items
    }

    fn selected_title(&self) -> String {
        self.environments
            .iter()
            .find(|(id, _)| *id == self.selected)
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| if self.selected.is_empty() { "本机".into() } else { self.selected.clone() })
    }

    fn fields(&self) -> Vec<Field> {
        if self.selected.is_empty() { vec![Field::Env, Field::Name] } else { vec![Field::Env, Field::Name, Field::Mount] }
    }

    fn cycle(&mut self, step: i32) {
        let fields = self.fields();
        let i = fields.iter().position(|f| *f == self.focus).unwrap_or(0) as i32;
        self.focus = fields[(i + step).rem_euclid(fields.len() as i32) as usize];
    }

    fn finish(&mut self, cx: &mut Cx, window: String) {
        let name = self.name.value.trim().to_string();
        cx.pop();
        if let Some(f) = self.on_done.take() {
            f((self.selected.clone(), name, window), cx);
        }
    }
}

const NAME_RULE: &str = "会话名需为 1-64 位字母、数字或 . _ -，且不能为 default";

impl Layer for CreateSession {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let env_h = self.env.height(84).min(8);
        let local = self.selected.is_empty();
        let h = 2 + 1 + 1 + 1 + env_h + 1 + 1 + 3 + if local { 0 } else { 5 } + 3;
        let inner = ui::frame(buf, boxed(area, 92, h));
        let inner = Rect { y: inner.y + 1, x: inner.x + 1, width: inner.width.saturating_sub(2), height: inner.height.saturating_sub(1) };
        let w = inner.width as usize;
        let mut y = inner.y;
        put(buf, inner.x, y, "新建 Herdr 会话", Style::default(), w);
        y += 2;
        put(buf, inner.x, y, "Tab 切换字段  Enter 下一步/提交  Esc 取消", ui::dim(), w);
        y += 1;
        put(buf, inner.x, y, &format!("当前目标环境：{}", self.selected_title()), Style::default(), w);
        y += 1;
        self.env.focused = self.focus == Field::Env;
        // 列表超过 8 行时让光标所在项可见。
        let start = self.env.cursor.saturating_sub(env_h.saturating_sub(1) as usize);
        let items = self.env.items.clone();
        let mut view = Choices::new(items[start..].to_vec());
        view.cursor = self.env.cursor - start;
        view.focused = self.env.focused;
        view.draw(buf, Rect { x: inner.x, y, width: inner.width, height: env_h });
        y += env_h + 1;
        put(buf, inner.x, y, "新会话名（字母/数字/._-）：", Style::default(), w);
        y += 1;
        input_box(buf, inner.x, y, inner.width, &self.name, "例如 dev 或 feature-a", self.focus == Field::Name);
        y += 3;
        if !local {
            y += 1;
            let hint = if self.windows.is_empty() { "（尚无，输入新名将自动新建）".to_string() } else { self.windows.iter().take(8).cloned().collect::<Vec<_>>().join("、") };
            put(buf, inner.x, y, &format!("挂载到本机窗口（可选，留空不挂载；已有：{hint}）："), Style::default(), w);
            y += 1;
            input_box(buf, inner.x, y, inner.width, &self.mount, "输入已有或新本机窗口名（如 work），留空不挂载", self.focus == Field::Mount);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => {
                cx.pop();
                return true;
            }
            KeyCode::Tab => {
                self.cycle(1);
                return true;
            }
            KeyCode::BackTab => {
                self.cycle(-1);
                return true;
            }
            _ => {}
        }
        match self.focus {
            Field::Env => {
                if let Some(Some(Event::Pressed(key))) = self.env.key(k) {
                    if let Some(id) = key.strip_prefix("env:") {
                        self.selected = id.to_string();
                        let cursor = self.env.cursor;
                        self.env = Choices::new(self.env_items());
                        self.env.cursor = cursor;
                        self.focus = Field::Name;
                    }
                }
            }
            Field::Name => {
                if k.code == KeyCode::Enter {
                    let name = self.name.value.trim().to_string();
                    if !is_named_session(&name) {
                        cx.warn(NAME_RULE);
                        return true;
                    }
                    if !self.selected.is_empty() {
                        self.focus = Field::Mount;
                        return true;
                    }
                    self.finish(cx, String::new());
                } else {
                    self.name.key(k);
                }
            }
            Field::Mount => {
                if k.code == KeyCode::Enter {
                    if !is_named_session(self.name.value.trim()) {
                        cx.warn(NAME_RULE);
                        self.focus = Field::Name;
                        return true;
                    }
                    let window = self.mount.value.trim().to_string();
                    if !window.is_empty() && window != "default" && !is_named_session(&window) {
                        cx.warn("本机窗口名需为 1-64 位字母、数字或 . _ -");
                        return true;
                    }
                    self.finish(cx, window);
                } else {
                    self.mount.key(k);
                }
            }
        }
        true
    }

    fn typing(&self) -> bool {
        self.focus != Field::Env
    }
}
