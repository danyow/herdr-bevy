//! 拖选复制。
//!
//! - 左键按下记下起点；拖动时按屏幕上的阅读顺序选中起点到当前位置之间的文字并反显。
//! - 松开时：在 Herdr 中（HERDR_ENV=1）且 Herdr 的 `[ui].copy_on_select` 未关闭，立即复制并清除选区；
//!   否则保留选区，按 Ctrl+C 复制。
//! - 没有拖动的单击交给页面定位；拖选本身不触发任何操作。
//! - 复制：在 Herdr 中一律用 OSC 52 交给终端（Herdr 负责写系统剪贴板）；普通终端先试本机剪贴板工具，
//!   都不可用时退回 OSC 52，并提示所用方式。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use base64::Engine;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Pos {
    pub x: u16,
    pub y: u16,
}

#[derive(Default)]
pub struct Selection {
    anchor: Option<Pos>,
    head: Option<Pos>,
    /// 已经拖动过（与单击区分）。
    pub dragged: bool,
    /// 按键仍按着。
    pub pressed: bool,
}

impl Selection {
    pub fn down(&mut self, x: u16, y: u16) {
        self.anchor = Some(Pos { x, y });
        self.head = Some(Pos { x, y });
        self.dragged = false;
        self.pressed = true;
    }

    pub fn drag(&mut self, x: u16, y: u16) {
        if !self.pressed {
            return;
        }
        let p = Pos { x, y };
        if Some(p) != self.anchor {
            self.dragged = true;
        }
        self.head = Some(p);
    }

    /// 松开左键；返回 true 表示这是一次拖选（而不是单击）。
    pub fn up(&mut self, x: u16, y: u16) -> bool {
        if !self.pressed {
            return false;
        }
        self.drag(x, y);
        self.pressed = false;
        if !self.dragged {
            self.clear();
            return false;
        }
        true
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragged = false;
        self.pressed = false;
    }

    /// 是否有可见的选区（拖动中或保留着）。
    pub fn active(&self) -> bool {
        self.dragged && self.anchor.is_some()
    }

    fn range(&self) -> Option<(Pos, Pos)> {
        let (a, b) = (self.anchor?, self.head?);
        Some(if (a.y, a.x) <= (b.y, b.x) { (a, b) } else { (b, a) })
    }

    fn row_span(&self, y: u16, width: u16) -> Option<(u16, u16)> {
        let (s, e) = self.range()?;
        if y < s.y || y > e.y {
            return None;
        }
        let first = if y == s.y { s.x } else { 0 };
        let last = if y == e.y { e.x.min(width.saturating_sub(1)) } else { width.saturating_sub(1) };
        (first <= last).then_some((first, last))
    }

    /// 在画好的屏幕上反显选区。
    pub fn highlight(&self, buf: &mut Buffer) {
        if !self.active() {
            return;
        }
        let area = buf.area;
        for y in area.top()..area.bottom() {
            if let Some((a, b)) = self.row_span(y, area.width) {
                for x in a..=b {
                    let cell = &mut buf[(x, y)];
                    let style = cell.style();
                    cell.set_style(if style.add_modifier.contains(Modifier::REVERSED) {
                        style.remove_modifier(Modifier::REVERSED).add_modifier(Modifier::UNDERLINED)
                    } else {
                        style.add_modifier(Modifier::REVERSED)
                    });
                }
            }
        }
    }

    /// 选区内的文字：每行去掉行尾空白，行间用换行连接；宽字符后面的占位格不计。
    pub fn text(&self, buf: &Buffer) -> String {
        let Some((s, e)) = self.range() else { return String::new() };
        let area = buf.area;
        let mut lines = Vec::new();
        for y in s.y..=e.y.min(area.bottom().saturating_sub(1)) {
            let Some((a, b)) = self.row_span(y, area.width) else { continue };
            lines.push(row_text(buf, y, a, b));
        }
        lines.join("\n")
    }
}

/// 屏幕上一行 [a, b] 列之间的文字（去掉行尾空白）。
pub fn row_text(buf: &Buffer, y: u16, a: u16, b: u16) -> String {
    let mut out = String::new();
    let mut x = 0u16;
    // 从行首走起，才能知道 a 是否落在某个宽字符的后半格。
    while x < buf.area.width {
        let sym = buf[(x, y)].symbol();
        let w = super::ui::sw(sym).max(1) as u16;
        if x >= a && x <= b {
            out.push_str(sym);
        } else if x < a && x + w > a && x + w - 1 <= b {
            out.push_str(sym);
        }
        x += w;
    }
    out.trim_end().to_string()
}

/// 整屏文字（测试用）。
pub fn screen_text(buf: &Buffer) -> String {
    (0..buf.area.height).map(|y| row_text(buf, y, 0, buf.area.width.saturating_sub(1))).collect::<Vec<_>>().join("\n")
}

/// Herdr 的框选复制设置：配置不存在或无效时用 Herdr 的默认值（开启）。
pub fn herdr_copy_on_select() -> bool {
    let path = std::env::var_os("HERDR_CONFIG_PATH").map(PathBuf::from).unwrap_or_else(|| {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".config"));
        base.join("herdr").join("config.toml")
    });
    let Ok(text) = std::fs::read_to_string(&path) else { return true };
    let Ok(doc) = toml::from_str::<toml::Table>(&text) else { return true };
    match doc.get("ui") {
        Some(toml::Value::Table(ui)) => match ui.get("copy_on_select") {
            Some(toml::Value::Boolean(b)) => *b,
            _ => true,
        },
        _ => true,
    }
}

pub fn in_herdr() -> bool {
    std::env::var("HERDR_ENV").as_deref() == Ok("1")
}

/// OSC 52 剪贴板请求。
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text.as_bytes()))
}

/// PATH 里有没有这个可执行文件。
fn installed(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| std::fs::metadata(d.join(name)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// 写入本机剪贴板工具；返回所用工具名，都不可用时返回空串。
pub fn copy_text(text: &str) -> String {
    let tools: [&[&str]; 4] = [&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "--clipboard", "--input"], &["pbcopy"]];
    for argv in tools {
        if !installed(argv[0]) {
            continue;
        }
        let child = Command::new(argv[0]).args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let Ok(mut child) = child else { continue };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return argv[0].to_string(),
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    break;
                }
            }
        }
    }
    String::new()
}

/// 一次复制的结果：要写给终端的 OSC 52（可能为空）与给用户的提示（可能为空）。
pub struct Copied {
    pub osc: String,
    pub note: String,
}

/// 复制文字：Herdr 中交给终端（不提示）；普通终端优先本机工具，退回 OSC 52。
pub fn copy(text: &str) -> Copied {
    if in_herdr() {
        return Copied { osc: osc52(text), note: String::new() };
    }
    let how = copy_text(text);
    let chars = text.chars().count();
    if how.is_empty() {
        return Copied { osc: osc52(text), note: format!("已复制 {chars} 个字符（OSC 52）") };
    }
    Copied { osc: String::new(), note: format!("已复制 {chars} 个字符（{how}）") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    #[test]
    fn select_text_across_rows() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 3));
        crate::ui::put(&mut buf, 0, 0, "中文ab", Style::default(), 10);
        crate::ui::put(&mut buf, 0, 1, "xyz", Style::default(), 10);
        let mut s = Selection::default();
        s.down(1, 0);
        s.drag(1, 1);
        assert!(s.up(1, 1));
        assert_eq!(s.text(&buf), "中文ab\nxy");
        let mut click = Selection::default();
        click.down(2, 2);
        assert!(!click.up(2, 2));
        assert!(!click.active());
    }
}
