//! 终端输出的统一出口：标准输出或标准错误是终端时，去掉文字里的控制字符。
//!
//! 舰队里任何一台机器给出的文字（安装日志、错误信息、会话标题）都可能带转义序列，原样打印会改写屏幕、
//! 伪造提示，或经 OSC 52 写剪贴板。本库的 println!、print!、eprintln!、eprint! 都换成这里的版本。
//! 输出到管道或文件时保持原样。需要输出颜色的地方直接用 `std::println!`，并自己先过滤外来文字。

use std::io::IsTerminal;

use serde_json::Value;

/// 会改变终端状态或文字显示顺序的字符；\n 与 \t 不算。
fn unsafe_char(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t') || matches!(c as u32, 0x202a..=0x202e | 0x2066..=0x2069)
}

/// 去掉控制字符，保留换行和制表符。
pub fn clean(text: &str) -> String {
    text.chars().filter(|c| !unsafe_char(*c)).collect()
}

/// 去掉控制字符，并把换行和制表符换成空格。
pub fn clean_line(text: &str) -> String {
    clean(text).replace(['\n', '\t'], " ")
}

/// 对 JSON 里的每段文字做 `clean`。
pub fn clean_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(clean(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(clean_value).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (clean(&k), clean_value(v))).collect()),
        other => other,
    }
}

pub fn stdout_text(text: String) -> String {
    if std::io::stdout().is_terminal() { clean(&text) } else { text }
}

pub fn stderr_text(text: String) -> String {
    if std::io::stderr().is_terminal() { clean(&text) } else { text }
}

macro_rules! println {
    () => { std::println!() };
    ($($arg:tt)*) => { std::println!("{}", $crate::out::stdout_text(format!($($arg)*))) };
}
macro_rules! print {
    ($($arg:tt)*) => { std::print!("{}", $crate::out::stdout_text(format!($($arg)*))) };
}
macro_rules! eprintln {
    () => { std::eprintln!() };
    ($($arg:tt)*) => { std::eprintln!("{}", $crate::out::stderr_text(format!($($arg)*))) };
}
macro_rules! eprint {
    ($($arg:tt)*) => { std::eprint!("{}", $crate::out::stderr_text(format!($($arg)*))) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_terminal_control() {
        assert_eq!(clean("甲\x1b]52;c;QUJD\x07乙\r\u{9b}2J\u{202e}丙\n\t丁"), "甲]52;c;QUJD乙2J丙\n\t丁");
        assert_eq!(clean_line("a\nb\x1b[2K"), "a b[2K");
        assert_eq!(clean_value(serde_json::json!({"a": ["\x1bx", 1]})), serde_json::json!({"a": ["x", 1]}));
    }
}
