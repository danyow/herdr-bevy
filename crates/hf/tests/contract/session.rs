//! 约定：hb tailscale、herdr、session、session-machines、session-route 的输出与文件。
//!
//! 用例在 cases/session.json：标题、参数、标准输入、环境变量、预置文件（`bin/` 下与路径含 `/bin/` 的设为可执行）。
//! 假的 hc 在本机执行 `hc exec` 的脚本，并用 HB_FAKE_MACHINE 告诉假的 herdr 当前是哪台机器；
//! 本机运行中的 main 会话的 socket 由测试线程应答，供本机会话取快照。
//! 比较 stdout、stderr（日志时间戳抹掉）、退出码、沙盒 home、state/*.json、config（不含 .git）的内容，
//! 以及改别名后配置仓库的提交记录；期望值在 golden/snapshots/session.json。
//!
//! 本文件也放 session_write.rs 共用的小工具：写入预置文件、递归遍历目录、git、假的 Herdr socket 服务。

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, data_dir};

/// 假 herdr：本机与 mac-arm 上的会话不同；本机运行中的 main 指向 $HB_STATE_DIR/fake-herdr.sock，
/// 设置 FAKE_SNAPSHOT 时测试线程在那里应答快照（见 [`FakeSocket`]）。
const FAKE_HERDR: &str = r#"#!/bin/sh
case "$1 $2" in
"session list")
  if [ "$HB_FAKE_MACHINE" = mac-arm ]; then
    echo '{"sessions": [{"name": "dev", "socket_path": "/nope", "running": true}, {"name": "default", "socket_path": "/d", "running": false}, {"name": "old", "socket_path": "/o", "running": false}]}'
    exit 0
  fi
  sock="$HB_STATE_DIR/fake-herdr.sock"
  echo "{\"sessions\": [{\"name\": \"main\", \"socket_path\": \"$sock\", \"running\": true}, {\"name\": \"default\", \"socket_path\": \"/d\", \"running\": false}, {\"name\": \"work\", \"socket_path\": \"/w\", \"running\": false}]}";;
"api snapshot") echo "{\"result\": {\"snapshot\": $FAKE_SNAPSHOT}}";;
"machine list") echo '{"machines": [{"id": "m1", "label": "mac/dev", "target": "mac-arm.hf", "session": "dev", "enabled": true},'\
  ' {"id": "m2", "label": "old", "target": "gone--direct.hf", "session": "s", "enabled": false}]}';;
*) exit 1;;
esac
"#;

/// 表驱动用例（cases/<名>.json）。
pub(crate) fn load_cases(name: &str) -> Value {
    let path = data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

pub(crate) fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("不是字符串：{v}"))
}

pub(crate) fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

/// 写入沙盒内文件（相对 root）；`exec` 时设为可执行。
pub(crate) fn put(b: &Sandbox, rel: &str, content: &str, exec: bool) {
    let path = b.root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    if exec {
        crate::harness::set_mode(&path, 0o755);
    }
}

/// 列出目录下全部条目（文件、目录、符号链接），不进入指向目录的符号链接。
pub(crate) fn rglob(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out
}

/// 路径（跟随符号链接）是普通文件。
pub(crate) fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// `rel` 的某一级目录名等于 `part`。
pub(crate) fn has_part(rel: &Path, part: &str) -> bool {
    rel.components().any(|c| c.as_os_str() == part)
}

/// 读出文本，无效的 UTF-8 字节换成替换字符。
pub(crate) fn read_text(p: &Path) -> String {
    String::from_utf8_lossy(&fs::read(p).unwrap_or_default()).into_owned()
}

/// 在沙盒环境里运行 git，失败时 panic。
pub(crate) fn git(b: &Sandbox, args: &[&str], env: &[(&str, &str)]) -> String {
    let mut c = Command::new("git");
    c.args(args).env_clear().envs(&b.env).current_dir(&b.home);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "git {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 日志行开头的时间戳抹成 `<T> `。
pub(crate) fn log_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} ").unwrap()).replace_all(text, "<T> ").into_owned()
}

/// 键排序后紧凑输出，只用于比较。
pub(crate) fn sorted_json(v: &Value) -> String {
    fn sort(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<_> = m.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), sort(&m[k]))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sort).collect()),
            _ => v.clone(),
        }
    }
    serde_json::to_string(&sort(v)).unwrap()
}

type Reply = dyn Fn(&str, &Value) -> Value + Send + Sync;

/// 假的 Herdr socket：在测试线程里应答，每个连接读一行 JSON 请求、回一行 JSON；记录收到的请求（键排序的 JSON）。
pub(crate) struct FakeSocket {
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl FakeSocket {
    pub(crate) fn start(path: &Path, reply: Box<Reply>) -> Self {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(path).unwrap_or_else(|e| panic!("无法监听 {}：{e}", path.display()));
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(vec![]));
        let (stop2, requests2) = (stop.clone(), requests.clone());
        let thread = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let conn = match listener.accept() {
                    Ok((conn, _)) => conn,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut line = String::new();
                if BufReader::new(&conn).read_line(&mut line).is_err() {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim_end_matches('\n')) else { continue };
                let method = request.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                // 缺省与空值当作空对象。
                let params = match request.get("params") {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => json!({}),
                    Some(Value::String(x)) if x.is_empty() => json!({}),
                    Some(Value::Array(x)) if x.is_empty() => json!({}),
                    Some(Value::Number(n)) if n.as_f64() == Some(0.0) => json!({}),
                    Some(p) => p.clone(),
                };
                requests2.lock().unwrap().push(sorted_json(&json!({"method": request.get("method"), "params": request.get("params")})));
                let mut text = serde_json::to_string(&reply(&method, &params)).unwrap();
                text.push('\n');
                let _ = (&conn).write_all(text.as_bytes());
            }
        });
        Self { stop, requests, thread: Some(thread) }
    }

    /// 停止应答，返回收到的请求。
    pub(crate) fn close(mut self) -> Vec<String> {
        self.shutdown();
        self.requests.lock().unwrap().clone()
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for FakeSocket {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[test]
fn session() {
    let mut snap = Snapshots::open("session");
    for case in load_cases("session").as_array().unwrap() {
        let title = s(&case["title"]);
        let b = Sandbox::new();
        for (rel, content) in case["files"].as_object().unwrap() {
            let content = match s(content) {
                "@FAKE_HERDR" => FAKE_HERDR,
                other => other,
            };
            put(&b, rel, content, rel.starts_with("bin/") || rel.contains("/bin/"));
            if content == FAKE_HERDR {
                // 远端会话列表经 `hb internal herdr-sessions`：假 hc 在本机执行，沙盒 PATH 里要有 hb 桩。
                put(&b, "bin/hb", &crate::harness::internal_hf_stub(), true);
            }
        }
        let fleet = b.config.join("fleet").display().to_string();
        if title.starts_with("session rename") {
            // 配置仓库：改别名后应提交 fleet.toml
            let g = ["-C", fleet.as_str(), "-c", "user.name=t", "-c", "user.email=t@x"];
            git(&b, &[&g[..], &["init", "-q", "-b", "main"]].concat(), &[]);
            git(&b, &[&g[..], &["add", "-A"]].concat(), &[]);
            git(&b, &[&g[..], &["commit", "-q", "-m", "init"]].concat(), &[]);
        }
        let env: Vec<(String, String)> = case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), b.expand(s(v)))).collect();
        // 本机会话的快照：起一个应答快照的 socket。
        let server = env.iter().find(|(k, _)| k == "FAKE_SNAPSHOT").map(|(_, snapshot)| {
            let snapshot: Value = serde_json::from_str(snapshot).unwrap();
            FakeSocket::start(
                &b.state.join("fake-herdr.sock"),
                Box::new(move |_, _| json!({"id": "x", "result": {"snapshot": snapshot.clone()}})),
            )
        });
        let argv = strings(&case["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let out = b.run(&argv, Some(s(&case["stdin"])), &env_ref);
        drop(server);
        let stdout = b.normalize(&out.stdout);
        // 日志行带时间戳，比较前抹掉。
        let stderr = log_neutral(&argparse_neutral(&b.normalize(&out.stderr)));
        let mut watched: Vec<PathBuf> = rglob(&b.home);
        if let Ok(entries) = fs::read_dir(&b.state) {
            watched.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")));
        }
        watched.extend(rglob(&b.config).into_iter().filter(|p| !has_part(p.strip_prefix(&b.config).unwrap(), ".git")));
        let mut files: Vec<(String, String)> = watched
            .iter()
            .filter(|p| is_file(p))
            .map(|p| (p.strip_prefix(&b.root).unwrap().display().to_string(), b.normalize(&read_text(p))))
            .collect();
        files.sort();
        let log = if b.config.join("fleet/.git").exists() {
            git(&b, &["-C", &fleet, "log", "--format=%s|%an|%ae", "--stat"], &[])
        } else {
            String::new()
        };
        snap.check(title, json!([out.code, stdout, stderr, files, log]));
    }
    snap.finish();
}
