//! 约定：YAML 读入（与 PyYAML 的 safe_load 一致），以及 Clash、流量、守护进程中用到它的路径。
//! 用例在 cases/zero_yaml.json。
//!
//! - YAML 差分：语料（Clash 配置与订阅的常见写法、YAML 1.1 隐式类型、锚点与别名、合并键、块标量、多行标量、
//!   流式集合、显式标签、文档标记、制表符、编码与 BOM、各类语法错误）经隐藏入口 HB_YAML_PROBE 读入，
//!   与随用例存放的 PyYAML 结果比较：读出的值（按 JSON）一致、报错文字逐字一致；
//!   PyYAML 能读但超出 JSON 值模型或抛出非 YAMLError 时，报 unsupported。
//! - 快照（golden/snapshots/zero_yaml.json）：clash import 读各种 YAML 写法后写出的
//!   加密 profile、YAML 报错；`hb clash` 子命令名之前或之间出现选项时 argparse 的汇总报错；
//!   守护进程 Clash 受管规则修复读到锚点、块标量等写法（HB_DAEMON_TICK）。
//! - 直接报错的写法（[clash] 无效、YAML 读出值模型之外的结果、
//!   守护进程修复遇到共用对象的 YAML），断言输出、退出码、没有写 forward.jsonl、没有改动文件。
//!
//! 受管规则（写进“已应用”的设备状态）已预先算好，随用例存放。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::harness::{Sandbox, Snapshots, SubTests, argparse_neutral, as_bin, hf_bin, run_command, run_command_raw, testing_rust};

fn cases() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        let path = crate::harness::data_dir().join("cases/zero_yaml.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    })
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// 文件内容：字符串或 `{"b64": …}` 的原始字节。
fn content_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::String(s) => s.as_bytes().to_vec(),
        _ => base64::engine::general_purpose::STANDARD.decode(v["b64"].as_str().unwrap()).unwrap(),
    }
}

fn write_files(b: &Sandbox, files: &Map<String, Value>) {
    for (rel, content) in files {
        let path = b.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content_bytes(content)).unwrap();
        // 权限显式设定：clash import 的比较含文件权限，不随运行测试时的 umask 变化。
        let mode = if rel.starts_with("bin/") { 0o755 } else { 0o644 };
        crate::harness::set_mode(&path, mode);
    }
}

fn with(base: &Value, extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut m = base.as_object().unwrap().clone();
    for (k, v) in extra {
        m.insert(k.to_string(), v.clone());
    }
    m
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

// ---- YAML 差分 ----

/// 经 HB_YAML_PROBE 读入，结果写成与用例里 PyYAML 结果相同的形状：{"ok": 值的 JSON 文本} / {"unsupported": null} / {"yaml_error": …}。
fn rs_result(data: &[u8], mode: &str) -> Value {
    let b = Sandbox::new();
    let mut c = b.command(&hf_bin(), &[], &[("HB_YAML_PROBE", mode)]);
    let out = run_command_raw(&mut c, Some(data), Duration::from_secs(30));
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    let got: Value = serde_json::from_slice(&out.stdout).unwrap();
    if let Some(v) = got.get("ok") {
        return json!({"ok": serde_json::to_string(v).unwrap()});
    }
    if got.get("unsupported").is_some() {
        return json!({"unsupported": null});
    }
    got
}

/// 用例里 PyYAML 结果的 ok 是 JSON 文本：按 JSON 重新写成与 [`rs_result`] 相同的写法（键序不变）。
fn py_result(expected: &Value) -> Value {
    match expected.get("ok") {
        Some(text) => {
            let v: Value = serde_json::from_str(text.as_str().unwrap()).unwrap();
            json!({"ok": serde_json::to_string(&v).unwrap()})
        }
        None => expected.clone(),
    }
}

#[test]
fn zero_yaml_differential() {
    if !testing_rust() {
        return;
    }
    let data = cases();
    let loose: Vec<&str> = data["loose"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    let mut t = SubTests::default();
    for case in data["text_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        for mode in ["str", "shared"] {
            t.run(&format!("{name} {mode}"), || {
                let got = rs_result(case["text"].as_str().unwrap().as_bytes(), mode);
                // !!binary、!!set、!!omap、!!pairs 的取值一律报 unsupported；内容无效时不要求给出 PyYAML 的报错文字。
                if loose.contains(&name) && got.get("unsupported").is_some() {
                    return;
                }
                assert_eq!(got, py_result(&case[mode]));
            });
        }
    }
    for case in data["bytes_cases"].as_array().unwrap() {
        t.run(&format!("bytes {}", case["name"].as_str().unwrap()), || {
            assert_eq!(rs_result(&content_bytes(&case["data"]), "bytes"), py_result(&case["expected"]));
        });
    }
    t.run("共用对象只在 shared 模式下接受", || {
        let text = content_bytes(&data["shared_text"]);
        assert_eq!(rs_result(&text, "str"), json!({"unsupported": null}));
        assert_eq!(rs_result(&text, "shared"), py_result(&data["shared_expected"]));
    });
    t.finish();
}

// ---- 快照用例 ----

/// traceback 随安装路径和版本变化，只保留异常所在的最后一行。
fn clash_traceback(text: &str) -> String {
    let Some((head, tail)) = text.split_once("Traceback (most recent call last):\n") else { return text.to_string() };
    format!("{head}<traceback>\n{}\n", tail.trim_end_matches('\n').lines().last().unwrap_or(""))
}

/// 输出、home/config/state 下的文件（权限与内容）、state/clash 下目录的权限。
fn clash_run(files: &Map<String, Value>, argv: &[&str]) -> Value {
    let b = Sandbox::new();
    // 从 fixture 复制来的配置文件的权限随检出时的 umask 变化，统一设定。
    let mut copied = vec![];
    walk(&b.config, &mut copied);
    for p in copied {
        crate::harness::set_mode(&p, 0o644);
    }
    write_files(&b, files);
    let mut c = b.command(&hf_bin(), argv, &[]);
    // 新建文件与目录的权限也不随运行测试时的 umask 变化。
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    let out = run_command(&mut c, None, Duration::from_secs(60));
    let mode = |p: &Path| format!("0o{:o}", std::fs::metadata(p).unwrap().permissions().mode() & 0o777);
    let mut paths = vec![];
    for dir in [&b.home, &b.config, &b.state] {
        walk(dir, &mut paths);
    }
    let mut snapshot: Vec<(String, String, String)> = paths
        .into_iter()
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name != "forward.jsonl" && !name.ends_with(".lock")
        })
        .map(|p| {
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            (rel, mode(&p), b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap())))
        })
        .collect();
    snapshot.sort();
    fn dirs(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            if std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir()) {
                out.push(e.path());
                dirs(&e.path(), out);
            }
        }
    }
    let mut dir_list = vec![];
    dirs(&b.state.join("clash"), &mut dir_list);
    let mut modes: Vec<(String, String)> =
        dir_list.iter().map(|p| (p.strip_prefix(&b.root).unwrap().display().to_string(), mode(p))).collect();
    modes.sort();
    json!([
        out.code,
        b.normalize(&out.stdout),
        clash_traceback(&argparse_neutral(&b.normalize(&out.stderr))),
        snapshot.iter().map(|(a, m, t)| json!([a, m, t])).collect::<Vec<_>>(),
        modes.iter().map(|(a, m)| json!([a, m])).collect::<Vec<_>>()
    ])
}

/// 假的 Mihomo 控制接口（HTTP）：记下全部请求，`/proxies/*` 的 PUT 改当前选择、GET 回当前选择，`/rules` 回空规则。
struct FakeHttp {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeHttp {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let now = Arc::new(Mutex::new("home".to_string()));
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
                // 逐个处理：请求记录的次序与到达次序一致。
                conn.set_nonblocking(false).unwrap();
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut data = vec![];
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(i + 4);
                    }
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break None,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                    }
                };
                let Some(head_end) = head_end else { continue };
                let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
                let mut first = head.split_whitespace();
                let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
                let length: usize = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim().to_string())
                    })
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while data.len() < head_end + length {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&data[head_end..(head_end + length).min(data.len())]).into_owned();
                reqs.lock().unwrap().push(format!("{method} {path} {body}").trim().to_string());
                let (code, reason, reply): (u16, &str, String) = if path.starts_with("/proxies/") {
                    if method == "PUT" {
                        let name = serde_json::from_str::<Value>(&body).ok().and_then(|v| v.get("name").cloned()).unwrap_or(Value::Null);
                        *now.lock().unwrap() = name.as_str().unwrap_or("").to_string();
                        (204, "No Content", String::new())
                    } else {
                        (200, "OK", format!("{{\"now\": {}}}", json!(*now.lock().unwrap())))
                    }
                } else if path == "/rules" {
                    (200, "OK", "{\"rules\": []}".into())
                } else {
                    (404, "Not Found", "{\"message\": \"not found\"}".into())
                };
                let msg = format!("HTTP/1.0 {code} {reason}\r\nContent-Length: {}\r\n\r\n{reply}", reply.len());
                let _ = conn.write_all(msg.as_bytes());
            }
        });
        Self { port, requests, stop, thread: Some(thread) }
    }
}

impl Drop for FakeHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn bwrap_works() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new("bwrap")
            .args(["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--tmpfs", "/run", "true"])
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn log_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} (\w+) hb: (.*)$")
}

/// 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
fn daemon_traceback(stderr: &str) -> String {
    let last_is_log = stderr.trim().lines().last().is_some_and(|l| log_line().is_match(l));
    if !stderr.contains("Traceback (most recent call last)") || last_is_log {
        return stderr.to_string();
    }
    let (head, tail) = stderr.split_once("Traceback (most recent call last)").unwrap();
    let last = tail.trim().lines().last().unwrap_or("");
    format!("{head}hb: {}\n", last.split_once(": ").map(|(_, r)| r).unwrap_or(last))
}

/// 状态与配置文件里随运行时刻变化的值抹平。
fn scrub_text(text: &str) -> String {
    static TIME: OnceLock<Regex> = OnceLock::new();
    static PROBED: OnceLock<Regex> = OnceLock::new();
    static BACKUP: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static BACKUPS: OnceLock<Regex> = OnceLock::new();
    let text = re(
        &TIME,
        r#""(at|updated_at|retry_at|last_attempt|applied_at|checked|ts|queued_at|time|next_attempt|repaired_at|fetched_at|pulled)": [0-9.e+]+"#,
    )
    .replace_all(text, "\"$1\": <时间>");
    let text = re(&PROBED, r#""probed_at": "\d{4}-\d\d-\d\dT[^"]*""#).replace_all(&text, "\"probed_at\": \"<T>\"");
    let text = re(&BACKUP, r#""backup": "[^"]*""#).replace_all(&text, "\"backup\": \"<备份>\"");
    let text = re(&HEAD, r#""head": "[0-9a-f]{40}""#).replace_all(&text, "\"head\": \"<提交>\"");
    re(&BACKUPS, r"(/backups/ctl-linux/)\d+").replace_all(&text, "${1}<N>").into_owned()
}

/// routes.json：测得的延迟随运行变化，只保留是否可达。
fn scrub_routes(text: &str) -> String {
    let Ok(mut data) = serde_json::from_str::<Value>(text) else { return text.to_string() };
    if let Some(m) = data.as_object_mut() {
        for entry in m.values_mut() {
            let Some(e) = entry.as_object_mut() else { continue };
            if e.contains_key("checked") {
                e.insert("checked".into(), json!("<时间>"));
            }
            if let Some(Value::Object(h)) = e.get_mut("history") {
                for hist in h.values_mut() {
                    if let Some(a) = hist.as_array_mut() {
                        for v in a.iter_mut() {
                            if !v.is_null() {
                                *v = json!("<ms>");
                            }
                        }
                    }
                }
            }
        }
    }
    crate::harness::pretty(&data)
}

fn unport(text: &str, ports: &[(String, &str)]) -> String {
    let mut text = text.to_string();
    for (value, key) in ports {
        text = Regex::new(&format!(r"\b{value}\b")).unwrap().replace_all(&text, *key).into_owned();
    }
    text
}

fn tick_files(b: &Sandbox, ports: &[(String, &str)]) -> Vec<(String, String)> {
    let mut paths = vec![];
    walk(&b.state, &mut paths);
    walk(&b.config, &mut paths);
    let mut out: Vec<(String, String)> = paths
        .into_iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if rel.split('/').any(|x| x == ".git") || name.ends_with(".lock") || name == "forward.jsonl" {
                return None;
            }
            // 被测程序的路径可能写成 -c（以解释器的 -c 运行时），写进 shell.sh 等处的 hb 路径抹平。
            let text = b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap())).replace("<SANDBOX>/home/-c", "<HB_BIN>");
            let text = unport(&text, ports);
            Some((rel, if name == "routes.json" { scrub_routes(&text) } else { scrub_text(&text) }))
        })
        .collect();
    out.sort();
    out
}

fn sorted_file_lines(path: &Path) -> Vec<String> {
    let mut lines: Vec<String> = std::fs::read_to_string(path).map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
    lines.sort();
    lines
}

/// Clash 定时任务（带假的 Mihomo 控制接口）：以 `HB_DAEMON_TICK=clash hb daemon` 运行；
/// 被测程序是脚本时由它的解释器执行用例里的 ref_tick。
/// 返回（退出码, 日志, 其余 `hb:` 行, stdout, hc 调用, 远程调用, 控制接口请求, 提交, 状态与配置文件）。
fn run_tick(files: &Map<String, Value>) -> Value {
    let data = cases();
    let http = FakeHttp::start();
    let b = Sandbox::new();
    let fleet_text = std::fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap();
    let closed = crate::harness::closed_port().to_string();
    let mut layout = data["tick_layout"].as_object().unwrap().clone();
    layout.extend(files.clone());
    let values = [
        ("{root}", b.root_str()),
        ("{fleet}", fleet_text),
        ("{closed}", closed.clone()),
        ("{sshd}", "1".into()),
        ("{http}", http.port.to_string()),
    ];
    for (rel, content) in &layout {
        let mut text = content.as_str().unwrap().to_string();
        for (k, v) in &values {
            text = text.replace(k, v);
        }
        let p = b.write(rel, &text);
        if rel.starts_with("bin/") {
            crate::harness::set_mode(&p, 0o755);
        }
    }
    let bin = hf_bin();
    let mut argv: Vec<String> = if testing_rust() {
        vec![bin.clone(), "daemon".into()]
    } else {
        let first = std::fs::read_to_string(&bin).unwrap().lines().next().unwrap_or("").to_string();
        let python = first.trim_start_matches("#!").trim().to_string();
        vec![python, "-c".into(), data["ref_tick"].as_str().unwrap().into(), "clash".into()]
    };
    if bwrap_works() {
        // 选路变化时会按进程命令行结束经该节点的连接：放进隔离的 PID 命名空间，碰不到宿主上的进程。
        // 角色核对按进程命令行认守护进程：先放一个假的守护进程，结果就不取决于被测程序自己的命令行。
        let dummy = b.write("dummy/hf", "#!/bin/sh\nsleep 300\n");
        crate::harness::set_mode(&dummy, 0o755);
        let mut wrapped: Vec<String> =
            ["bwrap", "--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--die-with-parent", "/bin/sh", "-c"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        wrapped.push("\"$0\" daemon & sleep 0.2; exec \"$@\"".into());
        wrapped.push(dummy.display().to_string());
        wrapped.extend(argv);
        argv = wrapped;
    }
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().envs(&b.env).current_dir(&b.home);
    if testing_rust() {
        c.env("HB_DAEMON_TICK", "clash");
    }
    let out = run_command(&mut c, None, Duration::from_secs(180));
    let mut stderr = b.normalize(&out.stderr);
    if out.code != 0 {
        stderr = daemon_traceback(&stderr);
    }
    let ports = [(closed, "{closed}"), (http.port.to_string(), "{http}")];
    let mut log: Vec<String> =
        stderr.lines().filter_map(|l| log_line().captures(l).map(|m| unport(&format!("{} {}", &m[1], &m[2]), &ports))).collect();
    log.sort();
    let mut rest: Vec<&str> = stderr.lines().filter(|l| !log_line().is_match(l) && l.starts_with("hb: ")).collect();
    rest.sort();
    let calls = sorted_file_lines(&b.home.join("tick-calls"));
    let remote: Vec<String> = b.read("home/calls.jsonl").map(|t| t.lines().map(|l| b.normalize(l)).collect()).unwrap_or_default();
    let commits = if b.config.join("fleet/.git").exists() {
        String::from_utf8_lossy(
            &Command::new("git").arg("-C").arg(b.config.join("fleet")).args(["log", "--format=%s"]).output().unwrap().stdout,
        )
        .into_owned()
    } else {
        String::new()
    };
    let requests = http.requests.lock().unwrap().clone();
    let files: Vec<Value> = tick_files(&b, &ports).into_iter().map(|(k, v)| json!([k, v])).collect();
    json!([out.code, log, rest, b.normalize(&out.stdout), calls, remote, requests, commits, files])
}

#[test]
fn zero_yaml() {
    let data = cases();
    let mut snap = Snapshots::open("zero_yaml");
    for case in data["imports"].as_array().unwrap() {
        let files = with(&data["common"], &[("home/src.yaml", case["text"].clone())]);
        let title = format!("import {}", case["title"].as_str().unwrap());
        snap.check(&title, clash_run(&files, &["clash", "import", "home", "src.yaml"]));
    }
    for argv in data["argparse"].as_array().unwrap() {
        let args: Vec<&str> = argv.as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        let b = Sandbox::new();
        let out = b.run(&args, Some(""), &[("COLUMNS", "80")]);
        assert!(!b.state.join("forward.jsonl").exists(), "{args:?}：不应转交给其他程序");
        let stdout = b.normalize(&as_bin(&hf_bin(), &out.stdout));
        let stderr = argparse_neutral(&b.normalize(&as_bin(&hf_bin(), &out.stderr)));
        snap.check(&format!("选项 {}", serde_json::to_string(argv).unwrap()), json!([out.code, stdout, stderr]));
    }
    snap.check("守护进程受管规则修复读到锚点与块标量", run_tick(data["guard_files"].as_object().unwrap()));
    snap.finish();
}

// ---- 直接报错的写法 ----

/// 运行一次：(退出码, stdout, stderr, 是否写了转发日志, 新建的文件)。
fn rust(files: &Map<String, Value>, argv: &[&str], env: &[(&str, &str)]) -> (i32, String, String, bool, Vec<String>) {
    let b = Sandbox::new();
    write_files(&b, files);
    let list = |b: &Sandbox| {
        let mut paths = vec![];
        walk(&b.root, &mut paths);
        let mut rels: Vec<String> = paths.into_iter().map(|p| p.strip_prefix(&b.root).unwrap().display().to_string()).collect();
        rels.sort();
        rels
    };
    let before = list(&b);
    let out = b.run(argv, None, env);
    let forwarded = b.state.join("forward.jsonl").exists();
    let created = list(&b).into_iter().filter(|p| !before.contains(p) && !p.ends_with(".lock") && !p.contains("/.git/")).collect();
    (out.code, b.normalize(&out.stdout), b.normalize(&out.stderr), forwarded, created)
}

#[test]
fn zero_yaml_rust_only() {
    if !testing_rust() {
        return;
    }
    let data = cases();
    let mut t = SubTests::default();
    let mut roles_bad = Map::new();
    roles_bad.insert("config/fleet/fleet.toml".into(), json!(data["roles"].as_str().unwrap().to_string() + "[clash]\nbogus = 1\n"));
    for argv in [&["clash", "status"][..], &["clash", "preview", "x"], &["clash", "compose", "x"], &["clash", "scene", "x"]] {
        t.run(&format!("[clash] 无效 {argv:?}"), || {
            let (code, out, err, forwarded, _) = rust(&roles_bad, argv, &[]);
            assert_eq!((code, out.as_str()), (1, ""));
            assert!(err.ends_with("hb: [clash] 配置无效：clash 存在未知字段 bogus\n"), "{err}");
            assert!(!forwarded);
        });
    }
    let unrepresentable = [
        ("dns: {}\nrules: []\nwhen: 2024-01-01\n", "YAML 含时间戳"),
        ("dns: {}\nrules: []\n1: a\n", "YAML 含非字符串的键 1"),
        ("dns: {}\nrules: []\npr: &pr {proxies: [a]}\ng: {<<: *pr}\n", "共用同一个映射或序列"),
        ("dns: {}\nrules: []\nx: .inf\n", "无穷大"),
        ("dns: {}\nrules: []\nx: !!int abc\n", "整数"),
    ];
    for (text, expected) in unrepresentable {
        t.run(&format!("import {expected}"), || {
            let files = with(&data["common"], &[("home/src.yaml", json!(text))]);
            let (code, out, err, forwarded, created) = rust(&files, &["clash", "import", "home", "src.yaml"], &[]);
            assert_eq!((code, out.as_str()), (1, ""));
            assert!(err.contains(expected), "{err}");
            assert!(err.starts_with("hb: "), "{err}");
            assert!(!forwarded);
            let age: Vec<&String> = created.iter().filter(|p| p.ends_with(".age")).collect();
            assert!(age.is_empty(), "{created:?}");
        });
    }
    t.run("status 读到时间戳", || {
        let files = with(&data["full"], &[("home/clash/a.yaml", json!("x: 2024-01-01\n"))]);
        let (code, out, err, forwarded, _) = rust(&files, &["clash", "status"], &[]);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("hb: YAML 含时间戳"), "{err}");
        assert!(!forwarded);
    });
    // 修复读到共用对象的 YAML：不写守护状态，只记“Clash 定时任务失败”。
    t.run("守护进程修复读到共用对象", || {
        let r = run_tick(data["guard_shared_files"].as_object().unwrap());
        assert_eq!(r[0], 0);
        let log: Vec<&str> = r[1].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        // 错误说明在下一行（“受管规则修复未执行：YAML 用锚点与别名……”），归一化后只留首行。
        assert!(log.contains(&"ERROR Clash 定时任务失败"), "{log:?}");
        assert!(!log.join(" ").contains("受管规则修复失败"), "{log:?}");
        let files = r[8].as_array().unwrap();
        let guard = files.iter().find(|f| f[0] == "state/clash/guard/ctl-linux.json").map(|f| f[1].as_str().unwrap()).unwrap_or("");
        assert!(guard.contains("\"failures\": 1"), "{guard}");
        assert!(!files.iter().any(|f| f[0].as_str().unwrap().contains("forward")));
    });
    t.finish();
}
