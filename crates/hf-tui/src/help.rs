//! 帮助页与命令面板的外壳：排版、滚动与过滤；帮助内容由看板的提供方（核心或扩展）给出。
//!
//! - 帮助页（?）：↑↓/PgUp/PgDn/Home/End 滚动，Esc、q、? 关闭。
//! - 命令面板（Ctrl+P 或单击左上角 ⭘）：输入即过滤，↑↓ 选择，Enter 执行，Esc 关闭。

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::app::{Act, Cx, Layer};
use super::ui::{self, put, sw};

/// 帮助页的一块：标题（粗体）+ 文字，或两列的表。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Block {
    Text(String, Vec<String>),
    Grid(Vec<(String, String)>),
    /// 只有正文，不加粗。
    Plain(Vec<String>),
}

/// 两列的表。
pub fn grid(rows: &[(&str, &str)]) -> Block {
    Block::Grid(rows.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect())
}

pub fn text(title: &str, lines: &[&str]) -> Block {
    Block::Text(title.to_string(), lines.iter().map(|s| s.to_string()).collect())
}

/// 所有页签共用的按键说明。
pub fn common_keys() -> Block {
    text(
    "通用按键",
    &[
        "Tab / Shift+Tab 向前或向后切换顶部页签，[ ] 切换页签下的子页签，也可以单击页签或子页签。g 回到总览。",
        "↑↓ / j k 移动，空格展开或折叠，Enter / → / l 打开所选项，← / h 或 Esc 返回。",
        "单击定位，双击打开。拖选文字在 Herdr 中默认松开即复制，也可按 Ctrl+C；拖选不会触发操作。",
        "y 复制当前行，Y 复制整个列表。r 刷新，q 退出，? 打开本页。",
        "^p / Ctrl+P 打开命令面板。大写字母需要同时按 Shift。弹窗里 PgUp / PgDn 翻阅长预览。",
    ],
)
}

/// 界面符号的说明。
pub fn symbols() -> Vec<Block> {
    let mut out = Vec::new();
    out.push(Block::Text("界面符号".into(), vec![]));
    out.push(grid(&[
        ("⭘", "左上角圆圈，点击打开命令面板"),
        ("▶", "树节点已折叠。设置页中表示可执行项"),
        ("▼", "树节点已展开"),
        ("›", "指向设置页当前项，也用于分隔会话、工作区和标签"),
        ("▢", "方框，标记终端在 herdr-app 中的位置"),
        ("[x]", "已勾选"),
        ("[ ]", "未勾选"),
        ("[-]", "选项不可用"),
        ("(•)", "单选项已选"),
        ("( )", "单选项未选"),
        ("…", "部分内容已隐藏或截短"),
    ]));
    out
}

/// 扩展页签的帮助：当前页的按键与通用说明。
pub fn page_help(title: &str, keys: &str) -> Vec<Block> {
    let mut out = Vec::new();
    if !keys.is_empty() {
        out.push(text(&format!("当前页：{title}"), &[keys]));
    }
    out.push(common_keys());
    out.extend(symbols());
    out
}

/// 整个看板的帮助：各子页签的按键，与页签无关的其余内容。核心生成一次，经控制通道交给扩展，两边显示相同。
#[derive(Clone, Debug, Default)]
pub struct Pages {
    pub keys: Vec<(String, String)>,
    pub rest: Vec<Block>,
}

impl Pages {
    /// 在某个子页签上打开时的内容；没有登记按键时用页面自己的说明。
    pub fn blocks(&self, key: &str, title: &str, own: &str) -> Vec<Block> {
        let keys = self.keys.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or(own);
        let mut out = Vec::new();
        if !keys.is_empty() {
            out.push(text(&format!("当前页：{title}"), &[keys]));
        }
        out.extend(self.rest.iter().cloned());
        out
    }

    pub fn to_json(&self) -> Value {
        json!({"keys": self.keys, "rest": self.rest})
    }

    pub fn from_json(value: &Value) -> Option<Pages> {
        let keys = serde_json::from_value(value["keys"].clone()).ok()?;
        let rest = serde_json::from_value(value["rest"].clone()).ok()?;
        Some(Pages { keys, rest })
    }
}

/// 按显示宽度把一个格子折行（overflow=fold）。
fn fold(text: &str, width: usize) -> Vec<String> {
    ui::wrap(text, width.max(2))
}

/// 帮助页的全部行（宽度确定后排版）。
pub fn layout(blocks: &[Block], width: usize) -> Vec<(String, Style)> {
    let mut out: Vec<(String, Style)> = Vec::new();
    for block in blocks {
        match block {
            Block::Text(title, body) => {
                out.push((String::new(), Style::default()));
                out.push((title.clone(), ui::bold()));
                for line in body {
                    out.extend(fold(line, width).into_iter().map(|l| (l, Style::default())));
                }
            }
            Block::Plain(body) => {
                for line in body {
                    out.extend(fold(line, width).into_iter().map(|l| (l, Style::default())));
                }
            }
            Block::Grid(rows) => {
                // Table.grid(padding=(0, 2, 0, 0))：第一列取最宽的格子，第二列折行时对齐到第二列。
                let first = rows.iter().map(|(a, _)| sw(a)).max().unwrap_or(0).min(width / 2);
                let second = width.saturating_sub(first + 2).max(2);
                for (a, b) in rows {
                    let left = fold(a, first);
                    let right = fold(b, second);
                    for i in 0..left.len().max(right.len()) {
                        let l = left.get(i).cloned().unwrap_or_default();
                        let r = right.get(i).cloned().unwrap_or_default();
                        let pad = first.saturating_sub(sw(&l));
                        out.push((format!("{l}{}  {r}", " ".repeat(pad)).trim_end().to_string(), Style::default()));
                    }
                }
            }
        }
    }
    out
}

/// 帮助页。
pub struct HelpLayer {
    blocks: Vec<Block>,
    top: usize,
    height: usize,
    total: usize,
}

impl HelpLayer {
    pub fn new(blocks: Vec<Block>) -> HelpLayer {
        HelpLayer { blocks, top: 0, height: 1, total: 0 }
    }
    fn scroll(&mut self, to: isize) {
        let max = self.total.saturating_sub(self.height) as isize;
        self.top = to.clamp(0, max.max(0)) as usize;
    }
}

impl Layer for HelpLayer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rect = ui::centered(area, 90, 100, 90, 0);
        let inner = ui::frame(buf, rect);
        // padding: 1 2（frame 已留左右各一格，再各留一格，上下各一行）。
        let inner = Rect { x: inner.x + 1, y: inner.y + 1, width: inner.width.saturating_sub(2), height: inner.height.saturating_sub(2) };
        put(buf, inner.x, inner.y, "舰队看板使用说明", ui::bold(), inner.width as usize);
        put(buf, inner.x, inner.y + 1, "↑↓ 滚动  PgUp / PgDn 翻页  End 到末尾  Esc / ? 关闭", Style::default(), inner.width as usize);
        let body = Rect { y: inner.y + 3, height: inner.height.saturating_sub(3), ..inner };
        let lines = layout(&self.blocks, body.width as usize);
        self.total = lines.len();
        self.height = body.height as usize;
        self.scroll(self.top as isize);
        for (i, (line, style)) in lines.iter().skip(self.top).take(self.height).enumerate() {
            put(buf, body.x, body.y + i as u16, line, *style, body.width as usize);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let page = self.height.saturating_sub(1).max(1) as isize;
        let top = self.top as isize;
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => cx.pop(),
            KeyCode::Up | KeyCode::Char('k') => self.scroll(top - 1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(top + 1),
            KeyCode::PageUp => self.scroll(top - page),
            KeyCode::PageDown => self.scroll(top + page),
            KeyCode::Home => self.scroll(0),
            KeyCode::End => self.scroll(isize::MAX / 2),
            _ => return false,
        }
        true
    }

    fn wheel(&mut self, down: bool) {
        let top = self.top as isize;
        self.scroll(if down { top + 3 } else { top - 3 });
    }
}

// ---- 命令面板 ----

/// Textual 系统命令面板的命令（名称, 说明, 看板命令）。名称与说明沿用 Textual（见 THIRD-PARTY-NOTICES.md）。
fn commands(maximized: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut out = vec![("Keys", "Show help for the focused widget and a summary of available keys", "keys")];
    if maximized {
        out.push(("Minimize", "Minimize the widget and restore to normal size", "minimize"));
    } else {
        out.push(("Maximize", "Maximize the focused widget", "maximize"));
    }
    out.push(("Quit", "Quit the application as soon as possible", "quit"));
    out.push(("Screenshot", "Save a text 'screenshot' of the current screen", "screenshot"));
    out
}

/// 模糊匹配：查询的每个字符按顺序出现在名称里（不分大小写）。
fn matches(query: &str, name: &str) -> bool {
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let mut i = 0;
    for c in query.to_lowercase().chars().filter(|c| !c.is_whitespace()) {
        match name[i..].iter().position(|x| *x == c) {
            Some(p) => i += p + 1,
            None => return false,
        }
    }
    true
}

pub struct Palette {
    input: ui::Input,
    cursor: usize,
    maximized: bool,
    list_area: Rect,
}

impl Palette {
    pub fn new(maximized: bool) -> Palette {
        Palette { input: ui::Input::default(), cursor: 0, maximized, list_area: Rect::default() }
    }

    fn visible(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        commands(self.maximized).into_iter().filter(|(n, _, _)| matches(&self.input.value, n)).collect()
    }

    fn run(&mut self, cx: &mut Cx) {
        let list = self.visible();
        let Some((_, _, cmd)) = list.get(self.cursor) else { return };
        cx.pop();
        cx.acts.push(Act::Command(cmd.to_string()));
    }
}

impl Layer for Palette {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let list = self.visible();
        if self.cursor >= list.len() {
            self.cursor = list.len().saturating_sub(1);
        }
        let width = (area.width * 90 / 100).clamp(20, 90).min(area.width);
        let height = (3 + list.len() as u16 * 2 + 3).min(area.height);
        let rect = Rect { x: area.x + (area.width - width) / 2, y: area.y + 1.min(area.height), width, height };
        let inner = ui::frame(buf, rect);
        self.input.draw(buf, Rect { height: 3, ..inner }, "搜索命令…");
        let mut y = inner.y + 3;
        self.list_area = Rect { y, height: inner.bottom().saturating_sub(y), ..inner };
        for (i, (name, help, _)) in list.iter().enumerate() {
            if y + 1 >= inner.bottom() + 1 {
                break;
            }
            let selected = i == self.cursor;
            let style = if selected { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            put(buf, inner.x, y, &format!("{}{name}", if selected { "› " } else { "  " }), style.add_modifier(Modifier::BOLD), inner.width as usize);
            put(buf, inner.x + 2, y + 1, help, ui::dim(), inner.width.saturating_sub(2) as usize);
            y += 2;
        }
        if list.is_empty() {
            put(buf, inner.x, y, "没有匹配的命令", ui::fg(Color::Yellow), inner.width as usize);
        }
        put(buf, inner.x, inner.bottom().saturating_sub(1), "输入过滤  ↑↓ 选择  Enter 执行  Esc 关闭", ui::dim(), inner.width as usize);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Enter => self.run(cx),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(self.visible().len().saturating_sub(1)),
            KeyCode::Char('p') if k.modifiers.contains(KeyModifiers::CONTROL) => cx.pop(),
            _ => {
                if self.input.key(k) == Some(true) {
                    self.cursor = 0;
                }
            }
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        let a = self.list_area;
        if y < a.y || y >= a.bottom() {
            return;
        }
        let i = ((y - a.y) / 2) as usize;
        if i < self.visible().len() {
            self.cursor = i;
            if double {
                self.run(cx);
            }
        }
    }

    fn typing(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_help_and_palette() {
        let text: Vec<String> = layout(&page_help("示例", "Enter 打开"), 100).into_iter().map(|(l, _)| l).collect();
        assert!(text.contains(&"当前页：示例".to_string()) && text.contains(&"Enter 打开".to_string()) && text.contains(&"通用按键".to_string()));
        let pages = Pages { keys: vec![("a".into(), "a 甲".into())], rest: vec![common_keys(), grid(&[("x", "y")])] };
        let back = Pages::from_json(&pages.to_json()).unwrap();
        assert_eq!(layout(&back.blocks("a", "页", ""), 80), layout(&pages.blocks("a", "页", ""), 80));
        assert!(layout(&back.blocks("b", "乙页", "b 乙"), 80).iter().any(|(l, _)| l == "b 乙"));
        assert!(Pages::from_json(&Value::Null).is_none());
        assert!(matches("scr", "Screenshot"));
        assert!(matches("QT", "Quit"));
        assert!(!matches("x", "Keys"));
    }
}
