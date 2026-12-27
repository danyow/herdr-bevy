//! 几组约定测试（clash、rcvw_*、ext）共用的用例读取与沙盒准备。

use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::Value;

use crate::harness::{Output, Sandbox, data_dir, hf_version, run_command};

/// 读取 cases/<名>.json：{"blobs": {名: 内容}, 其余键为用例表}。
pub fn load(name: &str) -> Value {
    let path = data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// 用例里的文件内容：字符串原样，{"blob": 名} 取共用内容，{"b64": …} 为二进制。
/// 文本里 `{version}` 换成被测程序的版本号，`{now}`、`{now-60}` 换成当前时间（浮点秒）。
pub fn content(data: &Value, v: &Value) -> Vec<u8> {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Object(m) if m.contains_key("b64") => {
            return base64::engine::general_purpose::STANDARD.decode(m["b64"].as_str().unwrap()).unwrap();
        }
        Value::Object(m) => data["blobs"][m["blob"].as_str().unwrap()].as_str().unwrap().to_string(),
        _ => panic!("无效的文件内容：{v}"),
    };
    let (now, before) = now_values();
    text.replace("{version}", &hf_version()).replace("{now-60}", &before).replace("{now}", &now).into_bytes()
}

/// 本次测试进程固定的“当前时间”与它 60 秒前（浮点秒），供 `{now}`、`{now-60}` 展开。
pub fn now_values() -> (String, String) {
    static NOW: OnceLock<(String, String)> = OnceLock::new();
    NOW.get_or_init(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        (format!("{now:?}"), format!("{:?}", now - 60.0))
    })
    .clone()
}

/// 记录里出现的 `{now}`、`{now-60}` 展开值换回占位符，快照不随运行时刻变化。
pub fn now_neutral(record: Value) -> Value {
    let (now, before) = now_values();
    let text = serde_json::to_string(&record).unwrap().replace(&before, "<NOW-60>").replace(&now, "<NOW>");
    serde_json::from_str(&text).unwrap()
}

/// 按用例写入沙盒文件（相对 root）；`bin/` 下的设为可执行。
pub fn prepare(b: &Sandbox, data: &Value, files: &Value) {
    for (rel, v) in files.as_object().unwrap() {
        write_bytes(&b.root.join(rel), &content(data, v), rel.starts_with("bin/"));
    }
}

pub fn write_bytes(path: &Path, bytes: &[u8], exec: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    if exec {
        crate::harness::set_mode(path, 0o755);
    }
}

/// 用例里的字符串表 → (键, 值) 列表，值里的 `{root}` 换成沙盒根。
pub fn env_of(b: &Sandbox, env: &Value) -> Vec<(String, String)> {
    match env.as_object() {
        Some(m) => m.iter().map(|(k, v)| (k.clone(), b.expand(v.as_str().unwrap()))).collect(),
        None => vec![],
    }
}

pub fn strs(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

/// 运行被测程序：stdin 为 None 时接 /dev/null。
pub fn exec(b: &Sandbox, argv: &[String], stdin: Option<&str>, env: &[(String, String)]) -> Output {
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let mut c = b.command(&crate::harness::hf_bin(), &argv, &[]);
    c.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    run_command(&mut c, stdin, Duration::from_secs(60))
}

/// 沙盒下 `dir` 里的全部文件（递归，不进入指向目录的符号链接），返回相对 root 的路径。
pub fn walk(b: &Sandbox, dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(link) = fs::symlink_metadata(&p) else { continue };
            if link.is_dir() {
                stack.push(p);
            } else if fs::metadata(&p).is_ok_and(|m| m.is_file()) {
                out.push(p.strip_prefix(&b.root).unwrap().to_path_buf());
            }
        }
    }
    out
}

pub fn read_lossy(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned()
}
