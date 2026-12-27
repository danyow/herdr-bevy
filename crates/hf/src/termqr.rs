// 终端与颜色的判断移植自 rich 15.0.0 的 console.py（https://github.com/Textualize/rich），用 Rust 改写。
// MIT，Copyright (c) 2020 Will McGugan。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 在终端里显示二维码。

#[derive(Clone, Copy, PartialEq)]
enum Colors {
    Standard,
    EightBit,
    TrueColor,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// 标准输出是不是终端、支持多少颜色、是否禁用颜色。
fn console() -> (bool, Option<Colors>, bool) {
    let terminal = match env("TTY_COMPATIBLE").as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => match env("FORCE_COLOR") {
            Some(v) => !v.is_empty(),
            None => unsafe { libc::isatty(1) == 1 },
        },
    };
    let term = env("TERM").unwrap_or_default();
    let dumb = terminal && matches!(term.to_lowercase().as_str(), "dumb" | "unknown");
    let system = if !terminal || dumb {
        None
    } else if matches!(env("COLORTERM").unwrap_or_default().trim().to_lowercase().as_str(), "truecolor" | "24bit") {
        Some(Colors::TrueColor)
    } else {
        let lowered = term.trim().to_lowercase();
        let colors = lowered.rsplit_once('-').map(|(_, c)| c).unwrap_or(&lowered);
        Some(if matches!(colors, "kitty" | "256color") { Colors::EightBit } else { Colors::Standard })
    };
    let no_color = env("NO_COLOR").is_some_and(|v| !v.is_empty());
    (terminal, system, no_color)
}

fn sgr(system: Colors, dark: bool, background: bool) -> String {
    match system {
        Colors::TrueColor => {
            let v = if dark { 0 } else { 255 };
            format!("{};2;{v};{v};{v}", if background { 48 } else { 38 })
        }
        Colors::EightBit => format!("{};5;{}", if background { 48 } else { 38 }, if dark { 16 } else { 231 }),
        Colors::Standard => match (dark, background) {
            (true, false) => "30".into(),
            (true, true) => "40".into(),
            (false, false) => "97".into(),
            (false, true) => "107".into(),
        },
    }
}

/// 用上半方块表示相邻两行，让终端中的二维码接近正方形；与 rich 打印的字节相同。
pub fn qr_text(url: &str) -> Result<String, String> {
    let matrix = crate::qr::matrix(url)?;
    let (terminal, system, no_color) = console();
    let color = terminal && system.is_some();
    let blank = vec![false; matrix[0].len()];
    let mut out = String::new();
    for row in (0..matrix.len()).step_by(2) {
        if row > 0 {
            out.push('\n');
        }
        let top = &matrix[row];
        let bottom = matrix.get(row + 1).unwrap_or(&blank);
        for (&upper, &lower) in top.iter().zip(bottom) {
            if color {
                let glyph = if upper == lower { ' ' } else { '▀' };
                match system {
                    Some(s) if !no_color => {
                        out.push_str(&format!("\x1b[{};{}m{glyph}\x1b[0m", sgr(s, upper, false), sgr(s, lower, true)));
                    }
                    _ => out.push(glyph),
                }
            } else {
                // 普通文本使用深色终端可见的字符，保持同样的几何形状。
                out.push(match (upper, lower) {
                    (true, true) => ' ',
                    (true, false) => '▄',
                    (false, true) => '▀',
                    (false, false) => '█',
                });
            }
        }
    }
    out.push('\n');
    Ok(out)
}
