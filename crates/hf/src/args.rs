// 移植自 CPython 3.12.3 的 Lib/argparse.py、Lib/textwrap.py（https://github.com/python/cpython），用 Rust 改写，只保留 hb 用到的参数形式，报错汇总到顶层命令。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! argparse 风格的小型参数解析：`-h/--help` 打印帮助并退出 0，
//! 用法错误打印 `usage: …` 与 `<prog>: error: …` 到 stderr 并退出 2。
//! 约定测试（crates/hf/tests/contract/cli_surface.rs）检查帮助里列出全部选项和可选值。
//!
//! 解析与排版规则：位置参数按“被选项隔开的段”成组匹配（_match_arguments_partial，
//! 段尾紧跟选项时不消费取零个值的 `?`/`*` 参数）；nargs 为 `?`、`*`、`+` 的位置参数与 `+` 选项；
//! 用法行先列选项再列位置参数，超出终端宽度时按 argparse 的规则折行；帮助的列宽与 HelpFormatter 相同
//! （带值选项写作 `-m, --message MESSAGE`）。

#![allow(dead_code)] // 通用解析器，部分构造方法暂时没有调用者。

use std::collections::HashMap;
use std::ffi::OsString;

/// 顶层解析器的用法行。
pub const ROOT_USAGE: &str = "usage: hb [-h] [--version] [-v] <命令> ...";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Nargs {
    /// 恰好一个（位置参数）或一个值（选项）。
    One,
    /// `?`
    Optional,
    /// `*`
    ZeroOrMore,
    /// `+`
    OneOrMore,
    /// 子命令：取一个命令名，其后全部交给子命令。
    Parser,
    /// 从第一个参数起全部原样收下（含选项和 `--`）。
    Remainder,
}

#[derive(Clone)]
pub struct Arg {
    /// 选项的写法（如 ["--config"]）；位置参数为空。
    pub flags: &'static [&'static str],
    pub dest: &'static str,
    pub metavar: Option<&'static str>,
    pub help: &'static str,
    pub takes_value: bool,
    pub required: bool,
    pub choices: &'static [&'static str],
    /// 位置参数可省略（nargs='?'）。
    pub optional: bool,
    /// 子命令：用法写作 `{a,b} ...`，报错用 dest 名。
    pub subcommand: bool,
    /// nargs：0 为单值，1 为 `*`，2 为 `+`，3 为 REMAINDER。
    pub many: u8,
    /// 子命令各自的说明（与 choices 一一对应），帮助里逐行列出。
    pub subhelp: &'static [&'static str],
    /// 互斥组编号（add_mutually_exclusive_group）；0 表示不在组内。同组选项须在参数表中相邻。
    pub group: u8,
    /// action='append'：每次出现追加一个值，用 values() 读取。
    pub append: bool,
    /// type=int：取值须能被 int() 解析。
    pub int: bool,
}

impl Arg {
    pub const fn flag(flags: &'static [&'static str], dest: &'static str, help: &'static str) -> Self {
        Arg { flags, dest, metavar: None, help, takes_value: false, required: false, choices: &[], optional: false, subcommand: false, many: 0, subhelp: &[], group: 0, append: false, int: false }
    }
    pub const fn option(flags: &'static [&'static str], dest: &'static str, help: &'static str) -> Self {
        Arg { flags, dest, metavar: None, help, takes_value: true, required: false, choices: &[], optional: false, subcommand: false, many: 0, subhelp: &[], group: 0, append: false, int: false }
    }
    pub const fn positional(dest: &'static str, help: &'static str) -> Self {
        Arg { flags: &[], dest, metavar: None, help, takes_value: true, required: true, choices: &[], optional: false, subcommand: false, many: 0, subhelp: &[], group: 0, append: false, int: false }
    }
    /// 子命令：必填，取值限定在 choices。
    pub const fn subcommand(dest: &'static str, choices: &'static [&'static str]) -> Self {
        Arg { flags: &[], dest, metavar: None, help: "", takes_value: true, required: true, choices, optional: false, subcommand: true, many: 0, subhelp: &[], group: 0, append: false, int: false }
    }
    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }
    pub const fn optional(mut self) -> Self {
        self.optional = true;
        self.required = false;
        self
    }
    pub const fn metavar(mut self, metavar: &'static str) -> Self {
        self.metavar = Some(metavar);
        self
    }
    pub const fn choices(mut self, choices: &'static [&'static str]) -> Self {
        self.choices = choices;
        self
    }
    /// nargs='*'
    pub const fn zero_or_more(mut self) -> Self {
        self.many = 1;
        if self.flags.is_empty() {
            self.required = false;
        }
        self
    }
    /// nargs='+'
    pub const fn one_or_more(mut self) -> Self {
        self.many = 2;
        self
    }
    /// 放进互斥组：用法行写作 `[-a A | -b B]`，同时给出时报 `not allowed with`。
    pub const fn exclusive(mut self, group: u8) -> Self {
        self.group = group;
        self
    }
    /// action='append'
    pub const fn append(mut self) -> Self {
        self.append = true;
        self
    }
    /// type=int
    pub const fn int(mut self) -> Self {
        self.int = true;
        self
    }
    /// 收下其余全部参数（只用于位置参数）。
    pub const fn remainder(mut self) -> Self {
        self.many = 3;
        self.required = false;
        self
    }
    pub const fn subhelp(mut self, help: &'static [&'static str]) -> Self {
        self.subhelp = help;
        self
    }
    fn nargs(&self) -> Nargs {
        if self.subcommand {
            Nargs::Parser
        } else if self.many == 1 {
            Nargs::ZeroOrMore
        } else if self.many == 2 {
            Nargs::OneOrMore
        } else if self.many == 3 {
            Nargs::Remainder
        } else if self.optional {
            Nargs::Optional
        } else {
            Nargs::One
        }
    }
    fn is_positional(&self) -> bool {
        self.flags.is_empty()
    }
    fn shown_metavar(&self) -> String {
        if let Some(m) = self.metavar {
            return m.to_string();
        }
        if !self.choices.is_empty() {
            return format!("{{{}}}", self.choices.join(","));
        }
        if self.is_positional() { self.dest.to_string() } else { self.dest.to_uppercase() }
    }
    /// 取值部分的写法。
    fn format_args(&self) -> String {
        let m = self.shown_metavar();
        match self.nargs() {
            Nargs::One => m,
            Nargs::Optional => format!("[{m}]"),
            Nargs::ZeroOrMore => format!("[{m} ...]"),
            Nargs::OneOrMore => format!("{m} [{m} ...]"),
            Nargs::Parser => format!("{m} ..."),
            Nargs::Remainder => "...".into(),
        }
    }
    /// 帮助里的写法。
    fn invocation(&self) -> String {
        if self.is_positional() {
            return self.shown_metavar();
        }
        if self.takes_value { format!("{} {}", self.flags.join(", "), self.format_args()) } else { self.flags.join(", ") }
    }
}

/// 顶层解析器会先给全部参数分类：任何一个参数是顶层长选项的含糊缩写（如 `--v`），
/// 都在子命令之前报 ambiguous option（不经顶层解析器的入口除外）。
pub fn root_ambiguity(argv: &[OsString]) -> Option<i32> {
    const ROOT: [&str; 5] = ["-h", "--help", "--version", "-v", "--verbose"];
    for word in argv.iter().map(|a| a.to_string_lossy()) {
        if word == "--" {
            break;
        }
        if !word.starts_with("--") || ROOT.contains(&word.as_ref()) {
            continue;
        }
        let (prefix, explicit) = match word.split_once('=') {
            Some((p, _)) if ROOT.contains(&p) => continue,
            Some((p, v)) => (p, Some(v)),
            None => (word.as_ref(), None),
        };
        let _ = explicit;
        let hits: Vec<&str> = ROOT.iter().copied().filter(|f| f.starts_with(prefix)).collect();
        if hits.len() > 1 {
            eprintln!("{ROOT_USAGE}\nhb: error: ambiguous option: {word} could match {}", hits.join(", "));
            return Some(2);
        }
    }
    None
}

/// 选项写法指向的动作。
#[derive(Clone, Copy)]
enum Target<'a> {
    Help,
    Arg(&'a Arg),
    Unknown,
}

/// 一个可能的选项：(动作, 写法, 分隔符, 显式取值)。
#[derive(Clone)]
struct Opt<'a> {
    target: Target<'a>,
    flag: String,
    sep: Option<String>,
    explicit: Option<String>,
}

/// 报错里带引号的文本写法（单引号，按需转义）。
fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

pub struct Parser {
    pub prog: &'static str,
    pub description: &'static str,
    pub args: Vec<Arg>,
}

#[derive(Default, Debug)]
pub struct Matches {
    values: HashMap<&'static str, String>,
    lists: HashMap<&'static str, Vec<String>>,
    flags: HashMap<&'static str, bool>,
}

impl Matches {
    pub fn value(&self, dest: &str) -> Option<&str> {
        self.values.get(dest).map(String::as_str)
    }
    pub fn values(&self, dest: &str) -> Vec<String> {
        self.lists.get(dest).cloned().unwrap_or_default()
    }
    pub fn flag(&self, dest: &str) -> bool {
        self.flags.get(dest).copied().unwrap_or(false)
    }
}

pub enum Exit {
    Code(i32),
}

thread_local! {
    /// split_subcommand 暂存的上级无法识别参数。
    static DEFERRED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 无法识别的参数由顶层解析器汇总报告，所以用的是顶层的用法行和 `hb:` 前缀。
pub fn report_unrecognized(extras: &[String]) -> Exit {
    eprintln!("{ROOT_USAGE}\nhb: error: unrecognized arguments: {}", extras.join(" "));
    Exit::Code(2)
}

/// 排版宽度：终端列数减 2（依次取 COLUMNS、标准输出所在终端、80）。
fn width() -> usize {
    if let Some(n) = std::env::var("COLUMNS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0) {
        return n.saturating_sub(2);
    }
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0;
    (if ok { size.ws_col as usize } else { 80 }).saturating_sub(2)
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// textwrap 的 wordsep_re（break_on_hyphens）：词内连字符前有两个字母、后接字母时，在连字符之后断开。
fn split_hyphens(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let letter = |c: char| c.is_alphabetic();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..chars.len() {
        if chars[i] == '-' && i >= 2 && letter(chars[i - 1]) && letter(chars[i - 2]) && chars.get(i + 1).is_some_and(|c| letter(*c)) {
            out.push(chars[start..=i].iter().collect());
            start = i + 1;
        }
    }
    out.push(chars[start..].iter().collect());
    out
}

/// 折行（空白已合并）：按空白与词内连字符断行；比整行还长的词先填满当前行剩下的位置。
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    // 词与词之间各一个空格块。
    let mut chunks: Vec<String> = Vec::new();
    for (i, word) in text.split_whitespace().enumerate() {
        if i > 0 {
            chunks.push(" ".into());
        }
        chunks.extend(split_hyphens(word));
    }
    chunks.reverse();
    let mut lines = Vec::new();
    while !chunks.is_empty() {
        let mut line: Vec<String> = Vec::new();
        let mut len = 0;
        if chunks.last().is_some_and(|c| c == " ") {
            chunks.pop();
        }
        while let Some(chunk) = chunks.last() {
            let l = chars(chunk);
            if len + l <= width {
                len += l;
                line.push(chunks.pop().unwrap());
            } else {
                break;
            }
        }
        if let Some(chunk) = chunks.last().filter(|c| chars(c) > width) {
            let space_left = if width < 1 { 1 } else { width.saturating_sub(len) };
            let cs: Vec<char> = chunk.chars().collect();
            // 截断处之前有连字符时在连字符之后断开（连字符前须有非连字符的字符）。
            let mut end = space_left.min(cs.len());
            if let Some(h) = cs[..end].iter().rposition(|c| *c == '-') {
                if h > 0 && cs[..h].iter().any(|c| *c != '-') {
                    end = h + 1;
                }
            }
            let head: String = cs[..end].iter().collect();
            let tail: String = cs[end..].iter().collect();
            chunks.pop();
            if !tail.is_empty() {
                chunks.push(tail);
            }
            if !head.is_empty() {
                line.push(head);
            }
        }
        if line.last().is_some_and(|c| c == " ") {
            line.pop();
        }
        if !line.is_empty() {
            lines.push(line.concat());
        }
    }
    lines
}

/// 能否解析为整数（十进制，允许正负号、首尾空白和数字间单个下划线）。
fn py_int(text: &str) -> bool {
    let t = text.trim();
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    !t.is_empty() && !t.starts_with('_') && !t.ends_with('_') && !t.contains("__") && t.chars().all(|c| py_decimal(c).is_some() || c == '_')
}

/// Unicode 15.0 各组十进制数字（Nd）的“0”所在码位，每组 0–9 连续。
const ND_ZEROS: [u32; 68] = [
    0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66, 0xde6, 0xe50, 0xed0, 0xf20, 0x1040,
    0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0,
    0xaa50, 0xabf0, 0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650, 0x116c0,
    0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60, 0x16ac0, 0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec,
    0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e950, 0x1fbf0,
];

/// 属于数字、却不是十进制数字的字符（上下标、带圈数字等；不能换算成整数）。
const DIGIT_ONLY: [(u32, u32); 20] = [
    (0xb2, 0xb3), (0xb9, 0xb9), (0x1369, 0x1371), (0x19da, 0x19da), (0x2070, 0x2070), (0x2074, 0x2079), (0x2080, 0x2089),
    (0x2460, 0x2468), (0x2474, 0x247c), (0x2488, 0x2490), (0x24ea, 0x24ea), (0x24f5, 0x24fd), (0x24ff, 0x24ff), (0x2776, 0x277e),
    (0x2780, 0x2788), (0x278a, 0x2792), (0x10a40, 0x10a43), (0x10e60, 0x10e68), (0x11052, 0x1105a), (0x1f100, 0x1f10a),
];

/// unicodedata.decimal：十进制数字的值。
pub fn py_decimal(c: char) -> Option<u32> {
    let code = c as u32;
    ND_ZEROS.iter().find(|z| code >= **z && code < **z + 10).map(|z| code - z)
}

/// 整串非空且每个字符都是数字（含上下标、带圈数字）。
pub fn py_isdigit(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| py_decimal(c).is_some() || DIGIT_ONLY.iter().any(|(a, b)| (*a..=*b).contains(&(c as u32))))
}

/// 整数取值（十进制，允许正负号、首尾空白、数字间单个下划线与任意 Unicode 十进制数字）；
/// 不能解析或超出 i64 时为 None。
pub fn py_int_value(text: &str) -> Option<i64> {
    let t = text.trim();
    let (negative, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if t.is_empty() || t.starts_with('_') || t.ends_with('_') || t.contains("__") {
        return None;
    }
    let mut value: i64 = 0;
    for c in t.chars().filter(|c| *c != '_') {
        let d = py_decimal(c)? as i64;
        value = value.checked_mul(10)?.checked_add(if negative { -d } else { d })?;
    }
    Some(value)
}

fn is_negative_number(text: &str) -> bool {
    let body = &text[1..];
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(body) || body.split_once('.').is_some_and(|(a, b)| (a.is_empty() || digits(a)) && digits(b))
}

/// 把用法文字切成片段，规则等同于正则`\(.*?\)+(?=\s|$)|\[.*?\]+(?=\s|$)|\S+`。
fn usage_parts(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut p = 0;
    while p < cs.len() {
        if cs[p].is_whitespace() {
            p += 1;
            continue;
        }
        let close = match cs[p] {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        let mut end = None;
        if let Some(close) = close {
            let mut j = p + 1;
            while j < cs.len() {
                if cs[j] == close {
                    let mut k = j;
                    while k < cs.len() && cs[k] == close {
                        k += 1;
                    }
                    if k == cs.len() || cs[k].is_whitespace() {
                        end = Some(k);
                        break;
                    }
                    j = k;
                } else {
                    j += 1;
                }
            }
        }
        let end = end.unwrap_or_else(|| {
            let mut k = p;
            while k < cs.len() && !cs[k].is_whitespace() {
                k += 1;
            }
            k
        });
        out.push(cs[p..end].iter().collect());
        p = end;
    }
    out
}

impl Parser {
    fn usage_text(&self) -> String {
        let prefix = "usage: ";
        let prog = self.prog;
        let mut opts: Vec<String> = Vec::new();
        let mut last_group = 0u8;
        for a in self.args.iter().filter(|a| !a.is_positional()) {
            let first = a.flags[0];
            let part = if a.takes_value { format!("{first} {}", a.format_args()) } else { first.to_string() };
            if a.group != 0 && a.group == last_group {
                // 互斥组的成员合进同一对方括号，以 “ | ” 分隔。
                let prev = opts.pop().unwrap_or_default();
                opts.push(format!("{} | {part}]", prev.trim_end_matches(']')));
            } else if a.required {
                opts.push(part);
            } else {
                opts.push(format!("[{part}]"));
            }
            last_group = a.group;
        }
        let opt_parts: Vec<String> = std::iter::once("[-h]".to_string()).chain(opts).collect();
        let pos_parts: Vec<String> = self.args.iter().filter(|a| a.is_positional()).map(Arg::format_args).collect();
        // 折行前把用法文字重新切成片段：方括号与圆括号整体算一段，其余按空白切开
        // （必填选项 `--base-url BASE_URL` 与 `term [term ...]` 因此可以在中间折行）。
        let opt_parts = usage_parts(&opt_parts.join(" "));
        let pos_parts = usage_parts(&pos_parts.join(" "));
        let usage = std::iter::once(prog.to_string()).chain(opt_parts.iter().cloned()).chain(pos_parts.iter().cloned()).collect::<Vec<_>>().join(" ");
        let text_width = width();
        if chars(prefix) + chars(&usage) <= text_width {
            return usage;
        }
        let get_lines = |parts: &[String], indent: &str, with_prefix: bool| -> Vec<String> {
            let mut lines = Vec::new();
            let mut line: Vec<&str> = Vec::new();
            let indent_length = chars(indent);
            let mut line_len = if with_prefix { chars(prefix) - 1 } else { indent_length - 1 };
            for part in parts {
                if line_len + 1 + chars(part) > text_width && !line.is_empty() {
                    lines.push(format!("{indent}{}", line.join(" ")));
                    line.clear();
                    line_len = indent_length - 1;
                }
                line.push(part);
                line_len += chars(part) + 1;
            }
            if !line.is_empty() {
                lines.push(format!("{indent}{}", line.join(" ")));
            }
            if with_prefix && !lines.is_empty() {
                lines[0] = lines[0].chars().skip(indent_length).collect();
            }
            lines
        };
        let lines = if (chars(prefix) + chars(prog)) as f64 <= 0.75 * text_width as f64 {
            let indent = " ".repeat(chars(prefix) + chars(prog) + 1);
            let first: Vec<String> = std::iter::once(prog.to_string()).chain(opt_parts.iter().cloned()).collect();
            let mut lines = get_lines(&first, &indent, true);
            lines.extend(get_lines(&pos_parts, &indent, false));
            lines
        } else {
            let indent = " ".repeat(chars(prefix));
            let all: Vec<String> = opt_parts.iter().chain(pos_parts.iter()).cloned().collect();
            let mut lines = get_lines(&all, &indent, false);
            if lines.len() > 1 {
                lines = get_lines(&opt_parts, &indent, false);
                lines.extend(get_lines(&pos_parts, &indent, false));
            }
            std::iter::once(prog.to_string()).chain(lines).collect()
        };
        lines.join("\n")
    }

    pub fn usage(&self) -> String {
        format!("usage: {}", self.usage_text())
    }

    pub fn help(&self) -> String {
        let total = width();
        // (缩进, 写法, 说明)：先位置参数（子命令的各项缩进 4），再选项。
        let mut positional: Vec<(usize, String, String)> = Vec::new();
        for arg in self.args.iter().filter(|a| a.is_positional()) {
            positional.push((2, arg.invocation(), arg.help.to_string()));
            if arg.subcommand {
                for (name, help) in arg.choices.iter().zip(arg.subhelp.iter()) {
                    positional.push((4, name.to_string(), help.to_string()));
                }
            }
        }
        let mut options: Vec<(usize, String, String)> = vec![(2, "-h, --help".into(), "show this help message and exit".into())];
        for arg in self.args.iter().filter(|a| !a.is_positional()) {
            options.push((2, arg.invocation(), arg.help.to_string()));
        }
        // 子命令各项按外层缩进（2）计算宽度，排版时却缩进 4，所以较长的子命令名会折到下一行。
        let max_len = positional.iter().chain(options.iter()).map(|(i, inv, _)| (*i).min(2) + chars(inv)).max().unwrap_or(0);
        let help_position = (max_len + 2).min(24.min(total.saturating_sub(20).max(4)));
        let help_width = total.saturating_sub(help_position).max(11);
        let render = |rows: &[(usize, String, String)]| -> String {
            let mut out = String::new();
            for (indent, inv, help) in rows {
                let action_width = help_position.saturating_sub(indent + 2);
                let pad = " ".repeat(*indent);
                if help.is_empty() {
                    out += &format!("{pad}{inv}\n");
                    continue;
                }
                let lines = wrap(help, help_width);
                if chars(inv) <= action_width {
                    let fill = " ".repeat(action_width - chars(inv));
                    out += &format!("{pad}{inv}{fill}  {}\n", lines[0]);
                } else {
                    out += &format!("{pad}{inv}\n{}{}\n", " ".repeat(help_position), lines[0]);
                }
                for line in &lines[1..] {
                    out += &format!("{}{line}\n", " ".repeat(help_position));
                }
            }
            out
        };
        let mut out = self.usage() + "\n";
        if !self.description.is_empty() {
            out += &format!("\n{}\n", wrap(self.description, total).join("\n"));
        }
        if !positional.is_empty() {
            out += "\npositional arguments:\n";
            out += &render(&positional);
        }
        out += "\noptions:\n";
        out += &render(&options);
        out
    }

    fn fail(&self, message: &str) -> Exit {
        eprintln!("{}\n{}: error: {message}", self.usage(), self.prog);
        Exit::Code(2)
    }

    /// 'O'：选项写法；'A'：参数。
    /// 本解析器的全部选项写法，按登记顺序（-h/--help 在最前）。
    fn option_strings(&self) -> Vec<(&'static str, Target<'_>)> {
        let mut all: Vec<(&'static str, Target<'_>)> = vec![("-h", Target::Help), ("--help", Target::Help)];
        for arg in self.args.iter().filter(|a| !a.is_positional()) {
            all.extend(arg.flags.iter().map(|f| (*f, Target::Arg(arg))));
        }
        all
    }

    fn exact(&self, name: &str) -> Option<Target<'_>> {
        self.option_strings().into_iter().find(|(f, _)| *f == name).map(|(_, t)| t)
    }

    /// 选项匹配：长选项按前缀匹配，短选项可紧跟取值。
    fn option_tuples(&self, word: &str) -> Vec<Opt<'_>> {
        let mut result = Vec::new();
        if word[1..].starts_with('-') {
            let (prefix, explicit) = match word.split_once('=') {
                Some((p, v)) => (p, Some(v.to_string())),
                None => (word, None),
            };
            for (flag, target) in self.option_strings() {
                if flag.starts_with(prefix) {
                    let sep = explicit.as_ref().map(|_| "=".to_string());
                    result.push(Opt { target, flag: flag.to_string(), sep, explicit: explicit.clone() });
                }
            }
        } else {
            let split = word.char_indices().nth(2).map(|(i, _)| i).unwrap_or(word.len());
            let (short, rest) = word.split_at(split);
            for (flag, target) in self.option_strings() {
                if flag == short {
                    result.push(Opt { target, flag: flag.to_string(), sep: Some(String::new()), explicit: Some(rest.to_string()) });
                } else if flag.starts_with(word) {
                    result.push(Opt { target, flag: flag.to_string(), sep: None, explicit: None });
                }
            }
        }
        result
    }

    /// 判断一个参数是不是选项：None 表示位置参数；目标为 Unknown 表示未知选项。
    fn parse_optional(&self, word: &str) -> Result<Option<Opt<'_>>, Exit> {
        if !word.starts_with('-') {
            return Ok(None);
        }
        if let Some(target) = self.exact(word) {
            return Ok(Some(Opt { target, flag: word.to_string(), sep: None, explicit: None }));
        }
        if word.chars().count() == 1 {
            return Ok(None);
        }
        if let Some((name, value)) = word.split_once('=') {
            if let Some(target) = self.exact(name) {
                return Ok(Some(Opt { target, flag: name.to_string(), sep: Some("=".into()), explicit: Some(value.to_string()) }));
            }
        }
        let mut tuples = self.option_tuples(word);
        if tuples.len() > 1 {
            let options: Vec<&str> = tuples.iter().map(|t| t.flag.as_str()).collect();
            return Err(self.fail(&format!("ambiguous option: {word} could match {}", options.join(", "))));
        }
        if let Some(only) = tuples.pop() {
            return Ok(Some(only));
        }
        if is_negative_number(word) || word.contains(' ') {
            return Ok(None);
        }
        Ok(Some(Opt { target: Target::Unknown, flag: word.to_string(), sep: None, explicit: None }))
    }

    /// 给尽量多的位置参数分配个数。
    fn match_partial(actions: &[&Arg], pattern: &[char]) -> Vec<usize> {
        fn attempt(actions: &[&Arg], pattern: &[char], p: usize) -> Option<Vec<usize>> {
            let Some(first) = actions.first() else { return Some(vec![]) };
            let run = pattern[p..].iter().take_while(|c| **c == 'A').count();
            let candidates: Vec<usize> = match first.nargs() {
                Nargs::One => if run >= 1 { vec![1] } else { vec![] },
                Nargs::Optional => if run >= 1 { vec![1, 0] } else { vec![0] },
                Nargs::ZeroOrMore => (0..=run).rev().collect(),
                Nargs::OneOrMore => (1..=run).rev().collect(),
                // 子命令名之后的参数仍由本解析器检查（调用方不再嵌套解析时，多余参数照样报错）。
                Nargs::Parser => if run >= 1 { vec![1] } else { vec![] },
                // REMAINDER 收下其后的全部参数，选项和 `--` 也不例外。
                Nargs::Remainder => vec![pattern.len() - p],
            };
            for n in candidates {
                if let Some(mut tail) = attempt(&actions[1..], pattern, p + n) {
                    tail.insert(0, n);
                    return Some(tail);
                }
            }
            None
        }
        for i in (1..=actions.len()).rev() {
            if let Some(mut counts) = attempt(&actions[..i], pattern, 0) {
                let end: usize = counts.iter().sum();
                if end < pattern.len() && pattern[end] == 'O' {
                    while counts.last() == Some(&0) {
                        counts.pop();
                    }
                }
                return counts;
            }
        }
        vec![]
    }

    fn check_choice(&self, arg: &Arg, value: &str) -> Result<(), Exit> {
        if arg.choices.is_empty() || arg.choices.contains(&value) {
            return Ok(());
        }
        let name = self.action_name(arg);
        // 可选值带引号。
        let choices = arg.choices.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
        Err(self.fail(&format!("argument {name}: invalid choice: '{value}' (choose from {choices})")))
    }

    /// 解析参数；需要退出时返回 Err(Exit)，调用方直接以该码退出。
    pub fn parse(&self, argv: &[OsString]) -> Result<Matches, Exit> {
        let (matches, mut extras) = self.parse_known(argv)?;
        // 上级解析器暂存的无法识别参数（split_subcommand）排在前面，一并报错。
        let deferred = DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut()));
        if !deferred.is_empty() {
            extras.splice(0..0, deferred);
        }
        if !extras.is_empty() {
            return Err(report_unrecognized(&extras));
        }
        Ok(matches)
    }

    /// 多级子命令在子命令名之前出现选项时：先在本级收下这些选项
    /// （-h 立即打印帮助，无法识别的暂存），再把子命令名及其后全部参数交给子命令的解析器，最后由顶层汇总报错。
    /// 要求本级只有 -h 与一个子命令位置参数（hb 的多级命令都是如此）。
    /// 返回 Ok(i)：args[i] 是有效的子命令名，之前无法识别的参数已暂存，由之后的 `parse` 汇总报错（调用方必须
    /// 再经 `parse` 解析子命令的参数）；Err：已打印帮助或报错。
    pub fn split_subcommand(&self, args: &[OsString]) -> Result<usize, Exit> {
        let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let mut i = 0;
        while i < words.len() && words[i] != "--" && self.parse_optional(&words[i])?.is_some() {
            i += 1;
        }
        let prefix = &args[..i];
        let Some(word) = words.get(i) else {
            return self.parse(args).and(Err(Exit::Code(2)));
        };
        let choices = self.args.iter().find(|a| a.subcommand).map(|a| a.choices).unwrap_or(&[]);
        if word == "--" {
            // “--” 连同其后的参数交给子命令位置参数，“--” 本身成了子命令名。
            if i + 1 == words.len() {
                return self.parse(args).and(Err(Exit::Code(2)));
            }
            let mut probe = prefix.to_vec();
            probe.extend([OsString::from("--"), OsString::from("--")]);
            return self.parse(&probe).and(Err(Exit::Code(2)));
        }
        let mut probe = prefix.to_vec();
        probe.push(args[i].clone());
        if !choices.contains(&word.as_str()) {
            return self.parse(&probe).and(Err(Exit::Code(2)));
        }
        let (_, extras) = self.parse_known(&probe)?;
        DEFERRED.with(|d| d.borrow_mut().extend(extras));
        Ok(i)
    }

    /// parse_known_args：无法识别的参数交给调用方（多级子命令时由最外层汇总报错）。
    pub fn parse_known(&self, argv: &[OsString]) -> Result<(Matches, Vec<String>), Exit> {
        let raw: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        // 第一个 “--” 之后全部是参数；它本身不交给任何参数。
        let mut words: Vec<String> = Vec::new();
        let mut pattern: Vec<char> = Vec::new();
        let mut options: Vec<Option<Opt<'_>>> = Vec::new();
        let mut after_dashes = false;
        // “--” 本身不交给任何参数，但 REMAINDER 会原样收下它。
        let remainder = self.args.iter().any(|a| a.nargs() == Nargs::Remainder);
        for word in &raw {
            if !after_dashes && word == "--" {
                after_dashes = true;
                if remainder {
                    pattern.push('-');
                    options.push(None);
                    words.push(word.clone());
                }
                continue;
            }
            let parsed = if after_dashes { None } else { self.parse_optional(word)? };
            pattern.push(if parsed.is_some() { 'O' } else { 'A' });
            options.push(parsed);
            words.push(word.clone());
        }
        let mut matches = Matches::default();
        let mut seen: Vec<&'static str> = Vec::new();
        let mut positionals: Vec<&Arg> = self.args.iter().filter(|a| a.is_positional()).collect();
        let mut extras: Vec<String> = Vec::new();

        let mut consume_positionals = |start: usize, matches: &mut Matches, seen: &mut Vec<&'static str>| -> Result<usize, Exit> {
            let counts = Self::match_partial(&positionals, &pattern[start..]);
            let mut index = start;
            for (arg, n) in positionals.iter().zip(counts.iter()) {
                let values: Vec<String> = words[index..index + n].to_vec();
                index += n;
                seen.push(arg.dest);
                match arg.nargs() {
                    Nargs::Parser => {
                        self.check_choice(arg, &values[0])?;
                        matches.values.insert(arg.dest, values[0].clone());
                    }
                    Nargs::One | Nargs::Optional => {
                        if let Some(v) = values.first() {
                            self.check_choice(arg, v)?;
                            matches.values.insert(arg.dest, v.clone());
                        }
                    }
                    Nargs::Remainder => {
                        matches.lists.insert(arg.dest, values);
                    }
                    Nargs::ZeroOrMore | Nargs::OneOrMore => {
                        for v in &values {
                            self.check_choice(arg, v)?;
                        }
                        matches.lists.insert(arg.dest, values);
                    }
                }
            }
            let used = counts.len();
            positionals.drain(..used);
            Ok(index)
        };

        let option_at: Vec<usize> = pattern.iter().enumerate().filter(|(_, c)| **c == 'O').map(|(i, _)| i).collect();
        let max_option = option_at.last().copied();
        let mut start = 0usize;
        while max_option.is_some_and(|m| start <= m) {
            let next = option_at.iter().copied().find(|i| *i >= start).unwrap();
            if start != next {
                let end = consume_positionals(start, &mut matches, &mut seen)?;
                if end > start {
                    start = end;
                    continue;
                }
                start = end;
            }
            if pattern.get(start) != Some(&'O') {
                extras.extend(words[start..next].iter().cloned());
                start = next;
            }
            // 选项：-xyz 可拆成多个短选项，最后一个可带取值。
            let Opt { mut target, mut flag, mut sep, mut explicit } = options[start].clone().expect("选项");
            let mut actions: Vec<(Target<'_>, Option<Vec<String>>)> = Vec::new();
            loop {
                let arg = match target {
                    Target::Unknown => {
                        extras.push(words[start].clone());
                        start += 1;
                        break;
                    }
                    Target::Help => None,
                    Target::Arg(arg) => Some(arg),
                };
                let name = arg.map(|a| self.action_name(a)).unwrap_or_else(|| "-h/--help".into());
                let takes = arg.is_some_and(|a| a.takes_value);
                if let Some(value) = explicit.take() {
                    let short = !flag[1..].starts_with('-');
                    if !takes && short && !value.is_empty() {
                        if sep.as_deref().is_some_and(|s| !s.is_empty()) || value.starts_with('-') {
                            return Err(self.fail(&format!("argument {name}: ignored explicit argument {}", py_repr(&value))));
                        }
                        actions.push((target, None));
                        let first = value.chars().next().unwrap();
                        let next = format!("-{first}");
                        let rest = &value[first.len_utf8()..];
                        match self.exact(&next) {
                            Some(t) => {
                                target = t;
                                flag = next;
                                if rest.is_empty() {
                                    sep = None;
                                    explicit = None;
                                } else if let Some(v) = rest.strip_prefix('=') {
                                    sep = Some("=".into());
                                    explicit = Some(v.to_string());
                                } else {
                                    sep = Some(String::new());
                                    explicit = Some(rest.to_string());
                                }
                                continue;
                            }
                            None => {
                                extras.push(format!("-{value}"));
                                start += 1;
                                break;
                            }
                        }
                    } else if takes {
                        actions.push((target, Some(vec![value])));
                        start += 1;
                        break;
                    } else {
                        return Err(self.fail(&format!("argument {name}: ignored explicit argument {}", py_repr(&value))));
                    }
                }
                let Some(arg) = arg.filter(|a| a.takes_value) else {
                    actions.push((target, None));
                    start += 1;
                    break;
                };
                let run = pattern[start + 1..].iter().take_while(|c| **c == 'A').count();
                let n = match arg.many {
                    0 if run == 0 => return Err(self.fail(&format!("argument {name}: expected one argument"))),
                    0 => 1,
                    2 if run == 0 => return Err(self.fail(&format!("argument {name}: expected at least one argument"))),
                    _ => run,
                };
                actions.push((target, Some(words[start + 1..start + 1 + n].to_vec())));
                start += 1 + n;
                break;
            }
            for (target, values) in actions {
                let Target::Arg(arg) = target else {
                    if matches!(target, Target::Help) {
                        print!("{}", self.help());
                        return Err(Exit::Code(0));
                    }
                    continue;
                };
                if arg.group != 0 {
                    if let Some(other) = self.args.iter().find(|o| o.group == arg.group && o.dest != arg.dest && seen.contains(&o.dest)) {
                        return Err(self.fail(&format!("argument {}: not allowed with argument {}", self.action_name(arg), self.action_name(other))));
                    }
                }
                seen.push(arg.dest);
                match values {
                    None => {
                        matches.flags.insert(arg.dest, true);
                    }
                    Some(values) => {
                        for v in &values {
                            if arg.int && !py_int(v) {
                                let shown = crate::pyos::py_repr(&serde_json::Value::String(v.clone()));
                                return Err(self.fail(&format!("argument {}: invalid int value: {shown}", self.action_name(arg))));
                            }
                            self.check_choice(arg, v)?;
                        }
                        if arg.append {
                            matches.lists.entry(arg.dest).or_default().extend(values);
                        } else if arg.many == 0 {
                            matches.values.insert(arg.dest, values.into_iter().next().unwrap_or_default());
                        } else {
                            matches.lists.insert(arg.dest, values);
                        }
                    }
                }
            }
        }
        let stop = consume_positionals(start, &mut matches, &mut seen)?;
        extras.extend(words[stop..].iter().cloned());
        let missing: Vec<String> = self
            .args
            .iter()
            .filter(|a| {
                // 可省略的子命令不算缺少参数；没有默认值的 `*` 位置参数视为必填。
                let needed = if a.is_positional() {
                    matches!(a.nargs(), Nargs::One | Nargs::OneOrMore | Nargs::ZeroOrMore) || (a.nargs() == Nargs::Parser && a.required)
                } else {
                    a.required
                };
                needed && !seen.contains(&a.dest)
            })
            .map(|a| self.action_name(a))
            .collect();
        if !missing.is_empty() {
            return Err(self.fail(&format!("the following arguments are required: {}", missing.join(", "))));
        }
        // 没有位置参数可以吸收 “--” 时，把它当作无法识别的参数。
        if after_dashes && !self.args.iter().any(Arg::is_positional) {
            extras.insert(0, "--".into());
        }
        Ok((matches, extras))
    }

    /// 报错里的参数名：选项用 “/” 连接的写法，位置参数用 metavar，没有时用 dest。
    fn action_name(&self, arg: &Arg) -> String {
        if !arg.is_positional() {
            return arg.flags.join("/");
        }
        arg.metavar.unwrap_or(arg.dest).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parser() -> Parser {
        Parser {
            prog: "hb role set",
            description: "",
            args: vec![
                Arg::positional("device", ""),
                Arg::positional("roles", "").zero_or_more(),
                Arg::option(&["--form"], "form", "").choices(&["pc", "vps", "container"]),
            ],
        }
    }

    #[test]
    fn chunks_like_argparse() {
        let m = parser().parse(&os(&["d", "--form", "pc", "a", "b"])).ok().unwrap();
        assert_eq!(m.value("device"), Some("d"));
        assert_eq!(m.values("roles"), vec!["a", "b"]);
        let m = parser().parse(&os(&["--form", "pc", "d", "a"])).ok().unwrap();
        assert_eq!(m.values("roles"), vec!["a"]);
    }

    #[test]
    fn plus_option() {
        let p = Parser {
            prog: "x",
            description: "",
            args: vec![Arg::positional("device", ""), Arg::option(&["--add"], "add", "").one_or_more().metavar("角色"), Arg::flag(&["--json"], "json", "")],
        };
        let m = p.parse(&os(&["d", "--add", "a", "b", "--json"])).ok().unwrap();
        assert_eq!(m.values("add"), vec!["a", "b"]);
        assert!(m.flag("json"));
        assert_eq!(p.usage(), "usage: x [-h] [--add 角色 [角色 ...]] [--json] device");
    }
}
