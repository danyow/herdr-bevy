// 移植自 PyYAML 6.0.4 的 reader.py、scanner.py、parser.py、composer.py、resolver.py、constructor.py（https://github.com/yaml/pyyaml），用 Rust 改写。
// MIT，Copyright (c) 2017-2021 Ingy döt Net，Copyright (c) 2006-2016 Kirill Simonov。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! YAML 1.1 读取，沿用 PyYAML 6.0 `safe_load` 的结构（Reader、Scanner、Parser、Composer、Resolver 与 SafeConstructor），
//! 用于读 Clash 配置、订阅与规则名单。
//!
//! 为什么不用现成的 YAML crate：saphyr、yaml-rust2 等按 YAML 1.2 解析，与 PyYAML（YAML 1.1）在合法性上有出入
//! （例如流式集合里普通标量中的 `?`、行内制表符，PyYAML 报错而它们照常读入），报错文字也不同。
//! 沿用 PyYAML 的结构后，读入结果与错误说明（含行列与片段）都和它一致，与写出部分（yaml_dump.rs）也对得上。
//!
//! 值模型是 serde_json::Value，PyYAML 能读出、但这里无法表示的结果返回 `Error::Unsupported`（调用方报错）：
//! 非字符串的键、时间戳、二进制、集合、有序映射、无穷大与 NaN、超出 64 位的整数、递归引用；
//! 以及取值与显式标签不符的写法（如 `!!int abc`）。
//! 锚点与别名（或合并键）让多处共用同一个映射或序列时，PyYAML 读成同一个对象，就地修改会影响所有引用处、
//! safe_dump 会写出 `&id001`；`load`/`load_bytes` 对此报 Unsupported，只读用途（摘要、比较）用 `load_shared`。

use regex::Regex;
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

/// 读入失败。
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// YAML 无效，内容是带行列与片段的说明。
    Yaml(String),
    /// YAML 有效，但结果超出本程序的值模型。
    Unsupported(String),
}

impl Error {
    pub fn text(&self) -> &str {
        match self {
            Error::Yaml(s) | Error::Unsupported(s) => s,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text())
    }
}

/// 解析文本；多处共用同一个映射或序列时报 Unsupported。
pub fn load(text: &str) -> Result<Value, Error> {
    let buf = reader_str(text)?;
    run(&buf, "<unicode string>", false)
}

/// 解析文本，允许多处共用同一个映射或序列（只读用途：摘要、比较、取字段）。
pub fn load_shared(text: &str) -> Result<Value, Error> {
    let buf = reader_str(text)?;
    run(&buf, "<unicode string>", true)
}

/// 解析字节：按 BOM 选 UTF-16 或 UTF-8 解码。
pub fn load_bytes(data: &[u8]) -> Result<Value, Error> {
    let buf = reader_bytes(data)?;
    run(&buf, "<byte string>", false)
}

fn run(buf: &[char], name: &str, allow_shared: bool) -> Result<Value, Error> {
    let mut loader = Loader::new(buf);
    let result = loader.single_data(allow_shared);
    match result {
        Ok(v) => Ok(v),
        Err(Fail::Marked(e)) => Err(Error::Yaml(e.render(buf, name))),
        Err(Fail::Unsupported(s)) => Err(Error::Unsupported(s)),
    }
}

// ---- Reader ----

fn printable(c: char) -> bool {
    let n = c as u32;
    matches!(n, 0x09 | 0x0a | 0x0d | 0x20..=0x7e | 0x85 | 0xa0..=0xd7ff | 0xe000..=0xfffd | 0x10000..=0x10ffff)
}

fn reader_error_unicode(chars: &[char], name: &str) -> Result<(), Error> {
    if let Some((pos, c)) = chars.iter().enumerate().find(|(_, c)| !printable(**c)) {
        return Err(Error::Yaml(format!(
            "unacceptable character #x{:04x}: special characters are not allowed\n  in \"{name}\", position {pos}",
            *c as u32
        )));
    }
    Ok(())
}

fn reader_str(text: &str) -> Result<Vec<char>, Error> {
    let mut buf: Vec<char> = text.chars().collect();
    reader_error_unicode(&buf, "<unicode string>")?;
    buf.push('\0');
    Ok(buf)
}

/// 解码错误，按 “unacceptable character” 的格式说明。
fn decode_error(_encoding: &str, byte: u8, reason: &str, position: usize) -> Error {
    Error::Yaml(format!("unacceptable character #x{byte:04x}: {reason}\n  in \"<byte string>\", position {position}"))
}

fn reader_bytes(data: &[u8]) -> Result<Vec<char>, Error> {
    let mut buf: Vec<char> = if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        let le = data[0] == 0xff;
        let encoding = if le { "utf-16-le" } else { "utf-16-be" };
        let units: Vec<u16> = data.chunks(2).filter(|c| c.len() == 2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xd800..0xdc00).contains(&u) {
                match units.get(i + 1) {
                    Some(&l) if (0xdc00..0xe000).contains(&l) => {
                        out.push(char::from_u32(0x10000 + (((u as u32) - 0xd800) << 10) + ((l as u32) - 0xdc00)).unwrap_or('\u{fffd}'));
                        i += 2;
                        continue;
                    }
                    Some(_) => return Err(decode_error(encoding, data[i * 2], "illegal UTF-16 surrogate", i * 2)),
                    None if data.len() % 2 == 1 => return Err(decode_error(encoding, data[i * 2], "unexpected end of data", i * 2)),
                    None => return Err(decode_error(encoding, data[i * 2], "unexpected end of data", i * 2)),
                }
            }
            if (0xdc00..0xe000).contains(&u) {
                return Err(decode_error(encoding, data[i * 2], "illegal encoding", i * 2));
            }
            out.push(char::from_u32(u as u32).unwrap_or('\u{fffd}'));
            i += 1;
        }
        if data.len() % 2 == 1 {
            return Err(decode_error(encoding, data[data.len() - 1], "truncated data", data.len() - 1));
        }
        out
    } else {
        match std::str::from_utf8(data) {
            Ok(s) => s.chars().collect(),
            Err(e) => {
                let start = e.valid_up_to();
                let byte = data[start];
                let reason = match e.error_len() {
                    None => "unexpected end of data",
                    Some(_) if matches!(byte, 0x80..=0xc1 | 0xf5..=0xff) => "invalid start byte",
                    Some(_) => "invalid continuation byte",
                };
                return Err(decode_error("utf-8", byte, reason, start));
            }
        }
    };
    reader_error_unicode(&buf, "<byte string>")?;
    buf.push('\0');
    Ok(buf)
}

/// 不是 UTF-8 时的说明。
pub(crate) fn utf8_error_text(data: &[u8]) -> String {
    let Err(e) = std::str::from_utf8(data) else { return String::new() };
    let start = e.valid_up_to();
    let byte = data[start];
    let (end, reason) = match e.error_len() {
        None => (data.len(), "unexpected end of data"),
        Some(_) if matches!(byte, 0x80..=0xc1 | 0xf5..=0xff) => (start + 1, "invalid start byte"),
        Some(n) => (start + n, "invalid continuation byte"),
    };
    if end == start + 1 {
        format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {start}: {reason}")
    } else {
        format!("'utf-8' codec can't decode bytes in position {start}-{}: {reason}", end - 1)
    }
}

// ---- 错误 ----

#[derive(Clone, Copy, Debug)]
struct Mark {
    index: usize,
    line: usize,
    column: usize,
}

#[derive(Debug)]
struct Marked {
    context: Option<String>,
    context_mark: Option<Mark>,
    problem: Option<String>,
    problem_mark: Option<Mark>,
}

enum Fail {
    Marked(Marked),
    Unsupported(String),
}

type R<T> = Result<T, Fail>;

fn marked(context: Option<&str>, context_mark: Option<Mark>, problem: String, problem_mark: Mark) -> Fail {
    Fail::Marked(Marked { context: context.map(str::to_string), context_mark, problem: Some(problem), problem_mark: Some(problem_mark) })
}

fn unsupported<T>(msg: String) -> R<T> {
    Err(Fail::Unsupported(msg))
}

const BREAKZ: &str = "\0\r\n\u{85}\u{2028}\u{2029}";
const BLANKZ: &str = "\0 \t\r\n\u{85}\u{2028}\u{2029}";
const BREAKS: &str = "\r\n\u{85}\u{2028}\u{2029}";

fn mark_str(mark: &Mark, buf: &[char], name: &str) -> String {
    // Mark.get_snippet(indent=4, max_length=75)
    let pointer = mark.index;
    let mut head = "";
    let mut start = pointer;
    while start > 0 && !BREAKZ.contains(buf[start - 1]) {
        start -= 1;
        if pointer - start > 36 {
            head = " ... ";
            start += 5;
            break;
        }
    }
    let mut tail = "";
    let mut end = pointer;
    while end < buf.len() && !BREAKZ.contains(buf[end]) {
        end += 1;
        if end - pointer > 36 {
            tail = " ... ";
            end -= 5;
            break;
        }
    }
    let snippet: String = buf[start..end].iter().collect();
    let caret = " ".repeat(4 + pointer - start + head.len());
    format!("  in \"{name}\", line {}, column {}:\n    {head}{snippet}{tail}\n{caret}^", mark.line + 1, mark.column + 1)
}

impl Marked {
    fn render(&self, buf: &[char], name: &str) -> String {
        let mut lines = Vec::new();
        if let Some(c) = &self.context {
            lines.push(c.clone());
        }
        if let Some(cm) = &self.context_mark {
            let differ = match (&self.problem, &self.problem_mark) {
                (Some(_), Some(pm)) => cm.line != pm.line || cm.column != pm.column,
                _ => true,
            };
            if differ {
                lines.push(mark_str(cm, buf, name));
            }
        }
        if let Some(p) = &self.problem {
            lines.push(p.clone());
        }
        if let Some(pm) = &self.problem_mark {
            lines.push(mark_str(pm, buf, name));
        }
        lines.join("\n")
    }
}

/// 说明里带引号的文本（不可打印的字符转义）。
fn repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        let n = c as u32;
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            _ if n < 0x20 || (0x7f..=0xa0).contains(&n) || n == 0xad => out.push_str(&format!("\\x{n:02x}")),
            _ if n < 0x7f => out.push(c),
            _ if !py_printable(n) => {
                if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// str.isprintable 对 U+00A1 以上字符的判断（Cc、Cf、Co、Zs、Zl、Zp 中常见的部分；未分配码位不在此列）。
fn py_printable(n: u32) -> bool {
    !matches!(n,
        0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2 | 0x1680 | 0x180e | 0x2000..=0x200f | 0x2028..=0x202f
        | 0x205f..=0x2064 | 0x2066..=0x206f | 0x3000 | 0xd800..=0xf8ff | 0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd
        | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f | 0xf0000..)
}

fn repr_char(c: char) -> String {
    repr(&c.to_string())
}

// ---- Scanner ----

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Directive(String, Option<DirValue>),
    DocumentStart,
    DocumentEnd,
    StreamStart,
    StreamEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias(String),
    Anchor(String),
    Tag(Option<String>, String),
    Scalar(String, bool),
}

#[derive(Debug, Clone, PartialEq)]
enum DirValue {
    Yaml(String),
    Tag(String, String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Directive,
    DocumentStart,
    DocumentEnd,
    StreamEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias,
    Anchor,
    Tag,
    Scalar,
    Other,
}

impl Tok {
    fn kind(&self) -> Kind {
        match self {
            Tok::Directive(..) => Kind::Directive,
            Tok::DocumentStart => Kind::DocumentStart,
            Tok::DocumentEnd => Kind::DocumentEnd,
            Tok::StreamStart => Kind::Other,
            Tok::StreamEnd => Kind::StreamEnd,
            Tok::BlockSequenceStart => Kind::BlockSequenceStart,
            Tok::BlockMappingStart => Kind::BlockMappingStart,
            Tok::BlockEnd => Kind::BlockEnd,
            Tok::FlowSequenceStart => Kind::FlowSequenceStart,
            Tok::FlowMappingStart => Kind::FlowMappingStart,
            Tok::FlowSequenceEnd => Kind::FlowSequenceEnd,
            Tok::FlowMappingEnd => Kind::FlowMappingEnd,
            Tok::Key => Kind::Key,
            Tok::Value => Kind::Value,
            Tok::BlockEntry => Kind::BlockEntry,
            Tok::FlowEntry => Kind::FlowEntry,
            Tok::Alias(_) => Kind::Alias,
            Tok::Anchor(_) => Kind::Anchor,
            Tok::Tag(..) => Kind::Tag,
            Tok::Scalar(..) => Kind::Scalar,
        }
    }
    fn id(&self) -> &'static str {
        match self {
            Tok::Directive(..) => "<directive>",
            Tok::DocumentStart => "<document start>",
            Tok::DocumentEnd => "<document end>",
            Tok::StreamStart => "<stream start>",
            Tok::StreamEnd => "<stream end>",
            Tok::BlockSequenceStart => "<block sequence start>",
            Tok::BlockMappingStart => "<block mapping start>",
            Tok::BlockEnd => "<block end>",
            Tok::FlowSequenceStart => "[",
            Tok::FlowMappingStart => "{",
            Tok::FlowSequenceEnd => "]",
            Tok::FlowMappingEnd => "}",
            Tok::Key => "?",
            Tok::Value => ":",
            Tok::BlockEntry => "-",
            Tok::FlowEntry => ",",
            Tok::Alias(_) => "<alias>",
            Tok::Anchor(_) => "<anchor>",
            Tok::Tag(..) => "<tag>",
            Tok::Scalar(..) => "<scalar>",
        }
    }
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    start: Mark,
    end: Mark,
}

struct SimpleKey {
    token_number: usize,
    required: bool,
    index: usize,
    line: usize,
    mark: Mark,
    column: usize,
}

struct Scanner<'a> {
    buf: &'a [char],
    p: usize,
    line: usize,
    column: usize,
    done: bool,
    flow_level: usize,
    tokens: VecDeque<Token>,
    tokens_taken: usize,
    indent: i64,
    indents: Vec<i64>,
    allow_simple_key: bool,
    possible: BTreeMap<usize, SimpleKey>,
}

impl<'a> Scanner<'a> {
    fn new(buf: &'a [char]) -> Self {
        let mut s = Scanner {
            buf,
            p: 0,
            line: 0,
            column: 0,
            done: false,
            flow_level: 0,
            tokens: VecDeque::new(),
            tokens_taken: 0,
            indent: -1,
            indents: Vec::new(),
            allow_simple_key: true,
            possible: BTreeMap::new(),
        };
        let mark = s.mark();
        s.tokens.push_back(Token { tok: Tok::StreamStart, start: mark, end: mark });
        s
    }

    // -- Reader --
    fn peek(&self, i: usize) -> char {
        self.buf.get(self.p + i).copied().unwrap_or('\0')
    }
    fn ch(&self) -> char {
        self.peek(0)
    }
    fn prefix(&self, n: usize) -> String {
        let end = (self.p + n).min(self.buf.len());
        self.buf[self.p..end].iter().collect()
    }
    fn forward(&mut self, n: usize) {
        for _ in 0..n {
            let ch = self.buf.get(self.p).copied().unwrap_or('\0');
            self.p += 1;
            if "\n\u{85}\u{2028}\u{2029}".contains(ch) || (ch == '\r' && self.ch() != '\n') {
                self.line += 1;
                self.column = 0;
            } else if ch != '\u{feff}' {
                self.column += 1;
            }
        }
    }
    fn mark(&self) -> Mark {
        Mark { index: self.p, line: self.line, column: self.column }
    }
    fn err<T>(&self, context: Option<&str>, context_mark: Option<Mark>, problem: String) -> R<T> {
        Err(marked(context, context_mark, problem, self.mark()))
    }

    // -- 公开接口 --
    fn check(&mut self, kinds: &[Kind]) -> R<bool> {
        Ok(self.peek_token()?.is_some_and(|t| kinds.contains(&t.tok.kind())))
    }
    fn peek_token(&mut self) -> R<Option<&Token>> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        Ok(self.tokens.front())
    }
    fn get_token(&mut self) -> R<Token> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        self.tokens_taken += 1;
        Ok(self.tokens.pop_front().expect("token"))
    }
    fn need_more_tokens(&mut self) -> R<bool> {
        if self.done {
            return Ok(false);
        }
        if self.tokens.is_empty() {
            return Ok(true);
        }
        self.stale_possible_simple_keys()?;
        Ok(self.next_possible_simple_key() == Some(self.tokens_taken))
    }

    fn fetch_more_tokens(&mut self) -> R<()> {
        self.scan_to_next_token();
        self.stale_possible_simple_keys()?;
        self.unwind_indent(self.column as i64);
        let ch = self.ch();
        let blank1 = BLANKZ.contains(self.peek(1));
        match ch {
            '\0' => return self.fetch_stream_end(),
            '%' if self.column == 0 => return self.fetch_directive(),
            '-' if self.check_document_indicator("---") => return self.fetch_document_indicator(Tok::DocumentStart),
            '.' if self.check_document_indicator("...") => return self.fetch_document_indicator(Tok::DocumentEnd),
            '[' => return self.fetch_flow_collection_start(Tok::FlowSequenceStart),
            '{' => return self.fetch_flow_collection_start(Tok::FlowMappingStart),
            ']' => return self.fetch_flow_collection_end(Tok::FlowSequenceEnd),
            '}' => return self.fetch_flow_collection_end(Tok::FlowMappingEnd),
            ',' => return self.fetch_flow_entry(),
            '-' if blank1 => return self.fetch_block_entry(),
            '?' if self.flow_level > 0 || blank1 => return self.fetch_key(),
            ':' if self.flow_level > 0 || blank1 => return self.fetch_value(),
            '*' => return self.fetch_anchor(true),
            '&' => return self.fetch_anchor(false),
            '!' => return self.fetch_tag(),
            '|' if self.flow_level == 0 => return self.fetch_block_scalar(false),
            '>' if self.flow_level == 0 => return self.fetch_block_scalar(true),
            '\'' => return self.fetch_flow_scalar(false),
            '"' => return self.fetch_flow_scalar(true),
            _ => {}
        }
        if self.check_plain() {
            return self.fetch_plain();
        }
        self.err(Some("while scanning for the next token"), None, format!("found character {} that cannot start any token", repr_char(ch)))
    }

    fn next_possible_simple_key(&self) -> Option<usize> {
        self.possible.values().map(|k| k.token_number).min()
    }

    fn stale_possible_simple_keys(&mut self) -> R<()> {
        let levels: Vec<usize> = self.possible.keys().copied().collect();
        for level in levels {
            let key = &self.possible[&level];
            if key.line != self.line || self.p - key.index > 1024 {
                if key.required {
                    return self.err(Some("while scanning a simple key"), Some(key.mark), "could not find expected ':'".into());
                }
                self.possible.remove(&level);
            }
        }
        Ok(())
    }

    fn save_possible_simple_key(&mut self) -> R<()> {
        let required = self.flow_level == 0 && self.indent == self.column as i64;
        if self.allow_simple_key {
            self.remove_possible_simple_key()?;
            let token_number = self.tokens_taken + self.tokens.len();
            let key = SimpleKey { token_number, required, index: self.p, line: self.line, column: self.column, mark: self.mark() };
            self.possible.insert(self.flow_level, key);
        }
        Ok(())
    }

    fn remove_possible_simple_key(&mut self) -> R<()> {
        if let Some(key) = self.possible.get(&self.flow_level) {
            if key.required {
                return self.err(Some("while scanning a simple key"), Some(key.mark), "could not find expected ':'".into());
            }
            self.possible.remove(&self.flow_level);
        }
        Ok(())
    }

    fn unwind_indent(&mut self, column: i64) {
        if self.flow_level > 0 {
            return;
        }
        while self.indent > column {
            let mark = self.mark();
            self.indent = self.indents.pop().unwrap_or(-1);
            self.tokens.push_back(Token { tok: Tok::BlockEnd, start: mark, end: mark });
        }
    }

    fn add_indent(&mut self, column: i64) -> bool {
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            return true;
        }
        false
    }

    fn push(&mut self, tok: Tok, start: Mark, end: Mark) {
        self.tokens.push_back(Token { tok, start, end });
    }

    fn fetch_stream_end(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.possible.clear();
        let mark = self.mark();
        self.push(Tok::StreamEnd, mark, mark);
        self.done = true;
        Ok(())
    }

    fn fetch_directive(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_directive()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn check_document_indicator(&self, text: &str) -> bool {
        self.column == 0 && self.prefix(3) == text && BLANKZ.contains(self.peek(3))
    }

    fn fetch_document_indicator(&mut self, tok: Tok) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let start = self.mark();
        self.forward(3);
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, tok: Tok) -> R<()> {
        self.save_possible_simple_key()?;
        self.flow_level = self.flow_level.wrapping_add(1);
        self.allow_simple_key = true;
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, tok: Tok) -> R<()> {
        self.remove_possible_simple_key()?;
        // 多余的右括号会让层数回绕，此后仍按流式集合内处理。
        self.flow_level = self.flow_level.wrapping_sub(1);
        self.allow_simple_key = false;
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> R<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(Tok::FlowEntry, start, end);
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> R<()> {
        if self.flow_level == 0 {
            if !self.allow_simple_key {
                return self.err(None, None, "sequence entries are not allowed here".into());
            }
            if self.add_indent(self.column as i64) {
                let mark = self.mark();
                self.push(Tok::BlockSequenceStart, mark, mark);
            }
        }
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(Tok::BlockEntry, start, end);
        Ok(())
    }

    fn fetch_key(&mut self) -> R<()> {
        if self.flow_level == 0 {
            if !self.allow_simple_key {
                return self.err(None, None, "mapping keys are not allowed here".into());
            }
            if self.add_indent(self.column as i64) {
                let mark = self.mark();
                self.push(Tok::BlockMappingStart, mark, mark);
            }
        }
        self.allow_simple_key = self.flow_level == 0;
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(Tok::Key, start, end);
        Ok(())
    }

    fn fetch_value(&mut self) -> R<()> {
        if let Some(key) = self.possible.remove(&self.flow_level) {
            let at = key.token_number - self.tokens_taken;
            self.tokens.insert(at, Token { tok: Tok::Key, start: key.mark, end: key.mark });
            if self.flow_level == 0 && self.add_indent(key.column as i64) {
                self.tokens.insert(at, Token { tok: Tok::BlockMappingStart, start: key.mark, end: key.mark });
            }
            self.allow_simple_key = false;
        } else {
            if self.flow_level == 0 && !self.allow_simple_key {
                return self.err(None, None, "mapping values are not allowed here".into());
            }
            if self.flow_level == 0 && self.add_indent(self.column as i64) {
                let mark = self.mark();
                self.push(Tok::BlockMappingStart, mark, mark);
            }
            self.allow_simple_key = self.flow_level == 0;
            self.remove_possible_simple_key()?;
        }
        let start = self.mark();
        self.forward(1);
        let end = self.mark();
        self.push(Tok::Value, start, end);
        Ok(())
    }

    fn fetch_anchor(&mut self, alias: bool) -> R<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_anchor(alias)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_tag(&mut self) -> R<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_tag()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_block_scalar(&mut self, folded: bool) -> R<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let token = self.scan_block_scalar(folded)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_flow_scalar(&mut self, double: bool) -> R<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_flow_scalar(double)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_plain(&mut self) -> R<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let token = self.scan_plain()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn check_plain(&self) -> bool {
        let ch = self.ch();
        !"\0 \t\r\n\u{85}\u{2028}\u{2029}-?:,[]{}#&*!|>'\"%@`".contains(ch)
            || (!BLANKZ.contains(self.peek(1)) && (ch == '-' || (self.flow_level == 0 && "?:".contains(ch))))
    }

    fn scan_to_next_token(&mut self) {
        if self.p == 0 && self.ch() == '\u{feff}' {
            self.forward(1);
        }
        loop {
            while self.ch() == ' ' {
                self.forward(1);
            }
            if self.ch() == '#' {
                while !BREAKZ.contains(self.ch()) {
                    self.forward(1);
                }
            }
            if !self.scan_line_break().is_empty() {
                if self.flow_level == 0 {
                    self.allow_simple_key = true;
                }
            } else {
                break;
            }
        }
    }

    fn scan_directive(&mut self) -> R<Token> {
        let start = self.mark();
        self.forward(1);
        let name = self.scan_directive_name(start)?;
        let value;
        let end;
        if name == "YAML" {
            value = Some(self.scan_yaml_directive_value(start)?);
            end = self.mark();
        } else if name == "TAG" {
            value = Some(self.scan_tag_directive_value(start)?);
            end = self.mark();
        } else {
            value = None;
            end = self.mark();
            while !BREAKZ.contains(self.ch()) {
                self.forward(1);
            }
        }
        self.scan_directive_ignored_line(start)?;
        Ok(Token { tok: Tok::Directive(name, value), start, end })
    }

    fn word_len(&self) -> usize {
        let mut length = 0;
        loop {
            let ch = self.peek(length);
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                length += 1;
            } else {
                return length;
            }
        }
    }

    fn scan_directive_name(&mut self, start: Mark) -> R<String> {
        let length = self.word_len();
        if length == 0 {
            let ch = self.peek(length);
            return self.err(Some("while scanning a directive"), Some(start), format!("expected alphabetic or numeric character, but found {}", repr_char(ch)));
        }
        let value = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected alphabetic or numeric character, but found {}", repr_char(ch)));
        }
        Ok(value)
    }

    fn scan_yaml_directive_value(&mut self, start: Mark) -> R<DirValue> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let major = self.scan_yaml_directive_number(start)?;
        if self.ch() != '.' {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected a digit or '.', but found {}", repr_char(self.ch())));
        }
        self.forward(1);
        let _minor = self.scan_yaml_directive_number(start)?;
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected a digit or ' ', but found {}", repr_char(self.ch())));
        }
        Ok(DirValue::Yaml(major))
    }

    fn scan_yaml_directive_number(&mut self, start: Mark) -> R<String> {
        let ch = self.ch();
        if !ch.is_ascii_digit() {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected a digit, but found {}", repr_char(ch)));
        }
        let mut length = 0;
        while self.peek(length).is_ascii_digit() {
            length += 1;
        }
        let value = self.prefix(length);
        self.forward(length);
        // int() 之后的值；只用于和 1 比较。
        let trimmed = value.trim_start_matches('0');
        Ok(if trimmed.is_empty() { "0".into() } else { trimmed.to_string() })
    }

    fn scan_tag_directive_value(&mut self, start: Mark) -> R<DirValue> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        let handle = self.scan_tag_handle("directive", start)?;
        if self.ch() != ' ' {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected ' ', but found {}", repr_char(self.ch())));
        }
        while self.ch() == ' ' {
            self.forward(1);
        }
        let prefix = self.scan_tag_uri("directive", start)?;
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected ' ', but found {}", repr_char(self.ch())));
        }
        Ok(DirValue::Tag(handle, prefix))
    }

    fn scan_directive_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        if self.ch() == '#' {
            while !BREAKZ.contains(self.ch()) {
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !BREAKZ.contains(ch) {
            return self.err(Some("while scanning a directive"), Some(start), format!("expected a comment or a line break, but found {}", repr_char(ch)));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_anchor(&mut self, alias: bool) -> R<Token> {
        let start = self.mark();
        let name = if alias { "while scanning an alias" } else { "while scanning an anchor" };
        self.forward(1);
        let length = self.word_len();
        if length == 0 {
            let ch = self.peek(length);
            return self.err(Some(name), Some(start), format!("expected alphabetic or numeric character, but found {}", repr_char(ch)));
        }
        let value = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if !"\0 \t\r\n\u{85}\u{2028}\u{2029}?:,]}%@`".contains(ch) {
            return self.err(Some(name), Some(start), format!("expected alphabetic or numeric character, but found {}", repr_char(ch)));
        }
        let end = self.mark();
        Ok(Token { tok: if alias { Tok::Alias(value) } else { Tok::Anchor(value) }, start, end })
    }

    fn scan_tag(&mut self) -> R<Token> {
        let start = self.mark();
        let mut ch = self.peek(1);
        let handle;
        let suffix;
        if ch == '<' {
            handle = None;
            self.forward(2);
            suffix = self.scan_tag_uri("tag", start)?;
            if self.ch() != '>' {
                return self.err(Some("while parsing a tag"), Some(start), format!("expected '>', but found {}", repr_char(self.ch())));
            }
            self.forward(1);
        } else if BLANKZ.contains(ch) {
            handle = None;
            suffix = "!".to_string();
            self.forward(1);
        } else {
            let mut length = 1;
            let mut use_handle = false;
            while !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
                if ch == '!' {
                    use_handle = true;
                    break;
                }
                length += 1;
                ch = self.peek(length);
            }
            if use_handle {
                handle = Some(self.scan_tag_handle("tag", start)?);
            } else {
                handle = Some("!".to_string());
                self.forward(1);
            }
            suffix = self.scan_tag_uri("tag", start)?;
        }
        let ch = self.ch();
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return self.err(Some("while scanning a tag"), Some(start), format!("expected ' ', but found {}", repr_char(ch)));
        }
        let end = self.mark();
        Ok(Token { tok: Tok::Tag(handle, suffix), start, end })
    }

    fn scan_block_scalar(&mut self, folded: bool) -> R<Token> {
        let mut chunks = String::new();
        let start = self.mark();
        self.forward(1);
        let (chomping, increment) = self.scan_block_scalar_indicators(start)?;
        self.scan_block_scalar_ignored_line(start)?;
        let min_indent = (self.indent + 1).max(1) as usize;
        let mut breaks: Vec<String>;
        let mut end;
        let indent;
        match increment {
            None => {
                let (b, max_indent, e) = self.scan_block_scalar_indentation();
                breaks = b;
                end = e;
                indent = min_indent.max(max_indent);
            }
            Some(inc) => {
                indent = min_indent + inc - 1;
                let (b, e) = self.scan_block_scalar_breaks(indent);
                breaks = b;
                end = e;
            }
        }
        let mut line_break = String::new();
        while self.column == indent && self.ch() != '\0' {
            chunks.extend(breaks.iter().map(String::as_str));
            let leading_non_space = !" \t".contains(self.ch());
            let mut length = 0;
            while !BREAKZ.contains(self.peek(length)) {
                length += 1;
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            line_break = self.scan_line_break();
            let (b, e) = self.scan_block_scalar_breaks(indent);
            breaks = b;
            end = e;
            if self.column == indent && self.ch() != '\0' {
                if folded && line_break == "\n" && leading_non_space && !" \t".contains(self.ch()) {
                    if breaks.is_empty() {
                        chunks.push(' ');
                    }
                } else {
                    chunks.push_str(&line_break);
                }
            } else {
                break;
            }
        }
        if chomping != Some(false) {
            chunks.push_str(&line_break);
        }
        if chomping == Some(true) {
            chunks.extend(breaks.iter().map(String::as_str));
        }
        Ok(Token { tok: Tok::Scalar(chunks, false), start, end })
    }

    fn scan_block_scalar_indicators(&mut self, start: Mark) -> R<(Option<bool>, Option<usize>)> {
        let mut chomping = None;
        let mut increment = None;
        let mut ch = self.ch();
        let zero = "expected indentation indicator in the range 1-9, but found 0";
        if ch == '+' || ch == '-' {
            chomping = Some(ch == '+');
            self.forward(1);
            ch = self.ch();
            if ch.is_ascii_digit() {
                let n = ch as usize - '0' as usize;
                if n == 0 {
                    return self.err(Some("while scanning a block scalar"), Some(start), zero.into());
                }
                increment = Some(n);
                self.forward(1);
            }
        } else if ch.is_ascii_digit() {
            let n = ch as usize - '0' as usize;
            if n == 0 {
                return self.err(Some("while scanning a block scalar"), Some(start), zero.into());
            }
            increment = Some(n);
            self.forward(1);
            ch = self.ch();
            if ch == '+' || ch == '-' {
                chomping = Some(ch == '+');
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !"\0 \r\n\u{85}\u{2028}\u{2029}".contains(ch) {
            return self.err(Some("while scanning a block scalar"), Some(start), format!("expected chomping or indentation indicators, but found {}", repr_char(ch)));
        }
        Ok((chomping, increment))
    }

    fn scan_block_scalar_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.ch() == ' ' {
            self.forward(1);
        }
        if self.ch() == '#' {
            while !BREAKZ.contains(self.ch()) {
                self.forward(1);
            }
        }
        let ch = self.ch();
        if !BREAKZ.contains(ch) {
            return self.err(Some("while scanning a block scalar"), Some(start), format!("expected a comment or a line break, but found {}", repr_char(ch)));
        }
        self.scan_line_break();
        Ok(())
    }

    fn scan_block_scalar_indentation(&mut self) -> (Vec<String>, usize, Mark) {
        let mut chunks = Vec::new();
        let mut max_indent = 0;
        let mut end = self.mark();
        while " \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
            if self.ch() != ' ' {
                chunks.push(self.scan_line_break());
                end = self.mark();
            } else {
                self.forward(1);
                if self.column > max_indent {
                    max_indent = self.column;
                }
            }
        }
        (chunks, max_indent, end)
    }

    fn scan_block_scalar_breaks(&mut self, indent: usize) -> (Vec<String>, Mark) {
        let mut chunks = Vec::new();
        let mut end = self.mark();
        while self.column < indent && self.ch() == ' ' {
            self.forward(1);
        }
        while BREAKS.contains(self.ch()) && self.ch() != '\0' {
            chunks.push(self.scan_line_break());
            end = self.mark();
            while self.column < indent && self.ch() == ' ' {
                self.forward(1);
            }
        }
        (chunks, end)
    }

    fn scan_flow_scalar(&mut self, double: bool) -> R<Token> {
        let mut chunks = String::new();
        let start = self.mark();
        let quote = self.ch();
        self.forward(1);
        self.scan_flow_scalar_non_spaces(double, start, &mut chunks)?;
        while self.ch() != quote {
            self.scan_flow_scalar_spaces(double, start, &mut chunks)?;
            self.scan_flow_scalar_non_spaces(double, start, &mut chunks)?;
        }
        self.forward(1);
        let end = self.mark();
        Ok(Token { tok: Tok::Scalar(chunks, false), start, end })
    }

    fn scan_flow_scalar_non_spaces(&mut self, double: bool, start: Mark, chunks: &mut String) -> R<()> {
        loop {
            let mut length = 0;
            while !"'\"\\\0 \t\r\n\u{85}\u{2028}\u{2029}".contains(self.peek(length)) {
                length += 1;
            }
            if length > 0 {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
            }
            let ch = self.ch();
            if !double && ch == '\'' && self.peek(1) == '\'' {
                chunks.push('\'');
                self.forward(2);
            } else if (double && ch == '\'') || (!double && (ch == '"' || ch == '\\')) {
                chunks.push(ch);
                self.forward(1);
            } else if double && ch == '\\' {
                self.forward(1);
                let ch = self.ch();
                let replacement = match ch {
                    '0' => Some('\0'),
                    'a' => Some('\u{7}'),
                    'b' => Some('\u{8}'),
                    't' | '\t' => Some('\t'),
                    'n' => Some('\n'),
                    'v' => Some('\u{b}'),
                    'f' => Some('\u{c}'),
                    'r' => Some('\r'),
                    'e' => Some('\u{1b}'),
                    ' ' => Some(' '),
                    '"' => Some('"'),
                    '\\' => Some('\\'),
                    '/' => Some('/'),
                    'N' => Some('\u{85}'),
                    '_' => Some('\u{a0}'),
                    'L' => Some('\u{2028}'),
                    'P' => Some('\u{2029}'),
                    _ => None,
                };
                if let Some(r) = replacement {
                    chunks.push(r);
                    self.forward(1);
                } else if let Some(length) = match ch {
                    'x' => Some(2),
                    'u' => Some(4),
                    'U' => Some(8),
                    _ => None,
                } {
                    self.forward(1);
                    for k in 0..length {
                        if !self.peek(k).is_ascii_hexdigit() {
                            return self.err(
                                Some("while scanning a double-quoted scalar"),
                                Some(start),
                                format!("expected escape sequence of {length} hexadecimal numbers, but found {}", repr_char(self.peek(k))),
                            );
                        }
                    }
                    let code = u32::from_str_radix(&self.prefix(length), 16).unwrap_or(0);
                    match char::from_u32(code) {
                        Some(c) => chunks.push(c),
                        // 超出 0x10FFFF 的码位与孤立代理码元都无法表示。
                        None => return unsupported(format!("YAML 双引号字符串含无法表示的转义 \\{ch}{}", self.prefix(length))),
                    }
                    self.forward(length);
                } else if BREAKS.contains(ch) && ch != '\0' {
                    self.scan_line_break();
                    self.scan_flow_scalar_breaks(start, chunks)?;
                } else {
                    return self.err(Some("while scanning a double-quoted scalar"), Some(start), format!("found unknown escape character {}", repr_char(ch)));
                }
            } else {
                return Ok(());
            }
        }
    }

    fn scan_flow_scalar_spaces(&mut self, _double: bool, start: Mark, chunks: &mut String) -> R<()> {
        let mut length = 0;
        while " \t".contains(self.peek(length)) {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        if ch == '\0' {
            return self.err(Some("while scanning a quoted scalar"), Some(start), "found unexpected end of stream".into());
        } else if BREAKS.contains(ch) {
            let line_break = self.scan_line_break();
            let mut breaks = String::new();
            self.scan_flow_scalar_breaks(start, &mut breaks)?;
            if line_break != "\n" {
                chunks.push_str(&line_break);
            } else if breaks.is_empty() {
                chunks.push(' ');
            }
            chunks.push_str(&breaks);
        } else {
            chunks.push_str(&whitespaces);
        }
        Ok(())
    }

    fn scan_flow_scalar_breaks(&mut self, start: Mark, chunks: &mut String) -> R<()> {
        loop {
            let prefix = self.prefix(3);
            if (prefix == "---" || prefix == "...") && BLANKZ.contains(self.peek(3)) {
                return self.err(Some("while scanning a quoted scalar"), Some(start), "found unexpected document separator".into());
            }
            while " \t".contains(self.ch()) {
                self.forward(1);
            }
            if BREAKS.contains(self.ch()) && self.ch() != '\0' {
                chunks.push_str(&self.scan_line_break());
            } else {
                return Ok(());
            }
        }
    }

    fn scan_plain(&mut self) -> R<Token> {
        let mut chunks = String::new();
        let start = self.mark();
        let mut end = start;
        let indent = self.indent + 1;
        let mut spaces: Vec<String> = Vec::new();
        loop {
            let mut length = 0;
            if self.ch() == '#' {
                break;
            }
            loop {
                let ch = self.peek(length);
                if BLANKZ.contains(ch)
                    || (ch == ':' && {
                        let next = self.peek(length + 1);
                        BLANKZ.contains(next) || (self.flow_level > 0 && ",[]{}".contains(next))
                    })
                    || (self.flow_level > 0 && ",?[]{}".contains(ch))
                {
                    break;
                }
                length += 1;
            }
            if length == 0 {
                break;
            }
            self.allow_simple_key = false;
            for s in &spaces {
                chunks.push_str(s);
            }
            chunks.push_str(&self.prefix(length));
            self.forward(length);
            end = self.mark();
            spaces = self.scan_plain_spaces();
            if spaces.is_empty() || self.ch() == '#' || (self.flow_level == 0 && (self.column as i64) < indent) {
                break;
            }
        }
        Ok(Token { tok: Tok::Scalar(chunks, true), start, end })
    }

    fn scan_plain_spaces(&mut self) -> Vec<String> {
        let mut chunks = Vec::new();
        let mut length = 0;
        while self.peek(length) == ' ' {
            length += 1;
        }
        let whitespaces = self.prefix(length);
        self.forward(length);
        let ch = self.ch();
        let separator = |s: &Self| {
            let prefix = s.prefix(3);
            (prefix == "---" || prefix == "...") && BLANKZ.contains(s.peek(3))
        };
        if BREAKS.contains(ch) && ch != '\0' {
            let line_break = self.scan_line_break();
            self.allow_simple_key = true;
            if separator(self) {
                return Vec::new();
            }
            let mut breaks = Vec::new();
            while " \r\n\u{85}\u{2028}\u{2029}".contains(self.ch()) {
                if self.ch() == ' ' {
                    self.forward(1);
                } else {
                    breaks.push(self.scan_line_break());
                    if separator(self) {
                        return Vec::new();
                    }
                }
            }
            if line_break != "\n" {
                chunks.push(line_break);
            } else if breaks.is_empty() {
                chunks.push(" ".into());
            }
            chunks.extend(breaks);
        } else if !whitespaces.is_empty() {
            chunks.push(whitespaces);
        }
        chunks
    }

    fn scan_tag_handle(&mut self, name: &str, start: Mark) -> R<String> {
        let context = format!("while scanning a {name}");
        let ch = self.ch();
        if ch != '!' {
            return self.err(Some(&context), Some(start), format!("expected '!', but found {}", repr_char(ch)));
        }
        let mut length = 1;
        let mut ch = self.peek(length);
        if ch != ' ' {
            while ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                length += 1;
                ch = self.peek(length);
            }
            if ch != '!' {
                self.forward(length);
                return self.err(Some(&context), Some(start), format!("expected '!', but found {}", repr_char(ch)));
            }
            length += 1;
        }
        let value = self.prefix(length);
        self.forward(length);
        Ok(value)
    }

    fn scan_tag_uri(&mut self, name: &str, start: Mark) -> R<String> {
        let mut chunks = String::new();
        let mut length = 0;
        let mut ch = self.peek(length);
        while ch.is_ascii_alphanumeric() || "-;/?:@&=+$,_.!~*'()[]%".contains(ch) && ch != '\0' {
            if ch == '%' {
                chunks.push_str(&self.prefix(length));
                self.forward(length);
                length = 0;
                chunks.push_str(&self.scan_uri_escapes(name, start)?);
            } else {
                length += 1;
            }
            ch = self.peek(length);
        }
        if length > 0 {
            chunks.push_str(&self.prefix(length));
            self.forward(length);
        }
        if chunks.is_empty() {
            return self.err(Some(&format!("while parsing a {name}")), Some(start), format!("expected URI, but found {}", repr_char(ch)));
        }
        Ok(chunks)
    }

    fn scan_uri_escapes(&mut self, name: &str, start: Mark) -> R<String> {
        let mut codes = Vec::new();
        let mark = self.mark();
        while self.ch() == '%' {
            self.forward(1);
            for k in 0..2 {
                if !self.peek(k).is_ascii_hexdigit() {
                    return self.err(
                        Some(&format!("while scanning a {name}")),
                        Some(start),
                        format!("expected URI escape sequence of 2 hexadecimal numbers, but found {}", repr_char(self.peek(k))),
                    );
                }
            }
            codes.push(u8::from_str_radix(&self.prefix(2), 16).unwrap_or(0));
            self.forward(2);
        }
        match String::from_utf8(codes) {
            Ok(s) => Ok(s),
            Err(e) => Err(marked(Some(&format!("while scanning a {name}")), Some(start), utf8_error_text(e.as_bytes()), mark)),
        }
    }

    fn scan_line_break(&mut self) -> String {
        let ch = self.ch();
        if "\r\n\u{85}".contains(ch) {
            if self.prefix(2) == "\r\n" {
                self.forward(2);
            } else {
                self.forward(1);
            }
            return "\n".into();
        } else if ch == '\u{2028}' || ch == '\u{2029}' {
            self.forward(1);
            return ch.to_string();
        }
        String::new()
    }
}

// ---- Parser ----

#[derive(Debug, Clone)]
enum Ev {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias(String),
    Scalar { anchor: Option<String>, tag: Option<String>, implicit: (bool, bool), value: String },
    SequenceStart { anchor: Option<String>, tag: Option<String> },
    SequenceEnd,
    MappingStart { anchor: Option<String>, tag: Option<String> },
    MappingEnd,
}

#[derive(Debug, Clone)]
struct Event {
    ev: Ev,
    start: Mark,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentEnd,
    DocumentContent,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
    End,
}

struct Parser<'a> {
    scanner: Scanner<'a>,
    current: Option<Event>,
    tag_handles: HashMap<String, String>,
    states: Vec<State>,
    marks: Vec<Mark>,
    state: State,
}

fn default_tags() -> HashMap<String, String> {
    HashMap::from([("!".to_string(), "!".to_string()), ("!!".to_string(), "tag:yaml.org,2002:".to_string())])
}

impl<'a> Parser<'a> {
    fn new(buf: &'a [char]) -> Self {
        Parser { scanner: Scanner::new(buf), current: None, tag_handles: HashMap::new(), states: Vec::new(), marks: Vec::new(), state: State::StreamStart }
    }

    fn peek_event(&mut self) -> R<Option<&Event>> {
        if self.current.is_none() && self.state != State::End {
            self.current = Some(self.step()?);
        }
        Ok(self.current.as_ref())
    }

    fn get_event(&mut self) -> R<Event> {
        self.peek_event()?;
        Ok(self.current.take().expect("event"))
    }

    fn check(&mut self, kinds: &[Kind]) -> R<bool> {
        self.scanner.check(kinds)
    }

    fn peek_tok(&mut self) -> R<Token> {
        Ok(self.scanner.peek_token()?.expect("token").clone())
    }

    fn pop_state(&mut self) -> State {
        self.states.pop().unwrap_or(State::End)
    }

    fn step(&mut self) -> R<Event> {
        match self.state {
            State::StreamStart => {
                let token = self.scanner.get_token()?;
                self.state = State::ImplicitDocumentStart;
                Ok(Event { ev: Ev::StreamStart, start: token.start })
            }
            State::ImplicitDocumentStart => {
                if !self.check(&[Kind::Directive, Kind::DocumentStart, Kind::StreamEnd])? {
                    self.tag_handles = default_tags();
                    let token = self.peek_tok()?;
                    self.states.push(State::DocumentEnd);
                    self.state = State::BlockNode;
                    Ok(Event { ev: Ev::DocumentStart, start: token.start })
                } else {
                    self.document_start()
                }
            }
            State::DocumentStart => self.document_start(),
            State::DocumentEnd => {
                let token = self.peek_tok()?;
                if self.check(&[Kind::DocumentEnd])? {
                    self.scanner.get_token()?;
                }
                self.state = State::DocumentStart;
                Ok(Event { ev: Ev::DocumentEnd, start: token.start })
            }
            State::DocumentContent => {
                if self.check(&[Kind::Directive, Kind::DocumentStart, Kind::DocumentEnd, Kind::StreamEnd])? {
                    let mark = self.peek_tok()?.start;
                    self.state = self.pop_state();
                    Ok(empty_scalar(mark))
                } else {
                    self.parse_node(true, false)
                }
            }
            State::BlockNode => self.parse_node(true, false),
            State::BlockSequenceFirstEntry => {
                let token = self.scanner.get_token()?;
                self.marks.push(token.start);
                self.block_sequence_entry()
            }
            State::BlockSequenceEntry => self.block_sequence_entry(),
            State::IndentlessSequenceEntry => {
                if self.check(&[Kind::BlockEntry])? {
                    let token = self.scanner.get_token()?;
                    if !self.check(&[Kind::BlockEntry, Kind::Key, Kind::Value, Kind::BlockEnd])? {
                        self.states.push(State::IndentlessSequenceEntry);
                        return self.parse_node(true, false);
                    }
                    self.state = State::IndentlessSequenceEntry;
                    return Ok(empty_scalar(token.end));
                }
                let token = self.peek_tok()?;
                self.state = self.pop_state();
                Ok(Event { ev: Ev::SequenceEnd, start: token.start })
            }
            State::BlockMappingFirstKey => {
                let token = self.scanner.get_token()?;
                self.marks.push(token.start);
                self.block_mapping_key()
            }
            State::BlockMappingKey => self.block_mapping_key(),
            State::BlockMappingValue => {
                if self.check(&[Kind::Value])? {
                    let token = self.scanner.get_token()?;
                    if !self.check(&[Kind::Key, Kind::Value, Kind::BlockEnd])? {
                        self.states.push(State::BlockMappingKey);
                        return self.parse_node(true, true);
                    }
                    self.state = State::BlockMappingKey;
                    return Ok(empty_scalar(token.end));
                }
                self.state = State::BlockMappingKey;
                let token = self.peek_tok()?;
                Ok(empty_scalar(token.start))
            }
            State::FlowSequenceFirstEntry => {
                let token = self.scanner.get_token()?;
                self.marks.push(token.start);
                self.flow_sequence_entry(true)
            }
            State::FlowSequenceEntry => self.flow_sequence_entry(false),
            State::FlowSequenceEntryMappingKey => {
                let token = self.scanner.get_token()?;
                if !self.check(&[Kind::Value, Kind::FlowEntry, Kind::FlowSequenceEnd])? {
                    self.states.push(State::FlowSequenceEntryMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = State::FlowSequenceEntryMappingValue;
                Ok(empty_scalar(token.end))
            }
            State::FlowSequenceEntryMappingValue => {
                if self.check(&[Kind::Value])? {
                    let token = self.scanner.get_token()?;
                    if !self.check(&[Kind::FlowEntry, Kind::FlowSequenceEnd])? {
                        self.states.push(State::FlowSequenceEntryMappingEnd);
                        return self.parse_node(false, false);
                    }
                    self.state = State::FlowSequenceEntryMappingEnd;
                    return Ok(empty_scalar(token.end));
                }
                self.state = State::FlowSequenceEntryMappingEnd;
                let token = self.peek_tok()?;
                Ok(empty_scalar(token.start))
            }
            State::FlowSequenceEntryMappingEnd => {
                self.state = State::FlowSequenceEntry;
                let token = self.peek_tok()?;
                Ok(Event { ev: Ev::MappingEnd, start: token.start })
            }
            State::FlowMappingFirstKey => {
                let token = self.scanner.get_token()?;
                self.marks.push(token.start);
                self.flow_mapping_key(true)
            }
            State::FlowMappingKey => self.flow_mapping_key(false),
            State::FlowMappingValue => {
                if self.check(&[Kind::Value])? {
                    let token = self.scanner.get_token()?;
                    if !self.check(&[Kind::FlowEntry, Kind::FlowMappingEnd])? {
                        self.states.push(State::FlowMappingKey);
                        return self.parse_node(false, false);
                    }
                    self.state = State::FlowMappingKey;
                    return Ok(empty_scalar(token.end));
                }
                self.state = State::FlowMappingKey;
                let token = self.peek_tok()?;
                Ok(empty_scalar(token.start))
            }
            State::FlowMappingEmptyValue => {
                self.state = State::FlowMappingKey;
                let token = self.peek_tok()?;
                Ok(empty_scalar(token.start))
            }
            State::End => unreachable!("parser ended"),
        }
    }

    fn document_start(&mut self) -> R<Event> {
        while self.check(&[Kind::DocumentEnd])? {
            self.scanner.get_token()?;
        }
        if !self.check(&[Kind::StreamEnd])? {
            let start = self.peek_tok()?.start;
            self.process_directives()?;
            if !self.check(&[Kind::DocumentStart])? {
                let token = self.peek_tok()?;
                return Err(marked(None, None, format!("expected '<document start>', but found {}", repr(token.tok.id())), token.start));
            }
            self.scanner.get_token()?;
            self.states.push(State::DocumentEnd);
            self.state = State::DocumentContent;
            Ok(Event { ev: Ev::DocumentStart, start })
        } else {
            let token = self.scanner.get_token()?;
            self.state = State::End;
            Ok(Event { ev: Ev::StreamEnd, start: token.start })
        }
    }

    fn process_directives(&mut self) -> R<()> {
        let mut version: Option<String> = None;
        self.tag_handles = HashMap::new();
        while self.check(&[Kind::Directive])? {
            let token = self.scanner.get_token()?;
            match &token.tok {
                Tok::Directive(name, Some(DirValue::Yaml(major))) if name == "YAML" => {
                    if version.is_some() {
                        return Err(marked(None, None, "found duplicate YAML directive".into(), token.start));
                    }
                    if major != "1" {
                        return Err(marked(None, None, "found incompatible YAML document (version 1.* is required)".into(), token.start));
                    }
                    version = Some(major.clone());
                }
                Tok::Directive(name, Some(DirValue::Tag(handle, prefix))) if name == "TAG" => {
                    if self.tag_handles.contains_key(handle) {
                        return Err(marked(None, None, format!("duplicate tag handle {}", repr(handle)), token.start));
                    }
                    self.tag_handles.insert(handle.clone(), prefix.clone());
                }
                _ => {}
            }
        }
        for (k, v) in default_tags() {
            self.tag_handles.entry(k).or_insert(v);
        }
        Ok(())
    }

    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> R<Event> {
        if self.check(&[Kind::Alias])? {
            let token = self.scanner.get_token()?;
            let Tok::Alias(name) = token.tok else { unreachable!() };
            self.state = self.pop_state();
            return Ok(Event { ev: Ev::Alias(name), start: token.start });
        }
        let mut anchor = None;
        let mut tag_token: Option<(Option<String>, String)> = None;
        let mut start_mark = None;
        let mut tag_mark = None;
        if self.check(&[Kind::Anchor])? {
            let token = self.scanner.get_token()?;
            start_mark = Some(token.start);
            if let Tok::Anchor(a) = token.tok {
                anchor = Some(a);
            }
            if self.check(&[Kind::Tag])? {
                let token = self.scanner.get_token()?;
                tag_mark = Some(token.start);
                if let Tok::Tag(h, s) = token.tok {
                    tag_token = Some((h, s));
                }
            }
        } else if self.check(&[Kind::Tag])? {
            let token = self.scanner.get_token()?;
            start_mark = Some(token.start);
            tag_mark = Some(token.start);
            if let Tok::Tag(h, s) = token.tok {
                tag_token = Some((h, s));
            }
            if self.check(&[Kind::Anchor])? {
                let token = self.scanner.get_token()?;
                if let Tok::Anchor(a) = token.tok {
                    anchor = Some(a);
                }
            }
        }
        let tag = match tag_token {
            None => None,
            Some((Some(handle), suffix)) => match self.tag_handles.get(&handle) {
                Some(prefix) => Some(format!("{prefix}{suffix}")),
                None => {
                    return Err(marked(Some("while parsing a node"), start_mark, format!("found undefined tag handle {}", repr(&handle)), tag_mark.expect("tag mark")));
                }
            },
            Some((None, suffix)) => Some(suffix),
        };
        let start = match start_mark {
            Some(m) => m,
            None => self.peek_tok()?.start,
        };
        if indentless_sequence && self.check(&[Kind::BlockEntry])? {
            self.state = State::IndentlessSequenceEntry;
            return Ok(Event { ev: Ev::SequenceStart { anchor, tag }, start });
        }
        if self.check(&[Kind::Scalar])? {
            let token = self.scanner.get_token()?;
            let Tok::Scalar(value, plain) = token.tok else { unreachable!() };
            let implicit = if (plain && tag.is_none()) || tag.as_deref() == Some("!") {
                (true, false)
            } else if tag.is_none() {
                (false, true)
            } else {
                (false, false)
            };
            self.state = self.pop_state();
            return Ok(Event { ev: Ev::Scalar { anchor, tag, implicit, value }, start });
        }
        if self.check(&[Kind::FlowSequenceStart])? {
            self.state = State::FlowSequenceFirstEntry;
            return Ok(Event { ev: Ev::SequenceStart { anchor, tag }, start });
        }
        if self.check(&[Kind::FlowMappingStart])? {
            self.state = State::FlowMappingFirstKey;
            return Ok(Event { ev: Ev::MappingStart { anchor, tag }, start });
        }
        if block && self.check(&[Kind::BlockSequenceStart])? {
            self.state = State::BlockSequenceFirstEntry;
            return Ok(Event { ev: Ev::SequenceStart { anchor, tag }, start });
        }
        if block && self.check(&[Kind::BlockMappingStart])? {
            self.state = State::BlockMappingFirstKey;
            return Ok(Event { ev: Ev::MappingStart { anchor, tag }, start });
        }
        if anchor.is_some() || tag.is_some() {
            let implicit = tag.is_none() || tag.as_deref() == Some("!");
            self.state = self.pop_state();
            return Ok(Event { ev: Ev::Scalar { anchor, tag, implicit: (implicit, false), value: String::new() }, start });
        }
        let token = self.peek_tok()?;
        let context = if block { "while parsing a block node" } else { "while parsing a flow node" };
        Err(marked(Some(context), Some(start), format!("expected the node content, but found {}", repr(token.tok.id())), token.start))
    }

    fn block_sequence_entry(&mut self) -> R<Event> {
        if self.check(&[Kind::BlockEntry])? {
            let token = self.scanner.get_token()?;
            if !self.check(&[Kind::BlockEntry, Kind::BlockEnd])? {
                self.states.push(State::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = State::BlockSequenceEntry;
            return Ok(empty_scalar(token.end));
        }
        if !self.check(&[Kind::BlockEnd])? {
            let token = self.peek_tok()?;
            return Err(marked(Some("while parsing a block collection"), self.marks.last().copied(), format!("expected <block end>, but found {}", repr(token.tok.id())), token.start));
        }
        let token = self.scanner.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Event { ev: Ev::SequenceEnd, start: token.start })
    }

    fn block_mapping_key(&mut self) -> R<Event> {
        if self.check(&[Kind::Key])? {
            let token = self.scanner.get_token()?;
            if !self.check(&[Kind::Key, Kind::Value, Kind::BlockEnd])? {
                self.states.push(State::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = State::BlockMappingValue;
            return Ok(empty_scalar(token.end));
        }
        if !self.check(&[Kind::BlockEnd])? {
            let token = self.peek_tok()?;
            return Err(marked(Some("while parsing a block mapping"), self.marks.last().copied(), format!("expected <block end>, but found {}", repr(token.tok.id())), token.start));
        }
        let token = self.scanner.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Event { ev: Ev::MappingEnd, start: token.start })
    }

    fn flow_sequence_entry(&mut self, first: bool) -> R<Event> {
        if !self.check(&[Kind::FlowSequenceEnd])? {
            if !first {
                if self.check(&[Kind::FlowEntry])? {
                    self.scanner.get_token()?;
                } else {
                    let token = self.peek_tok()?;
                    return Err(marked(Some("while parsing a flow sequence"), self.marks.last().copied(), format!("expected ',' or ']', but got {}", repr(token.tok.id())), token.start));
                }
            }
            if self.check(&[Kind::Key])? {
                let token = self.peek_tok()?;
                self.state = State::FlowSequenceEntryMappingKey;
                return Ok(Event { ev: Ev::MappingStart { anchor: None, tag: None }, start: token.start });
            } else if !self.check(&[Kind::FlowSequenceEnd])? {
                self.states.push(State::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        let token = self.scanner.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Event { ev: Ev::SequenceEnd, start: token.start })
    }

    fn flow_mapping_key(&mut self, first: bool) -> R<Event> {
        if !self.check(&[Kind::FlowMappingEnd])? {
            if !first {
                if self.check(&[Kind::FlowEntry])? {
                    self.scanner.get_token()?;
                } else {
                    let token = self.peek_tok()?;
                    return Err(marked(Some("while parsing a flow mapping"), self.marks.last().copied(), format!("expected ',' or '}}', but got {}", repr(token.tok.id())), token.start));
                }
            }
            if self.check(&[Kind::Key])? {
                let token = self.scanner.get_token()?;
                if !self.check(&[Kind::Value, Kind::FlowEntry, Kind::FlowMappingEnd])? {
                    self.states.push(State::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = State::FlowMappingValue;
                return Ok(empty_scalar(token.end));
            } else if !self.check(&[Kind::FlowMappingEnd])? {
                self.states.push(State::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        let token = self.scanner.get_token()?;
        self.state = self.pop_state();
        self.marks.pop();
        Ok(Event { ev: Ev::MappingEnd, start: token.start })
    }
}

fn empty_scalar(mark: Mark) -> Event {
    Event { ev: Ev::Scalar { anchor: None, tag: None, implicit: (true, false), value: String::new() }, start: mark }
}

// ---- Composer 与 Resolver ----

const STR: &str = "tag:yaml.org,2002:str";
const SEQ: &str = "tag:yaml.org,2002:seq";
const MAP: &str = "tag:yaml.org,2002:map";
const MERGE: &str = "tag:yaml.org,2002:merge";
const VALUE: &str = "tag:yaml.org,2002:value";

#[derive(Debug, Clone)]
enum NodeValue {
    Scalar(String),
    Seq(Vec<usize>),
    Map(Vec<(usize, usize)>),
}

#[derive(Debug, Clone)]
struct Node {
    tag: String,
    value: NodeValue,
    start: Mark,
}

impl Node {
    fn id(&self) -> &'static str {
        match self.value {
            NodeValue::Scalar(_) => "scalar",
            NodeValue::Seq(_) => "sequence",
            NodeValue::Map(_) => "mapping",
        }
    }
}

// 允许结尾有一个换行，写作 `\n?\z`。
static BOOL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)\n?\z").unwrap());
static FLOAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\n?\z").unwrap()
});
static INT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\n?\z").unwrap());
static MERGE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:<<)\n?\z").unwrap());
static NULL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:~|null|Null|NULL|)\n?\z").unwrap());
static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)\n?\z").unwrap()
});
static VALUE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:=)\n?\z").unwrap());

/// Resolver.resolve(ScalarNode, value, implicit)：按首字符挑选隐式解析器，顺序与注册顺序相同。
fn resolve_scalar(value: &str, implicit: (bool, bool)) -> &'static str {
    if implicit.0 {
        let first = value.chars().next();
        let candidates: &[(&str, &LazyLock<Regex>)] = match first {
            None => &[("tag:yaml.org,2002:null", &NULL_RE)],
            Some('y' | 'Y' | 't' | 'T' | 'f' | 'F' | 'o' | 'O') => &[("tag:yaml.org,2002:bool", &BOOL_RE)],
            Some('n' | 'N') => &[("tag:yaml.org,2002:bool", &BOOL_RE), ("tag:yaml.org,2002:null", &NULL_RE)],
            Some('-' | '+') => &[("tag:yaml.org,2002:float", &FLOAT_RE), ("tag:yaml.org,2002:int", &INT_RE)],
            Some('.') => &[("tag:yaml.org,2002:float", &FLOAT_RE)],
            Some('0'..='9') => &[("tag:yaml.org,2002:float", &FLOAT_RE), ("tag:yaml.org,2002:int", &INT_RE), ("tag:yaml.org,2002:timestamp", &TIMESTAMP_RE)],
            Some('<') => &[(MERGE, &MERGE_RE)],
            Some('~') => &[("tag:yaml.org,2002:null", &NULL_RE)],
            Some('=') => &[(VALUE, &VALUE_RE)],
            _ => &[],
        };
        for (tag, re) in candidates {
            if re.is_match(value) {
                return tag;
            }
        }
    }
    STR
}

struct Loader<'a> {
    parser: Parser<'a>,
    nodes: Vec<Node>,
    anchors: HashMap<String, usize>,
}

impl<'a> Loader<'a> {
    fn new(buf: &'a [char]) -> Self {
        Loader { parser: Parser::new(buf), nodes: Vec::new(), anchors: HashMap::new() }
    }

    fn check_event(&mut self, f: impl Fn(&Ev) -> bool) -> R<bool> {
        Ok(self.parser.peek_event()?.is_some_and(|e| f(&e.ev)))
    }

    /// Composer.get_single_node 与 BaseConstructor.get_single_data。
    fn single_data(&mut self, allow_shared: bool) -> R<Value> {
        self.parser.get_event()?;
        let mut document = None;
        if !self.check_event(|e| matches!(e, Ev::StreamEnd))? {
            document = Some(self.compose_document()?);
        }
        if !self.check_event(|e| matches!(e, Ev::StreamEnd))? {
            let event = self.parser.get_event()?;
            let start = document.map(|d| self.nodes[d].start);
            return Err(marked(Some("expected a single document in the stream"), start, "but found another document".into(), event.start));
        }
        self.parser.get_event()?;
        match document {
            None => Ok(Value::Null),
            Some(root) => {
                let mut constructor = Constructor { nodes: &mut self.nodes, objects: Vec::new(), constructed: HashMap::new(), queue: VecDeque::new() };
                let obj = constructor.construct_document(root)?;
                let mut out = Materialize { objects: &constructor.objects, active: HashSet::new(), done: HashSet::new(), shared: false };
                let value = out.value(obj)?;
                if out.shared && !allow_shared {
                    return unsupported("YAML 用锚点与别名（或合并键）让多处共用同一个映射或序列，PyYAML 会读成同一个对象，本程序不支持这种写法".into());
                }
                Ok(value)
            }
        }
    }

    fn compose_document(&mut self) -> R<usize> {
        self.parser.get_event()?;
        let node = self.compose_node()?;
        self.parser.get_event()?;
        self.anchors.clear();
        Ok(node)
    }

    fn compose_node(&mut self) -> R<usize> {
        if self.check_event(|e| matches!(e, Ev::Alias(_)))? {
            let event = self.parser.get_event()?;
            let Ev::Alias(anchor) = event.ev else { unreachable!() };
            return match self.anchors.get(&anchor) {
                Some(&id) => Ok(id),
                None => Err(marked(None, None, format!("found undefined alias {}", repr(&anchor)), event.start)),
            };
        }
        let event = self.parser.peek_event()?.expect("event").clone();
        let anchor = match &event.ev {
            Ev::Scalar { anchor, .. } | Ev::SequenceStart { anchor, .. } | Ev::MappingStart { anchor, .. } => anchor.clone(),
            _ => None,
        };
        if let Some(a) = &anchor {
            if let Some(&first) = self.anchors.get(a) {
                return Err(marked(Some(&format!("found duplicate anchor {}; first occurrence", repr(a))), Some(self.nodes[first].start), "second occurrence".into(), event.start));
            }
        }
        match event.ev {
            Ev::Scalar { tag, implicit, value, .. } => {
                self.parser.get_event()?;
                let tag = match tag {
                    Some(t) if t != "!" => t,
                    _ => resolve_scalar(&value, implicit).to_string(),
                };
                let id = self.push(Node { tag, value: NodeValue::Scalar(value), start: event.start });
                if let Some(a) = anchor {
                    self.anchors.insert(a, id);
                }
                Ok(id)
            }
            Ev::SequenceStart { tag, .. } => {
                self.parser.get_event()?;
                let tag = match tag {
                    Some(t) if t != "!" => t,
                    _ => SEQ.to_string(),
                };
                let id = self.push(Node { tag, value: NodeValue::Seq(Vec::new()), start: event.start });
                if let Some(a) = anchor {
                    self.anchors.insert(a, id);
                }
                while !self.check_event(|e| matches!(e, Ev::SequenceEnd))? {
                    let child = self.compose_node()?;
                    if let NodeValue::Seq(items) = &mut self.nodes[id].value {
                        items.push(child);
                    }
                }
                self.parser.get_event()?;
                Ok(id)
            }
            Ev::MappingStart { tag, .. } => {
                self.parser.get_event()?;
                let tag = match tag {
                    Some(t) if t != "!" => t,
                    _ => MAP.to_string(),
                };
                let id = self.push(Node { tag, value: NodeValue::Map(Vec::new()), start: event.start });
                if let Some(a) = anchor {
                    self.anchors.insert(a, id);
                }
                while !self.check_event(|e| matches!(e, Ev::MappingEnd))? {
                    let key = self.compose_node()?;
                    let value = self.compose_node()?;
                    if let NodeValue::Map(pairs) = &mut self.nodes[id].value {
                        pairs.push((key, value));
                    }
                }
                self.parser.get_event()?;
                Ok(id)
            }
            _ => unreachable!("unexpected event"),
        }
    }

    fn push(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }
}

// ---- SafeConstructor ----

#[derive(Debug, Clone)]
enum Obj {
    Scalar(Value),
    Seq(Vec<usize>),
    Map(Vec<(usize, usize)>),
    /// 值模型无法表示的结果：(说明, 是否可作字典键)。
    Bad(String, bool),
}

struct Constructor<'n> {
    nodes: &'n mut Vec<Node>,
    objects: Vec<Obj>,
    constructed: HashMap<usize, usize>,
    /// 待填充的映射与序列（先进先出）。
    queue: VecDeque<(usize, usize)>,
}

/// 合并键的身份：空串与 U+0100 以下的单字符按内容区分，其余按节点区分（与 PyYAML 在 CPython 上的行为一致）。
#[derive(Hash, PartialEq, Eq)]
enum KeyId {
    Text(String),
    Node(usize),
}

impl Constructor<'_> {
    fn construct_document(&mut self, root: usize) -> R<usize> {
        let obj = self.construct_object(root)?;
        while let Some((node, obj)) = self.queue.pop_front() {
            self.fill(node, obj)?;
        }
        Ok(obj)
    }

    fn new_obj(&mut self, obj: Obj) -> usize {
        self.objects.push(obj);
        self.objects.len() - 1
    }

    fn construct_object(&mut self, id: usize) -> R<usize> {
        if let Some(&obj) = self.constructed.get(&id) {
            return Ok(obj);
        }
        let tag = self.nodes[id].tag.clone();
        let start = self.nodes[id].start;
        let obj = match tag.as_str() {
            "tag:yaml.org,2002:null" => {
                self.construct_scalar(id)?;
                Obj::Scalar(Value::Null)
            }
            "tag:yaml.org,2002:bool" => {
                let value = self.construct_scalar(id)?;
                match value.to_lowercase().as_str() {
                    "yes" | "true" | "on" => Obj::Scalar(Value::Bool(true)),
                    "no" | "false" | "off" => Obj::Scalar(Value::Bool(false)),
                    _ => return unsupported(format!("YAML 的 !!bool 值 {} 无效（PyYAML 抛出 KeyError）", repr(&value))),
                }
            }
            "tag:yaml.org,2002:int" => {
                let value = self.construct_scalar(id)?;
                construct_int(&value)?
            }
            "tag:yaml.org,2002:float" => {
                let value = self.construct_scalar(id)?;
                construct_float(&value)?
            }
            "tag:yaml.org,2002:binary" => {
                let value = self.construct_scalar(id)?;
                Obj::Bad(format!("YAML 含二进制值 {}（PyYAML 读成 bytes），本程序不支持", repr(value.trim())), true)
            }
            "tag:yaml.org,2002:timestamp" => {
                let value = self.construct_scalar(id)?;
                Obj::Bad(format!("YAML 含时间戳 {}（PyYAML 读成日期对象），本程序不支持", repr(&value)), true)
            }
            "tag:yaml.org,2002:omap" | "tag:yaml.org,2002:pairs" => Obj::Bad(format!("YAML 含 !!{} 值（PyYAML 读成元组列表），本程序不支持", &tag[18..]), false),
            "tag:yaml.org,2002:set" => Obj::Bad("YAML 含 !!set 值（PyYAML 读成集合），本程序不支持".into(), false),
            STR => Obj::Scalar(Value::String(self.construct_scalar(id)?)),
            SEQ => {
                let obj = self.new_obj(Obj::Seq(Vec::new()));
                self.constructed.insert(id, obj);
                self.queue.push_back((id, obj));
                return Ok(obj);
            }
            MAP => {
                let obj = self.new_obj(Obj::Map(Vec::new()));
                self.constructed.insert(id, obj);
                self.queue.push_back((id, obj));
                return Ok(obj);
            }
            _ => return Err(marked(None, None, format!("could not determine a constructor for the tag {}", repr(&tag)), start)),
        };
        let obj = self.new_obj(obj);
        self.constructed.insert(id, obj);
        Ok(obj)
    }

    /// SafeConstructor.construct_scalar：映射节点里有 `=` 键时取它的值。
    fn construct_scalar(&mut self, id: usize) -> R<String> {
        if let NodeValue::Map(pairs) = &self.nodes[id].value {
            for &(k, v) in pairs.clone().iter() {
                if self.nodes[k].tag == VALUE {
                    return self.construct_scalar(v);
                }
            }
        }
        match &self.nodes[id].value {
            NodeValue::Scalar(s) => Ok(s.clone()),
            _ => Err(marked(None, None, format!("expected a scalar node, but found {}", self.nodes[id].id()), self.nodes[id].start)),
        }
    }

    /// 填充映射与序列的内容（对象先登记，排队后再填充）。
    fn fill(&mut self, id: usize, obj: usize) -> R<()> {
        if self.nodes[id].tag == SEQ {
            let NodeValue::Seq(items) = self.nodes[id].value.clone() else {
                return Err(marked(None, None, format!("expected a sequence node, but found {}", self.nodes[id].id()), self.nodes[id].start));
            };
            let mut out = Vec::new();
            for child in items {
                out.push(self.construct_object(child)?);
            }
            self.objects[obj] = Obj::Seq(out);
            return Ok(());
        }
        if !matches!(self.nodes[id].value, NodeValue::Map(_)) {
            return Err(marked(None, None, format!("expected a mapping node, but found {}", self.nodes[id].id()), self.nodes[id].start));
        }
        self.flatten_mapping(id)?;
        let pairs = self.map_pairs(id);
        let mut out = Vec::new();
        for (k, v) in pairs {
            let key = self.construct_object(k)?;
            let hashable = match &self.objects[key] {
                Obj::Seq(_) | Obj::Map(_) => false,
                Obj::Bad(_, h) => *h,
                Obj::Scalar(_) => true,
            };
            if !hashable {
                return Err(marked(Some("while constructing a mapping"), Some(self.nodes[id].start), "found unhashable key".into(), self.nodes[k].start));
            }
            let value = self.construct_object(v)?;
            out.push((key, value));
        }
        self.objects[obj] = Obj::Map(out);
        Ok(())
    }

    fn key_id(&self, key: usize) -> KeyId {
        match &self.nodes[key].value {
            NodeValue::Scalar(s) if s.is_empty() || (s.chars().count() == 1 && (s.chars().next().unwrap() as u32) < 0x100) => KeyId::Text(s.clone()),
            _ => KeyId::Node(key),
        }
    }

    fn map_pairs(&self, id: usize) -> Vec<(usize, usize)> {
        match &self.nodes[id].value {
            NodeValue::Map(p) => p.clone(),
            _ => Vec::new(),
        }
    }

    /// 展开合并键：就地改写节点，被别名共用的节点只展开一次。
    fn flatten_mapping(&mut self, id: usize) -> R<()> {
        let mut merge: Vec<(usize, usize)> = Vec::new();
        let mut merge_key_ids: HashSet<KeyId> = HashSet::new();
        let mut index = 0;
        loop {
            let pairs = self.map_pairs(id);
            if index >= pairs.len() {
                break;
            }
            let (key, value) = pairs[index];
            let key_tag = self.nodes[key].tag.clone();
            if key_tag == MERGE {
                if let NodeValue::Map(p) = &mut self.nodes[id].value {
                    p.remove(index);
                }
                match self.nodes[value].value.clone() {
                    NodeValue::Map(_) => {
                        self.flatten_mapping(value)?;
                        for pair in self.map_pairs(value) {
                            if merge_key_ids.insert(self.key_id(pair.0)) {
                                merge.push(pair);
                            }
                        }
                    }
                    NodeValue::Seq(items) => {
                        for sub in items {
                            if !matches!(self.nodes[sub].value, NodeValue::Map(_)) {
                                return Err(marked(
                                    Some("while constructing a mapping"),
                                    Some(self.nodes[id].start),
                                    format!("expected a mapping for merging, but found {}", self.nodes[sub].id()),
                                    self.nodes[sub].start,
                                ));
                            }
                            self.flatten_mapping(sub)?;
                            for pair in self.map_pairs(sub) {
                                if merge_key_ids.insert(self.key_id(pair.0)) {
                                    merge.push(pair);
                                }
                            }
                        }
                    }
                    NodeValue::Scalar(_) => {
                        return Err(marked(
                            Some("while constructing a mapping"),
                            Some(self.nodes[id].start),
                            format!("expected a mapping or list of mappings for merging, but found {}", self.nodes[value].id()),
                            self.nodes[value].start,
                        ));
                    }
                }
            } else if key_tag == VALUE {
                self.nodes[key].tag = STR.to_string();
                index += 1;
            } else {
                index += 1;
            }
        }
        if !merge.is_empty() {
            let rest = self.map_pairs(id);
            merge.extend(rest);
            self.nodes[id].value = NodeValue::Map(merge);
        }
        Ok(())
    }
}

/// 按进制解析整数（去掉首尾空白、可带一个符号；base 为 8/16/2 时可带对应前缀）。None 表示无法解析。
fn py_int(text: &str, base: u32) -> Option<i128> {
    let t = text.trim_matches(|c: char| c.is_whitespace());
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let lower = digits.to_ascii_lowercase();
    let digits = match base {
        16 => lower.strip_prefix("0x").unwrap_or(&lower).to_string(),
        8 => lower.strip_prefix("0o").unwrap_or(&lower).to_string(),
        2 => lower.strip_prefix("0b").unwrap_or(&lower).to_string(),
        _ => lower,
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(base)) {
        return None;
    }
    // 超出 i128 时当作“过大”（调用方报 Unsupported）。
    let v = u128::from_str_radix(&digits, base).ok().and_then(|v| i128::try_from(v).ok()).unwrap_or(i128::MAX);
    Some(if neg { -v } else { v })
}

fn int_obj(v: i128, text: &str) -> R<Obj> {
    if let Ok(i) = i64::try_from(v) {
        return Ok(Obj::Scalar(Value::from(i)));
    }
    if let Ok(u) = u64::try_from(v) {
        return Ok(Obj::Scalar(Value::from(u)));
    }
    Ok(Obj::Bad(format!("YAML 含超出 64 位的整数 {}，本程序不支持", repr(text)), true))
}

/// 按 YAML 1.1 的写法解析整数。
fn construct_int(text: &str) -> R<Obj> {
    let bad = || unsupported::<Obj>(format!("YAML 的整数 {} 无效（PyYAML 抛出 ValueError）", repr(text)));
    let mut value: String = text.replace('_', "");
    let mut sign: i128 = 1;
    match value.chars().next() {
        None => return unsupported(format!("YAML 的整数 {} 无效（PyYAML 抛出 IndexError）", repr(text))),
        Some('-') => sign = -1,
        _ => {}
    }
    if value.starts_with('+') || value.starts_with('-') {
        value.remove(0);
    }
    let result = if value == "0" {
        Some(0)
    } else if let Some(rest) = value.strip_prefix("0b") {
        py_int(rest, 2)
    } else if let Some(rest) = value.strip_prefix("0x") {
        py_int(rest, 16)
    } else if value.starts_with('0') {
        py_int(&value, 8)
    } else if value.contains(':') {
        let mut digits = Vec::new();
        for part in value.split(':') {
            match py_int(part, 10) {
                Some(d) => digits.push(d),
                None => return bad(),
            }
        }
        digits.reverse();
        let mut base: i128 = 1;
        let mut total: i128 = 0;
        for d in digits {
            total = total.saturating_add(d.saturating_mul(base));
            base = base.saturating_mul(60);
        }
        Some(total)
    } else {
        py_int(&value, 10)
    };
    match result {
        Some(v) => int_obj(v.saturating_mul(sign), text),
        None => bad(),
    }
}

/// 解析浮点数。
fn py_float(text: &str) -> Option<f64> {
    let t = text.trim_matches(|c: char| c.is_whitespace());
    if t.is_empty() || t.contains('_') {
        return None;
    }
    t.parse::<f64>().ok()
}

/// 按 YAML 1.1 的写法解析浮点数。
fn construct_float(text: &str) -> R<Obj> {
    let mut value = text.replace('_', "").to_lowercase();
    let mut sign = 1.0f64;
    match value.chars().next() {
        None => return unsupported(format!("YAML 的浮点数 {} 无效（PyYAML 抛出 IndexError）", repr(text))),
        Some('-') => sign = -1.0,
        _ => {}
    }
    if value.starts_with('+') || value.starts_with('-') {
        value.remove(0);
    }
    let result = if value == ".inf" || value == ".nan" {
        f64::INFINITY
    } else if value.contains(':') {
        let mut digits = Vec::new();
        for part in value.split(':') {
            match py_float(part) {
                Some(d) => digits.push(d),
                None => return unsupported(format!("YAML 的浮点数 {} 无效（PyYAML 抛出 ValueError）", repr(text))),
            }
        }
        digits.reverse();
        let mut base = 1.0f64;
        let mut total = 0.0f64;
        for d in digits {
            total += d * base;
            base *= 60.0;
        }
        sign * total
    } else {
        match py_float(&value) {
            Some(f) => sign * f,
            None => return unsupported(format!("YAML 的浮点数 {} 无效（PyYAML 抛出 ValueError）", repr(text))),
        }
    };
    match Number::from_f64(result) {
        Some(n) => Ok(Obj::Scalar(Value::Number(n))),
        None => Ok(Obj::Bad(format!("YAML 含无穷大或 NaN {}，本程序不支持", repr(text)), true)),
    }
}

// ---- 转成 serde_json 的值 ----

struct Materialize<'o> {
    objects: &'o [Obj],
    active: HashSet<usize>,
    done: HashSet<usize>,
    shared: bool,
}

impl Materialize<'_> {
    fn value(&mut self, obj: usize) -> R<Value> {
        match &self.objects[obj] {
            Obj::Scalar(v) => Ok(v.clone()),
            Obj::Bad(msg, _) => unsupported(msg.clone()),
            Obj::Seq(items) => {
                self.enter(obj)?;
                let mut out = Vec::new();
                for &item in items {
                    out.push(self.value(item)?);
                }
                self.active.remove(&obj);
                Ok(Value::Array(out))
            }
            Obj::Map(pairs) => {
                self.enter(obj)?;
                // 重复的键保留第一次出现的位置，取最后一次的值；被覆盖的值不再读取。
                let mut order: Vec<String> = Vec::new();
                let mut last: HashMap<String, usize> = HashMap::new();
                for &(k, v) in pairs {
                    let key = match &self.objects[k] {
                        Obj::Scalar(Value::String(s)) => s.clone(),
                        Obj::Scalar(other) => {
                            return unsupported(format!("YAML 含非字符串的键 {}（PyYAML 读成 {}），本程序不支持", crate::pyos::py_repr(other), py_type(other)));
                        }
                        Obj::Bad(msg, _) => return unsupported(msg.clone()),
                        _ => unreachable!("unhashable key"),
                    };
                    if last.insert(key.clone(), v).is_none() {
                        order.push(key);
                    }
                }
                let mut map = Map::new();
                for key in order {
                    let v = last[&key];
                    let value = self.value(v)?;
                    map.insert(key, value);
                }
                self.active.remove(&obj);
                Ok(Value::Object(map))
            }
        }
    }

    fn enter(&mut self, obj: usize) -> R<()> {
        if self.active.contains(&obj) {
            return unsupported("YAML 含递归引用（锚点引用了自身所在的映射或序列），本程序不支持".into());
        }
        if !self.done.insert(obj) {
            self.shared = true;
        }
        self.active.insert(obj);
        Ok(())
    }
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "None",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        _ => "str",
    }
}

// ---- 约定测试入口 ----

/// 约定测试用的隐藏入口（环境变量 HB_YAML_PROBE）：从标准输入读 YAML，输出一行 JSON：
/// `{"ok": 值}`、`{"yaml_error": 文字}` 或 `{"unsupported": 说明}`。
/// HB_YAML_PROBE=bytes 按字节读；shared 允许共用对象；其余按文本读（标准输入须为 UTF-8）。
pub const PROBE_ENV: &str = "HB_YAML_PROBE";

pub fn probe_main(mode: &str) -> i32 {
    use std::io::Read;
    let mut data = Vec::new();
    if std::io::stdin().read_to_end(&mut data).is_err() {
        return 2;
    }
    let result = match mode {
        "bytes" => load_bytes(&data),
        _ => match String::from_utf8(data) {
            Ok(text) if mode == "shared" => load_shared(&text),
            Ok(text) => load(&text),
            Err(_) => return 2,
        },
    };
    let out = match result {
        Ok(v) => serde_json::json!({"ok": v}),
        Err(Error::Yaml(s)) => serde_json::json!({"yaml_error": s}),
        Err(Error::Unsupported(s)) => serde_json::json!({"unsupported": s}),
    };
    println!("{out}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn basics() {
        let text = "# c\nmode: rule\nport: 7897\nipv6: true\nratio: 1.5\nempty:\nq: ''\nd: \"a\\u00e9\"\nlist:\n- a\n- 'b'\nnest:\n  x: [1, two, \"3\"]\n  y: {a: 1, b: x}\nproxies:\n  - name: n1\n    type: ss\n  - name: n2\nyes_str: 'yes'\nflag: off\nurl: http://a.b:80/x # note\nkey with space: v\n";
        assert_eq!(
            load(text).unwrap(),
            json!({"mode": "rule", "port": 7897, "ipv6": true, "ratio": 1.5, "empty": null, "q": "", "d": "aé",
                   "list": ["a", "b"], "nest": {"x": [1, "two", "3"], "y": {"a": 1, "b": "x"}},
                   "proxies": [{"name": "n1", "type": "ss"}, {"name": "n2"}], "yes_str": "yes", "flag": false,
                   "url": "http://a.b:80/x", "key with space": "v"})
        );
        assert_eq!(load("").unwrap(), Value::Null);
        assert_eq!(load("a: 1e5\nb: 1.0e+5\nc: 010\nd: 0x1F\ne: 1:30\n").unwrap(), json!({"a": "1e5", "b": 100000.0, "c": 8, "d": 31, "e": 90}));
        assert_eq!(load("a: &x 1\nb: *x\n").unwrap(), json!({"a": 1, "b": 1}));
        assert_eq!(load("a: |\n  x\n  y\nb: >-\n  p\n  q\n").unwrap(), json!({"a": "x\ny\n", "b": "p q"}));
        assert_eq!(load("a: b\n  c\n").unwrap(), json!({"a": "b c"}));
        assert!(matches!(load("1: a\n"), Err(Error::Unsupported(_))));
        assert!(matches!(load("a: 2024-01-01\n"), Err(Error::Unsupported(_))));
        assert!(matches!(load("a: &x [1]\nb: *x\n"), Err(Error::Unsupported(_))));
        assert_eq!(load_shared("a: &x [1]\nb: *x\n").unwrap(), json!({"a": [1], "b": [1]}));
        assert_eq!(
            load("a: &a {xx: 1, y: 1}\nb: &b {xx: 2, y: 2, z: 2}\nc: {<<: [*a, *b]}\n").unwrap(),
            json!({"a": {"xx": 1, "y": 1}, "b": {"xx": 2, "y": 2, "z": 2}, "c": {"xx": 2, "y": 1, "z": 2}})
        );
        assert_eq!(
            load("a:\tb").unwrap_err(),
            Error::Yaml("while scanning for the next token\nfound character '\\t' that cannot start any token\n  in \"<unicode string>\", line 1, column 3:\n    a:\tb\n      ^".into())
        );
    }
}
