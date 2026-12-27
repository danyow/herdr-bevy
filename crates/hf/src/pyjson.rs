//! JSON 输出。状态文件、签名内容与 `--json` 都用它，排版固定：
//! 默认分隔符 `", "`、`": "`；indent 时每层缩进 N 个空格。

use std::io;

use serde_json::Value;
use serde_json::ser::{Formatter, Serializer};

struct Python {
    indent: Option<usize>,
    level: usize,
    has_value: bool,
    /// separators=(',', ':')
    compact: bool,
}

impl Python {
    fn newline<W: ?Sized + io::Write>(&self, w: &mut W) -> io::Result<()> {
        if let Some(n) = self.indent {
            w.write_all(b"\n")?;
            w.write_all(" ".repeat(n * self.level).as_bytes())?;
        }
        Ok(())
    }
}

impl Formatter for Python {
    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.level += 1;
        self.has_value = false;
        w.write_all(b"[")
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.level -= 1;
        if self.has_value {
            self.newline(w)?;
        }
        self.has_value = true;
        w.write_all(b"]")
    }
    fn begin_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if !first {
            w.write_all(if self.indent.is_some() || self.compact { b"," } else { b", " })?;
        }
        self.newline(w)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, _w: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.level += 1;
        self.has_value = false;
        w.write_all(b"{")
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.level -= 1;
        if self.has_value {
            self.newline(w)?;
        }
        self.has_value = true;
        w.write_all(b"}")
    }
    fn begin_object_key<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if !first {
            w.write_all(if self.indent.is_some() || self.compact { b"," } else { b", " })?;
        }
        self.newline(w)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(if self.compact { b":" } else { b": " })
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, _w: &mut W) -> io::Result<()> {
        self.has_value = true;
        Ok(())
    }
    fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
        w.write_all(float_repr(value).as_bytes())
    }
}

/// 浮点数的写法：整数值带 `.0`，其余用最短往返表示；指数小于 -4 或不小于 16 时用科学计数（`1e+16`、`1.5e-05`）。
pub fn float_repr(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() { "NaN".into() } else if value > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sci = format!("{value:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if value != 0.0 && !(-4..16).contains(&exp) {
        return format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let text = format!("{value}");
    if text.contains('.') { text } else { format!("{text}.0") }
}

/// 键排序，非 ASCII 写成 \uXXXX；清理票据的指纹用它计算。
pub fn dumps_ascii_sorted(value: &Value) -> String {
    fn string(out: &mut String, s: &str) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn walk(out: &mut String, v: &Value) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => match (n.as_i64(), n.as_u64()) {
                (Some(i), _) => out.push_str(&i.to_string()),
                (_, Some(u)) => out.push_str(&u.to_string()),
                _ => out.push_str(&float_repr(n.as_f64().unwrap_or(0.0))),
            },
            Value::String(s) => string(out, s),
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    walk(out, x);
                }
                out.push(']');
            }
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    string(out, k);
                    out.push_str(": ");
                    walk(out, &o[k.as_str()]);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    walk(&mut out, value);
    out
}

fn dump(value: &Value, indent: Option<usize>) -> String {
    dump_with(value, indent, false)
}

fn dump_with(value: &Value, indent: Option<usize>, compact: bool) -> String {
    let mut out = Vec::new();
    let mut ser = Serializer::with_formatter(&mut out, Python { indent, level: 0, has_value: false, compact });
    serde::Serialize::serialize(value, &mut ser).expect("序列化 JSON");
    String::from_utf8(out).expect("JSON 是 UTF-8")
}

/// 默认分隔符，非 ASCII 原样写出。
pub fn dumps(value: &Value) -> String {
    dump(value, None)
}

/// 紧凑分隔符，非 ASCII 原样写出。
pub fn dumps_compact(value: &Value) -> String {
    dump_with(value, None, true)
}

/// 键排序、紧凑分隔符，非 ASCII 原样写出。
pub fn dumps_sorted_compact(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    dumps_compact(&sorted(value))
}

/// 每层缩进 n 个空格，非 ASCII 原样写出。
#[allow(dead_code)]
pub fn dumps_indent(value: &Value, indent: usize) -> String {
    dump(value, Some(indent))
}

/// 默认分隔符，非 ASCII 与 DEL 写成 \uXXXX。
pub fn dumps_ascii(value: &Value) -> String {
    let mut out = String::new();
    for c in dumps(value).chars() {
        if (c as u32) < 0x7f {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for unit in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python() {
        assert_eq!(dumps(&json!({"schema": 1, "protocol": 2})), r#"{"schema": 1, "protocol": 2}"#);
        assert_eq!(dumps(&json!({"a": [1, 2], "b": "中", "c": null, "d": true, "e": 1.5})),
                   r#"{"a": [1, 2], "b": "中", "c": null, "d": true, "e": 1.5}"#);
        assert_eq!(dumps_indent(&json!({"a": [1, {"b": []}], "c": {}}), 2),
                   "{\n  \"a\": [\n    1,\n    {\n      \"b\": []\n    }\n  ],\n  \"c\": {}\n}");
        assert_eq!(float_repr(3.0), "3.0");
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(1.5e-5), "1.5e-05");
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(1796270390.0438187), "1796270390.0438187");
        assert_eq!(dumps_ascii_sorted(&json!({"b": "中\n", "a": [1, null, 2.5]})), r#"{"a": [1, null, 2.5], "b": "\u4e2d\n"}"#);
        assert_eq!(float_repr(0.1), "0.1");
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(1.5e-5), "1.5e-05");
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(1732695300.25), "1732695300.25");
        assert_eq!(float_repr(-0.0), "-0.0");
        assert_eq!(dumps_compact(&json!({"a": [1, 2.0], "b": {}})), r#"{"a":[1,2.0],"b":{}}"#);
        assert_eq!(dumps_sorted_compact(&json!({"b": 1, "a": {"d": 1, "c": 2}})), r#"{"a":{"c":2,"d":1},"b":1}"#);
    }
}

/// JSON 解析错误的说明：常见的两类给出固定文字，其余用解析库的说明。
pub fn loads_error(text: &str, err: &serde_json::Error) -> String {
    let position = |char_index: usize| {
        let before: String = text.chars().take(char_index).collect();
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().map(|l| l.chars().count()).unwrap_or(0) + 1;
        format!("line {line} column {column} (char {char_index})")
    };
    // 先看开头是不是一个完整的值：是的话就是“Extra data”。
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    if let Some(Ok(_)) = stream.next() {
        let offset = stream.byte_offset();
        let rest = &text[offset..];
        let skipped = rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r']).len();
        let chars = text[..offset + skipped].chars().count();
        return format!("Extra data: {}", position(chars));
    }
    let first = text.chars().position(|c| !matches!(c, ' ' | '\t' | '\n' | '\r')).unwrap_or(text.chars().count());
    let starts_value = text.chars().nth(first).is_some_and(|c| "{[\"-0123456789tfnNI".contains(c));
    if !starts_value {
        return format!("Expecting value: {}", position(first));
    }
    // 截断在需要值的地方（如 "[1," 或 "{\"a\":"）：报告文本末尾缺值。
    if err.is_eof() && text.trim_end().ends_with([',', ':', '[']) {
        return format!("Expecting value: {}", position(text.chars().count()));
    }
    // 其余常见语法错误：按 serde 给出的行列换算成字符位置，套用同一格式。
    let message = err.to_string();
    let python = [
        ("key must be a string", "Expecting property name enclosed in double quotes"),
        ("expected `:`", "Expecting ':' delimiter"),
        ("expected `,` or `}`", "Expecting ',' delimiter"),
        ("expected `,` or `]`", "Expecting ',' delimiter"),
        ("expected value", "Expecting value"),
    ]
    .iter()
    .find(|(serde, _)| message.starts_with(serde))
    .map(|(_, py)| *py);
    if let Some(py) = python.filter(|_| !err.is_eof()) {
        let (line, column) = (err.line(), err.column());
        let before: usize = text.split('\n').take(line.saturating_sub(1)).map(|l| l.chars().count() + 1).sum();
        return format!("{py}: {}", position(before + column.saturating_sub(1)));
    }
    message
}
