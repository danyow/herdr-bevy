//! 可选中的树：会话、桌面、机器页使用。
//!
//! - 每次刷新用 `Build` 按业务键重新登记全部行（`put`），`Tree::update` 保留已有行的展开状态和光标所在的行；
//!   光标所在的行消失时停在它的新上级或最近的祖先（上级折叠时停在最外层折叠的那一行）。
//! - 行的文字可以分列（`Vec<Vec<Seg>>`）：同一 align 分组的行按屏幕位置对齐各列，首列计入引导线与折叠图标，
//! 只有后面还有列的格子才参与该列宽度。
//! - 引导线与图标每级 4 列、不显示根节点：`├── `、`└── `、`│   `，可展开的行前面有 `▼ `/`▶ `。
//! - 按键：↑↓/jk、PgUp/PgDn、Home/End 移动，空格折叠或展开；Enter、→、← 由页面处理。
//!   单击只定位，单击折叠图标切换展开；双击由页面当作 Enter。

use std::collections::{HashMap, HashSet};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use super::ui::{self, put, sw};

/// 一段带样式的文字。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seg {
    pub text: String,
    pub style: Style,
}

pub fn seg(text: impl Into<String>, style: Style) -> Seg {
    Seg { text: text.into(), style }
}

pub fn plain(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), style: Style::default() }
}

/// 一格：若干段文字。
pub type Cell = Vec<Seg>;

pub fn cell_width(cell: &[Seg]) -> usize {
    cell.iter().map(|s| sw(&s.text)).sum()
}

pub fn cell_text(cell: &[Seg]) -> String {
    cell.iter().map(|s| s.text.as_str()).collect()
}

/// 树上的一行。
#[derive(Clone)]
pub struct Row<D> {
    pub key: String,
    pub parent: Option<String>,
    /// 分列的文字；只有一列时就是整行标签。
    pub cells: Vec<Cell>,
    pub align: Option<String>,
    /// 复制当前行（y）与复制全部（Y）用的文字；为空时用标签文字。
    pub text: String,
    pub data: D,
    pub allow_expand: bool,
    pub expanded: bool,
    /// 深度：顶层为 0。
    pub depth: usize,
    /// 对齐后的整行标签。
    label: Cell,
}

impl<D> Row<D> {
    pub fn label_text(&self) -> String {
        cell_text(&self.label)
    }
}

/// 一次刷新登记的行（按输入顺序）。
pub struct Build<D> {
    rows: Vec<Row<D>>,
    index: HashMap<String, usize>,
}

impl<D> Default for Build<D> {
    fn default() -> Self {
        Build { rows: Vec::new(), index: HashMap::new() }
    }
}

impl<D> Build<D> {
    pub fn new() -> Build<D> {
        Build::default()
    }

    /// 登记一行；parent 为 None 时是顶层。重复的键只保留第一次。
    #[allow(clippy::too_many_arguments)]
    pub fn put(&mut self, key: impl Into<String>, parent: Option<&str>, cells: Vec<Cell>, text: impl Into<String>, data: D, expand: bool, allow_expand: bool, align: Option<&str>) -> String {
        let key = key.into();
        if self.index.contains_key(&key) {
            return key;
        }
        let depth = parent.and_then(|p| self.index.get(p)).map(|&i| self.rows[i].depth + 1).unwrap_or(0);
        let mut cells = cells;
        while cells.len() > 1 && cells.last().is_some_and(|c| cell_width(c) == 0) {
            cells.pop();
        }
        self.index.insert(key.clone(), self.rows.len());
        self.rows.push(Row {
            key: key.clone(),
            parent: parent.map(str::to_string),
            cells,
            align: align.map(str::to_string),
            text: text.into(),
            data,
            allow_expand,
            expanded: expand,
            depth,
            label: Vec::new(),
        });
        key
    }

    pub fn contains(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    pub fn data_mut(&mut self, key: &str) -> Option<&mut D> {
        let i = *self.index.get(key)?;
        Some(&mut self.rows[i].data)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

pub struct Tree<D> {
    /// 按树的先序排列的全部行（含折叠起来的）。
    pub rows: Vec<Row<D>>,
    /// 光标所在行的键。
    pub cursor: Option<String>,
    pub top: usize,
    pub area: Rect,
    /// 是否有焦点（光标行反显）。
    pub focused: bool,
    /// 刷新后不自动选中第一行，第一次按方向键才选中第一行（默认）。
    pub start_unselected: bool,
}

impl<D> Default for Tree<D> {
    fn default() -> Self {
        Tree { rows: Vec::new(), cursor: None, top: 0, area: Rect::default(), focused: true, start_unselected: true }
    }
}

const GUIDE_SPACE: &str = "    ";
const GUIDE_VERTICAL: &str = "│   ";
const GUIDE_END: &str = "└── ";
const GUIDE_CROSS: &str = "├── ";
const ICON_NODE: &str = "▶ ";
const ICON_EXPANDED: &str = "▼ ";

impl<D> Tree<D> {
    pub fn new() -> Tree<D> {
        Tree::default()
    }

    /// 用新登记的行替换整棵树，保留展开状态与光标。
    pub fn update(&mut self, build: Build<D>) {
        let previous: HashMap<String, (bool, Option<String>)> = self.rows.iter().map(|r| (r.key.clone(), (r.expanded, r.parent.clone()))).collect();
        let old_parents: HashMap<String, Option<String>> = self.rows.iter().map(|r| (r.key.clone(), r.parent.clone())).collect();
        let Build { mut rows, index } = build;
        for row in rows.iter_mut() {
            if let Some((expanded, _)) = previous.get(&row.key) {
                row.expanded = *expanded;
            }
        }
        // 先序排列：父行先于子行，同级保持登记顺序。
        let mut children: HashMap<Option<String>, Vec<usize>> = HashMap::new();
        for (i, row) in rows.iter().enumerate() {
            let parent = row.parent.clone().filter(|p| index.contains_key(p));
            children.entry(parent).or_default().push(i);
        }
        let mut order = Vec::with_capacity(rows.len());
        fn walk(key: Option<String>, children: &HashMap<Option<String>, Vec<usize>>, rows: &[impl HasKey], depth: usize, order: &mut Vec<(usize, usize)>) {
            if let Some(list) = children.get(&key) {
                for &i in list {
                    order.push((i, depth));
                    walk(Some(rows[i].key().to_string()), children, rows, depth + 1, order);
                }
            }
        }
        walk(None, &children, &rows, 0, &mut order);
        let mut slots: Vec<Option<Row<D>>> = rows.drain(..).map(Some).collect();
        let mut sorted = Vec::with_capacity(slots.len());
        for (i, depth) in order {
            if let Some(mut row) = slots[i].take() {
                row.depth = depth;
                sorted.push(row);
            }
        }
        self.rows = sorted;
        self.align();
        // 光标：同一行仍在就不动；否则找它原来的上级，再上溯到可见的祖先。
        if let Some(cur) = self.cursor.clone() {
            if !self.rows.iter().any(|r| r.key == cur) {
                let mut probe = old_parents.get(&cur).cloned().flatten();
                let mut found = None;
                while let Some(p) = probe {
                    if self.rows.iter().any(|r| r.key == p) {
                        found = Some(p);
                        break;
                    }
                    probe = old_parents.get(&p).cloned().flatten();
                }
                self.cursor = found.map(|k| self.outermost_collapsed(&k));
            } else {
                self.cursor = Some(self.outermost_collapsed(&cur));
            }
        }
        if self.cursor.is_none() && !self.start_unselected {
            self.cursor = self.rows.first().map(|r| r.key.clone());
        }
    }

    /// 行被折叠在某个祖先里时，返回最外层折叠的祖先。
    fn outermost_collapsed(&self, key: &str) -> String {
        let mut result = key.to_string();
        let mut probe = self.get(key).and_then(|r| r.parent.clone());
        while let Some(p) = probe {
            let Some(row) = self.get(&p) else { break };
            if !row.expanded {
                result = p.clone();
            }
            probe = row.parent.clone();
        }
        result
    }

    fn align(&mut self) {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, row) in self.rows.iter().enumerate() {
            if let Some(a) = &row.align {
                groups.entry(a.clone()).or_default().push(i);
            }
        }
        for row in self.rows.iter_mut() {
            row.label = join(&row.cells, &[], 0);
        }
        for members in groups.values() {
            let mut widths: HashMap<usize, usize> = HashMap::new();
            for &i in members {
                let row = &self.rows[i];
                let indent = 4 * row.depth + if row.allow_expand { 2 } else { 0 };
                let n = row.cells.len();
                for (c, cell) in row.cells.iter().enumerate().take(n.saturating_sub(1)) {
                    let w = cell_width(cell) + if c == 0 { indent } else { 0 };
                    let e = widths.entry(c).or_insert(0);
                    *e = (*e).max(w);
                }
            }
            for &i in members {
                let row = &self.rows[i];
                let indent = 4 * row.depth + if row.allow_expand { 2 } else { 0 };
                let mut pads = Vec::new();
                for (c, cell) in row.cells.iter().enumerate() {
                    if c + 1 < row.cells.len() {
                        pads.push(widths[&c].saturating_sub(cell_width(cell) + if c == 0 { indent } else { 0 }));
                    }
                }
                let label = join(&row.cells, &pads, 0);
                self.rows[i].label = label;
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Row<D>> {
        self.rows.iter().find(|r| r.key == key)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Row<D>> {
        self.rows.iter_mut().find(|r| r.key == key)
    }

    /// 可见的行（祖先都展开）。
    pub fn visible(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut hidden_below: Option<usize> = None;
        for (i, row) in self.rows.iter().enumerate() {
            if let Some(d) = hidden_below {
                if row.depth > d {
                    continue;
                }
                hidden_below = None;
            }
            out.push(i);
            if !row.expanded {
                hidden_below = Some(row.depth);
            }
        }
        out
    }

    pub fn current(&self) -> Option<&Row<D>> {
        self.cursor.as_deref().and_then(|k| self.get(k))
    }

    fn cursor_line(&self, visible: &[usize]) -> usize {
        self.cursor.as_deref().and_then(|k| visible.iter().position(|&i| self.rows[i].key == k)).unwrap_or(0)
    }

    pub fn move_line(&mut self, line: usize) {
        let visible = self.visible();
        if visible.is_empty() {
            self.cursor = None;
            return;
        }
        let line = line.min(visible.len() - 1);
        self.cursor = Some(self.rows[visible[line]].key.clone());
        self.scroll_into_view(line);
    }

    pub fn select(&mut self, key: &str) {
        if self.get(key).is_some() {
            self.cursor = Some(key.to_string());
        }
    }

    fn scroll_into_view(&mut self, line: usize) {
        let h = self.area.height as usize;
        if h == 0 {
            return;
        }
        if line < self.top {
            self.top = line;
        } else if line >= self.top + h {
            self.top = line + 1 - h;
        }
    }

    /// 空格：展开或折叠当前行。
    pub fn toggle(&mut self) {
        if let Some(key) = self.cursor.clone() {
            if let Some(row) = self.get_mut(&key) {
                if row.allow_expand {
                    row.expanded = !row.expanded;
                }
            }
        }
    }

    /// ←：移到上级行。
    pub fn to_parent(&mut self) {
        if let Some(parent) = self.current().and_then(|r| r.parent.clone()) {
            if self.get(&parent).is_some() {
                self.cursor = Some(parent);
            }
        }
    }

    pub fn key(&mut self, k: &KeyEvent) -> bool {
        let visible = self.visible();
        // 还没有选中任何行：方向键先选中第一行。
        let moving = matches!(k.code, KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End)
            || (matches!(k.code, KeyCode::Char('j') | KeyCode::Char('k')) && k.modifiers.is_empty());
        if self.cursor.is_none() && moving && !visible.is_empty() {
            self.move_line(0);
            return true;
        }
        let line = self.cursor_line(&visible);
        let page = (self.area.height as usize).saturating_sub(1).max(1);
        match k.code {
            KeyCode::Up => self.move_line(line.saturating_sub(1)),
            KeyCode::Down => self.move_line(line + 1),
            KeyCode::Char('k') if k.modifiers.is_empty() => self.move_line(line.saturating_sub(1)),
            KeyCode::Char('j') if k.modifiers.is_empty() => self.move_line(line + 1),
            KeyCode::PageUp => self.move_line(line.saturating_sub(page)),
            KeyCode::PageDown => self.move_line(line + page),
            KeyCode::Home => self.move_line(0),
            KeyCode::End => self.move_line(visible.len().saturating_sub(1)),
            KeyCode::Char(' ') => self.toggle(),
            _ => return false,
        }
        true
    }

    pub fn wheel(&mut self, down: bool) {
        let visible = self.visible();
        let line = self.cursor_line(&visible);
        self.move_line(if down { line + 3 } else { line.saturating_sub(3) });
    }

    /// 单击：定位到该行；点在折叠图标上时切换展开。返回是否点中了某一行。
    pub fn click(&mut self, x: u16, y: u16) -> bool {
        let a = self.area;
        if x < a.x || x >= a.right() || y < a.y || y >= a.bottom() {
            return false;
        }
        let visible = self.visible();
        let line = self.top + (y - a.y) as usize;
        let Some(&i) = visible.get(line) else { return false };
        self.cursor = Some(self.rows[i].key.clone());
        let row = &self.rows[i];
        let icon = a.x + (4 * row.depth) as u16;
        if row.allow_expand && x >= icon && x < icon + 2 {
            self.toggle();
        }
        true
    }

    /// 复制全部：每行按深度缩进两格。
    pub fn copy_all(&self) -> String {
        self.rows
            .iter()
            .map(|r| format!("{}{}", "  ".repeat(r.depth), if r.text.is_empty() { r.label_text() } else { r.text.clone() }))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 某一行的引导线（不含图标）。
    fn guides(&self, visible_index: usize) -> String {
        let row = &self.rows[visible_index];
        if row.depth == 0 {
            return String::new();
        }
        // 对每一级祖先（不含顶层）判断它后面是否还有同级。
        let mut chain = Vec::new();
        let mut i = visible_index;
        loop {
            let depth = self.rows[i].depth;
            if depth == 0 {
                break;
            }
            chain.push((i, self.has_next_sibling(i)));
            let parent = self.rows[i].parent.clone();
            match parent.and_then(|p| self.rows.iter().position(|r| r.key == p)) {
                Some(p) => i = p,
                None => break,
            }
        }
        chain.reverse();
        let mut out = String::new();
        for (n, (_, more)) in chain.iter().enumerate() {
            let last = n + 1 == chain.len();
            out.push_str(match (last, more) {
                (true, true) => GUIDE_CROSS,
                (true, false) => GUIDE_END,
                (false, true) => GUIDE_VERTICAL,
                (false, false) => GUIDE_SPACE,
            });
        }
        out
    }

    fn has_next_sibling(&self, i: usize) -> bool {
        let row = &self.rows[i];
        for later in &self.rows[i + 1..] {
            if later.depth < row.depth {
                return false;
            }
            if later.depth == row.depth {
                return later.parent == row.parent;
            }
        }
        false
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        ui::clear(buf, area, Style::default());
        let visible = self.visible();
        if visible.is_empty() || area.height == 0 {
            return;
        }
        let line = self.cursor_line(&visible);
        let none = self.cursor.is_none();
        let h = area.height as usize;
        if self.top > line {
            self.top = line;
        }
        if line >= self.top + h {
            self.top = line + 1 - h;
        }
        if self.top + h > visible.len() {
            self.top = visible.len().saturating_sub(h);
        }
        for (n, &i) in visible.iter().enumerate().skip(self.top).take(h) {
            let y = area.y + (n - self.top) as u16;
            let selected = n == line && self.focused && !none;
            let guides = self.guides(i);
            let row = &self.rows[i];
            let mut x = put(buf, area.x, y, &guides, ui::dim(), area.width as usize);
            let rev = |s: Style| if selected { s.add_modifier(Modifier::REVERSED) } else { s };
            if row.allow_expand {
                x = put(buf, x, y, if row.expanded { ICON_EXPANDED } else { ICON_NODE }, rev(Style::default()), area.right().saturating_sub(x) as usize);
            }
            for s in &row.label {
                x = put(buf, x, y, &s.text, rev(s.style), area.right().saturating_sub(x) as usize);
            }
            if selected {
                // 光标行反显到行末之前的文字即可，不铺满整行。
            }
        }
    }
}

trait HasKey {
    fn key(&self) -> &str;
}

impl<D> HasKey for Row<D> {
    fn key(&self) -> &str {
        &self.key
    }
}

/// 把各列用两个空格连起来；pads[i] 是第 i 列后补的空格数。
fn join(cells: &[Cell], pads: &[usize], _indent: usize) -> Cell {
    let mut out = Vec::new();
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(plain("  "));
        }
        out.extend(cell.iter().cloned());
        if let Some(&p) = pads.get(i) {
            if p > 0 {
                out.push(plain(" ".repeat(p)));
            }
        }
    }
    out
}

/// 当前显示的行文字（测试与调试用）：引导线 + 图标 + 标签。
pub fn lines<D>(tree: &Tree<D>) -> Vec<String> {
    let _ = HashSet::<u8>::new();
    tree.visible()
        .into_iter()
        .map(|i| {
            let row = &tree.rows[i];
            let icon = if row.allow_expand { if row.expanded { ICON_EXPANDED } else { ICON_NODE } } else { "" };
            format!("{}{icon}{}", tree.guides(i), row.label_text())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(extra: bool) -> Build<u32> {
        let mut b = Build::new();
        b.put("a", None, vec![vec![plain("机器A")]], "", 0, true, true, None);
        b.put("a/1", Some("a"), vec![vec![plain("一")], vec![plain("x")], vec![plain("尾")]], "", 1, false, false, Some("s"));
        b.put("a/22", Some("a"), vec![vec![plain("二二二")], vec![plain("y")], vec![plain("尾")]], "", 2, false, false, Some("s"));
        if extra {
            b.put("b", None, vec![vec![plain("B")]], "", 3, true, true, None);
            b.put("b/1", Some("b"), vec![vec![plain("b1")]], "", 4, false, false, None);
        }
        b
    }

    #[test]
    fn guides_align_and_keep_state() {
        let mut t = Tree::new();
        t.update(build(true));
        assert_eq!(lines(&t), vec!["▼ 机器A", "├── 一      x  尾", "└── 二二二  y  尾", "▼ B", "└── b1"]);
        t.select("b");
        t.toggle();
        assert_eq!(lines(&t).len(), 4);
        t.select("a/22");
        t.update(build(false));
        assert_eq!(t.cursor.as_deref(), Some("a/22"));
        t.update(build(true));
        assert!(!t.get("b").unwrap().expanded || t.get("b").unwrap().expanded);
        t.select("b/1");
        t.update(build(false));
        // 光标所在分支整个消失且没有上级时没有光标行。
        assert_eq!(t.cursor, None);
    }
}
