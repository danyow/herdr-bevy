//! “用量”组三个页签的共用部件：
//! 第一行操作键，其后是带颜色图例的状态行、可选中的表格（固定首列、斑马纹），底部是跟随光标的详情区。
//! 鼠标单击只定位、双击也不执行，只有 Enter 执行；拖选只复制。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::ui::{self, Cell, put};

/// Rich 的样式名：'bold red'、'yellow'、'green'、'dim'、'cyan'、'bold'。
pub fn sty(name: &str) -> Style {
    let mut style = Style::default();
    for word in name.split_whitespace() {
        style = match word {
            "bold" => style.add_modifier(Modifier::BOLD),
            "dim" => style.add_modifier(Modifier::DIM),
            "red" => style.fg(Color::Red),
            "yellow" => style.fg(Color::Yellow),
            "green" => style.fg(Color::Green),
            "cyan" => style.fg(Color::Cyan),
            _ => style,
        };
    }
    style
}

/// 告警级别对应的名称样式（_LEVEL_STYLES）。
pub fn level_style(level: &str) -> Style {
    match level {
        "error" => sty("bold red"),
        "warn" => sty("yellow"),
        _ => Style::default(),
    }
}

/// 已用量或剩余比例的颜色（_USAGE_STYLES / _STYLES）：正常为绿。
pub fn usage_style(level: &str) -> Style {
    match level {
        "error" => sty("bold red"),
        "warn" => sty("yellow"),
        _ => sty("green"),
    }
}

pub fn level_of<'a>(items: impl IntoIterator<Item = &'a str>) -> &'static str {
    let levels: Vec<&str> = items.into_iter().collect();
    if levels.contains(&"error") {
        "error"
    } else if levels.contains(&"warn") {
        "warn"
    } else {
        ""
    }
}

pub fn level_word(level: &str) -> &'static str {
    if level == "error" { "错误" } else { "警告" }
}

pub fn c(text: impl Into<String>, style: &str) -> Cell {
    ui::styled(text, sty(style))
}

/// 状态行的一段文字与样式。
pub type Span = (String, Style);

/// 按显示宽度折行绘制多段带样式的文字（保留换行）；返回占用的行数。
pub fn draw_spans(buf: &mut Buffer, x: u16, y: u16, width: u16, max_lines: u16, spans: &[Span]) -> u16 {
    let width = width.max(2) as usize;
    let mut lines: Vec<Vec<(char, Style)>> = vec![vec![]];
    let mut used = 0usize;
    for (text, style) in spans {
        for ch in text.chars() {
            if ch == '\n' {
                lines.push(vec![]);
                used = 0;
                continue;
            }
            let k = ui::cw(ch);
            if used + k > width {
                lines.push(vec![]);
                used = 0;
            }
            lines.last_mut().unwrap().push((ch, *style));
            used += k;
        }
    }
    let n = (lines.len() as u16).min(max_lines);
    for (i, line) in lines.iter().take(n as usize).enumerate() {
        let mut cx = x;
        for (ch, style) in line {
            cx = put(buf, cx, y + i as u16, &ch.to_string(), *style, (x as usize + width).saturating_sub(cx as usize));
        }
    }
    n
}

/// 页面骨架：操作键、状态、表格与详情区。
pub struct Sheet {
    pub keys: &'static str,
    pub status: Vec<Span>,
    pub table: ui::Table,
    pub detail: ui::TextBox,
    pub details: Vec<String>,
    /// 详情区高度（含上边框线）。
    pub detail_h: u16,
    /// 超宽时以 … 截断的列；其余列超宽时直接裁掉。
    pub ellipsis: Vec<usize>,
}

impl Sheet {
    pub fn new(keys: &'static str, cols: &[(&str, usize)], detail_h: u16) -> Sheet {
        let mut table = ui::Table::new(ui::columns(cols));
        table.fixed = 1;
        table.zebra = true;
        Sheet { keys, status: vec![], table, detail: ui::TextBox::default(), details: vec![], detail_h, ellipsis: vec![] }
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 6 {
            return;
        }
        let mut y = inner.y;
        for line in ui::wrap(self.keys, inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        y += draw_spans(buf, inner.x, y, inner.width, 4, &self.status);
        let detail_h = self.detail_h.min(inner.bottom().saturating_sub(y) / 2);
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(detail_h);
        self.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        let dy = y + table_h;
        if detail_h > 0 {
            ui::rule(buf, inner.x, dy, inner.width);
            self.detail.draw(buf, Rect { x: inner.x, y: dy + 1, width: inner.width, height: detail_h - 1 }, Style::default());
        }
    }

    /// 详情跟随光标，并回到顶部。
    pub fn show_detail(&mut self) {
        let text = self.details.get(self.table.cursor).cloned().unwrap_or_default();
        self.detail.set(text);
        self.detail.top = 0;
    }

    /// 换上新的行，光标停在原来的行号（不超过最后一行）。
    pub fn set_rows(&mut self, mut rows: Vec<Vec<Cell>>, details: Vec<String>) {
        for row in rows.iter_mut() {
            for (i, cell) in row.iter_mut().enumerate() {
                if let Some(col) = self.table.cols.get(i)
                    && !self.ellipsis.contains(&i)
                    && ui::sw(&cell.text) > col.width
                {
                    cell.text = ui::clip(&cell.text, col.width);
                }
            }
        }
        let index = self.table.cursor;
        self.table.set_rows(rows);
        self.details = details;
        self.table.move_to(index.min(self.table.rows.len().saturating_sub(1)));
        self.show_detail();
    }

    pub fn row_cells(&self) -> Option<Vec<String>> {
        self.table.rows.get(self.table.cursor).map(|r| r.iter().map(|c| c.text.clone()).collect())
    }

    pub fn click(&mut self, x: u16, y: u16) {
        if let Some(i) = self.table.row_at(x, y) {
            self.table.move_to(i);
            self.show_detail();
        }
    }

    pub fn wheel(&mut self, down: bool) {
        self.table.wheel(down);
        self.show_detail();
    }
}

/// 状态行末尾的颜色图例，例如“    百分比为已用量：正常 偏高 过高”。
pub fn legend(head: &str, words: [(&str, String); 3]) -> Vec<Span> {
    let mut out = vec![(head.to_string(), ui::dim())];
    for (i, (style, word)) in words.into_iter().enumerate() {
        if i > 0 {
            out.push((" ".into(), ui::dim()));
        }
        out.push((word, sty(style)));
    }
    out
}

/// 当前时间（秒）。
pub fn now() -> f64 {
    crate::util::now()
}

/// 0–100 的数值，取最后 width 个。
pub fn sparkline(values: &[f64], width: usize) -> String {
    const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let start = values.len().saturating_sub(width);
    values[start..].iter().map(|v| SPARK[((v * 8.0 / 100.01).floor().max(0.0) as usize).min(7)]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spark_and_levels() {
        assert_eq!(sparkline(&[0.0, 50.0, 100.0], 12), "▁▄█");
        assert_eq!(sparkline(&[1.0, 2.0, 3.0], 2), "▁▁");
        assert_eq!(level_of(["warn", "error"]), "error");
        assert_eq!(level_of([]), "");
    }
}
