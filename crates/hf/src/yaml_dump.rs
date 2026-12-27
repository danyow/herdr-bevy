// 移植自 PyYAML 6.0.4 的 emitter.py、serializer.py、representer.py（https://github.com/yaml/pyyaml），用 Rust 改写。
// MIT，Copyright (c) 2017-2021 Ingy döt Net，Copyright (c) 2006-2016 Kirill Simonov。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 写出 YAML：非 ASCII 原样写出，保持键的顺序，排版与 PyYAML 的 safe_dump 逐字节一致。
//!
//! 只处理 JSON 数据模型（映射、序列、字符串、整数、浮点数、布尔、空值），这正是 Clash 配置经
//! `yaml_load::load` 读回后的全部类型；共用同一对象的别名在读入时已拒绝，因此不会出现锚点和别名。
//! 发射器沿用 PyYAML emitter.py 的状态机（块样式、空集合用流样式、标量样式选择、按宽度折行）。

use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Clone)]
enum Ev {
    StreamStart,
    StreamEnd,
    DocStart,
    DocEnd,
    /// implicit = (按普通标量解析回同一类型, 带引号时按字符串解析回同一类型)
    Scalar { value: String, implicit: (bool, bool) },
    SeqStart,
    SeqEnd,
    MapStart,
    MapEnd,
}

static BOOL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$").unwrap());
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$").unwrap()
});
static INT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$").unwrap()
});
static NULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:~|null|Null|NULL|)$").unwrap());
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$").unwrap()
});

/// `$` 也匹配末尾换行之前：对去掉一个末尾换行的文本再匹配一次。
fn py_match(re: &Regex, text: &str) -> bool {
    re.is_match(text) || text.strip_suffix('\n').is_some_and(|t| re.is_match(t))
}

/// Resolver.resolve(ScalarNode, value, (True, False)) 是否仍得到 str（按首字符挑选隐式解析器）。
fn plain_is_str(value: &str) -> bool {
    let first = value.chars().next();
    let hit = |chars: &str, re: &Regex| match first {
        Some(c) => chars.contains(c) && py_match(re, value),
        None => false,
    };
    if hit("yYnNtTfFoO", &BOOL) || hit("-+0123456789.", &FLOAT) || hit("-+0123456789", &INT) {
        return false;
    }
    if value == "<<" || value == "=" {
        return false;
    }
    // null 解析器登记了 '~'、'n'、'N' 和空串
    if first.is_none() || (matches!(first, Some('~' | 'n' | 'N')) && py_match(&NULL, value)) {
        return false;
    }
    if hit("0123456789", &TIMESTAMP) {
        return false;
    }
    true
}

fn float_text(value: f64) -> String {
    if value.is_nan() {
        return ".nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { ".inf".into() } else { "-.inf".into() };
    }
    let text = crate::pyjson::float_repr(value).to_lowercase();
    if !text.contains('.') && text.contains('e') { text.replacen('e', ".0e", 1) } else { text }
}

fn events(value: &Value, out: &mut Vec<Ev>) {
    match value {
        Value::Null => out.push(Ev::Scalar { value: "null".into(), implicit: (true, false) }),
        Value::Bool(b) => out.push(Ev::Scalar { value: if *b { "true" } else { "false" }.into(), implicit: (true, false) }),
        Value::Number(n) => {
            let text = if n.is_f64() { float_text(n.as_f64().unwrap_or(0.0)) } else { n.to_string() };
            out.push(Ev::Scalar { value: text, implicit: (true, false) });
        }
        Value::String(s) => out.push(Ev::Scalar { value: s.clone(), implicit: (plain_is_str(s), true) }),
        Value::Array(items) => {
            out.push(Ev::SeqStart);
            for item in items {
                events(item, out);
            }
            out.push(Ev::SeqEnd);
        }
        Value::Object(map) => {
            out.push(Ev::MapStart);
            for (k, v) in map {
                out.push(Ev::Scalar { value: k.clone(), implicit: (plain_is_str(k), true) });
                events(v, out);
            }
            out.push(Ev::MapEnd);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    StreamStart,
    FirstDocStart,
    DocStart,
    DocEnd,
    DocRoot,
    Nothing,
    FirstFlowSeqItem,
    FlowSeqItem,
    FirstFlowMapKey,
    FlowMapKey,
    FlowMapSimpleValue,
    FlowMapValue,
    FirstBlockSeqItem,
    BlockSeqItem,
    FirstBlockMapKey,
    BlockMapKey,
    BlockMapSimpleValue,
    BlockMapValue,
}

struct Analysis {
    scalar: Vec<char>,
    empty: bool,
    multiline: bool,
    allow_flow_plain: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_ws(c: char) -> bool {
    matches!(c, '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn analyze(text: &str) -> Analysis {
    let s: Vec<char> = text.chars().collect();
    if s.is_empty() {
        return Analysis { scalar: s, empty: true, multiline: false, allow_flow_plain: false, allow_block_plain: true, allow_single_quoted: true };
    }
    let mut block_ind = false;
    let mut flow_ind = false;
    let mut line_breaks = false;
    let mut special = false;
    let (mut leading_space, mut leading_break, mut trailing_space, mut trailing_break) = (false, false, false, false);
    let (mut break_space, mut space_break) = (false, false);
    if text.starts_with("---") || text.starts_with("...") {
        block_ind = true;
        flow_ind = true;
    }
    let mut preceded_ws = true;
    let mut followed_ws = s.len() == 1 || is_ws(s[1]);
    let mut prev_space = false;
    let mut prev_break = false;
    let n = s.len();
    for (index, &ch) in s.iter().enumerate() {
        if index == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(ch) {
                flow_ind = true;
                block_ind = true;
            }
            if ch == '?' || ch == ':' {
                flow_ind = true;
                if followed_ws {
                    block_ind = true;
                }
            }
            if ch == '-' && followed_ws {
                flow_ind = true;
                block_ind = true;
            }
        } else {
            if ",?[]{}".contains(ch) {
                flow_ind = true;
            }
            if ch == ':' {
                flow_ind = true;
                if followed_ws {
                    block_ind = true;
                }
            }
            if ch == '#' && preceded_ws {
                flow_ind = true;
                block_ind = true;
            }
        }
        if is_break(ch) {
            line_breaks = true;
        }
        let code = ch as u32;
        if !(ch == '\n' || (0x20..=0x7e).contains(&code)) {
            let unicode = (ch == '\u{85}' || (0xa0..=0xd7ff).contains(&code) || (0xe000..=0xfffd).contains(&code) || (0x10000..0x10ffff).contains(&code)) && ch != '\u{feff}';
            if !unicode {
                special = true;
            }
        }
        if ch == ' ' {
            if index == 0 {
                leading_space = true;
            }
            if index == n - 1 {
                trailing_space = true;
            }
            if prev_break {
                break_space = true;
            }
            prev_space = true;
            prev_break = false;
        } else if is_break(ch) {
            if index == 0 {
                leading_break = true;
            }
            if index == n - 1 {
                trailing_break = true;
            }
            if prev_space {
                space_break = true;
            }
            prev_space = false;
            prev_break = true;
        } else {
            prev_space = false;
            prev_break = false;
        }
        preceded_ws = is_ws(ch);
        followed_ws = index + 2 >= n || is_ws(s[index + 2]);
    }
    let mut flow_plain = true;
    let mut block_plain = true;
    let mut single = true;
    if leading_space || leading_break || trailing_space || trailing_break {
        flow_plain = false;
        block_plain = false;
    }
    if break_space {
        flow_plain = false;
        block_plain = false;
        single = false;
    }
    if space_break || special {
        flow_plain = false;
        block_plain = false;
        single = false;
    }
    if line_breaks {
        flow_plain = false;
        block_plain = false;
    }
    if flow_ind {
        flow_plain = false;
    }
    if block_ind {
        block_plain = false;
    }
    Analysis { scalar: s, empty: false, multiline: line_breaks, allow_flow_plain: flow_plain, allow_block_plain: block_plain, allow_single_quoted: single }
}

struct Emitter {
    out: String,
    events: Vec<Ev>,
    pos: usize,
    event: Ev,
    states: Vec<State>,
    state: State,
    indents: Vec<Option<usize>>,
    indent: Option<usize>,
    flow_level: usize,
    root_context: bool,
    simple_key_context: bool,
    column: usize,
    whitespace: bool,
    indention: bool,
    open_ended: bool,
    best_width: usize,
    analysis: Option<Analysis>,
    style: Option<char>,
}

const BEST_INDENT: usize = 2;

impl Emitter {
    fn next_is(&self, f: fn(&Ev) -> bool) -> bool {
        self.events.get(self.pos).is_some_and(f)
    }

    fn increase_indent(&mut self, flow: bool, indentless: bool) {
        self.indents.push(self.indent);
        match self.indent {
            None => self.indent = Some(if flow { BEST_INDENT } else { 0 }),
            Some(i) if !indentless => self.indent = Some(i + BEST_INDENT),
            _ => {}
        }
    }

    fn pop_state(&mut self) {
        self.state = self.states.pop().unwrap_or(State::Nothing);
    }

    fn pop_indent(&mut self) {
        self.indent = self.indents.pop().flatten();
    }

    fn step(&mut self) {
        match self.state {
            State::StreamStart => self.state = State::FirstDocStart,
            State::FirstDocStart | State::DocStart => {
                if matches!(self.event, Ev::DocStart) {
                    // 首个文档总是隐式开始（根节点不会是空字符串标量）。
                    if self.state == State::DocStart {
                        self.write_indent();
                        self.write_indicator("---", true, false, false);
                    }
                    self.state = State::DocRoot;
                } else {
                    if self.open_ended {
                        self.write_indicator("...", true, false, false);
                        self.write_indent();
                    }
                    self.state = State::Nothing;
                }
            }
            State::DocEnd => {
                self.write_indent();
                self.state = State::DocStart;
            }
            State::DocRoot => {
                self.states.push(State::DocEnd);
                self.expect_node(true, false, false);
            }
            State::Nothing => {}
            State::FirstFlowSeqItem | State::FlowSeqItem => {
                if matches!(self.event, Ev::SeqEnd) {
                    self.pop_indent();
                    self.flow_level -= 1;
                    self.write_indicator("]", false, false, false);
                    self.pop_state();
                } else {
                    if self.state == State::FlowSeqItem {
                        self.write_indicator(",", false, false, false);
                    }
                    if self.column > self.best_width {
                        self.write_indent();
                    }
                    self.states.push(State::FlowSeqItem);
                    self.expect_node(false, false, false);
                }
            }
            State::FirstFlowMapKey | State::FlowMapKey => {
                if matches!(self.event, Ev::MapEnd) {
                    self.pop_indent();
                    self.flow_level -= 1;
                    self.write_indicator("}", false, false, false);
                    self.pop_state();
                } else {
                    if self.state == State::FlowMapKey {
                        self.write_indicator(",", false, false, false);
                    }
                    if self.column > self.best_width {
                        self.write_indent();
                    }
                    if self.check_simple_key() {
                        self.states.push(State::FlowMapSimpleValue);
                        self.expect_node(false, true, true);
                    } else {
                        self.write_indicator("?", true, false, false);
                        self.states.push(State::FlowMapValue);
                        self.expect_node(false, true, false);
                    }
                }
            }
            State::FlowMapSimpleValue => {
                self.write_indicator(":", false, false, false);
                self.states.push(State::FlowMapKey);
                self.expect_node(false, true, false);
            }
            State::FlowMapValue => {
                if self.column > self.best_width {
                    self.write_indent();
                }
                self.write_indicator(":", true, false, false);
                self.states.push(State::FlowMapKey);
                self.expect_node(false, true, false);
            }
            State::FirstBlockSeqItem | State::BlockSeqItem => {
                if self.state == State::BlockSeqItem && matches!(self.event, Ev::SeqEnd) {
                    self.pop_indent();
                    self.pop_state();
                } else {
                    self.write_indent();
                    self.write_indicator("-", true, false, true);
                    self.states.push(State::BlockSeqItem);
                    self.expect_node(false, false, false);
                }
            }
            State::FirstBlockMapKey | State::BlockMapKey => {
                if self.state == State::BlockMapKey && matches!(self.event, Ev::MapEnd) {
                    self.pop_indent();
                    self.pop_state();
                } else {
                    self.write_indent();
                    if self.check_simple_key() {
                        self.states.push(State::BlockMapSimpleValue);
                        self.expect_node(false, true, true);
                    } else {
                        self.write_indicator("?", true, false, true);
                        self.states.push(State::BlockMapValue);
                        self.expect_node(false, true, false);
                    }
                }
            }
            State::BlockMapSimpleValue => {
                self.write_indicator(":", false, false, false);
                self.states.push(State::BlockMapKey);
                self.expect_node(false, true, false);
            }
            State::BlockMapValue => {
                self.write_indent();
                self.write_indicator(":", true, false, true);
                self.states.push(State::BlockMapKey);
                self.expect_node(false, true, false);
            }
        }
    }

    fn check_simple_key(&mut self) -> bool {
        match &self.event {
            Ev::Scalar { value, .. } => {
                if self.analysis.is_none() {
                    self.analysis = Some(analyze(value));
                }
                let a = self.analysis.as_ref().unwrap();
                // 长度还要算上准备好的标签（字符串标量是 `!!str`）。
                a.scalar.len() + 5 < 128 && !a.empty && !a.multiline
            }
            Ev::SeqStart => self.next_is(|e| matches!(e, Ev::SeqEnd)),
            Ev::MapStart => self.next_is(|e| matches!(e, Ev::MapEnd)),
            _ => false,
        }
    }

    fn expect_node(&mut self, root: bool, mapping: bool, simple_key: bool) {
        self.root_context = root;
        let _ = mapping;
        self.simple_key_context = simple_key;
        let mapping_context = mapping;
        match self.event.clone() {
            Ev::Scalar { value, implicit } => {
                // process_tag：标量都能隐式解析回原类型，不写标签。
                if self.style.is_none() {
                    self.style = Some(self.choose_style(&value, implicit));
                }
                self.increase_indent(true, false);
                self.process_scalar(&value);
                self.pop_indent();
                self.pop_state();
            }
            Ev::SeqStart => {
                if self.flow_level > 0 || self.next_is(|e| matches!(e, Ev::SeqEnd)) {
                    self.write_indicator("[", true, true, false);
                    self.flow_level += 1;
                    self.increase_indent(true, false);
                    self.state = State::FirstFlowSeqItem;
                } else {
                    let indentless = mapping_context && !self.indention;
                    self.increase_indent(false, indentless);
                    self.state = State::FirstBlockSeqItem;
                }
            }
            Ev::MapStart => {
                if self.flow_level > 0 || self.next_is(|e| matches!(e, Ev::MapEnd)) {
                    self.write_indicator("{", true, true, false);
                    self.flow_level += 1;
                    self.increase_indent(true, false);
                    self.state = State::FirstFlowMapKey;
                } else {
                    self.increase_indent(false, false);
                    self.state = State::FirstBlockMapKey;
                }
            }
            _ => {}
        }
    }

    /// choose_scalar_style：'\0' 表示普通标量。
    fn choose_style(&mut self, value: &str, implicit: (bool, bool)) -> char {
        if self.analysis.is_none() {
            self.analysis = Some(analyze(value));
        }
        let a = self.analysis.as_ref().unwrap();
        if implicit.0
            && !(self.simple_key_context && (a.empty || a.multiline))
            && ((self.flow_level > 0 && a.allow_flow_plain) || (self.flow_level == 0 && a.allow_block_plain))
        {
            return '\0';
        }
        if a.allow_single_quoted && !(self.simple_key_context && a.multiline) {
            return '\'';
        }
        '"'
    }

    fn process_scalar(&mut self, value: &str) {
        if self.analysis.is_none() {
            self.analysis = Some(analyze(value));
        }
        let text = self.analysis.take().unwrap().scalar;
        let split = !self.simple_key_context;
        match self.style.take().unwrap_or('\0') {
            '"' => self.write_double_quoted(&text, split),
            '\'' => self.write_single_quoted(&text, split),
            _ => self.write_plain(&text, split),
        }
    }

    fn write(&mut self, data: &str) {
        self.out.push_str(data);
    }

    fn write_chars(&mut self, data: &[char]) {
        self.column += data.len();
        self.out.extend(data.iter());
    }

    fn write_indicator(&mut self, indicator: &str, need_ws: bool, whitespace: bool, indention: bool) {
        let data = if self.whitespace || !need_ws { indicator.to_string() } else { format!(" {indicator}") };
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.column += data.chars().count();
        self.open_ended = false;
        self.write(&data);
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break(None);
        }
        if self.column < indent {
            self.whitespace = true;
            let data = " ".repeat(indent - self.column);
            self.column = indent;
            self.write(&data);
        }
    }

    fn write_line_break(&mut self, data: Option<char>) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(data.unwrap_or('\n'));
    }

    fn write_single_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("'", true, false, false);
        let (mut spaces, mut breaks) = (false, false);
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > self.best_width && split && start != 0 && end != text.len() {
                        self.write_indent();
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    if text[start] == '\n' {
                        self.write_line_break(None);
                    }
                    for &br in &text[start..end] {
                        self.write_line_break(Some(br));
                    }
                    self.write_indent();
                    start = end;
                }
            } else if (ch.is_none() || ch.is_some_and(|c| c == ' ' || is_break(c) || c == '\'')) && start < end {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if ch == Some('\'') {
                self.column += 2;
                self.write("''");
                start = end + 1;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
        self.write_indicator("'", false, false, false);
    }

    fn write_double_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("\"", true, false, false);
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            let plain_ok = |c: char| {
                let n = c as u32;
                (0x20..=0x7e).contains(&n) || (0xa0..=0xd7ff).contains(&n) || (0xe000..=0xfffd).contains(&n)
            };
            if ch.is_none_or(|c| matches!(c, '"' | '\\' | '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{feff}') || !plain_ok(c)) {
                if start < end {
                    self.write_chars(&text[start..end]);
                    start = end;
                }
                if let Some(c) = ch {
                    let data = match c {
                        '\0' => "\\0".to_string(),
                        '\x07' => "\\a".into(),
                        '\x08' => "\\b".into(),
                        '\t' => "\\t".into(),
                        '\n' => "\\n".into(),
                        '\x0b' => "\\v".into(),
                        '\x0c' => "\\f".into(),
                        '\r' => "\\r".into(),
                        '\x1b' => "\\e".into(),
                        '"' => "\\\"".into(),
                        '\\' => "\\\\".into(),
                        '\u{85}' => "\\N".into(),
                        '\u{a0}' => "\\_".into(),
                        '\u{2028}' => "\\L".into(),
                        '\u{2029}' => "\\P".into(),
                        c if (c as u32) <= 0xff => format!("\\x{:02X}", c as u32),
                        c if (c as u32) <= 0xffff => format!("\\u{:04X}", c as u32),
                        c => format!("\\U{:08X}", c as u32),
                    };
                    self.column += data.chars().count();
                    self.write(&data);
                    start = end + 1;
                }
            }
            if 0 < end && end + 1 < text.len() && (ch == Some(' ') || start >= end) && self.column as isize + (end as isize - start as isize) > self.best_width as isize && split {
                let mut data: String = if start < end { text[start..end].iter().collect() } else { String::new() };
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.column += data.chars().count();
                self.write(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if text[start] == ' ' {
                    self.column += 1;
                    self.write("\\");
                }
            }
            end += 1;
        }
        self.write_indicator("\"", false, false, false);
    }

    fn write_plain(&mut self, text: &[char], split: bool) {
        if self.root_context {
            self.open_ended = true;
        }
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.column += 1;
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        let (mut spaces, mut breaks) = (false, false);
        let (mut start, mut end) = (0usize, 0usize);
        while end <= text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > self.best_width && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        self.write_chars(&text[start..end]);
                    }
                    start = end;
                }
            } else if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    if text[start] == '\n' {
                        self.write_line_break(None);
                    }
                    for &br in &text[start..end] {
                        self.write_line_break(Some(br));
                    }
                    self.write_indent();
                    self.whitespace = false;
                    self.indention = false;
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c)) {
                self.write_chars(&text[start..end]);
                start = end;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
            end += 1;
        }
    }
}

/// 写出 YAML 文本，按 width 折行。
pub fn safe_dump(value: &Value, width: usize) -> String {
    let mut evs = vec![Ev::StreamStart, Ev::DocStart];
    events(value, &mut evs);
    evs.extend([Ev::DocEnd, Ev::StreamEnd]);
    let mut e = Emitter {
        out: String::new(),
        events: evs,
        pos: 0,
        event: Ev::StreamStart,
        states: vec![],
        state: State::StreamStart,
        indents: vec![],
        indent: None,
        flow_level: 0,
        root_context: false,
        simple_key_context: false,
        column: 0,
        whitespace: true,
        indention: true,
        open_ended: false,
        best_width: if width > BEST_INDENT * 2 { width } else { 80 },
        analysis: None,
        style: None,
    };
    while e.pos < e.events.len() {
        e.event = e.events[e.pos].clone();
        e.pos += 1;
        e.step();
    }
    e.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fuzz_file() {
        let Ok(path) = std::env::var("YAML_FUZZ") else { return };
        let text = std::fs::read_to_string(&path).unwrap();
        let mut out = Vec::new();
        for line in text.lines() {
            let (w, j) = line.split_once(' ').unwrap();
            let v: Value = serde_json::from_str(j).unwrap();
            out.push(serde_json::to_string(&safe_dump(&v, w.parse().unwrap())).unwrap());
        }
        std::fs::write(format!("{path}.out"), out.join("\n")).unwrap();
    }

    #[test]
    fn like_pyyaml() {
        let v = json!({"a": 1, "b": [1, "x", {"c": null, "d": []}], "e": {}, "f": "yes", "g": "", "h": "a: b", "i": 1.5, "j": "🏠 自建", "k": [[1, 2], "- x"]});
        assert_eq!(
            safe_dump(&v, 80),
            "a: 1\nb:\n- 1\n- x\n- c: null\n  d: []\ne: {}\nf: 'yes'\ng: ''\nh: 'a: b'\ni: 1.5\nj: 🏠 自建\nk:\n- - 1\n  - 2\n- '- x'\n"
        );
        assert_eq!(safe_dump(&json!({"t": "a\tb", "n": "x\ny"}), 80), "t: \"a\\tb\"\nn: 'x\n\n  y'\n");
    }
}
