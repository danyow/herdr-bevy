//! 看板页签共用的弹层：确认、短表单、勾选列表。
//!
//! 全部是普通文字：没有按钮，弹层第一行写明按键；Tab/Shift+Tab 在字段与选项之间移动，Enter 确认，Esc 返回。
//! 密码字段只显示圆点，拖选复制也只能复制到圆点，机密不会经剪贴板泄露。

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::{Cx, Layer};
use super::ui::{self, put};

pub type Values = BTreeMap<String, String>;

// ---- 输入字段 ----

/// 一个字段：文字输入（可隐藏、可禁用）或固定选项。
pub struct Field {
    pub key: String,
    pub label: String,
    pub placeholder: String,
    pub input: ui::Input,
    pub password: bool,
    pub disabled: bool,
    /// 非空时是选项字段：(取值, 说明)。
    pub options: Vec<(String, String)>,
    pub index: usize,
}

impl Field {
    pub fn text(key: &str, label: &str, value: &str) -> Field {
        let mut input = ui::Input::default();
        input.set(value);
        Field { key: key.into(), label: label.into(), placeholder: String::new(), input, password: false, disabled: false, options: vec![], index: 0 }
    }

    /// 没有标签行、只有占位提示的输入框。
    pub fn bare(key: &str, value: &str, placeholder: &str) -> Field {
        let mut f = Field::text(key, "", value);
        f.placeholder = placeholder.into();
        f
    }

    pub fn password(mut self) -> Field {
        self.password = true;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Field {
        self.disabled = disabled;
        self
    }

    pub fn placeholder(mut self, text: &str) -> Field {
        self.placeholder = text.into();
        self
    }

    pub fn select(key: &str, label: &str, value: &str, options: Vec<(String, String)>) -> Field {
        let index = options.iter().position(|(v, _)| v == value).unwrap_or(0);
        Field { key: key.into(), label: label.into(), placeholder: String::new(), input: ui::Input::default(), password: false, disabled: false, options, index }
    }

    pub fn is_select(&self) -> bool {
        !self.options.is_empty()
    }

    /// 字段的值：选项字段取所选值，文字字段去掉首尾空白。
    pub fn value(&self) -> String {
        if self.is_select() {
            return self.options.get(self.index).map(|(v, _)| v.clone()).unwrap_or_default();
        }
        self.input.value.trim().to_string()
    }

    /// 原样的输入（不去空白）。
    pub fn raw(&self) -> &str {
        &self.input.value
    }

    fn height(&self) -> u16 {
        u16::from(!self.label.is_empty()) + 1
    }

    /// 编辑键；返回是否处理。
    pub fn key(&mut self, k: &KeyEvent) -> bool {
        if self.disabled {
            return false;
        }
        if self.is_select() {
            let n = self.options.len();
            match k.code {
                KeyCode::Left => self.index = (self.index + n - 1) % n,
                KeyCode::Right | KeyCode::Char(' ') => self.index = (self.index + 1) % n,
                _ => return false,
            }
            return true;
        }
        self.input.key(k).is_some()
    }

    /// 画出标签行（如有）与输入行，返回下一行的 y。
    pub fn draw(&self, buf: &mut Buffer, x: u16, y: u16, width: u16, focused: bool) -> u16 {
        let mut y = y;
        if !self.label.is_empty() {
            put(buf, x, y, &self.label, Style::default(), width as usize);
            y += 1;
        }
        let mark_style = if focused { ui::fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { ui::fg(Color::Blue) };
        let cx = put(buf, x, y, if focused { "› " } else { "  " }, mark_style, width as usize);
        let room = (x + width).saturating_sub(cx) as usize;
        if self.is_select() {
            let caption = self.options.get(self.index).map(|(_, c)| c.as_str()).unwrap_or("");
            let text = format!("‹ {caption} ›");
            let style = if focused { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            put(buf, cx, y, &text, style, room);
            return y + 1;
        }
        let style = if self.disabled { ui::dim() } else { Style::default() };
        let shown: String = if self.password { "•".repeat(self.input.value.chars().count()) } else { self.input.value.clone() };
        if shown.is_empty() {
            put(buf, cx, y, &self.placeholder, ui::dim(), room);
        } else {
            put(buf, cx, y, &shown, style, room);
        }
        // 下划线标出输入区域
        let end = x + width;
        for i in cx..end {
            let cell = &mut buf[(i, y)];
            cell.set_style(cell.style().add_modifier(Modifier::UNDERLINED));
        }
        if focused && !self.disabled {
            let before: String = if self.password { "•".repeat(self.input.cursor) } else { self.input.value.chars().take(self.input.cursor).collect() };
            let at = cx + ui::sw(&before) as u16;
            if at < end {
                let cell = &mut buf[(at, y)];
                cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
            }
        }
        y + 1
    }
}

pub fn values(fields: &[Field]) -> Values {
    fields.iter().map(|f| (f.key.clone(), f.value())).collect()
}

// ---- 可滚动的文字区 ----

/// 弹层里的长文字（预览、详情）：按宽度折行，PgUp/PgDn 翻页，↑↓ 在没有其他焦点时滚动。
#[derive(Default)]
struct Scroll {
    top: usize,
    lines: usize,
    height: usize,
}

impl Scroll {
    fn page(&mut self, dir: i32) {
        let step = self.height.saturating_sub(1).max(1);
        let max = self.lines.saturating_sub(self.height);
        self.top = if dir < 0 { self.top.saturating_sub(step) } else { (self.top + step).min(max) };
    }
    fn line(&mut self, dir: i32) {
        let max = self.lines.saturating_sub(self.height);
        self.top = if dir < 0 { self.top.saturating_sub(1) } else { (self.top + 1).min(max) };
    }
    fn draw(&mut self, buf: &mut Buffer, area: Rect, lines: &[String], style: Style) {
        self.lines = lines.len();
        self.height = area.height as usize;
        self.top = self.top.min(self.lines.saturating_sub(self.height));
        for (i, line) in lines.iter().skip(self.top).take(self.height).enumerate() {
            put(buf, area.x, area.y + i as u16, line, style, area.width as usize);
        }
        if self.lines > self.height && area.width > 0 {
            let more = format!("（{}/{} 行，PgUp/PgDn 翻页）", (self.top + self.height).min(self.lines), self.lines);
            let w = ui::sw(&more) as u16;
            if area.height > 0 && area.width > w {
                put(buf, area.right() - w, area.bottom() - 1, &more, ui::dim(), w as usize);
            }
        }
    }
}

fn wrap_all(text: &[String], width: u16) -> Vec<String> {
    text.iter().flat_map(|t| ui::wrap(t, width.max(2) as usize)).collect()
}

// ---- 确认弹层 ----

pub type OnOk = Box<dyn FnOnce(&mut Cx)>;

/// 确认页：标题、按键、说明；Enter 确认，Esc 返回，长内容 PgUp/PgDn 翻页。
pub struct Confirm {
    pub title: String,
    pub help: String,
    pub lines: Vec<String>,
    pub width: u16,
    on_ok: Option<OnOk>,
    scroll: Scroll,
}

impl Confirm {
    pub fn new(title: impl Into<String>, lines: Vec<String>, on_ok: impl FnOnce(&mut Cx) + 'static) -> Confirm {
        Confirm { title: title.into(), help: "Enter 确认  Esc 返回  PgUp/PgDn 翻页".into(), lines, width: 86, on_ok: Some(Box::new(on_ok)), scroll: Scroll::default() }
    }

    pub fn help(mut self, help: &str) -> Confirm {
        self.help = help.into();
        self
    }

    pub fn width(mut self, width: u16) -> Confirm {
        self.width = width;
        self
    }
}

impl Layer for Confirm {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner_w = self.width.min(area.width * 96 / 100).saturating_sub(4);
        let body = wrap_all(&self.lines, inner_w);
        let title = ui::wrap(&self.title, inner_w.max(2) as usize);
        let want = title.len() as u16 + 1 + body.len() as u16 + 2;
        let max_h = area.height * 90 / 100;
        let rect = ui::centered(area, 96, self.width, 0, want.min(max_h).max(5));
        let inner = ui::frame(buf, rect);
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, ui::bold(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, &self.help, ui::dim(), inner.width as usize);
        y += 1;
        let area = Rect { x: inner.x, y, width: inner.width, height: inner.bottom().saturating_sub(y) };
        self.scroll.draw(buf, area, &body, Style::default());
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
            KeyCode::PageUp => self.scroll.page(-1),
            KeyCode::PageDown => self.scroll.page(1),
            KeyCode::Up => self.scroll.line(-1),
            KeyCode::Down => self.scroll.line(1),
            _ => return true,
        }
        true
    }

    fn wheel(&mut self, down: bool) {
        for _ in 0..3 {
            self.scroll.line(if down { 1 } else { -1 });
        }
    }
}

// ---- 对话框：说明 + 字段 + 选项 ----

pub enum Answer {
    /// 选了“确认”：各字段的值。
    Values(Values),
    /// 选了某个选项。
    Choice(String),
}

pub type OnAnswer = Box<dyn FnOnce(Answer, &mut Cx)>;

/// 对话框：标题、说明、若干字段和一组选项。没有指定选项时是“取消 / 确认”，否则是这些选项加“返回”。
/// 选项是纯文字菜单（› 标出当前项），Tab/Shift+Tab 在字段和选项间移动，Enter 选定，Esc 取消。
pub struct Dialog {
    pub title: String,
    pub lines: Vec<String>,
    pub fields: Vec<Field>,
    pub choices: Vec<(String, String)>,
    pub width: u16,
    /// 当前焦点：字段下标；等于字段数时在选项上。
    focus: usize,
    cursor: usize,
    on_answer: Option<OnAnswer>,
    scroll: Scroll,
    options_y: u16,
    options_x: u16,
}

impl Dialog {
    pub fn new(title: impl Into<String>, lines: Vec<String>) -> Dialog {
        Dialog {
            title: title.into(),
            lines,
            fields: vec![],
            choices: vec![("_cancel".into(), "取消".into()), ("_confirm".into(), "确认".into())],
            width: 78,
            focus: 0,
            cursor: 0,
            on_answer: None,
            scroll: Scroll::default(),
            options_y: 0,
            options_x: 0,
        }
    }

    pub fn fields(mut self, fields: Vec<Field>) -> Dialog {
        self.fields = fields;
        self.focus = 0;
        self
    }

    /// 指定选项：末尾自动加“返回”。传空列表时只有“返回”（只读结果）。
    pub fn choices(mut self, choices: Vec<(String, String)>) -> Dialog {
        self.choices = choices;
        self.choices.push(("_cancel".into(), "返回".into()));
        self
    }

    pub fn on_answer(mut self, f: impl FnOnce(Answer, &mut Cx) + 'static) -> Dialog {
        self.on_answer = Some(Box::new(f));
        self
    }

    /// 只读的说明（结果、详情）：只有“返回”。
    pub fn info(title: impl Into<String>, lines: Vec<String>) -> Dialog {
        Dialog::new(title, lines).choices(vec![])
    }

    fn on_options(&self) -> bool {
        self.focus >= self.fields.len()
    }

    fn focus_step(&mut self, delta: i32) {
        let n = self.fields.len() as i32 + 1;
        let mut f = self.focus as i32;
        for _ in 0..n {
            f = (f + delta).rem_euclid(n);
            if f as usize >= self.fields.len() || !self.fields[f as usize].disabled {
                break;
            }
        }
        self.focus = f as usize;
    }

    fn pick(&mut self, cx: &mut Cx) {
        let Some((key, _)) = self.choices.get(self.cursor).cloned() else { return };
        cx.pop();
        if key == "_cancel" {
            return;
        }
        let answer = if key == "_confirm" { Answer::Values(values(&self.fields)) } else { Answer::Choice(key) };
        if let Some(f) = self.on_answer.take() {
            f(answer, cx);
        }
    }

    fn hint(&self) -> &'static str {
        if self.fields.is_empty() {
            "↑↓ 选择  Enter 确定  Esc 返回"
        } else {
            "Tab 切换字段  ↑↓ 选择  Enter 下一项或确定  Esc 返回"
        }
    }
}

impl Layer for Dialog {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner_w = self.width.min(area.width * 96 / 100).saturating_sub(4);
        let title = ui::wrap(&self.title, inner_w.max(2) as usize);
        let body = wrap_all(&self.lines, inner_w);
        let fields_h: u16 = self.fields.iter().map(Field::height).sum();
        let choices_h = self.choices.len() as u16;
        // 标题、按键行、空行、说明、字段、空行、选项，加上下边框
        let fixed = title.len() as u16 + 2 + fields_h + 1 + choices_h + 2;
        let max_h = area.height * 95 / 100;
        let body_h = (body.len() as u16).min(max_h.saturating_sub(fixed + u16::from(!body.is_empty())));
        let want = fixed + body_h + u16::from(!body.is_empty());
        let rect = ui::centered(area, 96, self.width, 0, want.min(max_h).max(5));
        let inner = ui::frame(buf, rect);
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, ui::bold(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, self.hint(), ui::dim(), inner.width as usize);
        y += 2;
        if !body.is_empty() {
            let area = Rect { x: inner.x, y, width: inner.width, height: body_h };
            self.scroll.draw(buf, area, &body, Style::default());
            y += body_h + 1;
        }
        for (i, field) in self.fields.iter().enumerate() {
            y = field.draw(buf, inner.x, y, inner.width, i == self.focus);
        }
        if !self.fields.is_empty() {
            y += 1;
        }
        self.options_y = y;
        self.options_x = inner.x;
        for (i, (_, label)) in self.choices.iter().enumerate() {
            let current = i == self.cursor;
            let mark = if current && self.on_options() { "› " } else { "  " };
            let x = put(buf, inner.x, y, mark, Style::default(), inner.width as usize);
            let style = if current && self.on_options() { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            put(buf, x, y, &format!("▶ {label}"), style, inner.right().saturating_sub(x) as usize);
            y += 1;
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => {
                cx.pop();
                return true;
            }
            KeyCode::Tab => {
                self.focus_step(1);
                return true;
            }
            KeyCode::BackTab => {
                self.focus_step(-1);
                return true;
            }
            KeyCode::PageUp => {
                self.scroll.page(-1);
                return true;
            }
            KeyCode::PageDown => {
                self.scroll.page(1);
                return true;
            }
            _ => {}
        }
        if self.on_options() {
            let n = self.choices.len();
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.cursor == 0 && !self.fields.is_empty() {
                        self.focus_step(-1);
                    } else {
                        self.cursor = (self.cursor + n - 1) % n.max(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1) % n.max(1),
                KeyCode::Home => self.cursor = 0,
                KeyCode::End => self.cursor = n.saturating_sub(1),
                KeyCode::Enter => self.pick(cx),
                _ => {}
            }
            return true;
        }
        match k.code {
            KeyCode::Enter | KeyCode::Down => self.focus_step(1),
            KeyCode::Up => self.focus_step(-1),
            _ => {
                let field = &mut self.fields[self.focus];
                field.key(k);
            }
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        if y >= self.options_y && ((y - self.options_y) as usize) < self.choices.len() {
            self.focus = self.fields.len();
            self.cursor = (y - self.options_y) as usize;
            if double {
                self.pick(cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        for _ in 0..3 {
            self.scroll.line(if down { 1 } else { -1 });
        }
    }

    fn typing(&self) -> bool {
        !self.on_options()
    }
}

// ---- 表单：若干输入框，Enter 提交 ----

/// 校验：返回要聚焦的字段 key 表示不提交。
pub type Check = Box<dyn Fn(&[Field]) -> Option<String>>;
pub type OnSubmit = Box<dyn FnOnce(Values, &[Field], &mut Cx)>;

pub struct Form {
    pub title: String,
    pub help: String,
    /// 帮助行之后的说明。
    pub lines: Vec<String>,
    pub fields: Vec<Field>,
    pub width: u16,
    focus: usize,
    check: Option<Check>,
    on_submit: Option<OnSubmit>,
}

impl Form {
    pub fn new(title: impl Into<String>, help: &str, fields: Vec<Field>) -> Form {
        let focus = fields.iter().position(|f| !f.disabled).unwrap_or(0);
        Form { title: title.into(), help: help.into(), lines: vec![], fields, width: 72, focus, check: None, on_submit: None }
    }

    pub fn lines(mut self, lines: Vec<String>) -> Form {
        self.lines = lines;
        self
    }

    pub fn width(mut self, width: u16) -> Form {
        self.width = width;
        self
    }

    /// 打开时的焦点字段。
    pub fn focus(mut self, key: &str) -> Form {
        if let Some(i) = self.fields.iter().position(|f| f.key == key) {
            self.focus = i;
        }
        self
    }

    pub fn check(mut self, f: impl Fn(&[Field]) -> Option<String> + 'static) -> Form {
        self.check = Some(Box::new(f));
        self
    }

    pub fn on_submit(mut self, f: impl FnOnce(Values, &[Field], &mut Cx) + 'static) -> Form {
        self.on_submit = Some(Box::new(f));
        self
    }

    fn step(&mut self, delta: i32) {
        let n = self.fields.len() as i32;
        if n == 0 {
            return;
        }
        let mut f = self.focus as i32;
        for _ in 0..n {
            f = (f + delta).rem_euclid(n);
            if !self.fields[f as usize].disabled {
                break;
            }
        }
        self.focus = f as usize;
    }

    fn submit(&mut self, cx: &mut Cx) {
        if let Some(check) = &self.check
            && let Some(key) = check(&self.fields)
        {
            if let Some(i) = self.fields.iter().position(|f| f.key == key) {
                self.focus = i;
            }
            return;
        }
        cx.pop();
        if let Some(f) = self.on_submit.take() {
            f(values(&self.fields), &self.fields, cx);
        }
    }
}

impl Layer for Form {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner_w = self.width.min(area.width * 96 / 100).saturating_sub(4);
        let title = ui::wrap(&self.title, inner_w.max(2) as usize);
        let lines = wrap_all(&self.lines, inner_w);
        let fields_h: u16 = self.fields.iter().map(|f| f.height() + 1).sum();
        let want = title.len() as u16 + 1 + lines.len() as u16 + 1 + fields_h + 2;
        let rect = ui::centered(area, 96, self.width, 0, want.min(area.height * 96 / 100).max(5));
        let inner = ui::frame(buf, rect);
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, ui::bold(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, &self.help, ui::dim(), inner.width as usize);
        y += 1;
        for line in &lines {
            put(buf, inner.x, y, line, ui::dim(), inner.width as usize);
            y += 1;
        }
        y += 1;
        for (i, field) in self.fields.iter().enumerate() {
            if y >= inner.bottom() {
                break;
            }
            y = field.draw(buf, inner.x, y, inner.width, i == self.focus) + 1;
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Tab | KeyCode::Down => self.step(1),
            KeyCode::BackTab | KeyCode::Up => self.step(-1),
            KeyCode::Enter => self.submit(cx),
            _ => {
                if let Some(field) = self.fields.get_mut(self.focus) {
                    field.key(k);
                }
            }
        }
        true
    }

    fn typing(&self) -> bool {
        true
    }
}

// ---- 勾选列表（ChoiceList）----

#[derive(Clone, Debug)]
pub enum Choice {
    Header(String),
    Check { key: String, label: String, value: bool, enabled: bool },
    Radio { group: String, key: String, label: String, value: bool },
    Button { key: String, label: String },
}

impl Choice {
    pub fn check(key: &str, label: &str, value: bool) -> Choice {
        Choice::Check { key: key.into(), label: label.into(), value, enabled: true }
    }
    pub fn radio(group: &str, key: &str, label: &str, value: bool) -> Choice {
        Choice::Radio { group: group.into(), key: key.into(), label: label.into(), value }
    }
    pub fn button(key: &str, label: &str) -> Choice {
        Choice::Button { key: key.into(), label: label.into() }
    }
    fn selectable(&self) -> bool {
        match self {
            Choice::Header(_) => false,
            Choice::Check { enabled, .. } => *enabled,
            _ => true,
        }
    }
}

/// ↑↓/jk 移动，空格切换，Enter 在按钮项上执行、在勾选项上切换。
pub struct ChoiceList {
    pub items: Vec<Choice>,
    pub cursor: usize,
    area: Rect,
}

impl ChoiceList {
    pub fn new(items: Vec<Choice>) -> ChoiceList {
        let cursor = items.iter().position(Choice::selectable).unwrap_or(0);
        ChoiceList { items, cursor, area: Rect::default() }
    }

    pub fn value(&self, key: &str) -> bool {
        self.items.iter().any(|it| match it {
            Choice::Check { key: k, value, enabled, .. } => k == key && *value && *enabled,
            Choice::Radio { key: k, value, .. } => k == key && *value,
            _ => false,
        })
    }

    pub fn radio(&self, group: &str) -> Option<String> {
        self.items.iter().find_map(|it| match it {
            Choice::Radio { group: g, key, value: true, .. } if g == group => Some(key.clone()),
            _ => None,
        })
    }

    fn moved(&mut self, delta: i32) {
        let n = self.items.len() as i32;
        let mut idx = self.cursor as i32;
        for _ in 0..n {
            idx = (idx + delta).rem_euclid(n);
            if self.items[idx as usize].selectable() {
                self.cursor = idx as usize;
                break;
            }
        }
    }

    fn toggle(&mut self) {
        let group = match &mut self.items[self.cursor] {
            Choice::Check { value, enabled: true, .. } => {
                *value = !*value;
                return;
            }
            Choice::Radio { group, .. } => group.clone(),
            _ => return,
        };
        let me = self.cursor;
        for (i, it) in self.items.iter_mut().enumerate() {
            if let Choice::Radio { group: g, value, .. } = it
                && *g == group
            {
                *value = i == me;
            }
        }
    }

    /// 处理按键；返回 Some(按钮 key) 表示在按钮上按了 Enter。
    pub fn key(&mut self, k: &KeyEvent) -> (bool, Option<String>) {
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match k.code {
            KeyCode::Up => self.moved(-1),
            KeyCode::Down => self.moved(1),
            KeyCode::Char('k') if plain => self.moved(-1),
            KeyCode::Char('j') if plain => self.moved(1),
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Enter => {
                if let Some(Choice::Button { key, .. }) = self.items.get(self.cursor) {
                    return (true, Some(key.clone()));
                }
                self.toggle();
            }
            _ => return (false, None),
        }
        (true, None)
    }

    pub fn height(&self) -> u16 {
        self.items.len() as u16
    }

    pub fn row_at(&self, y: u16) -> Option<usize> {
        let i = y.checked_sub(self.area.y)? as usize;
        (i < self.items.len() && i < self.area.height as usize && self.items[i].selectable()).then_some(i)
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        // 光标行保持可见
        let h = area.height as usize;
        let skip = if self.cursor >= h { self.cursor + 1 - h } else { 0 };
        for (i, it) in self.items.iter().enumerate().skip(skip).take(h) {
            let y = area.y + (i - skip) as u16;
            let current = i == self.cursor;
            let mark = if current { "› " } else { "  " };
            let (text, enabled) = match it {
                Choice::Header(label) => {
                    put(buf, area.x, y, label, ui::bold(), area.width as usize);
                    continue;
                }
                Choice::Check { label, value, enabled, .. } => {
                    let box_ = if !enabled { "[-]" } else if *value { "[x]" } else { "[ ]" };
                    (format!("{box_} {label}"), *enabled)
                }
                Choice::Radio { label, value, .. } => (format!("{} {label}", if *value { "(•)" } else { "( )" }), true),
                Choice::Button { label, .. } => (format!("▶ {label}"), true),
            };
            let x = put(buf, area.x, y, mark, Style::default(), area.width as usize);
            let style = if !enabled {
                ui::dim()
            } else if current {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            put(buf, x, y, &text, style, area.right().saturating_sub(x) as usize);
        }
    }
}

pub type OnPressed = Box<dyn FnOnce(String, &ChoiceList, &mut Cx)>;

/// 勾选弹层：标题、按键行、勾选列表；在按钮项上 Enter 提交。
pub struct Checks {
    pub title: String,
    pub help: String,
    pub list: ChoiceList,
    pub width: u16,
    submit_on_enter: bool,
    on_pressed: Option<OnPressed>,
}

impl Checks {
    pub fn new(title: impl Into<String>, help: &str, items: Vec<Choice>, on_pressed: impl FnOnce(String, &ChoiceList, &mut Cx) + 'static) -> Checks {
        Checks { title: title.into(), help: help.into(), list: ChoiceList::new(items), width: 80, submit_on_enter: false, on_pressed: Some(Box::new(on_pressed)) }
    }

    /// 无按钮模式：空格勾选，Enter 直接确认整个列表。
    pub fn submit_on_enter(mut self) -> Checks {
        self.submit_on_enter = true;
        self
    }

    fn press(&mut self, key: String, cx: &mut Cx) {
        cx.pop();
        if let Some(f) = self.on_pressed.take() {
            f(key, &self.list, cx);
        }
    }
}

impl Layer for Checks {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner_w = self.width.min(area.width * 96 / 100).saturating_sub(4);
        let title = ui::wrap(&self.title, inner_w.max(2) as usize);
        let want = title.len() as u16 + 2 + self.list.height() + 2;
        let rect = ui::centered(area, 96, self.width, 0, want.min(area.height * 90 / 100).max(5));
        let inner = ui::frame(buf, rect);
        let mut y = inner.y;
        for line in &title {
            put(buf, inner.x, y, line, ui::bold(), inner.width as usize);
            y += 1;
        }
        put(buf, inner.x, y, &self.help, ui::dim(), inner.width as usize);
        y += 2;
        self.list.draw(buf, Rect { x: inner.x, y, width: inner.width, height: inner.bottom().saturating_sub(y) });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if k.code == KeyCode::Esc {
            cx.pop();
            return true;
        }
        if self.submit_on_enter && k.code == KeyCode::Enter {
            self.press("save".into(), cx);
            return true;
        }
        if let (_, Some(key)) = self.list.key(k) {
            self.press(key, cx);
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.list.row_at(y) {
            self.list.cursor = i;
            if double && !self.submit_on_enter {
                let enter = KeyEvent::from(KeyCode::Enter);
                if let (_, Some(key)) = self.list.key(&enter) {
                    self.press(key, cx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Act, Blank, Host};
    use crate::select::screen_text;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn draw(host: &mut Host) -> String {
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 30));
        host.draw(&mut buf);
        screen_text(&buf)
    }

    #[test]
    fn dialog_fields_and_choices() {
        let got: Rc<RefCell<Option<Values>>> = Rc::default();
        let sink = got.clone();
        let mut host = Host::new(Box::new(Blank));
        let dialog = Dialog::new("登记 x", vec!["说明".into()])
            .fields(vec![
                Field::text("account", "受管登录账户", "agent"),
                Field::text("token", "令牌", "").password(),
                Field::select("role", "角色", "b", vec![("a".into(), "甲".into()), ("b".into(), "乙".into())]),
            ])
            .on_answer(move |a, _| {
                if let Answer::Values(v) = a {
                    *sink.borrow_mut() = Some(v);
                }
            });
        host.layers.push(Box::new(dialog));
        let text = draw(&mut host);
        assert!(text.contains("受管登录账户") && text.contains("agent") && text.contains("‹ 乙 ›"), "{text}");
        assert!(text.contains("▶ 取消") && text.contains("▶ 确认"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        key(&mut host, KeyCode::Tab);
        for c in "s3cret".chars() {
            key(&mut host, KeyCode::Char(c));
        }
        let text = draw(&mut host);
        assert!(text.contains("••••••") && !text.contains("s3cret"), "{text}");
        key(&mut host, KeyCode::Tab);
        key(&mut host, KeyCode::Left);
        key(&mut host, KeyCode::Tab);
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Enter);
        assert!(host.layers.is_empty());
        let v = got.borrow().clone().unwrap();
        assert_eq!(v["account"], "agent");
        assert_eq!(v["token"], "s3cret");
        assert_eq!(v["role"], "a");
    }

    #[test]
    fn checks_and_confirm() {
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = got.clone();
        let mut host = Host::new(Box::new(Blank));
        host.layers.push(Box::new(Checks::new(
            "共享",
            "↑↓ 移动  空格 勾选  Enter 在“保存”上提交  Esc 返回",
            vec![Choice::Header("共享给".into()), Choice::check("*", "所有人（*）", false), Choice::check("b@x", "b", true), Choice::button("save", "保存并发布")],
            move |key, list, _| {
                sink.borrow_mut().push(key);
                for k in ["*", "b@x"] {
                    if list.value(k) {
                        sink.borrow_mut().push(k.into());
                    }
                }
            },
        )));
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        assert!(draw(&mut host).contains("› [ ] 所有人（*）"));
        key(&mut host, KeyCode::Char(' '));
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Enter); // 勾选项上 Enter 切换
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Enter);
        assert_eq!(*got.borrow(), vec!["save".to_string(), "*".into()]);
        let ok = Rc::new(RefCell::new(false));
        let flag = ok.clone();
        host.layers.push(Box::new(Confirm::new("删除？", vec!["一行".into()], move |cx| {
            *flag.borrow_mut() = true;
            cx.acts.push(Act::Exit);
        })));
        assert!(draw(&mut host).contains("Enter 确认  Esc 返回"));
        key(&mut host, KeyCode::Enter);
        assert!(*ok.borrow() && host.exit);
    }
}
