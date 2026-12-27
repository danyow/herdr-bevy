//! 设备端内部子命令（核心与扩展的）共用的小工具：
//! 从 JSON 取字段并换算成文本、整数与浮点数，比较 JSON 值，以及带超时执行命令。

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::truthy;
use crate::pyos::{py_repr, py_str};

pub static NULL: Value = Value::Null;

/// 取字段：不存在或 v 不是对象时为 null。
pub fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&NULL)
}

/// 取字段：不存在时返回带引号的键名作说明。
pub fn key<'a>(v: &'a Value, k: &str) -> Result<&'a Value, String> {
    v.get(k).ok_or_else(|| py_repr(&Value::String(k.into())))
}

/// 取文本；空值（null、0、false、空串等）为空串。
pub fn s_or(v: &Value) -> String {
    if truthy(v) { py_str(v) } else { String::new() }
}

/// 换算成整数；失败时返回说明。
pub fn int(v: &Value) -> Result<i64, String> {
    crate::devcall::py_int(v).map_err(|e| e.text().to_string())
}

/// `int(x or 0)`
pub fn int_or(v: &Value) -> Result<i64, String> {
    if truthy(v) { int(v) } else { Ok(0) }
}

/// `float(x)`
pub fn float(v: &Value) -> Result<f64, String> {
    match v {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            let low = t.to_ascii_lowercase();
            match low.trim_start_matches(['+', '-']) {
                "inf" | "infinity" | "nan" => {}
                _ if t.chars().all(|c| c.is_ascii_digit() || "+-.eE".contains(c)) && !t.is_empty() => {}
                _ => return Err(format!("could not convert string to float: {}", py_repr(v))),
            }
            t.parse::<f64>().map_err(|_| format!("could not convert string to float: {}", py_repr(v)))
        }
        other => Err(format!("float() argument must be a string or a real number, not '{}'", crate::devcall::py_type(other))),
    }
}

/// `float(x or 0)`
pub fn float_or(v: &Value) -> Result<f64, String> {
    if truthy(v) { float(v) } else { Ok(0.0) }
}

/// JSON 里的浮点数（总是写成带小数点或科学计数的形式）。
pub fn fnum(f: f64) -> Value {
    serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
}

/// 比较两个值：数字（含布尔）按数值比较，列表与对象逐项比较。
pub fn py_eq(a: &Value, b: &Value) -> bool {
    let num = |v: &Value| match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    };
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(i), Some(j)) => i == j,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

/// `x in (None, 0)`：None、0、0.0、False。
pub fn none_or_zero(v: &Value) -> bool {
    matches!(v, Value::Null) || (matches!(v, Value::Number(_) | Value::Bool(_)) && !truthy(v))
}

/// 保序去重。
pub fn dedupe(items: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// 按插入次序的字典：同键后写覆盖值、保留首次位置；删除不打乱次序。
#[derive(Default, Clone)]
pub struct Dict(pub Vec<(String, Value)>);

impl Dict {
    pub fn insert(&mut self, k: String, v: Value) {
        match self.0.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v,
            None => self.0.push((k, v)),
        }
    }
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.0.iter().find(|(key, _)| key == k).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, k: &str) -> Option<&mut Value> {
        self.0.iter_mut().find(|(key, _)| key == k).map(|(_, v)| v)
    }
    pub fn pop(&mut self, k: &str) -> Option<Value> {
        let i = self.0.iter().position(|(key, _)| key == k)?;
        Some(self.0.remove(i).1)
    }
    pub fn contains(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
}

/// `{**a, **b}`
pub fn merged(a: &Value, b: &Value) -> Value {
    let mut out = a.as_object().cloned().unwrap_or_default();
    if let Some(b) = b.as_object() {
        for (k, v) in b {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// 读完标准输入并解析成 JSON；失败时返回说明。
pub fn read_task() -> Result<Value, String> {
    let mut raw = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    serde_json::from_str::<Value>(&text).map_err(|e| crate::pyjson::loads_error(&text, &e))
}

/// 输出一行紧凑 JSON 回执。
pub fn print_reply(reply: &Value) {
    println!("{}", crate::pyjson::dumps_compact(reply));
}

/// 执行结果：退出码、标准输出与标准错误（文本）。
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 执行失败：系统错误（命令不存在等）与超时，内容是说明文字。
pub enum RunErr {
    Os(String),
    Timeout(String),
}

impl RunErr {
    pub fn text(&self) -> &str {
        match self {
            RunErr::Os(t) | RunErr::Timeout(t) => t,
        }
    }
}

fn universal(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n").replace('\r', "\n")
}

fn strerror(code: i32) -> String {
    unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }.to_string_lossy().into_owned()
}

/// 执行命令：stdin 写入标准输入，超时时结束子进程；输出按文本读取，换行统一为 \n。
pub fn run(argv: &[String], stdin: Option<&str>, timeout: u64) -> Result<Out, RunErr> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().map_err(|e| {
        let code = e.raw_os_error().unwrap_or(0);
        RunErr::Os(format!("[Errno {code}] {}: {}", strerror(code), py_repr(&Value::String(argv[0].clone()))))
    })?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_string();
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let mut out_pipe = child.stdout.take().expect("stdout");
    let mut err_pipe = child.stderr.take().expect("stderr");
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let words: Vec<String> = argv.iter().map(|a| py_repr(&Value::String(a.clone()))).collect();
                return Err(RunErr::Timeout(format!("Command '[{}]' timed out after {timeout} seconds", words.join(", "))));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(RunErr::Os(e.to_string())),
        }
    };
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(0));
    let stdout = universal(&out_t.join().unwrap_or_default());
    let stderr = universal(&err_t.join().unwrap_or_default());
    Ok(Out { code, stdout, stderr })
}

/// URL 百分号编码，保留 `/`。
pub fn quote(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_semantics() {
        assert_eq!(s_or(&json!(null)), "");
        assert_eq!(s_or(&json!(1.0)), "1.0");
        assert_eq!(int_or(&json!(null)), Ok(0));
        assert_eq!(int_or(&json!("12")), Ok(12));
        assert!(int(&json!(null)).unwrap_err().contains("NoneType"));
        assert_eq!(float(&json!("1.5")), Ok(1.5));
        assert!(float(&json!("x")).is_err());
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert!(!py_eq(&json!("1"), &json!(1)));
        assert!(none_or_zero(&json!(0.0)) && none_or_zero(&json!(false)) && !none_or_zero(&json!("0")));
        assert_eq!(dedupe([3, 1, 3, 2]), vec![3, 1, 2]);
        assert_eq!(quote("a b@c/中"), "a%20b%40c/%E4%B8%AD");
        assert_eq!(key(&json!({}), "body").unwrap_err(), "'body'");
        let mut d = Dict::default();
        d.insert("a".into(), json!(1));
        d.insert("b".into(), json!(2));
        d.insert("a".into(), json!(3));
        d.insert("c".into(), json!(4));
        d.pop("b");
        assert_eq!(d.0.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(d.get("a"), Some(&json!(3)));
    }

    #[test]
    fn run_like_subprocess() {
        let out = run(&["sh".into(), "-c".into(), "cat; echo e >&2; exit 3".into()], Some("in\r\n"), 5).ok().unwrap();
        assert_eq!((out.code, out.stdout.as_str(), out.stderr.as_str()), (3, "in\n", "e\n"));
        match run(&["/nonexistent-hf-x".into()], None, 5) {
            Err(RunErr::Os(t)) => assert_eq!(t, "[Errno 2] No such file or directory: '/nonexistent-hf-x'"),
            _ => panic!(),
        }
        match run(&["sleep".into(), "5".into()], None, 0) {
            Err(RunErr::Timeout(t)) => assert_eq!(t, "Command '['sleep', '5']' timed out after 0 seconds"),
            _ => panic!(),
        }
    }
}
