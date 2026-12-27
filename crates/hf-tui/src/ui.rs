//! 看板的基础部件：按显示宽度截断与补齐、可选中的表格与树、文字框、菜单与勾选列表、弹层边框。
//!
//! 所有部件都直接写进 ratatui 的 Buffer；屏幕上的任何文字都能被拖选复制（见 select.rs），
//! 部件本身不区分“按钮”，操作一律由页面上写明的按键触发（AGENTS.md 的界面规范）。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// 字符串的显示宽度（中文等宽字符占两列）。
pub fn sw(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn cw(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// 补齐到 width 列；超出时截断并以 … 结尾：先取不超过 width-1 列的前缀并补空格，再加 …。
pub fn fit(s: &str, width: usize) -> String {
    let w = sw(s);
    if w <= width {
        return format!("{s}{}", " ".repeat(width - w));
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let k = cw(c);
        if used + k > width - 1 {
            break;
        }
        out.push(c);
        used += k;
    }
    out.push_str(&" ".repeat(width - 1 - used));
    out.push('…');
    out
}

/// 按显示宽度截断（不补齐、不加省略号）。
pub fn clip(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let k = cw(c);
        if used + k > width {
            break;
        }
        out.push(c);
        used += k;
    }
    out
}

/// 按显示宽度折行；保留原有换行。
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for c in raw.chars() {
            let c = if c == '\t' { ' ' } else { c };
            let k = cw(c);
            if used + k > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(c);
            used += k;
        }
        lines.push(line);
    }
    lines
}

/// 在 (x, y) 写入文字，最多占 max 列；返回写完后的 x。宽字符放不下时用空格补位。
pub fn put(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style, max: usize) -> u16 {
    let area = buf.area;
    if y < area.y || y >= area.bottom() || x >= area.right() {
        return x;
    }
    let limit = (area.right() - x) as usize;
    let max = max.min(limit);
    let mut used = 0usize;
    let mut cx = x;
    for c in text.chars() {
        if c.is_control() {
            continue;
        }
        let k = cw(c);
        if k == 0 {
            continue;
        }
        if used + k > max {
            if used < max {
                buf[(cx, y)].set_symbol(" ").set_style(style);
                cx += 1;
            }
            break;
        }
        let mut tmp = [0u8; 4];
        buf[(cx, y)].set_symbol(c.encode_utf8(&mut tmp)).set_style(style);
        for i in 1..k {
            buf[(cx + i as u16, y)].reset();
            buf[(cx + i as u16, y)].set_style(style);
        }
        cx += k as u16;
        used += k;
    }
    cx
}

/// 用空格清空一块区域。
pub fn clear(buf: &mut Buffer, area: Rect, style: Style) {
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        // 左边界压住宽字符的后半格时，把整个宽字符清掉，否则终端上仍显示旧字符。
        if area.left() > buf.area.left() && sw(buf[(area.left() - 1, y)].symbol()) > 1 {
            buf[(area.left() - 1, y)].set_symbol(" ");
        }
        for x in area.left()..area.right() {
            buf[(x, y)].reset();
            buf[(x, y)].set_style(style);
        }
    }
}

pub fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

pub fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

pub fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

/// 居中的弹层区域：宽度取屏幕的 pct% 且不超过 max_w；高度同理（height 为 0 时取 pct_h%）。
pub fn centered(area: Rect, pct_w: u16, max_w: u16, pct_h: u16, height: u16) -> Rect {
    let w = (area.width * pct_w / 100).min(max_w).max(10).min(area.width);
    let h = if height > 0 { height.min(area.height) } else { (area.height * pct_h / 100).max(5).min(area.height) };
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

/// 粗线边框，返回去掉边框和左右一格留白后的内容区。
pub fn frame(buf: &mut Buffer, rect: Rect) -> Rect {
    clear(buf, rect, Style::default());
    let style = fg(Color::Blue);
    let (l, r, t, b) = (rect.left(), rect.right() - 1, rect.top(), rect.bottom() - 1);
    for x in l..=r {
        buf[(x, t)].set_symbol("━").set_style(style);
        buf[(x, b)].set_symbol("━").set_style(style);
    }
    for y in t..=b {
        buf[(l, y)].set_symbol("┃").set_style(style);
        buf[(r, y)].set_symbol("┃").set_style(style);
    }
    buf[(l, t)].set_symbol("┏");
    buf[(r, t)].set_symbol("┓");
    buf[(l, b)].set_symbol("┗");
    buf[(r, b)].set_symbol("┛");
    Rect { x: l + 2, y: t + 1, width: rect.width.saturating_sub(4), height: rect.height.saturating_sub(2) }
}

/// 一行水平分隔线。
pub fn rule(buf: &mut Buffer, x: u16, y: u16, width: u16) {
    for i in 0..width {
        if x + i < buf.area.right() && y < buf.area.bottom() {
            buf[(x + i, y)].set_symbol("─").set_style(fg(Color::Blue));
        }
    }
}

// ---- 表格 ----

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    pub text: String,
    pub style: Style,
}

pub fn cell(text: impl Into<String>) -> Cell {
    Cell { text: text.into(), style: Style::default() }
}

pub fn styled(text: impl Into<String>, style: Style) -> Cell {
    Cell { text: text.into(), style }
}

#[derive(Clone, Debug)]
pub struct Column {
    pub label: String,
    pub width: usize,
}

pub fn columns(spec: &[(&str, usize)]) -> Vec<Column> {
    spec.iter().map(|(l, w)| Column { label: l.to_string(), width: *w }).collect()
}

/// 可选中的表格：光标行反显，↑↓/PgUp/PgDn/Home/End 移动，←→ 水平滚动（固定列不动）。
/// 每格两侧各留一格空白。
#[derive(Default)]
pub struct Table {
    pub cols: Vec<Column>,
    pub rows: Vec<Vec<Cell>>,
    pub cursor: usize,
    pub top: usize,
    pub hscroll: usize,
    pub fixed: usize,
    pub zebra: bool,
    pub header: bool,
    /// 超宽的格直接截断、不加省略号；默认加 …。
    pub crop: bool,
    pub area: Rect,
}

impl Table {
    pub fn new(cols: Vec<Column>) -> Table {
        Table { cols, header: true, ..Default::default() }
    }

    pub fn set_rows(&mut self, rows: Vec<Vec<Cell>>) {
        self.rows = rows;
        if self.cursor >= self.rows.len() {
            self.cursor = self.rows.len().saturating_sub(1);
        }
    }

    fn body_height(&self) -> usize {
        (self.area.height as usize).saturating_sub(usize::from(self.header)).max(1)
    }

    pub fn move_to(&mut self, row: usize) {
        if self.rows.is_empty() {
            self.cursor = 0;
            return;
        }
        self.cursor = row.min(self.rows.len() - 1);
        self.scroll_into_view();
    }

    pub fn scroll_into_view(&mut self) {
        if self.area.height == 0 {
            return; // 还没画过，绘制时再按实际高度调整
        }
        let h = self.body_height();
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + h {
            self.top = self.cursor + 1 - h;
        }
    }

    /// 表格自己处理的移动键；返回是否已处理。
    pub fn key(&mut self, k: &KeyEvent) -> bool {
        let page = self.body_height().saturating_sub(1).max(1);
        match k.code {
            KeyCode::Up => self.move_to(self.cursor.saturating_sub(1)),
            KeyCode::Down => self.move_to(self.cursor + 1),
            KeyCode::PageUp => self.move_to(self.cursor.saturating_sub(page)),
            KeyCode::PageDown => self.move_to(self.cursor + page),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(self.rows.len().saturating_sub(1)),
            KeyCode::Left => self.hscroll = self.hscroll.saturating_sub(1),
            KeyCode::Right => {
                if self.hscroll + self.fixed + 1 < self.cols.len() {
                    self.hscroll += 1
                }
            }
            _ => return false,
        }
        true
    }

    /// 鼠标单击的行号（只定位，不执行操作）。
    pub fn row_at(&self, x: u16, y: u16) -> Option<usize> {
        let a = self.area;
        if x < a.x || x >= a.right() || y < a.y + u16::from(self.header) || y >= a.bottom() {
            return None;
        }
        let row = self.top + (y - a.y - u16::from(self.header)) as usize;
        (row < self.rows.len()).then_some(row)
    }

    pub fn wheel(&mut self, down: bool) {
        if down {
            self.move_to(self.cursor + 3);
        } else {
            self.move_to(self.cursor.saturating_sub(3));
        }
    }

    fn visible_cols(&self) -> Vec<usize> {
        let fixed = self.fixed.min(self.cols.len());
        (0..fixed).chain((fixed + self.hscroll).min(self.cols.len())..self.cols.len()).collect()
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        clear(buf, area, Style::default());
        if area.height == 0 {
            return;
        }
        let h = self.body_height();
        if self.cursor >= self.rows.len() {
            self.cursor = self.rows.len().saturating_sub(1);
        }
        if self.top > self.cursor {
            self.top = self.cursor;
        }
        if self.cursor >= self.top + h {
            self.top = self.cursor + 1 - h;
        }
        let cols = self.visible_cols();
        let mut y = area.y;
        if self.header {
            let mut x = area.x;
            for &c in &cols {
                let col = &self.cols[c];
                x = put(buf, x, y, &format!(" {} ", fit(&col.label, col.width)), bold(), area.right().saturating_sub(x) as usize);
            }
            y += 1;
        }
        for (i, row) in self.rows.iter().enumerate().skip(self.top).take(h) {
            let mut x = area.x;
            let selected = i == self.cursor;
            let base = if selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else if self.zebra && i % 2 == 1 {
                Style::default().bg(Color::Indexed(235))
            } else {
                Style::default()
            };
            for &c in &cols {
                let col = &self.cols[c];
                let text = row.get(c).map(|c| c.text.as_str()).unwrap_or("");
                let style = base.patch(row.get(c).map(|c| c.style).unwrap_or_default());
                let style = if selected { style.add_modifier(Modifier::REVERSED) } else { style };
                let shown = if self.crop { let c = clip(text, col.width); format!("{c}{}", " ".repeat(col.width - sw(&c))) } else { fit(text, col.width) };
                x = put(buf, x, y, &format!(" {shown} "), style, area.right().saturating_sub(x) as usize);
            }
            if selected {
                while x < area.right() {
                    buf[(x, y)].set_style(base);
                    x += 1;
                }
            }
            y += 1;
        }
    }
}

// ---- 只读文字框 ----

/// 可滚动的多行文字；↑↓/PgUp/PgDn/Home/End 滚动。
#[derive(Default)]
pub struct TextBox {
    pub text: String,
    pub top: usize,
    pub area: Rect,
    lines: usize,
}

impl TextBox {
    pub fn set(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text != self.text {
            self.text = text;
            self.top = 0;
        }
    }

    pub fn key(&mut self, k: &KeyEvent) -> bool {
        let page = (self.area.height as usize).saturating_sub(1).max(1);
        let max = self.lines.saturating_sub(self.area.height as usize);
        match k.code {
            KeyCode::Up => self.top = self.top.saturating_sub(1),
            KeyCode::Down => self.top = (self.top + 1).min(max),
            KeyCode::Char('k') if k.modifiers.is_empty() => self.top = self.top.saturating_sub(1),
            KeyCode::Char('j') if k.modifiers.is_empty() => self.top = (self.top + 1).min(max),
            KeyCode::PageUp => self.top = self.top.saturating_sub(page),
            KeyCode::PageDown => self.top = (self.top + page).min(max),
            KeyCode::Home => self.top = 0,
            KeyCode::End => self.top = max,
            _ => return false,
        }
        true
    }

    pub fn wheel(&mut self, down: bool) {
        let max = self.lines.saturating_sub(self.area.height as usize);
        self.top = if down { (self.top + 3).min(max) } else { self.top.saturating_sub(3) };
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect, style: Style) {
        self.area = area;
        clear(buf, area, Style::default());
        let lines = wrap(&self.text, area.width as usize);
        self.lines = lines.len();
        self.top = self.top.min(self.lines.saturating_sub(area.height as usize));
        for (i, line) in lines.iter().skip(self.top).take(area.height as usize).enumerate() {
            put(buf, area.x, area.y + i as u16, line, style, area.width as usize);
        }
    }
}

// ---- 菜单（ChoiceList）----

#[derive(Clone, Debug)]
pub enum Item {
    Header(String),
    /// 可执行项：键、文字、是否可用。
    Choice { key: String, label: String, enabled: bool },
}

/// 纯文字菜单：↑↓/jk 移动（跳过标题和不可用项），Enter 选定。当前项以 › 标出并反显。
pub struct Menu {
    pub items: Vec<Item>,
    pub cursor: usize,
}

impl Menu {
    pub fn new(items: Vec<Item>) -> Menu {
        let cursor = items.iter().position(selectable).unwrap_or(0);
        Menu { items, cursor }
    }

    pub fn select_key(&mut self, key: &str) {
        if let Some(i) = self.items.iter().position(|it| matches!(it, Item::Choice { key: k, .. } if k == key)) {
            self.cursor = i;
        }
    }

    pub fn current(&self) -> Option<&str> {
        match self.items.get(self.cursor) {
            Some(Item::Choice { key, enabled: true, .. }) => Some(key),
            _ => None,
        }
    }

    pub fn moved(&mut self, delta: i32) {
        let n = self.items.len() as i32;
        let mut idx = self.cursor as i32;
        for _ in 0..n {
            idx = (idx + delta).rem_euclid(n);
            if selectable(&self.items[idx as usize]) {
                self.cursor = idx as usize;
                break;
            }
        }
    }

    pub fn key(&mut self, k: &KeyEvent) -> bool {
        match k.code {
            KeyCode::Up => self.moved(-1),
            KeyCode::Down => self.moved(1),
            KeyCode::Char('k') if k.modifiers.is_empty() => self.moved(-1),
            KeyCode::Char('j') if k.modifiers.is_empty() => self.moved(1),
            _ => return false,
        }
        true
    }

    pub fn height(&self) -> u16 {
        self.items.len() as u16
    }

    pub fn row_at(&self, area: Rect, y: u16) -> Option<usize> {
        let i = y.checked_sub(area.y)? as usize;
        (i < self.items.len() && selectable(&self.items[i])).then_some(i)
    }

    pub fn draw(&self, buf: &mut Buffer, area: Rect) {
        for (i, it) in self.items.iter().enumerate().take(area.height as usize) {
            let y = area.y + i as u16;
            match it {
                Item::Header(text) => {
                    put(buf, area.x, y, text, bold(), area.width as usize);
                }
                Item::Choice { label, enabled, .. } => {
                    let mark = if i == self.cursor { "›" } else { " " };
                    let x = put(buf, area.x, y, &format!("{mark} "), Style::default(), area.width as usize);
                    let style = if !enabled {
                        dim()
                    } else if i == self.cursor {
                        Style::default().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    put(buf, x, y, &format!("▶ {label}"), style, area.right().saturating_sub(x) as usize);
                }
            }
        }
    }
}

fn selectable(it: &Item) -> bool {
    matches!(it, Item::Choice { enabled: true, .. })
}

// ---- 单行输入框 ----

#[derive(Default)]
pub struct Input {
    pub value: String,
    pub cursor: usize,
}

impl Input {
    pub fn set(&mut self, value: &str) {
        self.value = value.to_string();
        self.cursor = self.value.chars().count();
    }

    /// 编辑键；返回内容是否变化（None 表示不是编辑键）。
    pub fn key(&mut self, k: &KeyEvent) -> Option<bool> {
        let chars: Vec<char> = self.value.chars().collect();
        match k.code {
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT) => {
                let mut chars = chars;
                chars.insert(self.cursor, c);
                self.cursor += 1;
                self.value = chars.into_iter().collect();
                Some(true)
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                self.value = chars[self.cursor..].iter().collect();
                self.cursor = 0;
                Some(true)
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let mut chars = chars;
                chars.remove(self.cursor - 1);
                self.cursor -= 1;
                self.value = chars.into_iter().collect();
                Some(true)
            }
            KeyCode::Delete if self.cursor < chars.len() => {
                let mut chars = chars;
                chars.remove(self.cursor);
                self.value = chars.into_iter().collect();
                Some(true)
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Some(false)
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(chars.len());
                Some(false)
            }
            KeyCode::Home => {
                self.cursor = 0;
                Some(false)
            }
            KeyCode::End => {
                self.cursor = chars.len();
                Some(false)
            }
            KeyCode::Backspace | KeyCode::Delete => Some(false),
            _ => None,
        }
    }

    /// 带边框的一行输入框（3 行高）；placeholder 在内容为空时显示。
    pub fn draw(&self, buf: &mut Buffer, area: Rect, placeholder: &str) {
        clear(buf, area, Style::default());
        if area.height >= 3 {
            let style = fg(Color::Blue);
            for x in area.left()..area.right() {
                buf[(x, area.y)].set_symbol("▔").set_style(style);
                buf[(x, area.y + 2)].set_symbol("▁").set_style(style);
            }
        }
        let y = if area.height >= 3 { area.y + 1 } else { area.y };
        let x = put(buf, area.x, y, "> ", fg(Color::Blue), area.width as usize);
        if self.value.is_empty() {
            put(buf, x, y, placeholder, dim(), area.right().saturating_sub(x) as usize);
            if x < area.right() {
                buf[(x, y)].set_style(Style::default().add_modifier(Modifier::REVERSED));
            }
            return;
        }
        let end = put(buf, x, y, &self.value, Style::default(), area.right().saturating_sub(x) as usize);
        let before: String = self.value.chars().take(self.cursor).collect();
        let cx = x + sw(&before) as u16;
        if cx < area.right() {
            buf[(cx, y)].set_style(Style::default().add_modifier(Modifier::REVERSED));
        }
        let _ = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_matches_textual() {
        assert_eq!(fit("已合入(等价,领先1)", 14), "已合入(等价, …");
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("中文名", 5), "中文…");
        assert_eq!(clip("中文名", 5), "中文");
        assert_eq!(wrap("一二三四", 5), vec!["一二", "三四"]);
    }
}
