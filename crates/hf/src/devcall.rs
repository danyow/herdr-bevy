//! 在设备上执行命令的公共部分（derp、easytier、punch-guard、traffic 共用）。
//!
//! - `run`：命令不存在或超时返回 None，输出按通用换行符解码。
//! - `remote_sh`：本机直接 `sh -c`，其余设备经舰队线路。
//! - `call`：经 `sudo -n <hb> internal <名字> <动作> --json` 在设备上以 root 执行，
//! 标准输入是一行 JSON 任务，标准输出最后一行是 `{"ok": …, "result": …}`。

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{self, Fleet, Node, truthy};
use crate::pyos::{py_repr, py_str};
use crate::routes::{self, State};
use crate::{hc, pyjson, ssh_access, util, work};

/// 两类错误：Rt 是可预料的失败（调用方可能处理后照常输出），Crash 是取值类型不符等内部错误；都退出 1。
pub enum Fail {
    Rt(String),
    Crash(String),
}

impl From<String> for Fail {
    fn from(text: String) -> Self {
        Fail::Rt(text)
    }
}

impl Fail {
    pub fn text(&self) -> &str {
        match self {
            Fail::Rt(t) | Fail::Crash(t) => t,
        }
    }
}

/// 执行结果：退出码、标准输出与标准错误（文本）。
pub struct Done {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 通用换行符：\r\n 与 \r 都换成 \n（text=True 的解码）。
fn universal(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n").replace('\r', "\n")
}

/// 命令不存在或超时返回 None；超时记一条警告。
pub fn run(argv: &[String], timeout: u64, input: Option<&str>) -> Option<Done> {
    let start = Instant::now();
    let limit = Duration::from_secs(timeout);
    match hc::run(argv, limit, input) {
        Some(out) => {
            use std::os::unix::process::ExitStatusExt;
            let code = out.status.code().unwrap_or_else(|| -out.status.signal().unwrap_or(0));
            Some(Done { code, stdout: universal(&out.stdout), stderr: universal(&out.stderr) })
        }
        None => {
            if start.elapsed() >= limit {
                util::log("WARNING", &format!("命令超时（{timeout}s）：{}", argv.join(" ")));
            }
            None
        }
    }
}

/// 空白字符：Unicode 空白再加 \x1c-\x1f。
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// 去掉首尾空白。
pub fn strip(text: &str) -> &str {
    text.trim_matches(py_isspace)
}

/// 按空白切分。
pub fn split_ws(text: &str) -> Vec<&str> {
    text.split(py_isspace).filter(|s| !s.is_empty()).collect()
}

/// 按行切分，不保留换行符。
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && iter.peek().is_some_and(|(_, n)| *n == '\n') {
                iter.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// s[-n:]（按字符）。
pub fn tail(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// 拼成一行 shell 命令，必要时给参数加引号。
pub fn shlex_join(words: &[String]) -> String {
    words.iter().map(|w| work::shell_quote(w)).collect::<Vec<_>>().join(" ")
}

/// 在指定设备上执行一行命令的 argv
pub fn remote_argv(fleet: &Fleet, name: &str, line: &str) -> Result<Vec<String>, String> {
    let policy = ssh_access::runtime()?;
    routes::remote_argv(fleet, name, line, &State::load(), policy.as_ref(), &mut BTreeSet::new(), &BTreeSet::new())
}

/// 在设备上执行 sh 脚本；超时或命令不存在时报错。
pub fn remote_sh(fleet: &Fleet, name: &str, script: &str, input: Option<&str>, timeout: u64) -> Result<Done, Fail> {
    let line = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
    let argv = if name == config::load_node().name { line } else { remote_argv(fleet, name, &shlex_join(&line))? };
    run(&argv, timeout, input).ok_or_else(|| Fail::Rt(format!("{name} 执行超时")))
}

/// 按登记名或主机名找设备。
pub fn host<'a>(fleet: &'a Fleet, name: &str) -> Result<&'a Node, String> {
    fleet.host_by_name(name).ok_or_else(|| format!("舰队中没有主机 {name}"))
}

/// 在设备上执行 args 的命令行：本机直接执行，否则沿舰队线路执行，并只接受已登记或已核对过的 SSH 主机身份。
pub fn node_argv(fleet: &Fleet, node: &Node, args: &[String]) -> Result<Vec<String>, String> {
    if node.name == config::load_node().name {
        return Ok(args.to_vec());
    }
    let line = args.iter().map(|a| work::shell_quote(a)).collect::<Vec<_>>().join(" ");
    let policy = ssh_access::runtime()?;
    let argv = routes::remote_argv(fleet, &node.name, &line, &State::load(), policy.as_ref(), &mut BTreeSet::new(), &BTreeSet::new())?;
    if argv.first().map(String::as_str) == Some("ssh") {
        return Ok(argv.into_iter().map(|a| if a == "StrictHostKeyChecking=accept-new" { "StrictHostKeyChecking=yes".into() } else { a }).collect());
    }
    Ok(argv)
}

/// 在设备上执行 `hb internal <名字>`：目标是本机时直接运行当前的 hb；远端设备没有可用的 hb（或太旧）时，
/// 从发布仓库安装 hb 后重试一次。安装失败时返回 Err（安装说明）；执行失败或超时返回 Ok(None)。
/// 只用于用户明确要求的操作；看板和后台任务的读取用 [`run_installed`]。
pub fn run_internal(fleet: &Fleet, node: &Node, name: &str, input: Option<&str>, timeout: Duration) -> Result<Option<std::process::Output>, String> {
    run_internal_with(fleet, node, name, input, timeout, true)
}

/// 与 run_internal 相同，但设备上缺 hb 或版本过旧时只报错，不安装。
pub fn run_installed(fleet: &Fleet, node: &Node, name: &str, input: Option<&str>, timeout: Duration) -> Result<Option<std::process::Output>, String> {
    run_internal_with(fleet, node, name, input, timeout, false)
}

fn run_internal_with(fleet: &Fleet, node: &Node, name: &str, input: Option<&str>, timeout: Duration, install: bool) -> Result<Option<std::process::Output>, String> {
    if node.name == crate::config::load_node().name {
        let exe = crate::paths::hf_exe().map_err(|e| format!("找不到当前的 hb：{e}"))?;
        let argv = vec![exe.to_string_lossy().into_owned(), "internal".into(), name.into()];
        return Ok(hc::run(&argv, timeout, input));
    }
    let argv = node_argv(fleet, node, &crate::internal::argv(name, &[], false))?;
    let out = hc::run(&argv, timeout, input);
    let Some(first) = &out else { return Ok(None) };
    if !crate::internal::missing(first.status.code().unwrap_or(-1), &String::from_utf8_lossy(&first.stderr)) {
        return Ok(out);
    }
    if !install {
        return Err(OUTDATED.into());
    }
    crate::internal::ensure_hf(node.display_name(), |script| {
        let argv = node_argv(fleet, node, &["sh".into(), "-c".into(), script.into()])?;
        match hc::run(&argv, Duration::from_secs(600), None) {
            Some(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
            Some(o) => Err(strip(&String::from_utf8_lossy(&o.stderr)).lines().last().unwrap_or("安装脚本失败").to_string()),
            None => Err("安装超时".into()),
        }
    })?;
    Ok(hc::run(&argv, timeout, input))
}

/// 值的类型名，用在报错说明里。
pub fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// 从不是对象的值里取字段时的报错。
pub fn no_get(value: &Value) -> Fail {
    Fail::Crash(format!("'{}' object has no attribute 'get'", py_type(value)))
}

/// 以 root 在设备上执行 `hb internal <helper> <动作> --json`，返回 result。
///
/// 本机直接 `sudo -n <本程序> internal …`；其他设备经远程通道执行 internal::argv 生成的脚本，
/// 设备上没有可用的 hb 时先从发布仓库安装再重试一次。
pub fn call(fleet: &Fleet, name: &str, helper: &str, action: &str, task: &Value, timeout: u64) -> Result<Value, Fail> {
    call_with(fleet, name, helper, action, task, timeout, true)
}

/// 与 call 相同，但设备上缺 hb 或版本过旧时只报错，不安装：用于看板与命令行的只读读取。
pub fn call_installed(fleet: &Fleet, name: &str, helper: &str, action: &str, task: &Value, timeout: u64) -> Result<Value, Fail> {
    call_with(fleet, name, helper, action, task, timeout, false)
}

fn call_with(fleet: &Fleet, name: &str, helper: &str, action: &str, task: &Value, timeout: u64, install: bool) -> Result<Value, Fail> {
    let node = fleet.host(name).ok_or_else(|| Fail::Crash(py_repr(&Value::String(name.to_string()))))?;
    let display = node.display_name().to_string();
    let args = vec![action.to_string(), "--json".to_string()];
    let input = pyjson::dumps(task);
    let result = if node.name == config::load_node().name {
        let exe = crate::paths::hf_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "hb".into());
        let mut line: Vec<String> = vec!["sudo".into(), "-n".into(), exe, "internal".into(), helper.into()];
        line.extend(args);
        run(&line, timeout, Some(&input)).ok_or_else(|| Fail::Rt(format!("连接 {display} 超时")))?
    } else {
        let line = remote_argv(fleet, &node.name, &shlex_join(&crate::internal::argv(helper, &args, true)))?;
        let first = run(&line, timeout, Some(&input)).ok_or_else(|| Fail::Rt(format!("连接 {display} 超时")))?;
        if crate::internal::missing(first.code, &first.stderr) {
            if !install {
                return Err(Fail::Rt(OUTDATED.into()));
            }
            crate::internal::ensure_hf(&display, |script| {
                let done = remote_sh(fleet, &node.name, script, None, 600).map_err(|e| e.text().to_string())?;
                if done.code == 0 { Ok(done.stdout) } else { Err(tail(strip(&format!("{}{}", done.stdout, done.stderr)), 300)) }
            })?;
            run(&line, timeout, Some(&input)).ok_or_else(|| Fail::Rt(format!("连接 {display} 超时")))?
        } else {
            first
        }
    };
    let stripped = strip(&result.stdout);
    let reply = splitlines(stripped).last().and_then(|l| serde_json::from_str::<Value>(l).ok());
    let Some(reply) = reply else {
        let source = if result.stderr.is_empty() { &result.stdout } else { &result.stderr };
        let detail = tail(strip(source), 300);
        return Err(Fail::Rt(format!("{display} 没有返回结果（退出码 {}）：{detail}", result.code)));
    };
    let Value::Object(map) = &reply else { return Err(no_get(&reply)) };
    if !map.get("ok").is_some_and(truthy) {
        let message = map.get("message").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "执行失败".into());
        return Err(Fail::Rt(format!("{display}：{message}")));
    }
    Ok(map.get("result").cloned().unwrap_or(Value::Null))
}

/// 设备上没有 hb，或 hb 还不认识这个内部命令。
pub const OUTDATED: &str = "设备上没有 hb 或版本过旧，请先安装或升级";

/// 从对象里取字段（缺省为 null）；不是对象时报错。
pub fn get<'a>(value: &'a Value, key: &str) -> Result<&'a Value, Fail> {
    static NULL: Value = Value::Null;
    match value {
        Value::Object(map) => Ok(map.get(key).unwrap_or(&NULL)),
        other => Err(no_get(other)),
    }
}

/// `role in value`：列表按元素相等，字符串按子串，字典按键。
pub fn contains(value: Option<&Value>, role: &str) -> bool {
    match value {
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(role)),
        Some(Value::String(s)) => s.contains(role),
        Some(Value::Object(map)) => map.contains_key(role),
        _ => false,
    }
}

/// 舰队配置的 role_params，缺省为空表
pub fn role_params(fleet: &Fleet) -> serde_json::Map<String, Value> {
    fleet.raw.get("role_params").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// 校验 IPv4 地址，不合法时给出具体原因。
pub fn ipv4(text: &str) -> Result<(), String> {
    let quoted = |s: &str| py_repr(&Value::String(s.to_string()));
    if text.contains('/') {
        return Err(format!("Unexpected '/' in {}", quoted(text)));
    }
    if text.is_empty() {
        return Err("Address cannot be empty".into());
    }
    let octets: Vec<&str> = text.split('.').collect();
    if octets.len() != 4 {
        return Err(format!("Expected 4 octets in {}", quoted(text)));
    }
    for octet in octets {
        let problem = if octet.is_empty() {
            "Empty octet not permitted".to_string()
        } else if !octet.chars().all(|c| c.is_ascii_digit()) {
            format!("Only decimal digits permitted in {}", quoted(octet))
        } else if octet.len() > 3 {
            format!("At most 3 characters permitted in {}", quoted(octet))
        } else if octet != "0" && octet.starts_with('0') {
            format!("Leading zeros are not permitted in {}", quoted(octet))
        } else if octet.parse::<u32>().unwrap_or(0) > 255 {
            format!("Octet {} (> 255) not permitted", octet.parse::<u32>().unwrap_or(0))
        } else {
            continue;
        };
        return Err(format!("{problem} in {}", quoted(text)));
    }
    Ok(())
}

/// 换算成整数：整数、浮点（截断）与整数字符串；失败时返回 Fail::Crash。
pub fn py_int(value: &Value) -> Result<i64, Fail> {
    match value {
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.is_finite() { Ok(f.trunc() as i64) } else { Err(Fail::Crash("cannot convert float to integer".into())) }
        }
        Value::String(s) => {
            let t = strip(s).replace('_', "");
            t.parse::<i64>().map_err(|_| Fail::Crash(format!("invalid literal for int() with base 10: {}", py_repr(value))))
        }
        other => crate::backup::py_int(other).map_err(Fail::Crash),
    }
}

/// 打印错误并给出退出码（两类错误都退出 1）。
pub fn report(fail: Fail) -> i32 {
    eprintln!("hb: {}", fail.text());
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_messages() {
        assert!(ipv4("1.2.3.4").is_ok());
        assert_eq!(ipv4("").unwrap_err(), "Address cannot be empty");
        assert_eq!(ipv4("1.2.3").unwrap_err(), "Expected 4 octets in '1.2.3'");
        assert_eq!(ipv4("1.2.3.x").unwrap_err(), "Only decimal digits permitted in 'x' in '1.2.3.x'");
        assert_eq!(ipv4("1.2.3.0001").unwrap_err(), "At most 3 characters permitted in '0001' in '1.2.3.0001'");
        assert_eq!(ipv4("1.2.3.01").unwrap_err(), "Leading zeros are not permitted in '01' in '1.2.3.01'");
        assert_eq!(ipv4("1.2.3.256").unwrap_err(), "Octet 256 (> 255) not permitted in '1.2.3.256'");
        assert_eq!(ipv4("1/2").unwrap_err(), "Unexpected '/' in '1/2'");
        assert_eq!(ipv4("1..2.3").unwrap_err(), "Empty octet not permitted in '1..2.3'");
    }

    #[test]
    fn lines() {
        assert_eq!(splitlines("a\r\nb\rc\n"), vec!["a", "b", "c"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(strip("\x1c a \n"), "a");
        assert_eq!(tail("一二三", 2), "二三");
    }
}
