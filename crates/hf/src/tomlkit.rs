// 移植自 tomlkit 0.15.3 的 parser.py、container.py、items.py（https://github.com/python-poetry/tomlkit），用 Rust 改写。
// MIT，Copyright (c) 2018 Sébastien Eustace。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 保留原样的 TOML 编辑：解析、增删改、原样输出。
//!
//! 改写 fleet.toml 时，空行、注释的归属和新表的位置都由 Container 的规则决定。规则来自 tomlkit 0.15 的
//! parser.py、container.py、items.py，只实现用得到的部分；数据结构也沿用它的划分（Container 的 body/_map/键顺序、
//! Trivia、Key 的原文），输出与 tomlkit 逐字节一致（由 testdata 里的差分语料守住）。
//!
//! 乱序表（同一张表被其他表隔开，tomlkit 用 OutOfOrderTableProxy）按 container.py 建模，
//! 包括代理套代理、片段删空后的处理、内部容器的装饰性空行与把代理转换成新表时对子对象的改动；
//! CRLF 换行、文件末尾无换行、会被重排的写法也在语料里。
//!
//! 返回 `Err(Unsupported)` 的情形：不是合法 TOML（先用 toml 解析校验）、无法完成的操作
//! （键已存在、往点分键里放表、乱序表的片段合并不了、删除只在容器里而不在表的键集里的键等），
//! 以及极少数没有支持的对象共享情形（错误文字以“对象已不在文档里”等开头）。调用方应在任何副作用之前报错。

#![allow(dead_code)]

use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub type Res<T> = Result<T, Unsupported>;

fn unsupported<T>(msg: impl Into<String>) -> Res<T> {
    Err(Unsupported(msg.into()))
}

// ---- 基本元素 ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trivia {
    pub indent: String,
    pub comment_ws: String,
    pub comment: String,
    pub trail: String,
}

impl Trivia {
    pub fn new() -> Trivia {
        Trivia { indent: String::new(), comment_ws: String::new(), comment: String::new(), trail: "\n".into() }
    }
    fn empty_trail() -> Trivia {
        Trivia { trail: String::new(), ..Trivia::new() }
    }
}

impl Default for Trivia {
    fn default() -> Self {
        Trivia::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    Bare,
    Basic,
    Literal,
}

/// SingleKey：键名、引号类型、原文（含两侧空白）、与值之间的分隔（` = `）、是否为点分键的前缀段。
#[derive(Debug, Clone)]
pub struct Key {
    pub key: String,
    pub t: KeyType,
    pub original: String,
    pub sep: String,
    pub dotted: bool,
}

impl Key {
    /// SingleKey(k)：按需加引号。
    pub fn new(k: &str) -> Key {
        let bare = !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if bare {
            Key { key: k.into(), t: KeyType::Bare, original: k.into(), sep: " = ".into(), dotted: false }
        } else {
            Key { key: k.into(), t: KeyType::Basic, original: format!("\"{}\"", escape_basic(k)), sep: " = ".into(), dotted: false }
        }
    }
}

/// 解析得到的键：一段或多段（点分键）。
#[derive(Debug, Clone)]
struct PKey {
    parts: Vec<Key>,
    sep: String,
}

impl PKey {
    fn single(k: Key) -> PKey {
        PKey { parts: vec![k], sep: String::new() }
    }
    fn names(&self) -> Vec<String> {
        self.parts.iter().map(|k| k.key.clone()).collect()
    }
    fn as_string(&self) -> String {
        if self.parts.len() == 1 {
            return self.parts[0].original.clone();
        }
        self.parts.iter().map(|k| k.original.as_str()).collect::<Vec<_>>().join(".")
    }
    fn is_multi(&self) -> bool {
        self.parts.len() > 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrType {
    Slb,
    Mlb,
    Sll,
    Mll,
}

impl StrType {
    fn delim(self) -> &'static str {
        match self {
            StrType::Slb => "\"",
            StrType::Mlb => "\"\"\"",
            StrType::Sll => "'",
            StrType::Mll => "'''",
        }
    }
    fn unit(self) -> char {
        self.delim().chars().next().unwrap()
    }
    fn is_basic(self) -> bool {
        matches!(self, StrType::Slb | StrType::Mlb)
    }
    fn is_multiline(self) -> bool {
        matches!(self, StrType::Mlb | StrType::Mll)
    }
    fn toggle(self) -> StrType {
        match self {
            StrType::Slb => StrType::Mlb,
            StrType::Mlb => StrType::Slb,
            StrType::Sll => StrType::Mll,
            StrType::Mll => StrType::Sll,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Table {
    pub body: Container,
    pub aot_element: bool,
    pub super_table: Option<bool>,
    pub name: Option<String>,
    pub display_name: Option<String>,
    /// 容器里有、但表自身的键集里没有的键：表数组后补的子表直接并进最后一个元素的容器，
    /// 没经过表的追加。删除这些键时报不支持。
    dict_missing: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct InlineTable {
    pub body: Container,
    pub new: bool,
}

#[derive(Debug, Clone)]
pub struct AoT {
    pub body: Vec<Item>,
    pub name: Option<String>,
    pub parsed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Group {
    indent: Option<String>,
    value: Option<Item>,
    comma: Option<String>,
    comment: Option<Item>,
}

impl Group {
    fn is_whitespace(&self) -> bool {
        self.value.is_none() && self.comment.is_none()
    }
    fn nonempty(&self) -> bool {
        self.indent.is_some() || self.value.is_some() || self.comma.is_some() || self.comment.is_some()
    }
    fn has_real_value(&self) -> bool {
        self.value.as_ref().is_some_and(|v| !matches!(v.kind, Kind::Null))
    }
}

#[derive(Debug, Clone)]
pub struct Array {
    groups: Vec<Group>,
    pub multiline: bool,
}

#[derive(Debug, Clone)]
pub enum Kind {
    Ws(String),
    Comment,
    Null,
    Str { t: StrType, value: String, original: String },
    Int { raw: String, value: i128 },
    Float { raw: String },
    Bool(bool),
    Date { raw: String },
    Array(Array),
    Inline(InlineTable),
    Table(Table),
    AoT(AoT),
}

/// 一个条目。id 是对象的身份：克隆保留 id（同一个对象移到别处），新建的条目取新 id；
/// 乱序表代理、视图都按 id 找回文档里的活对象。
#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub trivia: Trivia,
    pub(crate) id: u64,
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn new_id() -> u64 {
    NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Item {
    fn with(kind: Kind, trivia: Trivia) -> Item {
        Item { kind, trivia, id: new_id() }
    }
    fn new(kind: Kind) -> Item {
        Item::with(kind, Trivia::new())
    }
    fn ws(s: impl Into<String>) -> Item {
        Item::with(Kind::Ws(s.into()), Trivia::new())
    }
    fn null() -> Item {
        Item::with(Kind::Null, Trivia::empty_trail())
    }
    fn is_ws(&self) -> bool {
        matches!(self.kind, Kind::Ws(_))
    }
    fn is_null(&self) -> bool {
        matches!(self.kind, Kind::Null)
    }
    fn is_table(&self) -> bool {
        matches!(self.kind, Kind::Table(_))
    }
    fn is_aot(&self) -> bool {
        matches!(self.kind, Kind::AoT(_))
    }
    fn is_tableish(&self) -> bool {
        self.is_table() || self.is_aot()
    }
    pub fn as_table(&self) -> Option<&Table> {
        match &self.kind {
            Kind::Table(t) => Some(t),
            _ => None,
        }
    }
    pub fn as_table_mut(&mut self) -> Option<&mut Table> {
        match &mut self.kind {
            Kind::Table(t) => Some(t),
            _ => None,
        }
    }
    /// 标准表或内联表的内容。
    pub fn body(&self) -> Option<&Container> {
        match &self.kind {
            Kind::Table(t) => Some(&t.body),
            Kind::Inline(t) => Some(&t.body),
            _ => None,
        }
    }
    pub fn body_mut(&mut self) -> Option<&mut Container> {
        match &mut self.kind {
            Kind::Table(t) => Some(&mut t.body),
            Kind::Inline(t) => Some(&mut t.body),
            _ => None,
        }
    }
    pub fn is_dict(&self) -> bool {
        matches!(self.kind, Kind::Table(_) | Kind::Inline(_))
    }
    pub fn is_list(&self) -> bool {
        matches!(self.kind, Kind::Array(_) | Kind::AoT(_))
    }
    /// 字符串的值。
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            Kind::Str { value, .. } => Some(value),
            _ => None,
        }
    }
    /// 标量的文本；表与数组返回 None。
    pub fn py_str(&self) -> Option<String> {
        match &self.kind {
            Kind::Str { value, .. } => Some(value.clone()),
            Kind::Int { value, .. } => Some(value.to_string()),
            Kind::Bool(b) => Some(if *b { "True" } else { "False" }.into()),
            Kind::Float { raw } => {
                let clean: String = raw.chars().filter(|c| *c != '_').collect();
                let v: f64 = match clean.trim_start_matches('+') {
                    "inf" => f64::INFINITY,
                    "-inf" => f64::NEG_INFINITY,
                    "nan" | "-nan" => f64::NAN,
                    s => s.parse().ok()?,
                };
                Some(crate::pyjson::float_repr(v).replace("Infinity", "inf").replace("NaN", "nan"))
            }
            _ => None,
        }
    }
    /// 数组或表数组的元素。
    pub fn elements(&self) -> Vec<&Item> {
        match &self.kind {
            Kind::Array(a) => a.groups.iter().filter_map(|g| g.value.as_ref()).filter(|v| !v.is_null()).collect(),
            Kind::AoT(a) => a.body.iter().collect(),
            _ => Vec::new(),
        }
    }
    pub fn element_mut(&mut self, index: usize) -> Option<&mut Item> {
        match &mut self.kind {
            Kind::Array(a) => {
                let gi = a.index_map().get(index).copied()?;
                a.groups[gi].value.as_mut()
            }
            Kind::AoT(a) => a.body.get_mut(index),
            _ => None,
        }
    }

    pub fn as_string(&self) -> String {
        match &self.kind {
            Kind::Ws(s) => s.clone(),
            Kind::Comment => format!("{}{}{}", self.trivia.indent, self.trivia.comment, self.trivia.trail),
            Kind::Null => String::new(),
            Kind::Str { t, original, .. } => format!("{}{}{}", t.delim(), original, t.delim()),
            Kind::Int { raw, .. } | Kind::Float { raw } | Kind::Date { raw } => raw.clone(),
            Kind::Bool(b) => if *b { "true" } else { "false" }.into(),
            Kind::Array(a) => a.as_string(&self.trivia),
            Kind::Inline(t) => t.as_string(),
            Kind::Table(t) => t.body.as_string(),
            Kind::AoT(a) => a.body.iter().map(|t| t.as_string()).collect(),
        }
    }
}

fn table_item(table: Table, trivia: Trivia) -> Item {
    Item::with(Kind::Table(table), trivia)
}

impl Table {
    pub fn new(super_table: Option<bool>) -> Table {
        Table { body: Container::new(false), aot_element: false, super_table, name: None, display_name: None, dict_missing: Vec::new() }
    }
    fn parsed(body: Container, aot: bool, super_table: Option<bool>, name: Option<String>, display: Option<String>) -> Table {
        Table { body, aot_element: aot, super_table, name, display_name: display, dict_missing: Vec::new() }
    }
}

// ---- 转义 ----

const SLB_EXTRA: &[char] = &['"', '\\'];

/// escape_string(s, _basic_escapes)：控制字符、引号与反斜杠。
pub fn escape_basic(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\u{8}' => out += "\\b",
            '\t' => out += "\\t",
            '\n' => out += "\\n",
            '\u{c}' => out += "\\f",
            '\r' => out += "\\r",
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    let _ = SLB_EXTRA;
    out
}

/// String.from_raw(value)：单行基本字符串。
pub fn string_item(value: &str) -> Item {
    Item::new(Kind::Str { t: StrType::Slb, value: value.into(), original: escape_basic(value) })
}

// ---- 取值到条目 ----

/// 可以写入文档的值。
#[derive(Debug, Clone)]
pub enum PyVal {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<PyVal>),
    Dict(Vec<(String, PyVal)>),
    /// 已有的条目（例如从别处取下的表），或 [`new_table`]、[`new_inline_table`]、[`new_array`] 构造的条目。
    Item(Item),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    None,
    Table,
    Inline,
    Array,
    AoT,
}

/// 新建标准表。
pub fn new_table(super_table: Option<bool>) -> PyVal {
    PyVal::Item(table_item(Table::new(super_table), Trivia::new()))
}

/// 新建内联表。
pub fn new_inline_table() -> PyVal {
    PyVal::Item(Item::new(Kind::Inline(InlineTable { body: Container::new(false), new: true })))
}

/// 新建数组。
pub fn new_array() -> PyVal {
    PyVal::Item(Item::new(Kind::Array(Array { groups: Vec::new(), multiline: false })))
}

fn to_item(value: PyVal, parent: Parent) -> Res<Item> {
    Ok(match value {
        PyVal::Item(item) => item,
        PyVal::Bool(b) => Item::new(Kind::Bool(b)),
        PyVal::Int(i) => Item::new(Kind::Int { raw: i.to_string(), value: i as i128 }),
        PyVal::Float(f) => {
            if !f.is_finite() {
                return unsupported("非有限浮点数");
            }
            Item::new(Kind::Float { raw: crate::pyjson::float_repr(f) })
        }
        PyVal::Str(s) => string_item(&s),
        PyVal::Dict(entries) => {
            if matches!(parent, Parent::Array | Parent::Inline) {
                let mut val = Item::new(Kind::Inline(InlineTable { body: Container::new(false), new: false }));
                for (k, v) in entries {
                    let it = to_item(v, Parent::Inline)?;
                    inline_setitem(&mut val, &k, it)?;
                }
                val
            } else {
                let mut val = table_item(Table::new(None), Trivia::new());
                for (k, v) in entries {
                    let it = to_item(v, Parent::Table)?;
                    table_setitem(&mut val, &k, it)?;
                }
                val
            }
        }
        PyVal::List(values) => {
            let aot = !values.is_empty()
                && values.iter().all(|v| matches!(v, PyVal::Dict(_)))
                && matches!(parent, Parent::None | Parent::Table);
            if aot {
                let mut a = Item::with(Kind::AoT(AoT { body: Vec::new(), name: None, parsed: false }), Trivia::empty_trail());
                for v in values {
                    let PyVal::Dict(mut entries) = v else { unreachable!() };
                    // 表数组的元素：值为字典的键排在最后（稳定排序）。
                    entries.sort_by_key(|(_, v)| matches!(v, PyVal::Dict(_)));
                    let mut table = Item::new(Kind::Table(Table { aot_element: true, ..Table::new(None) }));
                    for (k, v) in entries {
                        let it = to_item(v, Parent::Table)?;
                        table_setitem(&mut table, &k, it)?;
                    }
                    aot_append(&mut a, table);
                }
                a
            } else {
                let mut a = Item::new(Kind::Array(Array { groups: Vec::new(), multiline: false }));
                for v in values {
                    let it = if let PyVal::Dict(entries) = v {
                        let mut table = Item::new(Kind::Inline(InlineTable { body: Container::new(false), new: true }));
                        for (k, v) in entries {
                            let mut it = to_item(v, Parent::Inline)?;
                            it.trivia.trail = String::new();
                            inline_setitem(&mut table, &k, it)?;
                        }
                        table
                    } else {
                        to_item(v, Parent::Array)?
                    };
                    array_append(&mut a, it);
                }
                a
            }
        }
    })
}

fn aot_append(aot_item: &mut Item, mut value: Item) {
    let indent = aot_item.trivia.indent.clone();
    let Kind::AoT(aot) = &mut aot_item.kind else { return };
    if let Some(sp) = space_run(&indent) {
        let (head, rest) = split_nonspace(&value.trivia.indent);
        value.trivia.indent = format!("{head}{sp}{rest}");
    }
    // 空表视为没有前一张表。
    let prev = aot.body.last().is_some_and(|t| t.body().is_some_and(|b| !b.is_empty()));
    if !aot.parsed && prev && !value.trivia.indent.contains('\n') {
        value.trivia.indent = format!("\n{}", value.trivia.indent);
    }
    aot.body.push(value);
}

/// re.match(r"(?s)^[^ ]*([ ]+).*$", s) 的第一组。
fn space_run(s: &str) -> Option<String> {
    let start = s.find(' ')?;
    let run: String = s[start..].chars().take_while(|c| *c == ' ').collect();
    Some(run)
}

/// re.match("(?s)^([^ ]*)(.*)$", s) 的两组。
fn split_nonspace(s: &str) -> (String, String) {
    match s.find(' ') {
        Some(i) => (s[..i].to_string(), s[i..].to_string()),
        None => (s.to_string(), String::new()),
    }
}

// ---- Array ----

impl Array {
    fn from_items(values: Vec<Item>) -> Array {
        Array { groups: group_values(values), multiline: false }
    }

    fn index_map(&self) -> Vec<usize> {
        self.groups.iter().enumerate().filter(|(_, g)| g.has_real_value()).map(|(i, _)| i).collect()
    }

    fn len(&self) -> usize {
        self.index_map().len()
    }

    fn iter_items(&self) -> Vec<Item> {
        let mut out = Vec::new();
        for g in &self.groups {
            if let Some(i) = &g.indent {
                out.push(Item::ws(i.clone()));
            }
            if let Some(v) = &g.value {
                out.push(v.clone());
            }
            if let Some(c) = &g.comma {
                out.push(Item::ws(c.clone()));
            }
            if let Some(c) = &g.comment {
                out.push(c.clone());
            }
        }
        out
    }

    fn as_string(&self, trivia: &Trivia) -> String {
        if !self.multiline || self.groups.is_empty() {
            let rendered = self.iter_items();
            let mut inner: String = rendered.iter().map(|v| v.as_string()).collect();
            if rendered.last().is_some_and(|v| matches!(v.kind, Kind::Comment)) {
                inner += "\n";
                inner += &trivia.indent;
            }
            return format!("[{inner}]");
        }
        let mut s = String::from("[\n");
        for g in &self.groups {
            let Some(v) = &g.value else { continue };
            s += &trivia.indent;
            s += "    ";
            s += &v.as_string();
            if !v.is_null() {
                s += ",";
            }
            if let Some(c) = &g.comment {
                s += &c.as_string();
            }
            s += "\n";
        }
        s += &trivia.indent;
        s += "]";
        s
    }
}

fn group_values(values: Vec<Item>) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut this = Group::default();
    let mut start_new = false;
    for item in values {
        match &item.kind {
            Kind::Ws(s) => {
                if !s.contains(',') || start_new {
                    groups.push(std::mem::take(&mut this));
                    this = Group { indent: Some(s.clone()), ..Group::default() };
                    start_new = false;
                } else {
                    if this.value.is_none() {
                        this.value = Some(Item::null());
                    }
                    this.comma = Some(s.clone());
                }
            }
            Kind::Comment => {
                if this.value.is_none() {
                    this.value = Some(Item::null());
                }
                this.comment = Some(item);
                start_new = true;
            }
            _ => {
                if this.value.is_none() {
                    this.value = Some(item);
                } else {
                    groups.push(std::mem::take(&mut this));
                    this = Group { value: Some(item), ..Group::default() };
                }
            }
        }
    }
    groups.push(this);
    groups.into_iter().filter(Group::nonempty).collect()
}

fn array_append(arr: &mut Item, it: Item) {
    let Kind::Array(a) = &mut arr.kind else { return };
    let pos = a.len();
    array_insert(a, pos, it);
}

/// Array.insert(pos, value)。
fn array_insert(a: &mut Array, pos: usize, it: Item) {
    let length = a.len();
    let mut default_indent = " ".to_string();
    let idx;
    if pos < length {
        idx = a.index_map()[pos];
    } else {
        let mut i = a.groups.len();
        if i >= 1 && a.groups[i - 1].is_whitespace() {
            i -= 1;
            if a.groups[i].indent.as_ref().is_some_and(|s| s.contains('\n')) {
                default_indent = "\n    ".into();
            }
        }
        idx = i;
    }
    let mut indent: Option<String> = None;
    let mut comma: Option<String> = if pos < length { Some(",".into()) } else { None };
    if idx < a.groups.len() && !a.groups[idx].is_whitespace() {
        indent = a.groups[idx].indent.clone();
    }
    if idx > 0 {
        let last = &mut a.groups[idx - 1];
        if indent.is_none() {
            indent = last.indent.clone();
        }
        let last_is_value = !last.value.as_ref().is_some_and(Item::is_null);
        if last_is_value && default_indent.contains('\n') {
            comma = last.comma.clone();
        }
        let comma_in_indent = indent.as_ref().is_some_and(|s| s.contains(','));
        if last.comma.is_none() && last_is_value && !comma_in_indent {
            last.comma = Some(",".into());
        }
    }
    if indent.as_ref().is_some_and(|s| s.contains(',')) {
        comma = None;
    }
    if indent.is_none() && (idx > 0 || default_indent.contains('\n')) {
        indent = Some(default_indent);
    }
    a.groups.insert(idx, Group { value: Some(it), indent, comma, comment: None });
}

/// Array.__setitem__(index, value)。
pub fn array_setitem(arr: &mut Item, index: usize, value: PyVal) -> Res<()> {
    let it = to_item(value, Parent::Array)?;
    let Kind::Array(a) = &mut arr.kind else { return unsupported("不是数组") };
    let Some(&gi) = a.index_map().get(index) else { return unsupported("下标越界") };
    a.groups[gi].value = Some(it);
    Ok(())
}

/// array.append(value)。
pub fn array_push(arr: &mut Item, value: PyVal) -> Res<()> {
    let it = to_item(value, Parent::Array)?;
    if !matches!(arr.kind, Kind::Array(_)) {
        return unsupported("不是数组");
    }
    array_append(arr, it);
    Ok(())
}

/// Array.__delitem__(index)。
pub fn array_delitem(arr: &mut Item, index: usize) -> Res<()> {
    let Kind::Array(a) = &mut arr.kind else { return unsupported("不是数组") };
    let Some(&idx) = a.index_map().get(index) else { return unsupported("下标越界") };
    let group_rm = a.groups.remove(idx);
    if idx == 0 && !a.groups.is_empty() {
        if let Some(ind) = &a.groups[0].indent {
            if !ind.is_empty() && !ind.contains('\n') {
                a.groups[0].indent = None;
            }
        }
    }
    let comma_in_indent = group_rm.indent.as_ref().is_some_and(|s| s.contains(','));
    let comma_in_comma = group_rm.comma.as_ref().is_some_and(|s| s.contains(','));
    if comma_in_indent && comma_in_comma {
        if let Some(group) = a.groups.get_mut(idx) {
            match &mut group.indent {
                None => group.indent = Some(",".into()),
                Some(s) if !s.contains(',') => {
                    if let Some(n) = s.find('\n') {
                        s.insert(n + 1, ',');
                    } else {
                        s.insert(0, ',');
                    }
                }
                _ => {}
            }
        }
    } else if !comma_in_indent && !comma_in_comma {
        for group in a.groups[idx..].iter_mut() {
            if let Some(s) = &mut group.indent {
                if s.contains(',') {
                    *s = s.replacen(',', "", 1);
                    break;
                }
            }
        }
    }
    if let Some(rm_indent) = group_rm.indent.as_ref().filter(|s| s.contains('\n')) {
        if let Some(group) = a.groups.get_mut(idx) {
            if !group.indent.as_ref().is_some_and(|s| s.contains('\n')) {
                group.indent = Some(rm_indent.clone());
            }
        }
    }
    if let Some(v) = a.groups.last_mut() {
        if !v.is_whitespace() {
            v.comma = None;
        }
    }
    Ok(())
}

// ---- InlineTable ----

impl InlineTable {
    fn as_string(&self) -> String {
        let body = &self.body.body;
        let mut buf = String::from("{");
        let mut emitted_key = false;
        let mut needs_separator = false;
        let mut has_explicit_commas = false;
        let mut last_item_idx: Option<usize> = None;
        let mut last_null_idx: isize = -1;
        for (i, (k, v)) in body.iter().enumerate() {
            if k.is_some() {
                last_item_idx = Some(i);
            } else if let Kind::Ws(s) = &v.kind {
                if s.contains(',') {
                    has_explicit_commas = true;
                }
            }
            if v.is_null() {
                last_null_idx = i as isize;
            }
        }
        let mut pending_separator = false;
        let mut last_value_end = buf.len();
        for (i, (k, v)) in body.iter().enumerate() {
            let Some(k) = k else {
                if let Kind::Ws(s) = &v.kind {
                    if s.contains(',') {
                        if !emitted_key {
                            buf += &s.replacen(',', "", 1);
                            continue;
                        }
                        let has_following_null = last_null_idx > i as isize;
                        let has_following_key = last_item_idx.is_some_and(|l| l > i);
                        if has_following_null && !has_following_key {
                            buf += &s.replacen(',', "", 1);
                            continue;
                        }
                        if pending_separator {
                            buf += &s.replacen(',', "", 1);
                            continue;
                        }
                        pending_separator = true;
                    }
                }
                if i == body.len() - 1 {
                    if self.new {
                        buf = buf.trim_end_matches([',', ' ']).to_string();
                    } else if !has_explicit_commas || v.as_string().contains(',') {
                        buf = buf.trim_end_matches(',').to_string();
                    }
                }
                let vs = v.as_string();
                buf += &vs;
                if vs.contains(',') {
                    needs_separator = false;
                }
                continue;
            };
            if has_explicit_commas && needs_separator {
                let following = format!("{}{}", &buf[last_value_end..], v.trivia.indent);
                let separator = if following.starts_with(' ') { "," } else { ", " };
                buf = format!("{}{}{}", &buf[..last_value_end], separator, &buf[last_value_end..]);
                needs_separator = false;
            }
            let v_trail = v.trivia.trail.replace('\n', "");
            let rendered = if let (true, Kind::Table(t)) = (k.dotted, &v.kind) {
                render_dotted(k, t).join(", ")
            } else {
                format!("{}{}{}{}", k.original, if k.dotted { "." } else { "" }, k.sep, v.as_string())
            };
            buf += &v.trivia.indent;
            buf += &rendered;
            last_value_end = buf.len();
            buf += &v.trivia.comment;
            buf += &v_trail;
            emitted_key = true;
            pending_separator = false;
            if has_explicit_commas {
                needs_separator = true;
            }
            if !has_explicit_commas && last_item_idx.is_some_and(|l| i < l) {
                buf += ",";
                if self.new {
                    buf += " ";
                }
            }
        }
        buf += "}";
        buf
    }
}

fn render_dotted(key: &Key, table: &Table) -> Vec<String> {
    let prefix = format!("{}.{}", key.original, key.sep);
    let mut parts = Vec::new();
    if !table.body.body.iter().any(|(k, _)| k.is_some()) {
        return vec![format!("{} = {{}}", key.original)];
    }
    for (k, v) in &table.body.body {
        let Some(k) = k else { continue };
        if let Kind::Table(t) = &v.kind {
            parts.extend(render_dotted(k, t).into_iter().map(|s| format!("{prefix}{s}")));
        } else {
            let trail = v.trivia.trail.replace('\n', "");
            parts.push(format!("{prefix}{}{}{}{}{}{}{}", v.trivia.indent, k.original, k.sep, v.as_string(), v.trivia.comment_ws, v.trivia.comment, trail));
        }
    }
    parts
}

// ---- Container ----

#[derive(Debug, Clone)]
pub struct Container {
    pub body: Vec<(Option<Key>, Item)>,
    map: HashMap<String, Vec<usize>>,
    order: Vec<String>,
    parsed: bool,
    table_keys: Vec<String>,
    /// 从容器里删掉或被替换掉的条目（这些对象仍可能被乱序表代理或视图引用），
    /// 带删除序号；只用于按 id 找回脱离文档的对象，不参与输出。
    removed: Vec<(u64, Item)>,
}

fn ends_with_whitespace(it: &Item) -> bool {
    match &it.kind {
        Kind::Ws(_) => true,
        Kind::Table(t) => t.body.previous_item(None).is_some_and(ends_with_whitespace),
        Kind::AoT(a) => a.body.last().is_some_and(ends_with_whitespace),
        _ => false,
    }
}

fn is_empty_aot(item: &Item) -> bool {
    matches!(&item.kind, Kind::AoT(a) if a.body.is_empty())
}

pub fn is_super_table(t: &Table) -> bool {
    if let Some(s) = t.super_table {
        return s;
    }
    if t.body.order.is_empty() {
        return false;
    }
    for k in &t.body.order {
        let idx = &t.body.map[k];
        if idx.len() > 1 {
            return false;
        }
        let (real_key, child) = &t.body.body[idx[0]];
        if !child.is_tableish() || real_key.as_ref().is_none_or(|k| k.dotted) {
            return false;
        }
    }
    true
}

fn emits_header(key: &Key, table: &Table) -> bool {
    !is_super_table(table)
        || (table.body.body.iter().any(|(_, v)| !matches!(v.kind, Kind::Table(_) | Kind::AoT(_) | Kind::Ws(_) | Kind::Null)) && !key.dotted)
        || (table.body.body.iter().any(|(k, v)| v.is_table() && k.as_ref().is_some_and(|k| k.dotted)) && !key.dotted)
}

fn header_less_aots(body: &[(Option<Key>, Item)], prefix: &str, found: &mut Vec<(String, Trivia)>) {
    for (k, v) in body {
        let Some(k) = k else { continue };
        let path = if prefix.is_empty() { k.original.clone() } else { format!("{prefix}.{}", k.original) };
        if is_empty_aot(v) {
            found.push((path, v.trivia.clone()));
        } else if let Kind::Table(t) = &v.kind {
            if !emits_header(k, t) {
                header_less_aots(&t.body.body, &path, found);
            }
        }
    }
}

fn render_empty_aots(body: &[(Option<Key>, Item)]) -> String {
    let mut found = Vec::new();
    header_less_aots(body, "", &mut found);
    found
        .into_iter()
        .map(|(key, t)| format!("{}{} = []{}{}{}", t.indent, key, t.comment_ws, t.comment, if t.trail.is_empty() { "\n" } else { &t.trail }))
        .collect()
}

fn invalidate_display_name(item: &mut Item) {
    match &mut item.kind {
        Kind::Table(t) => {
            t.display_name = None;
            let order = t.body.order.clone();
            for k in order {
                let idx = t.body.map[&k].clone();
                if idx.len() == 1 {
                    invalidate_display_name(&mut t.body.body[idx[0]].1);
                }
            }
        }
        Kind::AoT(a) => {
            for child in &mut a.body {
                invalidate_display_name(child);
            }
        }
        _ => {}
    }
}

fn strip_spaces(s: &str) -> &str {
    s.trim_matches(' ')
}

fn needs_newline(cur: &str, v: &Item) -> bool {
    let s = strip_spaces(cur);
    !s.is_empty() && !s.ends_with('\n') && !v.trivia.indent.contains('\n')
}

impl Container {
    pub fn new(parsed: bool) -> Container {
        Container { body: Vec::new(), map: HashMap::new(), order: Vec::new(), parsed, table_keys: Vec::new(), removed: Vec::new() }
    }

    /// 键（顺序：首次插入的位置，删除后重新插入排到最后）。
    pub fn keys(&self) -> Vec<String> {
        self.order.clone()
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// container[key]；乱序表不支持。
    pub fn get(&self, key: &str) -> Res<Option<&Item>> {
        match self.map.get(key) {
            None => Ok(None),
            Some(idx) if idx.len() > 1 => unsupported(format!("乱序表 {key}")),
            Some(idx) => Ok(Some(&self.body[idx[0]].1)),
        }
    }

    pub fn get_mut(&mut self, key: &str) -> Res<Option<&mut Item>> {
        match self.map.get(key) {
            None => Ok(None),
            Some(idx) if idx.len() > 1 => unsupported(format!("乱序表 {key}")),
            Some(idx) => {
                let i = idx[0];
                Ok(Some(&mut self.body[i].1))
            }
        }
    }

    fn order_set(&mut self, key: &str) {
        if !self.order.iter().any(|k| k == key) {
            self.order.push(key.to_string());
        }
    }

    fn order_del(&mut self, key: &str) {
        self.order.retain(|k| k != key);
    }

    fn previous_item_with_index(&self, idx: Option<usize>) -> Option<(usize, &Item)> {
        let end = match idx {
            Some(i) if i <= self.body.len() => i,
            _ => self.body.len(),
        };
        (0..end).rev().find(|&i| !self.body[i].1.is_null()).map(|i| (i, &self.body[i].1))
    }

    fn previous_item(&self, idx: Option<usize>) -> Option<&Item> {
        self.previous_item_with_index(idx).map(|(_, v)| v)
    }

    fn handle_dotted_key(&mut self, key: PKey, value: Item) -> Res<()> {
        if value.is_tableish() {
            return unsupported("Can't add a table to a dotted key");
        }
        let mut parts = key.parts;
        let mut name = parts.remove(0);
        let mut last = parts.pop().unwrap();
        name.dotted = true;
        last.sep = key.sep;
        let super_table = || table_item(Table::parsed(Container::new(true), false, Some(true), None, None), Trivia::new());
        // 自内向外：最内层的超级表装值，每个中间段再包一层。
        let mut inner = super_table();
        table_append(&mut inner, Some(last), value)?;
        for mut mid in parts.into_iter().rev() {
            mid.dotted = true;
            let mut t = super_table();
            table_append(&mut t, Some(mid), inner)?;
            inner = t;
        }
        self.append(Some(name), inner, true)
    }

    fn get_last_index_before_table(&self) -> usize {
        let mut last_index: isize = -1;
        for (i, (k, v)) in self.body.iter().enumerate() {
            if v.is_null() {
                continue;
            }
            if v.is_ws() {
                continue; // 解析得到的空白都不是 fixed
            }
            if v.is_tableish() && k.as_ref().is_some_and(|k| !k.dotted) {
                break;
            }
            if let (Kind::Table(t), Some(k)) = (&v.kind, k) {
                if k.dotted && renders_table_header(t) {
                    break;
                }
            }
            last_index = i as isize;
        }
        (last_index + 1) as usize
    }

    /// Container.append(key, item)。
    pub fn append(&mut self, key: Option<Key>, item: Item, validate: bool) -> Res<()> {
        self.append_inner(key, item, validate)
    }

    fn append_pkey(&mut self, key: PKey, item: Item) -> Res<()> {
        if key.is_multi() {
            return self.handle_dotted_key(key, item);
        }
        let mut k = key.parts.into_iter().next().unwrap();
        if k.sep.is_empty() {
            k.sep = key.sep;
        }
        self.append_inner(Some(k), item, true)
    }

    fn append_inner(&mut self, key: Option<Key>, mut item: Item, validate: bool) -> Res<()> {
        match &mut item.kind {
            Kind::Table(t) if t.name.is_none() => t.name = key.as_ref().map(|k| k.key.clone()),
            Kind::AoT(a) if a.name.is_none() => a.name = key.as_ref().map(|k| k.key.clone()),
            _ => {}
        }
        let prev_ws = self.previous_item(None).is_some_and(|p| p.is_ws() || ends_with_whitespace(p));
        if item.is_table() {
            if !self.parsed {
                invalidate_display_name(&mut item);
            }
            if !self.body.is_empty()
                && !(self.parsed || !item.trivia.indent.is_empty() || prev_ws)
                && key.as_ref().is_some_and(|k| !k.dotted)
            {
                item.trivia.indent = "\n".into();
            }
        }
        if item.is_aot() && !self.body.is_empty() && !self.parsed {
            invalidate_display_name(&mut item);
            if let Kind::AoT(a) = &mut item.kind {
                if let Some(first) = a.body.first_mut() {
                    if !(first.trivia.indent.contains('\n') || prev_ws) {
                        first.trivia.indent = format!("\n{}", first.trivia.indent);
                    }
                }
            }
        }
        if let Some(k) = key.as_ref().filter(|k| self.map.contains_key(&k.key)) {
            // 解析阶段不必构造代理来校验。
            if !self.parsed {
                self.proxy_check(&k.key)?;
            }
            let current_idx = self.map[&k.key].clone();
            let ci = *current_idx.last().unwrap();
            let body_key_dotted = self.body[ci].0.as_ref().is_some_and(|k| k.dotted);
            let body_key_name = self.body[ci].0.as_ref().map(|k| k.key.clone());
            let item_is_table = item.is_table();
            if item_is_table {
                let Kind::Table(it) = &item.kind else { unreachable!() };
                let item_aot_el = it.aot_element;
                let item_super = is_super_table(it);
                let current = &self.body[ci].1;
                if !current.is_tableish() {
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                }
                if item_aot_el {
                    if !current.is_aot() {
                        let cur = self.body[ci].1.clone();
                        let mut aot = Item::with(Kind::AoT(AoT { body: Vec::new(), name: None, parsed: self.parsed }), Trivia::empty_trail());
                        aot_append(&mut aot, cur);
                        aot_append(&mut aot, item);
                        self.replace(&k.key, NewKey::Key(k.clone()), aot)?;
                    } else {
                        aot_append(&mut self.body[ci].1, item);
                    }
                    return Ok(());
                } else if current.is_aot() {
                    if item_super {
                        if let Kind::AoT(a) = &mut self.body[ci].1.kind {
                            if let Some(last) = a.body.last_mut() {
                                let Kind::Table(it) = item.kind else { unreachable!() };
                                for (kk, vv) in it.body.body {
                                    // 已在表里的键（并进已有的表数组等）本来就在键集里。
                                    let name = kk.as_ref().map(|k| k.key.clone()).filter(|n| !last.body().unwrap().contains(n));
                                    last.body_mut().unwrap().append(kk, vv, true)?;
                                    if let (Some(name), Kind::Table(lt)) = (name, &mut last.kind) {
                                        if !lt.dict_missing.contains(&name) {
                                            lt.dict_missing.push(name);
                                        }
                                    }
                                }
                                return Ok(());
                            }
                        }
                    }
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                } else if is_super_table(current.as_table().unwrap()) {
                    if item_super {
                        if k.dotted || body_key_dotted || self.table_keys.last() != body_key_name.as_ref() {
                            let idx = if k.dotted && !self.parsed { self.get_last_index_before_table() } else { self.body.len() };
                            if idx < self.body.len() {
                                self.insert_at(idx, k.clone(), item)?;
                            } else {
                                self.raw_append(Some(k.clone()), item)?;
                            }
                            if validate {
                                self.validate_ooo(&k.key)?;
                            }
                            return Ok(());
                        }
                        let Kind::Table(it) = item.kind else { unreachable!() };
                        for (kk, vv) in it.body.body {
                            table_append(&mut self.body[ci].1, kk, vv)?;
                        }
                        return Ok(());
                    } else if body_key_dotted {
                        return unsupported("Redefinition of an existing table");
                    }
                } else if !item_super {
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                }
            } else if item.is_aot() {
                if !self.body[ci].1.is_aot() {
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                }
                let Kind::AoT(a) = item.kind else { unreachable!() };
                for t in a.body {
                    aot_append(&mut self.body[ci].1, t);
                }
                return Ok(());
            } else {
                return unsupported(format!("Key \"{}\" already exists.", k.key));
            }
        }
        let is_table = item.is_tableish();
        if let Some(k) = &key {
            if !self.body.is_empty() && !self.parsed && (!is_table || k.dotted) {
                let last_index = self.get_last_index_before_table();
                if last_index < self.body.len() {
                    let after = &mut self.body[last_index].1;
                    if !(after.is_ws() || after.trivia.indent.contains('\n')) {
                        after.trivia.indent = format!("\n{}", after.trivia.indent);
                    }
                    return self.insert_at(last_index, k.clone(), item);
                } else {
                    let last = self.body.len() - 1;
                    let previous = &mut self.body[last].1;
                    if let Kind::Table(pt) = &mut previous.kind {
                        if is_super_table(pt) {
                            let ptrail = previous.trivia.trail.clone();
                            let Kind::Table(pt) = &mut previous.kind else { unreachable!() };
                            if let Some((pi, _)) = pt.body.previous_item_with_index(None) {
                                let child = &mut pt.body.body[pi].1;
                                if !child.is_ws() && ptrail.contains('\n') && !child.trivia.trail.contains('\n') {
                                    child.trivia.trail += &ptrail;
                                }
                            }
                        }
                    }
                    let previous = &mut self.body[last].1;
                    if !(previous.is_ws() || ends_with_whitespace(previous) || previous.trivia.trail.contains('\n')) {
                        previous.trivia.trail += "\n";
                    }
                }
            }
        }
        let name = key.as_ref().map(|k| k.key.clone());
        self.raw_append(key, item)?;
        if let (true, Some(name)) = (validate, name) {
            self.validate_ooo(&name)?;
        }
        Ok(())
    }

    fn raw_append(&mut self, key: Option<Key>, item: Item) -> Res<()> {
        if let Some(k) = &key {
            if let Some(idx) = self.map.get(&k.key) {
                let current = &self.body[*idx.last().unwrap()].1;
                if !current.is_table() {
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                }
                let n = self.body.len();
                self.map.get_mut(&k.key).unwrap().push(n);
            } else {
                self.map.insert(k.key.clone(), vec![self.body.len()]);
            }
        }
        let is_table = item.is_tableish();
        if let Some(k) = &key {
            if is_table {
                self.table_keys.push(k.key.clone());
            }
            self.order_set(&k.key);
        }
        self.body.push((key, item));
        Ok(())
    }

    /// Container.remove(key)。
    pub fn remove(&mut self, key: &str) -> Res<()> {
        let Some(idx) = self.map.remove(key) else { return unsupported(format!("Key \"{key}\" does not exist.")) };
        for i in idx {
            self.bury(i);
        }
        self.order_del(key);
        Ok(())
    }

    /// body[i] 换成 Null，原条目进墓地。
    fn bury(&mut self, i: usize) {
        let (_, old) = std::mem::replace(&mut self.body[i], (None, Item::null()));
        if !old.is_null() && !old.is_ws() {
            self.removed.push((new_id(), old));
        }
    }

    /// 校验乱序表：同一个键的各片段逐项放进临时容器，看能否合并（冲突时报不支持）。
    fn validate_ooo(&self, key: &str) -> Res<()> {
        let Some(idx) = self.map.get(key) else { return Ok(()) };
        if idx.len() < 2 {
            return Ok(());
        }
        let mut temp = Container::new(true);
        for &i in idx {
            if let Kind::Table(t) = &self.body[i].1.kind {
                for (k, v) in &t.body.body {
                    temp.append_inner(k.clone(), v.clone(), true)?;
                }
            }
        }
        temp.validate_all()
    }

    /// 查询乱序键时先核对各片段能否合并，合并不了时报不支持。
    fn proxy_check(&self, key: &str) -> Res<()> {
        let Some(idx) = self.map.get(key) else { return Ok(()) };
        if idx.len() < 2 {
            return Ok(());
        }
        let mut ic = Container::new(true);
        for &i in idx {
            let Kind::Table(t) = &self.body[i].1.kind else { continue };
            for (k, v) in &t.body.body {
                if let (Some(k), true) = (k, v.is_aot()) {
                    if let Some(j) = ic.map.get(&k.key).filter(|j| j.len() == 1).map(|j| j[0]) {
                        if let Kind::AoT(existing) = &mut ic.body[j].1.kind {
                            existing.body.extend(v.elements().into_iter().cloned());
                            continue;
                        }
                    }
                }
                ic.raw_append(k.clone(), v.clone())?;
            }
        }
        ic.validate_all()
    }

    fn validate_all(&self) -> Res<()> {
        let keys: Vec<String> = self.map.iter().filter(|(_, v)| v.len() > 1).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.validate_ooo(&k)?;
        }
        Ok(())
    }

    fn insert_at(&mut self, idx: usize, key: Key, item: Item) -> Res<()> {
        if idx + 1 > self.body.len() {
            return unsupported(format!("Unable to insert at position {idx}"));
        }
        if idx > 0 {
            let item_tableish = item.is_tableish();
            let prev = &mut self.body[idx - 1].1;
            if !(prev.is_ws() || ends_with_whitespace(prev) || item_tableish || prev.trivia.trail.contains('\n')) {
                prev.trivia.trail += "\n";
            }
        }
        for v in self.map.values_mut() {
            for i in v.iter_mut() {
                if *i >= idx {
                    *i += 1;
                }
            }
        }
        if let Some(v) = self.map.get_mut(&key.key) {
            v.push(idx);
        } else {
            self.map.insert(key.key.clone(), vec![idx]);
        }
        self.order_set(&key.key);
        self.body.insert(idx, (Some(key), item));
        Ok(())
    }

    fn replace(&mut self, key: &str, new_key: NewKey, value: Item) -> Res<()> {
        let Some(idx) = self.map.get(key).cloned() else { return unsupported(format!("Key \"{key}\" does not exist.")) };
        self.replace_at(idx, new_key, value)
    }

    fn replace_at(&mut self, idx: Vec<usize>, new_key: NewKey, mut value: Item) -> Res<()> {
        for &i in &idx[1..] {
            self.bury(i);
        }
        let mut idx = idx[0] as isize;
        let (k, v) = self.body[idx as usize].clone();
        let k = k.unwrap();
        let value_is_table = value.is_table();
        let value_is_header = value.is_aot() || matches!(&value.kind, Kind::Table(t) if !is_super_table(t));
        let dotted_to_header = k.dotted && value_is_header;
        let reposition_dotted = dotted_to_header
            && self.body[idx as usize + 1..].iter().any(|(ck, cv)| {
                !(cv.is_null() || cv.is_ws()) && !(cv.is_tableish() && ck.as_ref().is_none_or(|ck| !ck.dotted))
            });
        let new_key = match new_key {
            NewKey::Key(nk) => nk,
            NewKey::Str(s) => {
                if value.is_tableish() != v.is_tableish() || s != k.key || dotted_to_header {
                    Key::new(&s)
                } else {
                    k.clone()
                }
            }
        };
        self.map.remove(&k.key);
        self.map.insert(new_key.key.clone(), vec![idx as usize]);
        if new_key.key != k.key {
            self.order_del(&k.key);
        }
        if value.is_tableish() != v.is_tableish() || reposition_dotted {
            self.remove(&k.key)?;
            invalidate_display_name(&mut value);
            if value.is_tableish() {
                let mut found = None;
                for i in idx as usize..self.body.len() {
                    let (ck, cv) = &self.body[i];
                    if cv.is_tableish() && !ck.as_ref().is_some_and(|ck| ck.dotted) {
                        found = Some(i);
                        break;
                    }
                }
                match found {
                    Some(i) => {
                        self.insert_at(i, new_key.clone(), value)?;
                        idx = i as isize;
                    }
                    None => {
                        idx = -1;
                        self.append_inner(Some(new_key.clone()), value, true)?;
                    }
                }
            } else {
                idx = -1;
                self.append_inner(Some(new_key.clone()), value, true)?;
            }
        } else {
            if !(value.is_ws() || value.is_aot()) {
                value.trivia.indent = v.trivia.indent.clone();
                if value.trivia.comment_ws.is_empty() {
                    value.trivia.comment_ws = v.trivia.comment_ws.clone();
                }
                if value.trivia.comment.is_empty() {
                    value.trivia.comment = v.trivia.comment.clone();
                }
                value.trivia.trail = v.trivia.trail.clone();
            }
            invalidate_display_name(&mut value);
            let (_, old) = std::mem::replace(&mut self.body[idx as usize], (Some(new_key.clone()), value));
            if old.id != self.body[idx as usize].1.id {
                self.removed.push((new_id(), old));
            }
        }
        // 新值是标准表时补一个装饰性的空行。
        let pos = if idx < 0 { None } else { Some(idx as usize) };
        let (last, _) = self.previous_item_with_index(None).unwrap();
        let i = pos.unwrap_or(last);
        if value_is_table {
            let has_ws = ends_with_whitespace(&self.body[i].1);
            let replace_has_ws = matches!(&v.kind, Kind::Table(t) if t.body.body.last().is_some_and(|(_, x)| x.is_ws()));
            let next_ws = i < last && self.body[i + 1].1.is_ws();
            if (i < last || replace_has_ws) && !(next_ws || has_ws) {
                table_append(&mut self.body[i].1, None, Item::ws("\n"))?;
            }
            self.order_set(&new_key.key);
        }
        Ok(())
    }

    /// Container.__setitem__(key, value)。
    pub fn setitem(&mut self, key: &str, value: PyVal) -> Res<()> {
        let item = self.item_for_key(key, value, Parent::None)?;
        self.setitem_item(key, item)
    }

    /// Container._item_for_key：原值是字面字符串时，新的普通字符串尽量沿用单引号写法。
    fn item_for_key(&self, key: &str, value: PyVal, parent: Parent) -> Res<Item> {
        if let PyVal::Str(text) = &value {
            if let Ok(Some(Item { kind: Kind::Str { t: StrType::Sll, .. }, .. })) = self.get(key) {
                let invalid = text.chars().any(|c| c == '\'' || ((c as u32) < 0x20 && c != '\t') || c as u32 == 0x7f);
                if !invalid {
                    return Ok(Item::new(Kind::Str { t: StrType::Sll, value: text.clone(), original: text.clone() }));
                }
            }
        }
        to_item(value, parent)
    }

    fn setitem_item(&mut self, key: &str, item: Item) -> Res<()> {
        if self.map.contains_key(key) {
            self.proxy_check(key)?;
            self.replace(key, NewKey::Str(key.to_string()), item)
        } else {
            self.append_inner(Some(Key::new(key)), item, true)
        }
    }

    /// del container[key]（乱序表的各片段一并删掉）。
    pub fn delitem(&mut self, key: &str) -> Res<()> {
        self.remove(key)
    }

    /// container.pop(key, None)：存在时删除并返回 true。
    pub fn pop(&mut self, key: &str) -> Res<bool> {
        if !self.contains(key) {
            return Ok(false);
        }
        self.delitem(key)?;
        Ok(true)
    }

    /// container.setdefault(key, default)（文档根）。
    pub fn setdefault(&mut self, key: &str, default: PyVal) -> Res<&mut Item> {
        if !self.contains(key) {
            self.setitem(key, default)?;
        }
        self.get_mut(key).map(|o| o.unwrap())
    }

    pub fn as_string(&self) -> String {
        let mut s = render_empty_aots(&self.body);
        for (k, v) in &self.body {
            match k {
                Some(k) => {
                    if is_empty_aot(v) {
                        continue;
                    }
                    match &v.kind {
                        Kind::Table(t) => {
                            if needs_newline(&s, v) {
                                s.push('\n');
                            }
                            s += &render_table(k, t, &v.trivia, None);
                        }
                        Kind::AoT(a) => {
                            if needs_newline(&s, v) {
                                s.push('\n');
                            }
                            s += &render_aot(k, a, None);
                        }
                        _ => s += &render_simple_item(Some(k), v, None),
                    }
                }
                None => s += &v.as_string(),
            }
        }
        s
    }
}

enum NewKey {
    Key(Key),
    Str(String),
}

fn renders_table_header(table: &Table) -> bool {
    for (k, v) in &table.body.body {
        match &v.kind {
            Kind::AoT(_) => return true,
            Kind::Table(t) => {
                if k.as_ref().is_some_and(|k| k.dotted) && is_super_table(t) {
                    if renders_table_header(t) {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn render_table(key: &Key, table: &Table, trivia: &Trivia, prefix: Option<&str>) -> String {
    let mut cur = String::new();
    let name = match &table.display_name {
        Some(d) => d.clone(),
        None => match prefix {
            Some(p) => format!("{p}.{}", key.original),
            None => key.original.clone(),
        },
    };
    let header = emits_header(key, table);
    if header {
        let (open, close) = if table.aot_element { ("[[", "]]") } else { ("[", "]") };
        let nl = if !trivia.trail.contains('\n') && !table.body.order.is_empty() { "\n" } else { "" };
        cur += &format!("{}{open}{name}{close}{}{}{}{nl}", trivia.indent, trivia.comment_ws, trivia.comment, trivia.trail);
    } else if trivia.indent == "\n" {
        cur += &trivia.indent;
    }
    if header {
        cur += &render_empty_aots(&table.body.body);
    }
    for (k, v) in &table.body.body {
        if k.is_some() && is_empty_aot(v) {
            continue;
        }
        match &v.kind {
            Kind::Table(t) => {
                if needs_newline(&cur, v) {
                    cur.push('\n');
                }
                let k = k.as_ref().unwrap();
                if is_super_table(t) && k.dotted && !key.dotted {
                    cur += &render_table(k, t, &v.trivia, None);
                } else {
                    cur += &render_table(k, t, &v.trivia, Some(&name));
                }
            }
            Kind::AoT(a) => {
                if needs_newline(&cur, v) {
                    cur.push('\n');
                }
                cur += &render_aot(k.as_ref().unwrap(), a, Some(&name));
            }
            _ => cur += &render_simple_item(k.as_ref(), v, if key.dotted { Some(&name) } else { None }),
        }
    }
    cur
}

fn render_aot(key: &Key, aot: &AoT, prefix: Option<&str>) -> String {
    let name = match prefix {
        Some(p) => format!("{p}.{}", key.original),
        None => key.original.clone(),
    };
    aot.body.iter().map(|t| render_aot_table(t, &name)).collect()
}

fn render_aot_table(item: &Item, prefix: &str) -> String {
    let Kind::Table(table) = &item.kind else { return item.as_string() };
    let tr = &item.trivia;
    let mut cur = format!("{}[[{prefix}]]{}{}{}", tr.indent, tr.comment_ws, tr.comment, tr.trail);
    cur += &render_empty_aots(&table.body.body);
    for (k, v) in &table.body.body {
        if k.is_some() && is_empty_aot(v) {
            continue;
        }
        match &v.kind {
            Kind::Table(t) => {
                let k = k.as_ref().unwrap();
                if is_super_table(t) && k.dotted {
                    cur += &render_table(k, t, &v.trivia, None);
                } else {
                    cur += &render_table(k, t, &v.trivia, Some(prefix));
                }
            }
            Kind::AoT(a) => cur += &render_aot(k.as_ref().unwrap(), a, Some(prefix)),
            _ => cur += &render_simple_item(k.as_ref(), v, None),
        }
    }
    cur
}

fn render_simple_item(key: Option<&Key>, item: &Item, prefix: Option<&str>) -> String {
    let Some(key) = key else { return item.as_string() };
    let name = match prefix {
        Some(p) => format!("{p}.{}", key.original),
        None => key.original.clone(),
    };
    format!("{}{}{}{}{}{}{}", item.trivia.indent, name, key.sep, item.as_string(), item.trivia.comment_ws, item.trivia.comment, item.trivia.trail)
}

// ---- 表的操作（AbstractTable / Table / InlineTable） ----

/// Table.append(key, item)（含按表头缩进补齐）。
fn table_append(table: &mut Item, key: Option<Key>, item: Item) -> Res<()> {
    table_append_as(table, key, item, true)
}

/// 往表里追加：先追加，再按表头缩进补齐。key 是 Key 对象时补的是追加后容器里该键的条目
/// （可能是并入的已有表数组或表；乱序键与布尔值不补）；字符串键与空白补在传入的对象上。
fn table_append_as(table: &mut Item, key: Option<Key>, item: Item, key_obj: bool) -> Res<()> {
    let indent = space_run(&table.trivia.indent);
    let name = key.as_ref().map(|k| k.key.clone());
    let id = item.id;
    let Some(body) = table.body_mut() else { return unsupported("不是表") };
    body.append_inner(key, item, true)?;
    let target = match (&name, key_obj) {
        (Some(name), true) => match body.map.get(name) {
            Some(idx) if idx.len() == 1 => Some(idx[0]),
            _ => None,
        },
        _ => body.body.iter().rposition(|(_, v)| v.id == id),
    };
    if let Some(sp) = indent {
        if let Some(i) = target {
            let it = &mut body.body[i].1;
            let python_value = key_obj && matches!(it.kind, Kind::Bool(_));
            if !it.is_ws() && !python_value {
                let (head, rest) = split_nonspace(&it.trivia.indent);
                it.trivia.indent = format!("{head}{sp}{rest}");
            }
        }
    }
    if let (Some(name), Kind::Table(t)) = (name, &mut table.kind) {
        t.dict_missing.retain(|k| *k != name);
    }
    Ok(())
}

/// table.append(key, value)（Table.append，公开给调用方）。
pub fn table_append_key(table: &mut Item, key: &str, value: PyVal) -> Res<()> {
    let it = to_item(value, Parent::Table)?;
    table_append_as(table, Some(Key::new(key)), it, false)
}

/// AbstractTable.__setitem__（标准表）。
fn table_setitem(table: &mut Item, key: &str, value: Item) -> Res<()> {
    let tindent = table.trivia.indent.clone();
    let Some(body) = table.body_mut() else { return unsupported("不是表") };
    let is_replace = body.contains(key);
    body.setitem_item(key, value)?;
    if let Kind::Table(t) = &mut table.kind {
        t.dict_missing.retain(|k| k != key);
    }
    let body = table.body_mut().unwrap();
    if is_replace {
        return Ok(());
    }
    let Some(sp) = space_run(&tindent) else { return Ok(()) };
    if let Some(idx) = body.map.get(key).cloned() {
        let it = &mut body.body[*idx.last().unwrap()].1;
        if !it.is_ws() {
            let (head, rest) = split_nonspace(&it.trivia.indent);
            it.trivia.indent = format!("{head}{sp}{rest}");
        }
    }
    Ok(())
}

/// InlineTable.__setitem__。
fn inline_setitem(table: &mut Item, key: &str, mut value: Item) -> Res<()> {
    value.trivia.comment = String::new();
    if value.is_table() {
        return unsupported("Inline tables cannot contain a table");
    }
    table_setitem(table, key, value)
}

/// table[key] = value：按表的类型（标准表、内联表）走对应的逻辑。
pub fn setitem(table: &mut Item, key: &str, value: PyVal) -> Res<()> {
    match &table.kind {
        Kind::Table(t) => {
            let it = t.body.item_for_key(key, value, Parent::Table)?;
            table_setitem(table, key, it)
        }
        Kind::Inline(t) => {
            let it = t.body.item_for_key(key, value, Parent::Inline)?;
            inline_setitem(table, key, it)
        }
        _ => unsupported("不是表"),
    }
}

/// del table[key]。
pub fn delitem(table: &mut Item, key: &str) -> Res<()> {
    let Some(body) = table.body_mut() else { return unsupported("不是表") };
    body.delitem(key)?;
    if let Kind::Table(t) = &table.kind {
        if t.dict_missing.iter().any(|k| k == key) {
            return unsupported(format!("KeyError: '{key}'"));
        }
    }
    Ok(())
}

/// table.setdefault(key, default)。
pub fn setdefault<'a>(table: &'a mut Item, key: &str, default: PyVal) -> Res<&'a mut Item> {
    let present = table.body().ok_or_else(|| Unsupported("不是表".into()))?.contains(key);
    if !present {
        setitem(table, key, default)?;
    }
    table.body_mut().unwrap().get_mut(key).map(|o| o.unwrap())
}

/// 取出 container[key] 的值（布尔值取值，其余取条目本身），
/// 用于把条目移到别的键下：取出、删除旧键、以新键写入。
pub fn getitem(body: &Container, key: &str) -> Res<Option<PyVal>> {
    Ok(body.get(key)?.map(|i| match i.kind {
        Kind::Bool(b) => PyVal::Bool(b),
        _ => PyVal::Item(i.clone()),
    }))
}

// ---- 文档 ----

#[derive(Debug, Clone)]
pub struct Document {
    pub root: Container,
}

impl Document {
    /// 解析文档。
    /// 不能原样输出的写法（被其他表隔开的表数组、缩进的表头、内联表中日期后的空格等）
    /// 按 tomlkit 的方式重排（差分语料中的“非原样文档”守住）。
    ///
    /// 先按通用换行把 `\r\n`、`\r` 换成 `\n`，所以 CRLF 文件写回后是 LF。
    /// 要保留 CRLF 时用 [`Document::parse_raw`]。
    pub fn parse(text: &str) -> Res<Document> {
        if text.contains('\r') {
            return Document::parse_raw(&text.replace("\r\n", "\n").replace('\r', "\n"));
        }
        Document::parse_raw(text)
    }

    /// 按原文解析（CRLF 原样保留）。
    pub fn parse_raw(text: &str) -> Res<Document> {
        if text.parse::<toml::Table>().is_err() {
            return unsupported("不是合法的 TOML");
        }
        let mut p = Parser::new(text);
        let mut root = p.parse()?;
        set_parsing(&mut root, false);
        Ok(Document { root })
    }

    /// 空文档。
    pub fn empty() -> Document {
        Document { root: Container::new(false) }
    }

    /// 写出全文。
    pub fn dumps(&self) -> String {
        self.root.as_string()
    }
}

// ---- 视图：普通条目或乱序表 ----
//
// 取到的表、值和乱序表代理都是引用：按对象身份（Item::id）找回文档里的活对象。
// 乱序表代理按 container.py 的 OutOfOrderTableProxy 建模：片段表列表（_tables）、键到片段的映射
// （_tables_map，删掉片段后不更新，会过时）、内部容器（_internal_container，条目引用
// 片段里的活对象，赋普通值时另有自己的对象）和自身的键顺序。代理套代理时，内层代理的容器是外层的内部容器，
// 删空的片段只从外层的内部容器里去掉（文档里仍保留）。

use std::cell::RefCell;
use std::rc::Rc;

/// 从文档根出发的一步：容器 body 的下标、数组/表数组的元素下标，或容器墓地（已删除条目）的下标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Body(usize),
    Elem(usize),
    Removed(usize),
}

/// 取到的一个对象：文档根、条目（按 id）或乱序表代理。
#[derive(Debug, Clone)]
pub struct View(VK);

#[derive(Debug, Clone)]
enum VK {
    Root,
    /// ctx：经由哪个代理拿到（代理内部容器自己的对象只在那里能找到）。
    Item { id: u64, ctx: Option<Rc<RefCell<Proxy>>> },
    Proxy(Rc<RefCell<Proxy>>),
}

impl View {
    pub fn is_proxy(&self) -> bool {
        matches!(self.0, VK::Proxy(_))
    }
    fn ctx(&self) -> Option<Rc<RefCell<Proxy>>> {
        match &self.0 {
            VK::Item { ctx, .. } => ctx.clone(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
enum Owner {
    Root,
    Item(u64),
    Ic(Rc<RefCell<Proxy>>),
}

#[derive(Debug)]
struct Proxy {
    container: Owner,
    tables: Vec<u64>,
    tables_map: Vec<(String, Vec<usize>)>,
    ic: Ic,
    keys: Vec<String>,
}

/// 代理的内部容器（parsed=True 的 Container）：键值条目引用活对象，空白与注释存副本。
#[derive(Debug, Default)]
struct Ic {
    body: Vec<(Option<Key>, IcVal)>,
    map: HashMap<String, Vec<usize>>,
    order: Vec<String>,
    /// _validation_cache：构造时校验过的乱序键及其片段数；内部容器一有替换或删除就清空。
    /// 缓存覆盖时 `key in 内部容器` 不再构造代理（也就不会再校验出异常）。
    validated: HashMap<String, usize>,
}

#[derive(Debug, Clone)]
enum IcVal {
    Ref(u64),
    Own(Item),
    Null,
}

/// 内部容器算法用到的条目特征。
#[derive(Default)]
struct Info {
    null: bool,
    ws: bool,
    table: bool,
    aot: bool,
    super_table: bool,
    last_ws: bool,
    ends_ws: bool,
    trivia: Trivia,
}

impl Info {
    fn of(it: Option<&Item>) -> Info {
        let Some(it) = it else { return Info { null: true, ..Info::default() } };
        Info {
            null: it.is_null(),
            ws: it.is_ws(),
            table: it.is_table(),
            aot: it.is_aot(),
            super_table: it.as_table().is_some_and(is_super_table),
            last_ws: it.as_table().is_some_and(|t| t.body.body.last().is_some_and(|(_, x)| x.is_ws())),
            ends_ws: ends_with_whitespace(it),
            trivia: it.trivia.clone(),
        }
    }
    fn tableish(&self) -> bool {
        self.table || self.aot
    }
}

fn order_set(order: &mut Vec<String>, key: &str) {
    if !order.iter().any(|k| k == key) {
        order.push(key.to_string());
    }
}

fn order_del(order: &mut Vec<String>, key: &str) {
    order.retain(|k| k != key);
}

fn pyval_tableish(v: &PyVal) -> bool {
    match v {
        PyVal::Item(i) => i.is_tableish(),
        PyVal::Dict(_) => true,
        PyVal::List(items) => !items.is_empty() && items.iter().all(|x| matches!(x, PyVal::Dict(_))),
        _ => false,
    }
}

fn not_exist<T>(key: &str) -> Res<T> {
    unsupported(format!("Key \"{key}\" does not exist."))
}

impl Container {
    /// Container._remove_at(idx)：只用于乱序表片段。
    fn remove_at(&mut self, idx: usize) -> Res<()> {
        let Some(key) = self.body[idx].0.as_ref().map(|k| k.key.clone()) else { return unsupported("internal") };
        if !self.map.contains_key(&key) {
            return not_exist(&key);
        }
        self.bury(idx);
        let index = self.map.get_mut(&key).unwrap();
        if index.len() > 1 {
            index.retain(|i| *i != idx);
        } else {
            self.map.remove(&key);
            self.order_del(&key);
        }
        Ok(())
    }
}

// ---- 按 id 找对象 ----

fn item_children(it: &Item) -> Vec<&Item> {
    match &it.kind {
        Kind::Table(t) => t.body.body.iter().map(|(_, v)| v).collect(),
        Kind::Inline(t) => t.body.body.iter().map(|(_, v)| v).collect(),
        _ => it.elements(),
    }
}

fn find_live_in(c: &Container, id: u64, path: &mut Vec<Step>) -> bool {
    for (i, (_, v)) in c.body.iter().enumerate() {
        path.push(Step::Body(i));
        if v.id == id || find_live_item(v, id, path) {
            return true;
        }
        path.pop();
    }
    false
}

fn find_live_item(v: &Item, id: u64, path: &mut Vec<Step>) -> bool {
    match &v.kind {
        Kind::Table(t) => find_live_in(&t.body, id, path),
        Kind::Inline(t) => find_live_in(&t.body, id, path),
        Kind::Array(_) | Kind::AoT(_) => {
            for (i, e) in v.elements().into_iter().enumerate() {
                path.push(Step::Elem(i));
                if e.id == id || find_live_item(e, id, path) {
                    return true;
                }
                path.pop();
            }
            false
        }
        _ => false,
    }
}

/// 墓地里的对象（取最近一次删除的那份）：seq 为最近的已删除祖先的删除序号（None 表示仍在文档里）。
fn find_dead_in(c: &Container, id: u64, path: &mut Vec<Step>, seq: Option<u64>, best: &mut Option<(u64, Vec<Step>)>) {
    for (i, (_, v)) in c.body.iter().enumerate() {
        path.push(Step::Body(i));
        find_dead_item(v, id, path, seq, best);
        path.pop();
    }
    for (i, (s, v)) in c.removed.iter().enumerate() {
        path.push(Step::Removed(i));
        find_dead_item(v, id, path, Some(*s), best);
        path.pop();
    }
}

fn find_dead_item(v: &Item, id: u64, path: &mut Vec<Step>, seq: Option<u64>, best: &mut Option<(u64, Vec<Step>)>) {
    if let Some(s) = seq {
        if v.id == id && best.as_ref().is_none_or(|(b, _)| s > *b) {
            *best = Some((s, path.clone()));
        }
    }
    match &v.kind {
        Kind::Table(t) => find_dead_in(&t.body, id, path, seq, best),
        Kind::Inline(t) => find_dead_in(&t.body, id, path, seq, best),
        Kind::Array(_) | Kind::AoT(_) => {
            for (i, e) in v.elements().into_iter().enumerate() {
                path.push(Step::Elem(i));
                find_dead_item(e, id, path, seq, best);
                path.pop();
            }
        }
        _ => {}
    }
}

fn find_in_item(v: &Item, id: u64) -> Option<&Item> {
    if v.id == id {
        return Some(v);
    }
    item_children(v).into_iter().find_map(|c| find_in_item(c, id))
}

fn find_in_item_mut(v: &mut Item, id: u64) -> Option<&mut Item> {
    if v.id == id {
        return Some(v);
    }
    match &mut v.kind {
        Kind::Table(t) => t.body.body.iter_mut().find_map(|(_, c)| find_in_item_mut(c, id)),
        Kind::Inline(t) => t.body.body.iter_mut().find_map(|(_, c)| find_in_item_mut(c, id)),
        Kind::AoT(a) => a.body.iter_mut().find_map(|c| find_in_item_mut(c, id)),
        Kind::Array(a) => a.groups.iter_mut().filter_map(|g| g.value.as_mut()).find_map(|c| find_in_item_mut(c, id)),
        _ => None,
    }
}

impl Document {
    pub fn root_view(&self) -> View {
        View(VK::Root)
    }

    fn locate(&self, id: u64) -> Option<Vec<Step>> {
        let mut path = Vec::new();
        if find_live_in(&self.root, id, &mut path) {
            return Some(path);
        }
        let mut best = None;
        find_dead_in(&self.root, id, &mut Vec::new(), None, &mut best);
        best.map(|(_, p)| p)
    }

    fn at(&self, loc: &[Step]) -> Option<&Item> {
        let mut item: Option<&Item> = None;
        for step in loc {
            item = Some(match (step, item) {
                (Step::Body(i), None) => &self.root.body.get(*i)?.1,
                (Step::Removed(i), None) => &self.root.removed.get(*i)?.1,
                (Step::Body(i), Some(it)) => &it.body()?.body.get(*i)?.1,
                (Step::Removed(i), Some(it)) => &it.body()?.removed.get(*i)?.1,
                (Step::Elem(i), Some(it)) => *it.elements().get(*i)?,
                (Step::Elem(_), None) => return None,
            });
        }
        item
    }

    fn at_mut(&mut self, loc: &[Step]) -> Option<&mut Item> {
        let (first, rest) = loc.split_first()?;
        let mut item = match first {
            Step::Body(i) => &mut self.root.body.get_mut(*i)?.1,
            Step::Removed(i) => &mut self.root.removed.get_mut(*i)?.1,
            Step::Elem(_) => return None,
        };
        for step in rest {
            item = match step {
                Step::Body(i) => &mut item.body_mut()?.body.get_mut(*i)?.1,
                Step::Removed(i) => &mut item.body_mut()?.removed.get_mut(*i)?.1,
                Step::Elem(i) => item.element_mut(*i)?,
            };
        }
        Some(item)
    }

    /// 文档里（含墓地）按 id 找对象。
    fn resolve(&self, id: u64) -> Option<&Item> {
        self.locate(id).and_then(|p| self.at(&p))
    }

    /// 在对象上执行 f：先找文档（含墓地），再找取得它的代理的内部容器。
    fn with_item<R>(&self, id: u64, ctx: &Option<Rc<RefCell<Proxy>>>, f: impl FnOnce(&Item) -> R) -> Option<R> {
        if let Some(it) = self.resolve(id) {
            return Some(f(it));
        }
        let ctx = ctx.as_ref()?;
        let p = ctx.borrow();
        let mut it = p
            .ic
            .body
            .iter()
            .find_map(|(_, v)| match v {
                IcVal::Own(it) => find_in_item(it, id),
                _ => None,
            })?
            .clone();
        drop(p);
        // 与文档共用的子对象以文档里的现状为准。
        self.refresh_shared(&mut it);
        Some(f(&it))
    }

    /// 改写对象：文档里的直接改；代理内部容器自己的对象（它的子对象与文档共用）先取回文档里
    /// 子对象的现状，改完再把共用的子对象写回文档。
    fn with_item_mut<R>(&mut self, id: u64, ctx: &Option<Rc<RefCell<Proxy>>>, f: impl FnOnce(&mut Item) -> R) -> Option<R> {
        if let Some(path) = self.locate(id) {
            return self.at_mut(&path).map(f);
        }
        let ctx = ctx.as_ref()?;
        let mut p = ctx.borrow_mut();
        let it = p.ic.body.iter_mut().find_map(|(_, v)| match v {
            IcVal::Own(it) => find_in_item_mut(it, id),
            _ => None,
        })?;
        self.refresh_shared(it);
        let r = f(it);
        self.write_back(it);
        Some(r)
    }

    /// 自己的对象里与文档共用的子对象换成文档里的现状。
    fn refresh_shared(&self, item: &mut Item) {
        let children: Vec<&mut Item> = match &mut item.kind {
            Kind::Table(t) => t.body.body.iter_mut().map(|(_, v)| v).collect(),
            Kind::Inline(t) => t.body.body.iter_mut().map(|(_, v)| v).collect(),
            Kind::AoT(a) => a.body.iter_mut().collect(),
            _ => Vec::new(),
        };
        for child in children {
            if child.is_ws() || child.is_null() {
                continue;
            }
            match self.resolve(child.id) {
                Some(live) => *child = live.clone(),
                None => self.refresh_shared(child),
            }
        }
    }

    fn view_item<R>(&self, v: &View, f: impl FnOnce(&Item) -> R) -> Option<R> {
        match &v.0 {
            VK::Item { id, ctx } => self.with_item(*id, ctx, f),
            _ => None,
        }
    }

    fn view_item_mut<R>(&mut self, v: &View, f: impl FnOnce(&mut Item) -> R) -> Res<R> {
        match &v.0 {
            VK::Item { id, ctx } => self.with_item_mut(*id, ctx, f).ok_or_else(|| Unsupported("对象已不在文档里".into())),
            _ => unsupported("不是条目"),
        }
    }

    /// 文档里的片段表（按 id）：执行 f。
    fn part_mut<R>(&mut self, id: u64, f: impl FnOnce(&mut Item) -> R) -> Res<R> {
        let path = self.locate(id).ok_or_else(|| Unsupported("乱序表片段已不在文档里".into()))?;
        self.at_mut(&path).map(f).ok_or_else(|| Unsupported("internal".into()))
    }

    fn part_len(&self, id: u64) -> usize {
        self.resolve(id).and_then(Item::body).map_or(0, Container::len)
    }

    // ---- 代理的构造与内部容器 ----

    fn ic_item<'a>(&'a self, v: &'a IcVal) -> Option<&'a Item> {
        match v {
            IcVal::Ref(id) => self.resolve(*id),
            IcVal::Own(it) => Some(it),
            IcVal::Null => None,
        }
    }

    fn ic_info(&self, v: &IcVal) -> Info {
        match v {
            IcVal::Null => Info::of(None),
            _ => Info::of(self.ic_item(v)),
        }
    }

    /// Container._raw_append（内部容器）。
    fn ic_raw_append(&self, ic: &mut Ic, key: Option<Key>, val: IcVal) -> Res<()> {
        if let Some(k) = &key {
            let n = ic.body.len();
            if let Some(idx) = ic.map.get(&k.key) {
                let current = &ic.body[*idx.last().unwrap()].1;
                if !self.ic_item(current).is_some_and(Item::is_table) {
                    return unsupported(format!("Key \"{}\" already exists.", k.key));
                }
                ic.map.get_mut(&k.key).unwrap().push(n);
            } else {
                ic.map.insert(k.key.clone(), vec![n]);
            }
            order_set(&mut ic.order, &k.key);
        }
        ic.body.push((key, val));
        Ok(())
    }

    /// OutOfOrderTableProxy._merge_aot_fragment：后面片段里的同名表数组并成一个新的表数组（元素是活对象）。
    fn ic_merge_aot(&self, ic: &mut Ic, key: &Option<Key>, item: &Item) -> bool {
        let Some(k) = key else { return false };
        if !item.is_aot() {
            return false;
        }
        let Some(idx) = ic.map.get(&k.key) else { return false };
        if idx.len() > 1 {
            return false;
        }
        let i = idx[0];
        let Some(existing) = self.ic_item(&ic.body[i].1).filter(|e| e.is_aot()) else { return false };
        let mut body: Vec<Item> = existing.elements().into_iter().cloned().collect();
        body.extend(item.elements().into_iter().cloned());
        let merged = Item::with(Kind::AoT(AoT { body, name: None, parsed: true }), Trivia::empty_trail());
        ic.body[i].1 = IcVal::Own(merged);
        true
    }

    /// 内部容器的 _validate_out_of_order_table()：各乱序键的片段能否合并。
    fn ic_validate(&self, ic: &mut Ic) -> Res<()> {
        let tuples: Vec<(String, usize)> = ic.map.iter().filter(|(_, v)| v.len() > 1).map(|(k, v)| (k.clone(), v.len())).collect();
        ic.validated = tuples.into_iter().collect();
        for idx in ic.map.values().filter(|v| v.len() > 1) {
            let mut temp = Container::new(true);
            for &i in idx {
                if let Some(Item { kind: Kind::Table(t), .. }) = self.ic_item(&ic.body[i].1) {
                    for (k, v) in &t.body.body {
                        temp.append_inner(k.clone(), v.clone(), true)?;
                    }
                }
            }
            temp.validate_all()?;
        }
        Ok(())
    }

    /// OutOfOrderTableProxy(container, indices)。
    fn build_proxy(&self, container: Owner, parts: Vec<u64>) -> Res<Rc<RefCell<Proxy>>> {
        let mut p = Proxy { container, tables: Vec::new(), tables_map: Vec::new(), ic: Ic::default(), keys: Vec::new() };
        for tid in parts {
            let Some(Item { kind: Kind::Table(t), .. }) = self.resolve(tid) else { continue };
            p.tables.push(tid);
            let ti = p.tables.len() - 1;
            for (k, v) in &t.body.body {
                if !self.ic_merge_aot(&mut p.ic, k, v) {
                    let val = match (k, &v.kind) {
                        (Some(_), _) => IcVal::Ref(v.id),
                        (None, Kind::Null) => IcVal::Null,
                        (None, _) => IcVal::Own(v.clone()),
                    };
                    self.ic_raw_append(&mut p.ic, k.clone(), val)?;
                }
                if let Some(k) = k {
                    match p.tables_map.iter_mut().find(|(name, _)| *name == k.key) {
                        Some((_, list)) => {
                            if !list.contains(&ti) {
                                list.push(ti);
                            }
                        }
                        None => p.tables_map.push((k.key.clone(), vec![ti])),
                    }
                    order_set(&mut p.keys, &k.key);
                }
            }
        }
        self.ic_validate(&mut p.ic)?;
        Ok(Rc::new(RefCell::new(p)))
    }

    /// 容器 c（文档根或表 id）里 key 对应的多个片段组成的代理。
    fn proxy_of(&self, owner: Owner, c: &Container, key: &str) -> Res<Rc<RefCell<Proxy>>> {
        let parts = c.map[key].iter().map(|&i| c.body[i].1.id).collect();
        self.build_proxy(owner, parts)
    }

    fn ic_remove(ic: &mut Ic, key: &str) -> Res<()> {
        let Some(idx) = ic.map.remove(key) else { return not_exist(key) };
        ic.validated.clear();
        for i in idx {
            ic.body[i] = (None, IcVal::Null);
        }
        order_del(&mut ic.order, key);
        Ok(())
    }

    fn ic_remove_at(ic: &mut Ic, idx: usize) -> Res<()> {
        let Some(key) = ic.body[idx].0.as_ref().map(|k| k.key.clone()) else { return unsupported("internal") };
        let Some(index) = ic.map.get_mut(&key) else { return not_exist(&key) };
        ic.validated.clear();
        ic.body[idx] = (None, IcVal::Null);
        if index.len() > 1 {
            index.retain(|i| *i != idx);
        } else {
            ic.map.remove(&key);
            order_del(&mut ic.order, &key);
        }
        Ok(())
    }

    fn ic_insert_at(ic: &mut Ic, idx: usize, key: Key, val: IcVal) {
        for v in ic.map.values_mut() {
            for i in v.iter_mut() {
                if *i >= idx {
                    *i += 1;
                }
            }
        }
        ic.map.entry(key.key.clone()).or_default().push(idx);
        order_set(&mut ic.order, &key.key);
        ic.body.insert(idx, (Some(key), val));
    }

    /// 赋值后再写一次内部容器。对文档有影响的只有：新值是标准表对象时
    /// 按内部容器的布局补的装饰性空行（值与片段里存的是同一个对象）。
    fn ic_set(&mut self, ic: &mut Ic, key: &str, mut val: IcVal, is_str: bool) -> Res<()> {
        // `key in 内部容器`（缓存失效时构造代理）与 _item_for_key 对字符串值的 self.get(key)（总是构造）。
        if let Some(idx) = ic.map.get(key).filter(|i| i.len() > 1) {
            if is_str || ic.validated.get(key) != Some(&idx.len()) {
                let parts = idx.iter().filter_map(|&i| match &ic.body[i].1 {
                    IcVal::Ref(id) => Some(*id),
                    IcVal::Own(it) => Some(it.id),
                    IcVal::Null => None,
                });
                self.build_proxy(Owner::Root, parts.collect())?;
            }
        }
        if !ic.map.contains_key(key) {
            if let IcVal::Own(it) = &mut val {
                match &mut it.kind {
                    Kind::Table(t) if t.name.is_none() => t.name = Some(key.to_string()),
                    Kind::AoT(a) if a.name.is_none() => a.name = Some(key.to_string()),
                    _ => {}
                }
            }
            return self.ic_raw_append(ic, Some(Key::new(key)), val);
        }
        let idx_vec = ic.map[key].clone();
        ic.validated.clear();
        for &i in &idx_vec[1..] {
            ic.body[i] = (None, IcVal::Null);
        }
        let mut idx = idx_vec[0] as isize;
        let (k, v) = ic.body[idx as usize].clone();
        let k = k.ok_or_else(|| Unsupported("internal".into()))?;
        let vi = self.ic_info(&v);
        let ni = self.ic_info(&val);
        let value_header = ni.aot || (ni.table && !ni.super_table);
        let dotted_to_header = k.dotted && value_header;
        let reposition = dotted_to_header
            && ic.body[idx as usize + 1..].iter().any(|(ck, cv)| {
                let ci = self.ic_info(cv);
                !(ci.null || ci.ws) && !(ci.tableish() && ck.as_ref().is_none_or(|ck| !ck.dotted))
            });
        let change = ni.tableish() != vi.tableish();
        let new_key = if change || key != k.key || dotted_to_header { Key::new(key) } else { k.clone() };
        ic.map.remove(&k.key);
        ic.map.insert(new_key.key.clone(), vec![idx as usize]);
        if new_key.key != k.key {
            order_del(&mut ic.order, &k.key);
        }
        if change || reposition {
            Self::ic_remove(ic, &k.key)?;
            let mut placed = false;
            if ni.tableish() {
                for i in idx as usize..ic.body.len() {
                    let (ck, cv) = &ic.body[i];
                    if self.ic_info(cv).tableish() && !ck.as_ref().is_some_and(|ck| ck.dotted) {
                        Self::ic_insert_at(ic, i, new_key.clone(), val.clone());
                        idx = i as isize;
                        placed = true;
                        break;
                    }
                }
            }
            if !placed {
                idx = -1;
                self.ic_raw_append(ic, Some(new_key.clone()), val.clone())?;
            }
        } else {
            if let IcVal::Own(it) = &mut val {
                if !(it.is_ws() || it.is_aot()) {
                    it.trivia.indent = vi.trivia.indent.clone();
                    if it.trivia.comment_ws.is_empty() {
                        it.trivia.comment_ws = vi.trivia.comment_ws.clone();
                    }
                    if it.trivia.comment.is_empty() {
                        it.trivia.comment = vi.trivia.comment.clone();
                    }
                    it.trivia.trail = vi.trivia.trail.clone();
                }
            }
            ic.body[idx as usize] = (Some(new_key.clone()), val.clone());
        }
        if ni.table {
            let Some(last) = (0..ic.body.len()).rev().find(|&i| !matches!(ic.body[i].1, IcVal::Null)) else { return Ok(()) };
            let i = if idx < 0 { last } else { idx as usize };
            let next_ws = i < last && self.ic_info(&ic.body[i + 1].1).ws;
            let replace_has_ws = vi.table && vi.last_ws;
            if (i < last || replace_has_ws) && !(next_ws || ni.ends_ws) {
                match &mut ic.body[i].1 {
                    IcVal::Ref(id) => {
                        let id = *id;
                        self.part_mut(id, |t| table_append(t, None, Item::ws("\n")))??;
                    }
                    IcVal::Own(it) => table_append(it, None, Item::ws("\n"))?,
                    IcVal::Null => {}
                }
            }
            order_set(&mut ic.order, &new_key.key);
        }
        Ok(())
    }

    // ---- 代理的读写 ----

    /// 代理转换成新表时的值（按键逐个取值：嵌套代理再转换）。
    fn proxy_dict(&self, p: &Rc<RefCell<Proxy>>) -> Res<PyVal> {
        let keys = p.borrow().keys.clone();
        let mut out = Vec::new();
        for k in keys {
            let v = match self.proxy_get(p, &k)? {
                None => return not_exist(&k),
                Some(v) => v,
            };
            out.push((k, self.pyval_of(&v)?));
        }
        Ok(PyVal::Dict(out))
    }

    /// 取到的对象作为可以写入文档的值。
    fn pyval_of(&self, v: &View) -> Res<PyVal> {
        match &v.0 {
            VK::Proxy(p) => self.proxy_dict(p),
            VK::Item { .. } => {
                let it = self.view_item(v, Item::clone).ok_or_else(|| Unsupported("internal".into()))?;
                Ok(match it.kind {
                    Kind::Bool(b) => PyVal::Bool(b),
                    _ => PyVal::Item(it),
                })
            }
            VK::Root => unsupported("文档根"),
        }
    }

    /// items.item(proxy) 的副作用：转换时新表逐个接收活对象，会改动它们（缩进、换行、显示名）。
    /// 转换结果丢弃，把改动写回文档里的同一批对象。
    fn convert_proxy(&mut self, p: &Rc<RefCell<Proxy>>) -> Res<()> {
        let dict = self.proxy_dict(p)?;
        let table = to_item(dict, Parent::None)?;
        self.write_back(&table);
        Ok(())
    }

    fn write_back(&mut self, item: &Item) {
        for child in item_children(item) {
            if child.is_ws() || child.is_null() {
                continue;
            }
            match self.locate(child.id) {
                Some(path) => {
                    if let Some(slot) = self.at_mut(&path) {
                        *slot = child.clone();
                    }
                }
                None => self.write_back(child),
            }
        }
    }

    /// 该键是否为表或表数组：片段里该键本身是乱序表时会先转换（带副作用）。
    fn part_value_tableish(&mut self, tid: u64, key: &str) -> Res<bool> {
        let (tuple, tableish) = {
            let c = self.resolve(tid).and_then(Item::body).ok_or_else(|| Unsupported("internal".into()))?;
            let Some(idx) = c.map.get(key) else { return not_exist(key) };
            (idx.len() > 1, idx.len() == 1 && c.body[idx[0]].1.is_tableish())
        };
        if !tuple {
            return Ok(tableish);
        }
        let p = {
            let c = self.resolve(tid).and_then(Item::body).unwrap();
            self.proxy_of(Owner::Item(tid), c, key)?
        };
        self.convert_proxy(&p)?;
        Ok(true)
    }

    /// 表里是否有表或表数组以外的值。
    fn part_has_plain(&mut self, tid: u64) -> Res<bool> {
        let keys = self.resolve(tid).and_then(Item::body).map(Container::keys).unwrap_or_default();
        for k in keys {
            if !self.part_value_tableish(tid, &k)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// OutOfOrderTableProxy._remove_table。
    fn remove_table(&mut self, pb: &mut Proxy, tid: u64) -> Res<()> {
        // list.remove 按相等比较：删掉的是第一个同样为空的片段。
        if let Some(j) = pb.tables.iter().position(|&t| self.part_len(t) == 0) {
            pb.tables.remove(j);
        }
        match pb.container.clone() {
            Owner::Root => {
                if let Some(i) = self.root.body.iter().position(|(_, v)| v.id == tid) {
                    self.root.remove_at(i)?;
                }
            }
            Owner::Item(cid) => {
                self.part_mut(cid, |c| -> Res<()> {
                    let Some(body) = c.body_mut() else { return Ok(()) };
                    if let Some(i) = body.body.iter().position(|(_, v)| v.id == tid) {
                        body.remove_at(i)?;
                    }
                    Ok(())
                })??;
            }
            Owner::Ic(parent) => {
                let mut parent = parent.borrow_mut();
                if let Some(i) = parent.ic.body.iter().position(|(_, v)| matches!(v, IcVal::Ref(id) if *id == tid)) {
                    Self::ic_remove_at(&mut parent.ic, i)?;
                }
            }
        }
        Ok(())
    }

    fn proxy_get(&self, p: &Rc<RefCell<Proxy>>, key: &str) -> Res<Option<View>> {
        let parts = {
            let pb = p.borrow();
            let Some(idx) = pb.ic.map.get(key) else { return Ok(None) };
            if idx.len() == 1 {
                let id = match &pb.ic.body[idx[0]].1 {
                    IcVal::Ref(id) => *id,
                    IcVal::Own(it) => it.id,
                    IcVal::Null => return Ok(None),
                };
                return Ok(Some(View(VK::Item { id, ctx: Some(p.clone()) })));
            }
            idx.iter()
                .filter_map(|&i| match &pb.ic.body[i].1 {
                    IcVal::Ref(id) => Some(*id),
                    IcVal::Own(it) => Some(it.id),
                    IcVal::Null => None,
                })
                .collect()
        };
        Ok(Some(View(VK::Proxy(self.build_proxy(Owner::Ic(p.clone()), parts)?))))
    }

    /// OutOfOrderTableProxy.__setitem__。
    fn proxy_set(&mut self, p: &Rc<RefCell<Proxy>>, key: &str, value: PyVal) -> Res<()> {
        let tableish = pyval_tableish(&value);
        let is_str = matches!(value, PyVal::Str(_));
        let shared = match &value {
            PyVal::Item(it) => Some(it.id),
            _ => None,
        };
        let mut pb = p.borrow_mut();
        if let Some(mi) = pb.tables_map.iter().position(|(k, _)| k == key) {
            while pb.tables_map[mi].1.len() > 1 {
                let ti = pb.tables_map[mi].1.pop().unwrap();
                let tid = *pb.tables.get(ti).ok_or_else(|| Unsupported("list index out of range".into()))?;
                self.part_mut(tid, |t| delitem(t, key))??;
                if self.part_len(tid) == 0 {
                    self.remove_table(&mut pb, tid)?;
                }
            }
            let ti = pb.tables_map[mi].1[0];
            let tid = *pb.tables.get(ti).ok_or_else(|| Unsupported("list index out of range".into()))?;
            if self.part_value_tableish(tid, key)? && !tableish {
                self.part_mut(tid, |t| delitem(t, key))??;
                pb.tables_map.remove(mi);
                drop(pb);
                return self.proxy_set(p, key, value);
            }
            self.part_mut(tid, |t| setitem(t, key, value.clone()))??;
        } else if !pb.tables.is_empty() {
            let mut ti = 0;
            if !tableish {
                let mut found = None;
                for (i, tid) in pb.tables.clone().into_iter().enumerate() {
                    if self.part_has_plain(tid)? {
                        found = Some(i);
                        break;
                    }
                }
                ti = match found {
                    Some(i) => i,
                    None => pb
                        .tables
                        .iter()
                        .position(|&t| !self.resolve(t).and_then(Item::as_table).is_some_and(is_super_table))
                        .unwrap_or(0),
                };
            }
            let tid = pb.tables[ti];
            self.part_mut(tid, |t| setitem(t, key, value.clone()))??;
            pb.tables_map.push((key.to_string(), vec![ti]));
        } else {
            match pb.container.clone() {
                Owner::Root => self.root.setitem(key, value.clone())?,
                Owner::Item(cid) => self.part_mut(cid, |t| setitem(t, key, value.clone()))??,
                Owner::Ic(_) => return unsupported("乱序表代理没有片段"),
            }
        }
        let val = match shared {
            Some(id) => IcVal::Ref(id),
            None => IcVal::Own(to_item(value, Parent::None)?),
        };
        let mut ic = std::mem::take(&mut pb.ic);
        let result = self.ic_set(&mut ic, key, val, is_str);
        pb.ic = ic;
        result?;
        order_set(&mut pb.keys, key);
        Ok(())
    }

    /// OutOfOrderTableProxy.__delitem__。
    fn proxy_del(&mut self, p: &Rc<RefCell<Proxy>>, key: &str) -> Res<()> {
        let mut pb = p.borrow_mut();
        let Some(mi) = pb.tables_map.iter().position(|(k, _)| k == key) else { return not_exist(key) };
        let list = pb.tables_map[mi].1.clone();
        for &ti in list.iter().rev() {
            let tid = *pb.tables.get(ti).ok_or_else(|| Unsupported("list index out of range".into()))?;
            self.part_mut(tid, |t| delitem(t, key))??;
            if self.part_len(tid) == 0 && pb.tables.len() > 1 {
                self.remove_table(&mut pb, tid)?;
            }
        }
        pb.tables_map.remove(mi);
        Self::ic_remove(&mut pb.ic, key)?;
        order_del(&mut pb.keys, key);
        Ok(())
    }

    // ---- 公开接口 ----

    /// 单个条目（乱序表代理、文档根与代理内部的对象返回 None）。
    pub fn item(&self, v: &View) -> Option<&Item> {
        match &v.0 {
            VK::Item { id, .. } => self.resolve(*id),
            _ => None,
        }
    }

    pub fn item_mut(&mut self, v: &View) -> Option<&mut Item> {
        match &v.0 {
            VK::Item { id, .. } => {
                let path = self.locate(*id)?;
                self.at_mut(&path)
            }
            _ => None,
        }
    }

    /// 是否为表：文档根、表、内联表与乱序表代理。
    pub fn is_dict(&self, v: &View) -> bool {
        match &v.0 {
            VK::Root | VK::Proxy(_) => true,
            VK::Item { .. } => self.view_item(v, Item::is_dict).unwrap_or(false),
        }
    }

    pub fn is_list(&self, v: &View) -> bool {
        self.view_item(v, Item::is_list).unwrap_or(false)
    }

    /// 键，按 [`Container::keys`] 的顺序。
    pub fn keys(&self, v: &View) -> Vec<String> {
        match &v.0 {
            VK::Root => self.root.keys(),
            VK::Proxy(p) => p.borrow().keys.clone(),
            VK::Item { .. } => self.view_item(v, |it| it.body().map(Container::keys).unwrap_or_default()).unwrap_or_default(),
        }
    }

    pub fn contains(&self, v: &View, key: &str) -> bool {
        match &v.0 {
            VK::Root => self.root.contains(key),
            VK::Proxy(p) => p.borrow().ic.map.contains_key(key),
            VK::Item { .. } => self.view_item(v, |it| it.body().is_some_and(|c| c.contains(key))).unwrap_or(false),
        }
    }

    pub fn is_empty(&self, v: &View) -> bool {
        self.keys(v).is_empty()
    }

    /// x[key]（不存在时 None）。
    pub fn get(&self, v: &View, key: &str) -> Res<Option<View>> {
        let ctx = v.ctx();
        let found = |c: &Container, owner: Owner| -> Res<Option<View>> {
            let Some(idx) = c.map.get(key) else { return Ok(None) };
            if idx.len() == 1 {
                return Ok(Some(View(VK::Item { id: c.body[idx[0]].1.id, ctx: ctx.clone() })));
            }
            Ok(Some(View(VK::Proxy(self.proxy_of(owner, c, key)?))))
        };
        match &v.0 {
            VK::Root => found(&self.root, Owner::Root),
            VK::Proxy(p) => self.proxy_get(p, key),
            VK::Item { id, ctx: ictx } => {
                let owned = if self.resolve(*id).is_some() { None } else { self.with_item(*id, ictx, Item::clone) };
                let item = match &owned {
                    Some(it) => it,
                    None => self.resolve(*id).ok_or_else(|| Unsupported("对象已不在文档里".into()))?,
                };
                let c = item.body().ok_or_else(|| Unsupported("不是表".into()))?;
                if owned.is_some() && c.map.get(key).is_some_and(|i| i.len() > 1) {
                    return unsupported("代理内部对象里的乱序表");
                }
                found(c, Owner::Item(*id))
            }
        }
    }

    /// 数组或表数组的元素。
    pub fn elements(&self, v: &View) -> Vec<View> {
        let ctx = v.ctx();
        let ids = self.view_item(v, |it| it.elements().iter().map(|e| e.id).collect::<Vec<_>>()).unwrap_or_default();
        ids.into_iter().map(|id| View(VK::Item { id, ctx: ctx.clone() })).collect()
    }

    /// 取出一个值，用于把条目移到别的键下；乱序表代理转成同内容的字典，赋值时转换成新表。
    pub fn take(&self, v: &View, key: &str) -> Res<Option<PyVal>> {
        match self.get(v, key)? {
            None => Ok(None),
            Some(child) => self.pyval_of(&child).map(Some),
        }
    }

    /// x[key] = value。
    pub fn set(&mut self, v: &mut View, key: &str, value: PyVal) -> Res<()> {
        match &v.0 {
            VK::Root => self.root.setitem(key, value),
            VK::Proxy(p) => {
                let p = p.clone();
                self.proxy_set(&p, key, value)
            }
            VK::Item { .. } => self.view_item_mut(v, |it| setitem(it, key, value))?,
        }
    }

    /// del x[key]。
    pub fn del(&mut self, v: &mut View, key: &str) -> Res<()> {
        match &v.0 {
            VK::Root => self.root.delitem(key),
            VK::Proxy(p) => {
                let p = p.clone();
                self.proxy_del(&p, key)
            }
            VK::Item { .. } => self.view_item_mut(v, |it| delitem(it, key))?,
        }
    }

    /// x.pop(key, None)。
    pub fn pop(&mut self, v: &mut View, key: &str) -> Res<()> {
        if !self.is_dict(v) {
            return unsupported("不是表");
        }
        if self.contains(v, key) {
            self.del(v, key)?;
        }
        Ok(())
    }

    /// x.setdefault(key, default)。
    pub fn setdefault(&mut self, v: &mut View, key: &str, default: PyVal) -> Res<View> {
        if !self.is_dict(v) {
            return unsupported("不是表");
        }
        if !self.contains(v, key) {
            self.set(v, key, default)?;
        }
        self.get(v, key)?.ok_or_else(|| Unsupported("internal".into()))
    }

    /// array[index] = value。
    pub fn array_set(&mut self, v: &View, index: usize, value: PyVal) -> Res<()> {
        self.view_item_mut(v, |it| array_setitem(it, index, value))?
    }

    /// del array[index]。
    pub fn array_del(&mut self, v: &View, index: usize) -> Res<()> {
        self.view_item_mut(v, |it| array_delitem(it, index))?
    }

    /// array.append(value)。
    pub fn array_append(&mut self, v: &View, value: PyVal) -> Res<()> {
        self.view_item_mut(v, |it| array_push(it, value))?
    }

    /// 标量的文本；表、数组与代理返回 None。
    pub fn py_str(&self, v: &View) -> Option<String> {
        self.view_item(v, Item::py_str).flatten()
    }

    pub fn as_str(&self, v: &View) -> Option<&str> {
        self.item(v).and_then(Item::as_str)
    }
}

fn set_parsing(c: &mut Container, parsing: bool) {
    c.parsed = parsing;
    for (_, v) in c.body.iter_mut() {
        match &mut v.kind {
            Kind::Table(t) => set_parsing(&mut t.body, parsing),
            Kind::AoT(a) => {
                for t in a.body.iter_mut() {
                    if let Kind::Table(t) = &mut t.kind {
                        set_parsing(&mut t.body, parsing);
                    }
                }
            }
            _ => {}
        }
    }
}

// ---- 解析 ----

const EOF: char = '\0';

struct Parser {
    src: Vec<char>,
    idx: usize,
    marker: usize,
    current: char,
    aot_stack: Vec<Vec<String>>,
}

fn in_set(c: char, set: &str) -> bool {
    c != EOF && set.contains(c)
}

const SPACES: &str = " \t";
const WS: &str = " \t\n\r";
const NUM_STOP: &str = " \t\n\r#,]}";
const DATE_TAIL_STOP: &str = "\t\n\r#,]}";

fn bare_or_space(c: char) -> bool {
    c != EOF && (c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' || c == '\t')
}

fn err<T>(msg: &str) -> Res<T> {
    unsupported(format!("tomlkit 解析失败：{msg}"))
}

impl Parser {
    fn new(text: &str) -> Parser {
        let src: Vec<char> = text.chars().collect();
        let current = src.first().copied().unwrap_or(EOF);
        Parser { idx: if src.is_empty() { 0 } else { 0 }, marker: 0, current, src, aot_stack: Vec::new() }
    }

    fn end(&self) -> bool {
        self.idx >= self.src.len()
    }

    fn inc(&mut self) -> bool {
        let next = self.idx + 1;
        if next < self.src.len() {
            self.idx = next;
            self.current = self.src[next];
            true
        } else {
            self.idx = self.src.len();
            self.current = EOF;
            false
        }
    }

    fn inc_or(&mut self) -> Res<()> {
        if self.inc() { Ok(()) } else { err("unexpected end of file") }
    }

    fn mark(&mut self) {
        self.marker = self.idx;
    }

    fn extract(&self) -> String {
        if self.marker >= self.idx {
            return String::new();
        }
        self.src[self.marker..self.idx].iter().collect()
    }

    fn slice(&self, a: usize, b: usize) -> String {
        self.src[a..b].iter().collect()
    }

    fn save(&self) -> (usize, char, usize) {
        (self.idx, self.current, self.marker)
    }

    fn restore(&mut self, s: (usize, char, usize), marker: bool) {
        self.idx = s.0;
        self.current = s.1;
        if marker {
            self.marker = s.2;
        }
    }

    fn advance_while(&mut self, f: impl Fn(char) -> bool) {
        let mut i = self.idx;
        while i < self.src.len() && f(self.src[i]) {
            i += 1;
        }
        self.idx = i;
        self.current = self.src.get(i).copied().unwrap_or(EOF);
    }

    fn advance_until(&mut self, stop: &str) {
        self.advance_while(|c| !stop.contains(c));
    }

    fn parse(&mut self) -> Res<Container> {
        let mut body = Container::new(true);
        while !self.end() {
            if self.current == '[' {
                break;
            }
            let Some((key, value)) = self.parse_item()? else { break };
            let multi = key.as_ref().is_some_and(PKey::is_multi);
            if multi || !merge_ws(&value, &mut body) {
                match key {
                    Some(k) => body.append_pkey(k, value)?,
                    None => body.append(None, value, true)?,
                }
            }
            self.mark();
        }
        while !self.end() {
            let (key, value) = self.parse_table(None)?;
            let value = match &value.kind {
                Kind::Table(t) if t.aot_element => self.parse_aot(value, vec![key.key.clone()])?,
                _ => value,
            };
            body.append(Some(key), value, true)?;
        }
        Ok(body)
    }

    fn parse_item(&mut self) -> Res<Option<(Option<PKey>, Item)>> {
        self.mark();
        let saved = self.save();
        loop {
            let c = self.current;
            if c == '\n' {
                self.inc();
                return Ok(Some((None, Item::ws(self.extract()))));
            } else if in_set(c, " \t\r") {
                if c == '\r' && self.src.get(self.idx + 1) != Some(&'\n') {
                    return err("CR");
                }
                if !self.inc() {
                    return Ok(Some((None, Item::ws(self.extract()))));
                }
            } else if c == '#' {
                let indent = self.extract();
                let (cws, comment, trail) = self.parse_comment_trail(true)?;
                return Ok(Some((None, Item::with(Kind::Comment, Trivia { indent, comment_ws: cws, comment, trail }))));
            } else if c == '[' {
                return Ok(None);
            } else {
                self.restore(saved, false);
                break;
            }
        }
        let (k, v) = self.parse_key_value(true)?;
        Ok(Some((Some(k), v)))
    }

    fn parse_comment_trail(&mut self, parse_trail: bool) -> Res<(String, String, String)> {
        if self.end() {
            return Ok((String::new(), String::new(), String::new()));
        }
        let mut comment = String::new();
        let mut comment_ws = String::new();
        self.mark();
        loop {
            let c = self.current;
            if c == '\n' {
                break;
            } else if c == '#' {
                comment_ws = self.extract();
                self.mark();
                self.inc();
                while !self.end() && !in_set(self.current, "\n\r") {
                    let code = self.current as u32;
                    if code == 0x7f || (code <= 0x1f && code != 9) {
                        return err("control char in comment");
                    }
                    if !self.inc() {
                        break;
                    }
                }
                comment = self.extract();
                self.mark();
                break;
            } else if in_set(c, " \t\r") {
                if c == '\r' && self.src.get(self.idx + 1) != Some(&'\n') {
                    return err("CR");
                }
                self.inc();
            } else {
                return err("unexpected char");
            }
            if self.end() {
                break;
            }
        }
        let mut trail = String::new();
        if parse_trail {
            self.advance_while(|c| SPACES.contains(c));
            if self.current == '\r' {
                if self.src.get(self.idx + 1) != Some(&'\n') {
                    return err("CR");
                }
                self.inc();
            }
            if self.current == '\n' {
                self.inc();
            }
            if self.idx != self.marker || in_set(self.current, WS) {
                trail = self.extract();
            }
        }
        Ok((comment_ws, comment, trail))
    }

    fn parse_key_value(&mut self, parse_comment: bool) -> Res<(PKey, Item)> {
        self.mark();
        self.advance_while(|c| SPACES.contains(c));
        let indent = self.extract();
        let mut key = self.parse_key()?;
        self.mark();
        let mut found_equals = self.current == '=';
        while in_set(self.current, "= \t") && self.inc() {
            if self.current == '=' {
                if found_equals {
                    return err("unexpected =");
                }
                found_equals = true;
            }
        }
        if !found_equals {
            return err("expected =");
        }
        key.sep = self.extract();
        let mut val = self.parse_value()?;
        if parse_comment {
            let (cws, comment, trail) = self.parse_comment_trail(true)?;
            if val.trivia.comment_ws.is_empty() {
                val.trivia.comment_ws = cws;
            }
            val.trivia.comment = comment;
            val.trivia.trail = trail;
        } else {
            val.trivia.trail = String::new();
        }
        val.trivia.indent = indent;
        Ok((key, val))
    }

    fn parse_key(&mut self) -> Res<PKey> {
        let mut parts = vec![self.parse_simple_key()?];
        while self.current == '.' {
            self.inc();
            parts.push(self.parse_simple_key()?);
        }
        Ok(PKey { parts, sep: String::new() })
    }

    fn parse_simple_key(&mut self) -> Res<Key> {
        self.mark();
        self.advance_while(|c| SPACES.contains(c));
        if self.current == '"' || self.current == '\'' {
            let mut original = self.extract();
            let (t, kt) = if self.current == '"' { (StrType::Slb, KeyType::Basic) } else { (StrType::Sll, KeyType::Literal) };
            let s = self.parse_string(t)?;
            let Kind::Str { t: st, value, .. } = &s.kind else { unreachable!() };
            if st.is_multiline() {
                return err("multiline key");
            }
            let value = value.clone();
            original += &s.as_string();
            self.mark();
            self.advance_while(|c| SPACES.contains(c));
            original += &self.extract();
            Ok(Key { key: value, t: kt, original, sep: String::new(), dotted: false })
        } else {
            self.advance_while(bare_or_space);
            let original = self.extract();
            let key = original.trim().to_string();
            if key.is_empty() {
                return err("empty key");
            }
            if key.contains([' ', '\t']) {
                return err("invalid key");
            }
            Ok(Key { key, t: KeyType::Bare, original, sep: String::new(), dotted: false })
        }
    }

    fn peek(&mut self, n: usize) -> String {
        let saved = self.save();
        let mut buf = String::new();
        for _ in 0..n {
            if self.current != EOF && !" \t\n\r#,]}".contains(self.current) {
                buf.push(self.current);
                self.inc();
                continue;
            }
            break;
        }
        self.restore(saved, false);
        buf
    }

    fn parse_value(&mut self) -> Res<Item> {
        self.mark();
        let c = self.current;
        if c == '"' {
            return self.parse_string(StrType::Slb);
        }
        if c == '\'' {
            return self.parse_string(StrType::Sll);
        }
        if c == 't' || c == 'f' {
            let word = if c == 't' { "true" } else { "false" };
            for w in word.chars() {
                if self.current != w {
                    return err("bad bool");
                }
                self.inc();
            }
            return Ok(Item::new(Kind::Bool(c == 't')));
        }
        if c == '[' {
            return self.parse_array();
        }
        if c == '{' {
            return self.parse_inline_table();
        }
        let peek = self.peek(4);
        if c == '+' || c == '-' || ["+inf", "-inf", "inf", "+nan", "-nan", "nan"].contains(&peek.as_str()) {
            self.advance_until(NUM_STOP);
            let raw = self.extract();
            return parse_number(&raw).ok_or_else(|| Unsupported("tomlkit 解析失败：number".into()));
        }
        if c.is_ascii_digit() {
            self.advance_until(NUM_STOP);
            let raw = self.extract();
            static LOOSE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let loose = LOOSE.get_or_init(|| regex::Regex::new(
                r"^(?P<date>(\d{4})-(\d{2})-(\d{2}))?((?P<sep>[Tt ])?(?P<time>(\d{2}):(\d{2})(:(\d{2})(\.([0-9]+))?)?)(?P<tz>([Zz])|([\+\-]([01][0-9]|2[0-3]):([0-5][0-9])))?)?$",
            )
            .unwrap());
            if let Some(m) = loose.captures(&raw) {
                let (date, time) = (m.name("date").is_some(), m.name("time").is_some());
                if date && time {
                    return Ok(Item::new(Kind::Date { raw }));
                }
                if date {
                    self.mark();
                    self.advance_until(DATE_TAIL_STOP);
                    let time_raw = self.extract();
                    let time_part = time_raw.trim_end().to_string();
                    let mut item = Item::new(Kind::Date { raw: raw.clone() });
                    item.trivia.comment_ws = time_raw[time_part.len()..].to_string();
                    if time_part.is_empty() {
                        return Ok(item);
                    }
                    item.kind = Kind::Date { raw: raw + &time_part };
                    return Ok(item);
                }
                if time {
                    return Ok(Item::new(Kind::Date { raw }));
                }
            }
            return parse_number(&raw).ok_or_else(|| Unsupported("tomlkit 解析失败：number".into()));
        }
        err("unexpected char in value")
    }

    fn parse_array(&mut self) -> Res<Item> {
        self.inc_or()?;
        let mut elems: Vec<Item> = Vec::new();
        let mut prev_value = false;
        loop {
            let mark = self.idx;
            self.advance_while(|c| WS.contains(c));
            let indent = self.slice(mark, self.idx);
            if indent.contains(['\n', '\r']) {
                elems.push(Item::ws(indent));
                continue;
            }
            if self.current == '#' {
                let (cws, comment, trail) = self.parse_comment_trail(false)?;
                elems.push(Item::with(Kind::Comment, Trivia { indent, comment_ws: cws, comment, trail }));
                continue;
            }
            if !indent.is_empty() {
                elems.push(Item::ws(indent));
                continue;
            }
            if !prev_value && self.current != ']' {
                if self.end() {
                    return err("eof in array");
                }
                elems.push(self.parse_value()?);
                prev_value = true;
                continue;
            }
            if prev_value && self.current == ',' {
                self.inc_or()?;
                if let Some(Item { kind: Kind::Ws(s), .. }) = elems.last_mut() {
                    s.push(',');
                } else {
                    elems.push(Item::ws(","));
                }
                prev_value = false;
                continue;
            }
            if self.current == ']' {
                self.inc();
                break;
            }
            return err("unexpected char in array");
        }
        Ok(Item::new(Kind::Array(Array::from_items(elems))))
    }

    fn parse_inline_table(&mut self) -> Res<Item> {
        self.inc_or()?;
        let mut elems = Container::new(true);
        let mut expect_key = true;
        loop {
            loop {
                let mark = self.idx;
                self.advance_while(|c| WS.contains(c));
                let raw = self.slice(mark, self.idx);
                if !raw.is_empty() {
                    elems.append(None, Item::ws(raw), true)?;
                }
                if self.current != '#' {
                    break;
                }
                let (cws, comment, trail) = self.parse_comment_trail(false)?;
                elems.append(None, Item::with(Kind::Comment, Trivia { indent: String::new(), comment_ws: cws, comment, trail }), true)?;
            }
            if self.current == '}' {
                self.inc();
                break;
            }
            if self.end() {
                return err("eof in inline table");
            }
            if expect_key {
                if self.current == ',' {
                    return err("unexpected ,");
                }
                let (key, val) = self.parse_key_value(false)?;
                elems.append_pkey(key, val)?;
                expect_key = false;
                continue;
            }
            if self.current != ',' {
                return err("expected ,");
            }
            elems.append(None, Item::ws(","), true)?;
            self.inc_or()?;
            expect_key = true;
        }
        Ok(Item::new(Kind::Inline(InlineTable { body: elems, new: false })))
    }

    fn parse_string(&mut self, delim0: StrType) -> Res<Item> {
        let mut delim = delim0;
        if self.current != delim.unit() {
            return err("bad string start");
        }
        self.inc_or()?;
        if self.current == delim.unit() {
            if !self.inc() || self.current != delim.unit() {
                return Ok(Item::new(Kind::Str { t: delim, value: String::new(), original: String::new() }));
            }
            self.inc_or()?;
            delim = delim.toggle();
        }
        self.mark();
        let mut value = String::new();
        if delim.is_multiline() && self.current == '\n' {
            self.inc_or()?;
        } else if delim.is_multiline() && self.current == '\r' && self.src.get(self.idx + 1) == Some(&'\n') {
            self.inc_or()?;
            self.inc_or()?;
        }
        let mut escaped = false;
        loop {
            if self.end() {
                return err("eof in string");
            }
            let c = self.current;
            let code = c as u32;
            if !escaped && delim.is_multiline() == false && (code == 0x7f || (code <= 0x1f && code != 9)) {
                return err("control char in string");
            }
            if !escaped && delim.is_multiline() && (code == 0x7f || (code <= 0x1f && code != 9 && code != 10 && code != 13)) {
                return err("control char in string");
            }
            if !escaped && c == delim.unit() {
                let mut original = self.extract();
                if delim.is_multiline() {
                    let mut close = String::new();
                    while self.current == delim.unit() {
                        close.push(self.current);
                        self.inc();
                    }
                    let n = close.chars().count();
                    if n < 3 {
                        value += &close;
                        continue;
                    }
                    if n == 3 {
                        return Ok(Item::new(Kind::Str { t: delim, value, original }));
                    }
                    if n >= 6 {
                        return err("too many quotes");
                    }
                    let extra: String = close.chars().take(n - 3).collect();
                    value += &extra;
                    original += &extra;
                    return Ok(Item::new(Kind::Str { t: delim, value, original }));
                }
                self.inc();
                return Ok(Item::new(Kind::Str { t: delim, value, original }));
            } else if delim.is_basic() && escaped {
                value += &self.parse_escaped_char(delim.is_multiline())?;
                escaped = false;
            } else if delim.is_basic() && c == '\\' {
                escaped = true;
                self.inc_or()?;
            } else {
                value.push(c);
                self.inc();
            }
        }
    }

    fn parse_escaped_char(&mut self, multiline: bool) -> Res<String> {
        if multiline && in_set(self.current, WS) {
            let mut tmp = String::new();
            while in_set(self.current, WS) {
                tmp.push(self.current);
                self.inc_or()?;
            }
            if !tmp.contains('\n') {
                return err("bad escape");
            }
            return Ok(String::new());
        }
        let simple = match self.current {
            'b' => Some('\u{8}'),
            't' => Some('\t'),
            'n' => Some('\n'),
            'f' => Some('\u{c}'),
            'r' => Some('\r'),
            'e' => Some('\u{1b}'),
            '"' => Some('"'),
            '\\' => Some('\\'),
            _ => None,
        };
        if let Some(c) = simple {
            self.inc_or()?;
            return Ok(c.to_string());
        }
        let n = match self.current {
            'u' => 4,
            'U' => 8,
            'x' => 2,
            _ => return err("bad escape"),
        };
        let start = self.idx + 1;
        if start + n > self.src.len() {
            return err("bad escape");
        }
        let hex: String = self.src[start..start + n].iter().collect();
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return err("bad escape");
        }
        let code = u32::from_str_radix(&hex, 16).map_err(|_| Unsupported("bad escape".into()))?;
        let ch = char::from_u32(code).ok_or_else(|| Unsupported("bad escape".into()))?;
        for _ in 0..=n {
            self.inc();
        }
        Ok(ch.to_string())
    }

    fn peek_table(&mut self) -> Res<(bool, Vec<String>)> {
        let saved = self.save();
        self.inc();
        let mut aot = false;
        if self.current == '[' {
            self.inc();
            aot = true;
        }
        let key = self.parse_key();
        self.restore(saved, true);
        Ok((aot, key?.names()))
    }

    fn parse_aot(&mut self, first: Item, name_first: Vec<String>) -> Res<Item> {
        let mut payload = vec![first];
        self.aot_stack.push(name_first.clone());
        while !self.end() {
            let (is_aot_next, name_next) = self.peek_table()?;
            if is_aot_next && name_next == name_first {
                let (_, table) = self.parse_table(Some(&name_first))?;
                payload.push(table);
            } else {
                break;
            }
        }
        self.aot_stack.pop();
        let mut a = Item::with(Kind::AoT(AoT { body: Vec::new(), name: None, parsed: true }), Trivia::empty_trail());
        for t in payload {
            aot_append(&mut a, t);
        }
        Ok(a)
    }

    fn parse_table(&mut self, parent_name: Option<&[String]>) -> Res<(Key, Item)> {
        if self.current != '[' {
            return err("table");
        }
        let indent = self.extract();
        self.inc();
        if self.end() {
            return err("eof");
        }
        let mut is_aot = false;
        if self.current == '[' {
            if !self.inc() {
                return err("eof");
            }
            is_aot = true;
        }
        let full_key = self.parse_key()?;
        if self.end() || self.current != ']' {
            return err("bad table header");
        }
        let full_names = full_key.names();
        let display = full_key.as_string();
        let parent_parts = parent_name.map(|p| p.len()).unwrap_or(0);
        let missing_table = full_key.parts.len() > parent_parts + 1;
        let name_parts: Vec<Key> = full_key.parts[parent_parts.min(full_key.parts.len())..].to_vec();
        self.inc();
        if is_aot {
            if self.end() || self.current != ']' {
                return err("bad aot header");
            }
            self.inc();
        }
        let (cws, comment, trail) = self.parse_comment_trail(true)?;
        let tr = Trivia { indent: indent.clone(), comment_ws: cws.clone(), comment: comment.clone(), trail: trail.clone() };
        let first_name = name_parts.first().map(|k| k.key.clone()).unwrap_or_else(|| full_names.join("."));
        // 路径：result（最外层，可能是补出的超级表）与 table（最内层，接收键值）。
        let mut result: Option<Item> = None;
        let mut key: Key;
        // 最内层表沿路径的键（相对 result）。
        let mut chain_keys: Vec<Key> = Vec::new();
        let mut table = table_item(
            Table::parsed(Container::new(true), is_aot, Some(false), Some(first_name.clone()), Some(display.clone())),
            tr.clone(),
        );
        if name_parts.len() > 1 {
            let in_stack = self.aot_stack.iter().any(|s| s.len() == 1 && s[0] == name_parts[0].key);
            let _ = missing_table;
            let sup = table_item(
                Table::parsed(Container::new(true), is_aot && in_stack, Some(true), Some(name_parts[0].key.clone()), None),
                Trivia { indent: String::new(), comment_ws: cws.clone(), comment: comment.clone(), trail: trail.clone() },
            );
            result = Some(sup);
            key = name_parts[0].clone();
            let n = name_parts.len();
            for (i, name) in name_parts[1..].iter().enumerate() {
                let last = i == n - 2;
                let child = table_item(
                    Table::parsed(
                        Container::new(true),
                        is_aot && last,
                        Some(!last),
                        Some(name.key.clone()),
                        if last { Some(display.clone()) } else { None },
                    ),
                    tr.clone(),
                );
                chain_keys.push(name.clone());
                if last {
                    table = child;
                } else {
                    // 中间的超级表先放入路径，最后再组装。
                    let parent = descend(result.as_mut().unwrap(), &chain_keys[..chain_keys.len() - 1], is_aot)?;
                    table_raw_append(parent, Some(name.clone()), child)?;
                }
            }
        } else {
            key = name_parts.first().cloned().unwrap_or_else(|| full_key.parts[0].clone());
        }
        // 解析表体
        let mut children: Vec<(Key, Item)> = Vec::new();
        while !self.end() {
            if let Some((k, v)) = self.parse_item()? {
                let body = table.body_mut().unwrap();
                if !merge_ws(&v, body) {
                    match k {
                        Some(k) => {
                            if k.is_multi() {
                                body.handle_dotted_key(k, v)?;
                            } else {
                                let mut kk = k.parts.into_iter().next().unwrap();
                                kk.sep = k.sep;
                                body.append(Some(kk), v, false)?;
                            }
                        }
                        None => body.append(None, v, false)?,
                    }
                }
            } else if self.current == '[' {
                let (_, key_next) = self.peek_table()?;
                if is_child(&full_names, &key_next) {
                    let (kn, tn) = self.parse_table(Some(&full_names))?;
                    children.push((kn, tn));
                    while !self.end() {
                        let (_, key_next) = self.peek_table()?;
                        if !is_child(&full_names, &key_next) {
                            break;
                        }
                        let (kn, tn) = self.parse_table(Some(&full_names))?;
                        children.push((kn, tn));
                    }
                }
                break;
            } else {
                return err("internal");
            }
        }
        for (kn, tn) in children {
            table_raw_append(&mut table, Some(kn), tn)?;
        }
        let out = match result {
            None => {
                let mut r = table;
                if is_aot && (self.aot_stack.is_empty() || full_names != *self.aot_stack.last().unwrap()) {
                    r = self.parse_aot(r, full_names.clone())?;
                }
                r
            }
            Some(mut sup) => {
                let last_key = chain_keys.last().unwrap().clone();
                let parent = descend(&mut sup, &chain_keys[..chain_keys.len() - 1], is_aot)?;
                if is_aot {
                    let name = parent.as_table().and_then(|t| t.name.clone());
                    let mut a = Item::with(Kind::AoT(AoT { body: Vec::new(), name, parsed: true }), Trivia::empty_trail());
                    aot_append(&mut a, table);
                    table_raw_append(parent, Some(last_key), a)?;
                } else {
                    table_raw_append(parent, Some(last_key), table)?;
                }
                sup
            }
        };
        key.sep = String::new();
        Ok((key, out))
    }
}

/// 沿超级表链往下走到最内层的父表。
fn descend<'a>(root: &'a mut Item, keys: &[Key], _aot: bool) -> Res<&'a mut Item> {
    let mut cur = root;
    for k in keys {
        let body = cur.body_mut().unwrap();
        let idx = body.map.get(&k.key).and_then(|v| v.last().copied()).ok_or_else(|| Unsupported("internal".into()))?;
        cur = &mut body.body[idx].1;
    }
    Ok(cur)
}

/// Table.raw_append：不补缩进。
fn table_raw_append(table: &mut Item, key: Option<Key>, item: Item) -> Res<()> {
    let body = table.body_mut().ok_or_else(|| Unsupported("internal".into()))?;
    body.append(key, item, false)
}

fn is_child(parent: &[String], child: &[String]) -> bool {
    parent != child && child.len() >= parent.len() && child[..parent.len()] == *parent
}

fn merge_ws(item: &Item, container: &mut Container) -> bool {
    let Kind::Ws(s) = &item.kind else { return false };
    match container.body.last_mut() {
        Some((_, Item { kind: Kind::Ws(last), .. })) => {
            last.push_str(s);
            true
        }
        _ => false,
    }
}

fn parse_number(raw0: &str) -> Option<Item> {
    let (sign, raw) = match raw0.chars().next() {
        Some(c @ ('+' | '-')) => (c.to_string(), &raw0[1..]),
        _ => (String::new(), raw0),
    };
    if raw.chars().count() > 1
        && ((raw.starts_with('0') && !["0.", "0o", "0x", "0b", "0e", "0E"].iter().any(|p| raw.starts_with(p)))
            || (!sign.is_empty() && raw.starts_with('.')))
    {
        return None;
    }
    if ["0o", "0x", "0b"].iter().any(|p| raw.starts_with(p)) && !sign.is_empty() {
        return None;
    }
    let (base, digit): (u32, fn(char) -> bool) = if raw.starts_with("0b") {
        (2, |c| c == '0' || c == '1')
    } else if raw.starts_with("0o") {
        (8, |c| ('0'..='7').contains(&c))
    } else if raw.starts_with("0x") {
        (16, |c| c.is_ascii_hexdigit())
    } else {
        (10, |c| c.is_ascii_digit())
    };
    let chars: Vec<char> = raw.chars().collect();
    let mut clean = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' && i > 0 && i + 1 < chars.len() && digit(chars[i - 1]) && digit(chars[i + 1]) {
            continue;
        }
        clean.push(c);
    }
    let clean = clean.to_lowercase();
    if clean.contains('_') {
        return None;
    }
    if (clean == "inf" || clean == "nan") && raw != clean {
        return None;
    }
    if clean.ends_with('.') || (!clean.starts_with("0x") && clean.split('e').next().unwrap_or("").ends_with('.')) {
        return None;
    }
    let digits = if base == 10 { clean.as_str() } else { &clean[2..] };
    if !digits.is_empty() && digits.chars().all(|c| c.is_digit(base)) {
        let v = i128::from_str_radix(digits, base).ok()?;
        let v = if sign == "-" { -v } else { v };
        return Some(Item::new(Kind::Int { raw: raw0.to_string(), value: v }));
    }
    if base == 10 && (clean.contains('.') || clean.contains('e') || clean == "inf" || clean == "nan") {
        let ok = clean == "inf" || clean == "nan" || format!("{sign}{clean}").parse::<f64>().is_ok();
        if ok {
            return Some(Item::new(Kind::Float { raw: raw0.to_string() }));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn roundtrip_basic() {
        let text = "# c\na = 1\n\n[nodes.x]\nb = \"y\" # z\n[[nodes.x.routes]]\nj = 1\n\n[s]\nm = [\n  \"a\", # c\n  \"b\",\n]\nt = {a = 1, b.c = 2}\n";
        let doc = Document::parse(text).unwrap();
        assert_eq!(doc.dumps(), text);
        // 按通用换行读入；parse_raw 保留 CRLF。
        assert_eq!(Document::parse("a = 1\r\n[t]\r\nb = 2").unwrap().dumps(), "a = 1\n[t]\nb = 2");
        assert_eq!(Document::parse_raw("a = 1\r\n").unwrap().dumps(), "a = 1\r\n");
    }

    fn pyval(v: &Value) -> PyVal {
        match v {
            Value::Bool(b) => PyVal::Bool(*b),
            Value::Number(n) => PyVal::Int(n.as_i64().unwrap()),
            Value::String(s) => PyVal::Str(s.clone()),
            Value::Array(a) => PyVal::List(a.iter().map(pyval).collect()),
            Value::Object(o) => {
                if let Some(t) = o.get("__table__") {
                    return new_table(t.as_bool());
                }
                if o.contains_key("__inline__") {
                    return new_inline_table();
                }
                if o.contains_key("__array__") {
                    return new_array();
                }
                PyVal::Dict(o.iter().map(|(k, v)| (k.clone(), pyval(v))).collect())
            }
            Value::Null => unreachable!(),
        }
    }

    fn nav(doc: &Document, start: &View, path: &[Value]) -> Res<View> {
        let mut v = start.clone();
        for seg in path {
            v = match seg {
                Value::String(k) => doc.get(&v, k)?.ok_or_else(|| Unsupported("nav".into()))?,
                Value::Number(i) => doc.elements(&v).get(i.as_u64().unwrap() as usize).cloned().ok_or_else(|| Unsupported("nav".into()))?,
                _ => unreachable!(),
            };
        }
        Ok(v)
    }

    fn apply(doc: &mut Document, start: &View, op: &[Value]) -> Res<()> {
        let name = op[0].as_str().unwrap();
        let v = nav(doc, start, op[1].as_array().unwrap())?;
        if name == "seq" {
            for sub in op[2].as_array().unwrap() {
                apply(doc, &v, sub.as_array().unwrap())?;
            }
            return Ok(());
        }
        let r = apply_one(doc, v.clone(), op, name);
        if std::env::var("HB_TOMLKIT_TRACE").is_ok() {
            eprintln!("OP {}\n{}", Value::Array(op.to_vec()), Value::String(doc.dumps()));
        }
        r
    }

    fn apply_one(doc: &mut Document, mut v: View, op: &[Value], name: &str) -> Res<()> {
        if name.starts_with("arr") {
            let index = || op[2].as_u64().unwrap() as usize;
            return match name {
                "arrset" => doc.array_set(&v, index(), pyval(&op[3])),
                "arrdel" => doc.array_del(&v, index()),
                _ => doc.array_append(&v, pyval(&op[2])),
            };
        }
        let key = op[2].as_str().unwrap();
        match name {
            "set" => doc.set(&mut v, key, pyval(&op[3])),
            "del" => doc.del(&mut v, key),
            "setdefault" => doc.setdefault(&mut v, key, pyval(&op[3])).map(|_| ()),
            "sdset" => {
                let mut child = doc.setdefault(&mut v, key, pyval(&op[3]))?;
                doc.set(&mut child, op[4].as_str().unwrap(), pyval(&op[5]))
            }
            "move" => {
                let item = doc.take(&v, key)?.ok_or_else(|| Unsupported("move".into()))?;
                doc.del(&mut v, key)?;
                doc.set(&mut v, op[3].as_str().unwrap(), item)
            }
            _ => unreachable!(),
        }
    }

    /// HB_TOMLKIT_FILE 指向的文件能原样输出（一次性核对真实配置用，只读）。
    #[test]
    fn roundtrip_file() {
        let Ok(path) = std::env::var("HB_TOMLKIT_FILE") else { return };
        let text = std::fs::read_to_string(path).unwrap();
        let doc = Document::parse(&text).unwrap();
        assert_eq!(doc.dumps(), text);
        let root = doc.root_view();
        for key in doc.root.keys() {
            eprintln!("{key}: {}", if doc.get(&root, &key).unwrap().unwrap().is_proxy() { "乱序表" } else { "表" });
        }
    }

    /// 与 tomlkit 的差分语料逐条对比。语料由 tomlkit 0.15 生成并已冻结。
    #[test]
    fn corpus() {
        // HB_TOMLKIT_CORPUS 可指向临时生成的更大语料做一次性核对。
        // 默认两份：随机文档与乱序表为主的文档。
        let texts = match std::env::var("HB_TOMLKIT_CORPUS") {
            Ok(path) => vec![std::fs::read_to_string(path).unwrap()],
            Err(_) => vec![
                include_str!("../testdata/tomlkit_corpus.json").to_string(),
                include_str!("../testdata/tomlkit_corpus_ooo.json").to_string(),
            ],
        };
        let mut all = Vec::new();
        for text in &texts {
            let data: Value = serde_json::from_str(text).unwrap();
            all.extend(data["cases"].as_array().unwrap().iter().cloned());
        }
        let cases = &all;
        let (mut ok, mut skipped, mut failed) = (0, 0, Vec::new());
        let mut reasons: HashMap<String, usize> = HashMap::new();
        let mut nonrt = (0, 0);
        for (n, case) in cases.iter().enumerate() {
            let text = case["doc"].as_str().unwrap();
            // tomlkit 自身不能原样输出的文档：输出须与 tomlkit 的重排一致（dump）。
            let lenient = case.get("roundtrip").is_some();
            if let Ok(only) = std::env::var("HB_TOMLKIT_TRACE") {
                if only != n.to_string() {
                    continue;
                }
            }
            let doc = Document::parse_raw(text);
            let mut doc = match doc {
                Ok(d) => d,
                Err(e) => {
                    if lenient {
                        nonrt.1 += 1;
                        continue;
                    }
                    failed.push(format!("#{n} 解析失败 {e} {text:?}"));
                    continue;
                }
            };
            let want_dump = case.get("dump").and_then(Value::as_str).unwrap_or(text);
            if doc.dumps() != want_dump {
                if lenient {
                    nonrt.1 += 1;
                    if std::env::var("HB_TOMLKIT_VERBOSE").is_ok() {
                        eprintln!("#{n} 非原样文档输出不同\n文档 {text:?}\n期望 {want_dump:?}\n实际 {:?}\n", doc.dumps());
                    }
                    continue;
                }
                failed.push(format!("#{n} 原样输出不同 {text:?}"));
                continue;
            }
            let mut result = Ok(());
            let root = doc.root_view();
            for op in case["ops"].as_array().unwrap() {
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(&mut doc, &root, op.as_array().unwrap())));
                result = match caught {
                    Ok(r) => r,
                    Err(_) => {
                        failed.push(format!("#{n} 崩溃\n文档 {text:?}\n操作 {}", case["ops"]));
                        Err(Unsupported("panic".into()))
                    }
                };
                if result.is_err() {
                    break;
                }
            }
            let tag = if lenient { "非原样文档" } else { "" };
            match (result, case["out"].as_str()) {
                (Ok(()), Some(want)) => {
                    let got = doc.dumps();
                    if got == want {
                        ok += 1;
                        if lenient {
                            nonrt.0 += 1;
                        }
                    } else {
                        failed.push(format!("#{n} {tag}输出不同\n文档 {text:?}\n操作 {}\n期望 {want:?}\n实际 {got:?}", case["ops"]));
                    }
                }
                (Ok(()), None) => {
                    failed.push(format!("#{n} tomlkit 报错而 Rust 成功\n文档 {text:?}\n操作 {}\n实际 {:?}", case["ops"], doc.dumps()));
                }
                (Err(e), want) => {
                    if want.is_some() {
                        *reasons.entry(e.0.chars().take(40).collect()).or_default() += 1;
                        if std::env::var("HB_TOMLKIT_VERBOSE").is_ok() {
                            eprintln!("#{n} 跳过：{}\n文档 {text:?}\n操作 {}\n", e.0, case["ops"]);
                        }
                    }
                    skipped += 1
                }
            }
        }
        let mut reasons: Vec<_> = reasons.into_iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!("tomlkit 成功而 Rust 拒绝的原因：{reasons:?}");
        eprintln!("非原样文档：一致 {}，解析或输出不同 {}", nonrt.0, nonrt.1);
        for f in failed.iter().take(5) {
            eprintln!("{f}\n");
        }
        eprintln!("一致 {ok}，跳过 {skipped}，不一致 {}", failed.len());
        let limit: usize = std::env::var("HB_TOMLKIT_SHOW").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
        for f in failed.iter().skip(5).take(limit.saturating_sub(5)) {
            eprintln!("{f}\n");
        }
        assert!(failed.is_empty());
        // 跳过的多是 tomlkit 自身也报错的操作；tomlkit 成功而这里拒绝的不得超过 1%。
        let rejected: usize = reasons.iter().map(|(_, n)| n).sum();
        assert!(rejected * 100 <= cases.len(), "Rust 拒绝过多：{rejected}");
    }
}
