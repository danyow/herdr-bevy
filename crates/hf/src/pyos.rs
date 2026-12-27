// 路径函数移植自 CPython 3.12.3 的 Lib/posixpath.py（https://github.com/python/cpython），用 Rust 改写；其余是本项目的代码。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 路径运算、取值文本、本地时间格式和 uuid4 等小工具。
//! 路径与时间的写法会存进状态文件和配置，改动会让已有记录对不上。

use std::path::Path;

use serde_json::Value;

/// 当前时间（秒，带小数）。
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// 修改时间：秒 + 纳秒 × 1e-9。
pub fn mtime_of(meta: &std::fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9
}

/// os.lstat(path).st_mtime；出错时 None。
pub fn lmtime(path: &str) -> Option<f64> {
    std::fs::symlink_metadata(path).ok().map(|m| mtime_of(&m))
}

pub fn isdir(path: &str) -> bool {
    Path::new(path).is_dir()
}

pub fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// posixpath.normpath
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && parts.is_empty()) || parts.last() == Some(&"..") {
            parts.push(comp);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let joined = parts.join("/");
    let out = format!("{}{joined}", "/".repeat(initial));
    if out.is_empty() { ".".into() } else { out }
}

/// 当前目录，取不到时用 "/"。
fn getcwd() -> String {
    std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into())
}

/// 绝对路径（不解析符号链接）。
pub fn abspath(path: &str) -> String {
    if path.starts_with('/') { normpath(path) } else { normpath(&join(&getcwd(), path)) }
}

/// 拼接两段路径；第二段是绝对路径时取代第一段。
pub fn join(base: &str, rest: &str) -> String {
    if rest.starts_with('/') {
        rest.to_string()
    } else if base.is_empty() || base.ends_with('/') {
        format!("{base}{rest}")
    } else {
        format!("{base}/{rest}")
    }
}

/// 解析符号链接：逐段解析，不存在的部分按字面保留。
pub fn realpath(path: &str) -> String {
    let start = if path.starts_with('/') { path.to_string() } else { join(&getcwd(), path) };
    let mut resolved = String::new();
    let mut rest: Vec<String> = start.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect();
    rest.reverse();
    let mut hops = 0;
    while let Some(comp) = rest.pop() {
        if comp == "." {
            continue;
        }
        if comp == ".." {
            if let Some(i) = resolved.rfind('/') {
                resolved.truncate(i);
            }
            continue;
        }
        let candidate = format!("{resolved}/{comp}");
        match std::fs::read_link(&candidate) {
            Ok(target) if hops < 40 => {
                hops += 1;
                let target = target.to_string_lossy().into_owned();
                if target.starts_with('/') {
                    resolved.clear();
                }
                let mut more: Vec<String> = target.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect();
                more.reverse();
                rest.extend(more);
            }
            _ => resolved = candidate,
        }
    }
    if resolved.is_empty() { "/".into() } else { resolved }
}

/// Path(path).resolve()（非严格）。
pub fn resolve(path: &str) -> String {
    realpath(path)
}

/// 规整路径：合并重复斜杠、去掉 "." 与末尾斜杠（不处理 ".."）。
pub fn pure_path(path: &str) -> String {
    let lead = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    let out = format!("{lead}{}", parts.join("/"));
    if out.is_empty() { ".".into() } else { out }
}

/// 上级目录部分。
pub fn dirname(path: &str) -> String {
    let i = path.rfind('/').map(|i| i + 1).unwrap_or(0);
    let head = &path[..i];
    if !head.is_empty() && head.chars().any(|c| c != '/') { head.trim_end_matches('/').to_string() } else { head.to_string() }
}

/// 最后一段。
pub fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or("").to_string()
}

/// pathlib 的 Path(path).name（先去掉末尾的斜杠）。
pub fn path_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    basename(trimmed)
}

/// path 相对 start 的路径。
pub fn relpath(path: &str, start: &str) -> String {
    let a = abspath(path);
    let b = abspath(start);
    let pa: Vec<&str> = a.split('/').filter(|c| !c.is_empty()).collect();
    let pb: Vec<&str> = b.split('/').filter(|c| !c.is_empty()).collect();
    let common = pa.iter().zip(&pb).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<&str> = vec![".."; pb.len() - common];
    parts.extend(&pa[common..]);
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// 共同的上级路径（全部是绝对路径时）。
pub fn commonpath(paths: &[String]) -> String {
    let Some(first) = paths.first() else { return "/".into() };
    let absolute = first.starts_with('/');
    let split = |p: &str| p.split('/').filter(|c| !c.is_empty() && *c != ".").map(str::to_string).collect::<Vec<_>>();
    let mut common = split(first);
    for p in &paths[1..] {
        let other = split(p);
        let n = common.iter().zip(&other).take_while(|(x, y)| x == y).count();
        common.truncate(n);
    }
    format!("{}{}", if absolute { "/" } else { "" }, common.join("/"))
}

/// 展开开头的 `~`。
pub fn expanduser(path: &str) -> String {
    if !path.starts_with('~') {
        return path.to_string();
    }
    let end = path.find('/').unwrap_or(path.len());
    let user = &path[1..end];
    let home = if user.is_empty() {
        crate::paths::home().to_string_lossy().into_owned()
    } else {
        let Ok(name) = std::ffi::CString::new(user) else { return path.to_string() };
        let pw = unsafe { libc::getpwnam(name.as_ptr()) };
        if pw.is_null() {
            return path.to_string();
        }
        unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) }.to_string_lossy().into_owned()
    };
    let home = home.trim_end_matches('/');
    let out = format!("{home}{}", &path[end..]);
    if out.is_empty() { "/".into() } else { out }
}

/// 带引号的取值文本（字符串用单引号）。
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => {
            let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        other => py_str(other),
    }
}

/// 取值文本：字符串原样，null、true、false 写成 None、True、False，列表与对象按 [`py_repr`]。
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => crate::pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => s.clone(),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter().map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}

unsafe extern "C" {
    fn tzset();
}

/// time.localtime(ts) 后按 strftime 格式化。
pub fn strftime_local(fmt: &str, ts: f64) -> String {
    let t = ts.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        tzset();
        libc::localtime_r(&t, &mut tm);
    }
    let Ok(c_fmt) = std::ffi::CString::new(fmt) else { return String::new() };
    let mut buf = vec![0u8; 256];
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), c_fmt.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// 本地时间的年份。
pub fn local_year(ts: f64) -> i32 {
    let t = ts.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        tzset();
        libc::localtime_r(&t, &mut tm);
    }
    tm.tm_year + 1900
}

/// 随机的 uuid4，十六进制、不带连字符。
pub fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    crate::util::fill_random(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_like_python() {
        assert_eq!(normpath("//a//b/../c/."), "//a/c");
        assert_eq!(normpath("///a/./b"), "/a/b");
        assert_eq!(normpath("a/../../b"), "../b");
        assert_eq!(normpath("/.."), "/");
        assert_eq!(dirname("/a/b"), "/a");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("a"), "");
        assert_eq!(dirname("/a//b"), "/a");
        assert_eq!(relpath("/a/b/c", "/a"), "b/c");
        assert_eq!(relpath("/x/y", "/a/b"), "../../x/y");
        assert_eq!(relpath("/a", "/a"), ".");
        assert_eq!(commonpath(&["/a/b/c".into(), "/a/b/d".into(), "/a/bc".into()]), "/a");
        assert_eq!(commonpath(&["/".into()]), "/");
        assert_eq!(realpath("/nonexistent-hf/x/../y"), "/nonexistent-hf/y");
    }

    #[test]
    fn str_like_python() {
        assert_eq!(py_str(&serde_json::json!(null)), "None");
        assert_eq!(py_str(&serde_json::json!(1.0)), "1.0");
        assert_eq!(py_str(&serde_json::json!(["a", 1, null])), "['a', 1, None]");
        assert_eq!(uuid4_hex().len(), 32);
    }
}
