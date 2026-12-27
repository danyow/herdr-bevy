//! 文字勾选列表与带选项的确认弹层，会话、桌面、机器、总览使用。
//! 表单与对话框在 forms.rs。
//!
//! `Choices`：标题、复选 `[x]`/`[ ]`、单选 `(•)`/`( )`、可执行项 `▶ 文字`；不可用项显示 `[-]` 并变暗。
//! ↑↓/jk 移动（跳过标题与不可用项），空格切换，Enter 对可执行项返回 Pressed、对选项切换。
//! `Confirm`：列出将执行的步骤；可带选项（勾选后步骤实时更新）。Enter 执行、Esc 取消。

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::app::{Cx, Layer};
use super::ui::{self, put};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Header,
    Check,
    /// 单选组名。
    Radio(String),
    Button,
}

#[derive(Clone, Debug)]
pub struct Choice {
    pub kind: Kind,
    pub key: String,
    pub label: String,
    pub value: bool,
    pub enabled: bool,
    /// 页面自定义的标记（如 needs_join）。
    pub tag: String,
}

pub fn header(label: impl Into<String>) -> Choice {
    Choice { kind: Kind::Header, key: String::new(), label: label.into(), value: false, enabled: true, tag: String::new() }
}

pub fn check(key: impl Into<String>, label: impl Into<String>, value: bool) -> Choice {
    Choice { kind: Kind::Check, key: key.into(), label: label.into(), value, enabled: true, tag: String::new() }
}

pub fn radio(group: impl Into<String>, key: impl Into<String>, label: impl Into<String>, value: bool) -> Choice {
    Choice { kind: Kind::Radio(group.into()), key: key.into(), label: label.into(), value, enabled: true, tag: String::new() }
}

pub fn button(key: impl Into<String>, label: impl Into<String>) -> Choice {
    Choice { kind: Kind::Button, key: key.into(), label: label.into(), value: false, enabled: true, tag: String::new() }
}

impl Choice {
    pub fn enabled(mut self, enabled: bool) -> Choice {
        self.enabled = enabled;
        self
    }
    pub fn tag(mut self, tag: &str) -> Choice {
        self.tag = tag.to_string();
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// 勾选状态变了。
    Changed,
    /// 按下了可执行项。
    Pressed(String),
}

pub struct Choices {
    pub items: Vec<Choice>,
    pub cursor: usize,
    pub focused: bool,
    pub area: Rect,
}

fn selectable(it: &Choice) -> bool {
    it.kind != Kind::Header && it.enabled
}

impl Choices {
    pub fn new(items: Vec<Choice>) -> Choices {
        let cursor = items.iter().position(selectable).unwrap_or(0);
        Choices { items, cursor, focused: true, area: Rect::default() }
    }

    pub fn value(&self, key: &str) -> bool {
        self.items
            .iter()
            .find(|x| x.key == key && x.kind != Kind::Header)
            .is_some_and(|it| matches!(it.kind, Kind::Check | Kind::Radio(_)) && it.enabled && it.value)
    }

    pub fn has(&self, key: &str) -> bool {
        self.items.iter().any(|x| x.key == key && x.kind != Kind::Header)
    }

    /// 单选组当前选中的键。
    pub fn radio(&self, group: &str) -> Option<String> {
        self.items.iter().find(|x| x.kind == Kind::Radio(group.to_string()) && x.value).map(|x| x.key.clone())
    }

    pub fn set_value(&mut self, key: &str, value: bool) {
        for x in self.items.iter_mut().filter(|x| x.key == key) {
            x.value = value;
        }
    }

    pub fn set_enabled(&mut self, key: &str, enabled: bool) {
        for x in self.items.iter_mut().filter(|x| x.key == key && x.kind != Kind::Header) {
            x.enabled = enabled;
        }
    }

    pub fn select_key(&mut self, key: &str) {
        if let Some(i) = self.items.iter().position(|x| x.key == key && x.kind != Kind::Header) {
            self.cursor = i;
        }
    }

    pub fn current(&self) -> Option<&Choice> {
        self.items.get(self.cursor)
    }

    pub fn moved(&mut self, delta: i32) {
        let n = self.items.len() as i32;
        if n == 0 {
            return;
        }
        let mut idx = self.cursor as i32;
        for _ in 0..n {
            idx = (idx + delta).rem_euclid(n);
            if selectable(&self.items[idx as usize]) {
                self.cursor = idx as usize;
                break;
            }
        }
    }

    pub fn toggle(&mut self) -> Option<Event> {
        let it = self.items.get(self.cursor)?.clone();
        if !it.enabled {
            return None;
        }
        match &it.kind {
            Kind::Check => self.items[self.cursor].value = !it.value,
            Kind::Radio(group) => {
                for (i, x) in self.items.iter_mut().enumerate() {
                    if x.kind == Kind::Radio(group.clone()) {
                        x.value = i == self.cursor;
                    }
                }
            }
            _ => return None,
        }
        Some(Event::Changed)
    }

    pub fn activate(&mut self) -> Option<Event> {
        let it = self.items.get(self.cursor)?;
        if it.kind == Kind::Button {
            if !it.enabled {
                return None;
            }
            return Some(Event::Pressed(it.key.clone()));
        }
        self.toggle()
    }

    /// 处理按键：返回 Some(事件) 表示勾选变化或按下了可执行项；Some(None) 表示只移动了光标。
    pub fn key(&mut self, k: &KeyEvent) -> Option<Option<Event>> {
        match k.code {
            KeyCode::Up => self.moved(-1),
            KeyCode::Down => self.moved(1),
            KeyCode::Char('k') if k.modifiers.is_empty() => self.moved(-1),
            KeyCode::Char('j') if k.modifiers.is_empty() => self.moved(1),
            KeyCode::Char(' ') => return Some(self.toggle()),
            KeyCode::Enter => return Some(self.activate()),
            _ => return None,
        }
        Some(None)
    }

    /// 每项占的行数（按宽度折行）。
    fn line_texts(&self, width: usize) -> Vec<(usize, Vec<String>)> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let text = match &it.kind {
                    Kind::Header => it.label.clone(),
                    Kind::Check | Kind::Radio(_) => {
                        let (on, off) = if matches!(it.kind, Kind::Radio(_)) { ("(•)", "( )") } else { ("[x]", "[ ]") };
                        let mark = if !it.enabled { "[-]" } else if it.value { on } else { off };
                        format!("  {mark} {}", it.label)
                    }
                    Kind::Button => format!("  ▶ {}", it.label),
                };
                (i, ui::wrap(&text, width.max(4)))
            })
            .collect()
    }

    /// 第 index 项第一行相对于列表顶部的行号。
    pub fn offset_of(&self, index: usize, width: u16) -> u16 {
        self.line_texts(width as usize).iter().take(index).map(|(_, l)| l.len() as u16).sum()
    }

    pub fn height(&self, width: u16) -> u16 {
        self.line_texts(width as usize).iter().map(|(_, l)| l.len() as u16).sum()
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        let mut y = area.y;
        let width = area.width as usize;
        for (i, lines) in self.line_texts(width) {
            let it = &self.items[i];
            for (n, line) in lines.iter().enumerate() {
                if y >= area.bottom() {
                    return;
                }
                let style = match &it.kind {
                    Kind::Header => ui::bold(),
                    _ if !it.enabled => ui::dim(),
                    _ if i == self.cursor => Style::default().add_modifier(Modifier::REVERSED),
                    _ => Style::default(),
                };
                if it.kind == Kind::Header {
                    put(buf, area.x, y, line, style, width);
                } else if n == 0 {
                    let mark = if i == self.cursor && self.focused { "›" } else { " " };
                    let x = put(buf, area.x, y, &format!("{mark} "), Style::default(), width);
                    // 去掉为对齐加的两个空格（标记占位）。
                    let body = line.strip_prefix("  ").unwrap_or(line);
                    put(buf, x, y, body, style, area.right().saturating_sub(x) as usize);
                } else {
                    put(buf, area.x, y, line, style, width);
                }
                y += 1;
            }
        }
    }

    /// 单击所在的项（只定位，不切换）。
    pub fn row_at(&self, y: u16) -> Option<usize> {
        let a = self.area;
        if y < a.y || y >= a.bottom() {
            return None;
        }
        let mut line = a.y;
        for (i, lines) in self.line_texts(a.width as usize) {
            let h = lines.len() as u16;
            if y >= line && y < line + h {
                return selectable(&self.items[i]).then_some(i);
            }
            line += h;
        }
        None
    }

    pub fn values(&self) -> BTreeMap<String, bool> {
        self.items.iter().filter(|x| x.kind == Kind::Check).map(|x| (x.key.clone(), self.value(&x.key))).collect()
    }
}

// ---- 确认弹层 ----

pub type StepsFor = Box<dyn Fn(&BTreeMap<String, bool>) -> Vec<String>>;
pub type OnConfirm = Box<dyn FnOnce(BTreeMap<String, bool>, &mut Cx)>;

/// 操作确认：标题、按键、可选的勾选项与实时更新的步骤；Enter 执行（返回选项），Esc 取消。
pub struct Confirm {
    pub title: String,
    steps_for: StepsFor,
    options: Option<Choices>,
    on_confirm: Option<OnConfirm>,
    /// Esc 取消时调用（可选）。
    on_cancel: Option<Box<dyn FnOnce(&mut Cx)>>,
    body: ui::TextBox,
    area: Rect,
}

impl Confirm {
    /// options：(键, 说明, 默认值)。
    pub fn new(title: impl Into<String>, steps_for: StepsFor, options: Vec<(&str, &str, bool)>, on_confirm: OnConfirm) -> Confirm {
        let options = if options.is_empty() { None } else { Some(Choices::new(options.into_iter().map(|(k, l, v)| check(k, l, v)).collect())) };
        Confirm { title: title.into(), steps_for, options, on_confirm: Some(on_confirm), on_cancel: None, body: ui::TextBox::default(), area: Rect::default() }
    }

    /// 固定步骤、没有选项的确认。
    pub fn simple(title: impl Into<String>, steps: Vec<String>, on_confirm: OnConfirm) -> Confirm {
        Confirm::new(title, Box::new(move |_| steps.clone()), vec![], on_confirm)
    }

    /// 取消时的回调。
    pub fn on_cancel(mut self, f: Box<dyn FnOnce(&mut Cx)>) -> Confirm {
        self.on_cancel = Some(f);
        self
    }

    pub fn values(&self) -> BTreeMap<String, bool> {
        self.options.as_ref().map(Choices::values).unwrap_or_default()
    }

    pub fn steps_text(&self) -> String {
        let steps = (self.steps_for)(&self.values());
        if steps.is_empty() {
            return "没有需要执行的步骤".into();
        }
        let mut lines = vec!["执行步骤".to_string()];
        lines.extend(steps.iter().enumerate().map(|(i, s)| format!("  {}. {s}", i + 1)));
        lines.join("\n")
    }

    pub fn keys(&self) -> String {
        format!("{}Enter 执行  Esc 取消", if self.options.is_some() { "↑↓ 选择  空格 勾选  " } else { "" })
    }
}

impl Layer for Confirm {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let width = 80.min(area.width * 96 / 100).max(20);
        let inner_w = width.saturating_sub(4);
        let title = ui::wrap(&self.title, inner_w as usize);
        let opt_h = self.options.as_ref().map(|o| o.height(inner_w)).unwrap_or(0);
        let steps = self.steps_text();
        let steps_h = ui::wrap(&steps, inner_w as usize).len() as u16;
        let want = title.len() as u16 + 1 + opt_h + 1 + steps_h + 1 + 2;
        let height = want.min(area.height * 9 / 10).max(6);
        let rect = Rect { x: area.x + (area.width - width) / 2, y: area.y + (area.height.saturating_sub(height)) / 2, width, height };
        let inner = ui::frame(buf, rect);
        self.area = inner;
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, Style::default(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, &self.keys(), ui::dim(), inner.width as usize);
        y += 1;
        if let Some(o) = self.options.as_mut() {
            let h = opt_h.min(inner.bottom().saturating_sub(y));
            o.draw(buf, Rect { x: inner.x, y, width: inner.width, height: h });
            y += h;
        }
        y += 1;
        self.body.set(steps);
        if y < inner.bottom() {
            self.body.draw(buf, Rect { x: inner.x, y, width: inner.width, height: inner.bottom() - y }, Style::default());
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => {
                cx.pop();
                if let Some(f) = self.on_cancel.take() {
                    f(cx);
                }
                true
            }
            KeyCode::Enter => {
                let values = self.values();
                cx.pop();
                if let Some(f) = self.on_confirm.take() {
                    f(values, cx);
                }
                true
            }
            KeyCode::PageUp | KeyCode::PageDown => self.body.key(k),
            _ => match self.options.as_mut() {
                Some(o) => o.key(k).is_some(),
                None => self.body.key(k),
            },
        }
    }

    fn click(&mut self, _x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        if let Some(o) = self.options.as_mut() {
            if let Some(i) = o.row_at(y) {
                o.cursor = i;
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        self.body.wheel(down);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_toggle_and_radio() {
        let mut c = Choices::new(vec![header("组"), check("a", "甲", false), radio("g", "x", "X", true), radio("g", "y", "Y", false), button("go", "应用")]);
        assert_eq!(c.cursor, 1);
        assert_eq!(c.toggle(), Some(Event::Changed));
        assert!(c.value("a"));
        c.moved(1);
        c.moved(1);
        c.toggle();
        assert_eq!(c.radio("g").as_deref(), Some("y"));
        c.moved(1);
        assert_eq!(c.activate(), Some(Event::Pressed("go".into())));
    }

    #[test]
    fn confirm_steps() {
        let c = Confirm::new("删除？", Box::new(|o| if o.get("x") == Some(&true) { vec!["a".into(), "b".into()] } else { vec!["a".into()] }), vec![("x", "清理", true)], Box::new(|_, _| {}));
        assert_eq!(c.steps_text(), "执行步骤\n  1. a\n  2. b");
        assert_eq!(c.keys(), "↑↓ 选择  空格 勾选  Enter 执行  Esc 取消");
    }
}
