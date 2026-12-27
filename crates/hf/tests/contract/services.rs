//! 约定：spawn、rules、naming、service、expose、open 的输出与文件。
//!
//! 外部工具换成记录参数的桩：hc 把每次调用写进 home/hc.log，`hc exec` 在本机用 sh 执行（rules 列项目、expose 执行
//! tailscale serve），`hc run` 返回固定地址；herdr 的会话列表来自环境变量；需要 Herdr socket 的场景在测试线程里起一个
//! 假的 unix socket 服务，记录收到的请求。docker、systemctl、curl 是本机桩，服务经 command 线路在本机执行。
//! 比较 stdout、stderr、退出码、home 与配置目录下的文件、forwards.json，以及假 socket 收到的请求；
//! 期望值在 golden/snapshots/services.json。用例在 cases/services.json
//! （标题、参数、环境变量、预置文件、是否起假的 Herdr socket；参数与环境里的 `{root}` 换成沙盒根）。

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral};

/// 假的 Herdr socket：记录请求，按方法返回固定结果。离开作用域时停止。
struct FakeHerdr {
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn reply(method: &str, params: &Value) -> Value {
    match method {
        "session.snapshot" => json!({"result": {"snapshot": {
            "workspaces": [{"workspace_id": "w1", "label": "主"}, {"workspace_id": 2, "label": "数字"}],
            "panes": [], "tabs": []}}}),
        "tab.create" => match params.get("label").and_then(Value::as_str) {
            Some("notab") => json!({"result": null}),
            Some("err") => json!({"error": {"code": "bad_request", "message": "不行"}}),
            _ => {
                // 缺省、null、空串、0、false 都换成空串。
                let ws = match params.get("workspace_id") {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => json!(""),
                    Some(Value::String(s)) if s.is_empty() => json!(""),
                    Some(Value::Number(n)) if n.as_f64() == Some(0.0) => json!(""),
                    Some(v) => v.clone(),
                };
                json!({"result": {"tab": {"tab_id": "tab9", "workspace_id": ws}}})
            }
        },
        _ => json!({"error": {"code": "unknown", "message": method}}),
    }
}

impl FakeHerdr {
    fn start(path: &Path) -> Self {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let stop = Arc::new(AtomicBool::new(false));
        let (reqs, flag) = (requests.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                let mut conn = match listener.accept() {
                    Ok((c, _)) => c,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                };
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut data = vec![];
                let mut buf = [0u8; 65536];
                while !data.contains(&b'\n') {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                    }
                }
                let line = data.split(|b| *b == b'\n').next().unwrap_or_default();
                let request: Value = serde_json::from_slice(line).unwrap_or(Value::Null);
                let method = request.get("method").cloned().unwrap_or(Value::Null);
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                reqs.lock().unwrap().push(serde_json::to_string(&json!({"method": method, "params": params})).unwrap());
                let empty = json!({});
                let p = if params.is_object() { &params } else { &empty };
                let body = serde_json::to_string(&reply(method.as_str().unwrap_or(""), p)).unwrap() + "\n";
                let _ = conn.write_all(body.as_bytes());
            }
        });
        Self { requests, stop, thread: Some(thread) }
    }
}

impl Drop for FakeHerdr {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// home、config（不含 .git）下的文件与 state/forwards.json：符号链接记链接目标，其余记归一化后的内容。
fn watched(b: &Sandbox) -> Vec<Value> {
    fn walk(dir: &Path, skip_git: bool, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if skip_git && e.file_name() == ".git" {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
            if meta.is_symlink() || meta.is_file() {
                out.push(p);
            } else if meta.is_dir() {
                walk(&p, skip_git, out);
            }
        }
    }
    let mut paths = vec![];
    walk(&b.home, false, &mut paths);
    walk(&b.config, true, &mut paths);
    let forwards = b.state.join("forwards.json");
    if std::fs::symlink_metadata(&forwards).is_ok() {
        paths.push(forwards);
    }
    let mut out: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            let text = match std::fs::read_link(&p) {
                // 链接目标可能指向沙盒内，归一化后才与沙盒位置无关。
                Ok(target) => "link:".to_string() + &b.normalize(&target.display().to_string()),
                Err(_) => b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap())),
            };
            (rel, text)
        })
        .collect();
    out.sort();
    out.into_iter().map(|(k, v)| json!([k, v])).collect()
}

#[test]
fn services() {
    let path = crate::harness::data_dir().join("cases/services.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut snap = Snapshots::open("services");
    for case in &cases {
        let b = Sandbox::new();
        for (rel, content) in case["files"].as_object().unwrap() {
            let content = content.as_str().unwrap();
            let p = b.write(rel, content);
            if content.starts_with("#!") {
                crate::harness::set_mode(&p, 0o755);
            }
        }
        let server = case["herdr"].as_bool().unwrap().then(|| FakeHerdr::start(&b.root.join("sessions/main/herdr.sock")));
        let argv: Vec<String> = case["argv"].as_array().unwrap().iter().map(|a| b.expand(a.as_str().unwrap())).collect();
        let env: Vec<(String, String)> =
            case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), b.expand(v.as_str().unwrap()))).collect();
        let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let out = b.run(&argv_ref, None, &env_ref);
        let requests: Vec<String> = match server {
            Some(s) => {
                let reqs = s.requests.lock().unwrap().clone();
                drop(s);
                reqs.iter().map(|r| b.normalize(r)).collect()
            }
            None => vec![],
        };
        snap.check(
            case["title"].as_str().unwrap(),
            json!([out.code, b.normalize(&out.stdout), argparse_neutral(&b.normalize(&out.stderr)), watched(&b), requests]),
        );
    }
    snap.finish();
}
