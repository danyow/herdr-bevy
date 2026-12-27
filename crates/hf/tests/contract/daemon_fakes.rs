//! 守护进程几组约定测试共用的假程序与假服务（在测试线程里实现）。
//!
//! - [`FakeCli`]：命令行桩的“远程过程调用”。沙盒里的桩是一小段 sh：把参数写进临时目录，
//!   经命名管道交给测试线程处理，再把线程给出的 stdout、stderr、退出码原样输出。流式输出（`hc events`）的桩
//!   `exec cat`，被结束时读端随之关闭，线程据此停下。
//! - [`fake_hc`]：假 hc（终端表在 home/hc/terminals.json，`hc events` 按时间表改表并输出事件）。
//! - [`HerdrServer`]：假 Herdr socket（每个会话一个 unix socket）。
//! - [`FakeSshd`]、[`FakeHttp`]：只说 SSH 标识的 TCP 服务、记账的 HTTP 服务（Mihomo 控制接口与订阅下载）。
//! - [`FAKE_SH`]：认出局域网网关脚本的假 sh（POSIX sh）。

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::hf_bin;

// ---- 通用 ----

/// bwrap 可用（能新建 PID 命名空间并挂 tmpfs）时返回其路径。
pub fn bwrap() -> Option<&'static str> {
    static B: OnceLock<Option<String>> = OnceLock::new();
    B.get_or_init(|| {
        let path = std::env::var("PATH").unwrap_or_default();
        let found = path.split(':').map(|d| Path::new(d).join("bwrap")).find(|p| p.is_file())?;
        let mut c = Command::new(&found);
        c.args(["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--tmpfs", "/run", "true"]);
        let out = crate::harness::run_command(&mut c, None, Duration::from_secs(20));
        (out.code == 0).then(|| found.display().to_string())
    })
    .as_deref()
}

/// 被测程序是脚本（用 HB_BIN 换成的其他实现）时，返回首行 shebang 里的解释器：
/// 定时任务改由这个解释器执行用例里的脚本。被测的是本次构建的 hb 时为 None。
pub fn ref_python() -> Option<String> {
    if crate::harness::testing_rust() {
        return None;
    }
    let text = fs::read_to_string(hf_bin()).ok()?;
    let first = text.lines().next()?;
    first.strip_prefix("#!").map(|p| p.trim().to_string()).filter(|p| p.contains("python"))
}

/// 按 stop 可中断地睡到 deadline；被要求停止时返回 false。
pub fn sleep_until(stop: &AtomicBool, deadline: Instant) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

/// 日志行：`时间 级别 hb: 说明`。
pub fn log_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} (\w+) hb: (.*)$").unwrap())
}

/// 日志按行排序比较；非日志行去掉，日志行只保留级别与说明。
pub fn normalize_log(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text.lines().filter_map(|l| log_line().captures(l).map(|m| format!("{} {}", &m[1], &m[2]))).collect();
    out.sort();
    out
}

/// 文件按行排序；不存在时为空。
pub fn sorted_lines(path: &Path) -> Vec<String> {
    let mut lines: Vec<String> = fs::read_to_string(path).map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
    lines.sort();
    lines
}

/// 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
pub fn traceback_line(stderr: &str) -> String {
    let marker = "Traceback (most recent call last)";
    let last_is_log = stderr.trim().lines().last().is_some_and(|l| log_line().is_match(l));
    let Some(pos) = stderr.find(marker).filter(|_| !last_is_log) else { return stderr.to_string() };
    let (head, tail) = (&stderr[..pos], &stderr[pos + marker.len()..]);
    let last = tail.trim().lines().last().unwrap_or_default();
    let said = last.split_once(": ").map_or(last, |(_, b)| b);
    format!("{head}hb: {said}\n")
}

/// 默认分隔符（逗号、冒号后带空格）的 JSON，非 ASCII 原样写出，键按插入顺序。
pub fn py_dumps(v: &Value) -> String {
    struct PyFormatter;
    impl serde_json::ser::Formatter for PyFormatter {
        fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            w.write_all(b": ")
        }
    }
    let mut buf = vec![];
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PyFormatter);
    serde::Serialize::serialize(v, &mut ser).unwrap();
    String::from_utf8(buf).unwrap()
}

/// 键排序后的 [`py_dumps`]（`sort_keys=True`）。
pub fn py_dumps_sorted(v: &Value) -> String {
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
    py_dumps(&sort(v))
}

/// 带引号、转义后的文本（记录部署脚本的标准输入时用）。
pub fn py_repr(s: &str) -> String {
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

fn mkfifo(path: &Path) {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo {} 失败", path.display());
}

/// 管道写端的读端已全部关闭。
fn reader_gone(f: &File) -> bool {
    let mut p = libc::pollfd { fd: f.as_raw_fd(), events: 0, revents: 0 };
    (unsafe { libc::poll(&mut p, 1, 0) }) > 0 && p.revents & (libc::POLLERR | libc::POLLHUP) != 0
}

/// 流式输出写完后空等，直到测试结束或读端关闭。
pub fn idle(out: &File, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) && !reader_gone(out) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- 命令行桩 ----

/// 一次桩调用（工具名只写在请求里，便于调试）。
pub struct Call {
    pub args: Vec<String>,
}

/// 流式输出：在初始 stdout 之后继续写，直到返回。参数为管道写端与停止标志。
pub type Stream = Box<dyn FnOnce(&mut File, &AtomicBool) + Send>;

/// 桩调用的结果。带 stream 时退出码视为 0、stderr 为空（桩直接 `exec cat`）。
#[derive(Default)]
pub struct Reply {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stream: Option<Stream>,
}

impl Reply {
    pub fn out(stdout: impl Into<String>) -> Self {
        Self { stdout: stdout.into(), ..Default::default() }
    }
    pub fn fail(code: i32, stderr: impl Into<String>) -> Self {
        Self { code, stderr: stderr.into(), ..Default::default() }
    }
}

pub type Handler = Arc<dyn Fn(&Call) -> Reply + Send + Sync>;

/// 命令行桩的服务端：目录 dir 下的命名管道 req 收请求，每个请求一个线程。离开作用域时停止并收掉全部线程。
pub struct FakeCli {
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    main: Option<JoinHandle<()>>,
}

impl FakeCli {
    pub fn start(dir: PathBuf, handler: Handler) -> Self {
        fs::create_dir_all(&dir).unwrap();
        let req = dir.join("req");
        mkfifo(&req);
        // 读写方式打开：没有写端时也不会读到 EOF。
        let pipe = OpenOptions::new().read(true).write(true).open(&req).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let main = std::thread::spawn(move || {
            let mut workers = vec![];
            for line in BufReader::new(pipe).lines() {
                let Ok(line) = line else { break };
                if line == "quit" {
                    break;
                }
                let Some((tool, path)) = line.split_once(' ') else { continue };
                let (handler, stop, tool, path) = (handler.clone(), stop2.clone(), tool.to_string(), PathBuf::from(path));
                workers.push(std::thread::spawn(move || serve_call(&handler, &stop, tool, &path)));
            }
            stop2.store(true, Ordering::Relaxed);
            for w in workers {
                let _ = w.join();
            }
        });
        Self { dir, stop, main: Some(main) }
    }

    /// 桩脚本：tool 为请求里的工具名。
    pub fn stub(&self, tool: &str) -> String {
        let dir = self.dir.display();
        format!(
            r#"#!/bin/sh
d=$(mktemp -d "{dir}/c.XXXXXX") || exit 97
n=0
for a; do printf '%s' "$a" > "$d/a$n"; n=$((n+1)); done
echo $n > "$d/argc"
mkfifo "$d/out" || exit 97
echo "{tool} $d" >> "{dir}/req"
exec 3< "$d/out"
read -r mode <&3
if [ "$mode" = stream ]; then rm -rf "$d"; exec cat <&3; fi
cat <&3
cat "$d/err" >&2
code=$(cat "$d/code" 2>/dev/null || echo 98)
rm -rf "$d"
exit "$code"
"#
        )
    }
}

impl Drop for FakeCli {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut f) = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(self.dir.join("req")) {
            let _ = f.write_all(b"quit\n");
        }
        if let Some(m) = self.main.take() {
            let _ = m.join();
        }
    }
}

fn serve_call(handler: &Handler, stop: &AtomicBool, tool: String, d: &Path) {
    let argc: usize = fs::read_to_string(d.join("argc")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let args = (0..argc).map(|i| String::from_utf8_lossy(&fs::read(d.join(format!("a{i}"))).unwrap_or_default()).into_owned()).collect();
    let _ = tool; // 每个服务端只接一种桩，工具名只用于调试
    // 处理出错（例如假 hc 读不到终端表）时：退出码 1，stderr 是 traceback。
    let call = Call { args };
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&call))).unwrap_or_else(|e| {
        let msg = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
        Reply::fail(1, format!("Traceback (most recent call last):\nError: {msg}\n"))
    });
    let streaming = reply.stream.is_some();
    if !streaming {
        let _ = fs::write(d.join("err"), &reply.stderr);
        let _ = fs::write(d.join("code"), reply.code.to_string());
    }
    // 桩打开读端之前写端打不开（ENXIO），等它；测试结束则放弃。
    let out = d.join("out");
    let mut f = loop {
        match OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&out) {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && !stop.load(Ordering::Relaxed) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(_) => return,
        }
    };
    unsafe {
        let flags = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
    let header = if streaming { "stream\n" } else { "once\n" };
    if f.write_all(header.as_bytes()).is_err() || f.write_all(reply.stdout.as_bytes()).is_err() {
        return;
    }
    if let Some(s) = reply.stream {
        s(&mut f, stop);
    }
}

// ---- 假 hc ----

/// 假 hc：终端表在 home/hc/terminals.json，`hc events` 第一次先停 1 秒再输出快照，
/// 随后按 home/hc/events.json 的时间表修改终端表并输出事件；label、kill、rm 记入 home/hc-calls。
pub fn fake_hc(home: PathBuf) -> Handler {
    let lock = Arc::new(Mutex::new(()));
    Arc::new(move |call: &Call| {
        let home = home.clone();
        let path = home.join("hc/terminals.json");
        let load = {
            let path = path.clone();
            move || -> Vec<Value> { serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap() }
        };
        let save = {
            let path = path.clone();
            move |items: &Vec<Value>| {
                let tmp = path.with_extension("json.tmp");
                fs::write(&tmp, py_dumps(&json!(items))).unwrap();
                fs::rename(&tmp, &path).unwrap();
            }
        };
        if !home.join("hc").is_dir() {
            // 没有 home/hc 目录（锁文件放在里面）时直接失败。
            return Reply::fail(1, "Traceback (most recent call last):\nFileNotFoundError: home/hc\n");
        }
        let args: Vec<&str> = call.args.iter().map(String::as_str).filter(|a| *a != "--json").collect();
        let cmd = args.first().copied().unwrap_or("");
        match cmd {
            "server" => {
                let pid: i64 = fs::read_to_string(home.join("hc/core_pid")).unwrap().trim().parse().unwrap();
                Reply::out(py_dumps(&json!({"pid": pid})) + "\n")
            }
            "events" => {
                let first = home.join("hc/events-started");
                let lock = lock.clone();
                if first.exists() {
                    // 重连：只给快照，不再重放时间表。
                    let snapshot = py_dumps(&json!({"terminals": load()})) + "\n";
                    return Reply { stream: Some(Box::new(move |out, stop| idle(out, stop))), ..Reply::out(snapshot) };
                }
                fs::write(&first, "").unwrap();
                let stream: Stream = Box::new(move |out, stop| {
                    // 第一次连接时晚一点给快照，让 Herdr 会话先订阅上。
                    if !sleep_until(stop, Instant::now() + Duration::from_secs(1)) {
                        return;
                    }
                    let start = Instant::now();
                    let items = {
                        let _g = lock.lock().unwrap();
                        load()
                    };
                    if writeln!(out, "{}", py_dumps(&json!({"terminals": items}))).is_err() {
                        return;
                    }
                    let script: Vec<Value> =
                        fs::read_to_string(home.join("hc/events.json")).ok().map(|t| serde_json::from_str(&t).unwrap()).unwrap_or_default();
                    for step in script {
                        let at = Duration::from_secs_f64(step["at"].as_f64().unwrap());
                        if !sleep_until(stop, start + at) || reader_gone(out) {
                            return;
                        }
                        if let Some(core) = step.get("core") {
                            fs::write(home.join("hc/core_pid"), core.to_string()).unwrap();
                        }
                        {
                            let _g = lock.lock().unwrap();
                            let mut items = load();
                            if let Some(set) = step.get("set").and_then(Value::as_object) {
                                for (address, change) in set {
                                    for t in items.iter_mut().filter(|t| t["address"] == *address) {
                                        for (k, v) in change.as_object().unwrap() {
                                            t[k] = v.clone();
                                        }
                                    }
                                }
                            }
                            save(&items);
                        }
                        let emit = match &step["emit"] {
                            Value::String(s) => s.clone(),
                            v => py_dumps(v),
                        };
                        if writeln!(out, "{emit}").is_err() {
                            return;
                        }
                    }
                    idle(out, stop);
                });
                Reply { stream: Some(stream), ..Default::default() }
            }
            "get" => match load().into_iter().find(|t| args.get(1).is_some_and(|a| t["address"] == *a)) {
                Some(t) => Reply::out(py_dumps(&t) + "\n"),
                None => Reply::fail(1, "terminal not found\n"),
            },
            "ls" => {
                let mut items = load();
                if args.len() > 2 && args[1] == "--label" {
                    let (key, value) = args[2].split_once('=').unwrap_or((args[2], ""));
                    items.retain(|t| t.get("labels").and_then(|l| l.get(key)).and_then(Value::as_str) == Some(value));
                }
                let rows: Vec<Value> = items
                    .iter()
                    .map(|t| json!({"address": t["address"], "state": t.get("state").cloned().unwrap_or(Value::Null)}))
                    .collect();
                Reply::out(py_dumps(&json!({"terminals": rows})) + "\n")
            }
            "label" | "kill" | "rm" => {
                let mut f = OpenOptions::new().create(true).append(true).open(home.join("hc-calls")).unwrap();
                writeln!(f, "{}", args.join(" ")).unwrap();
                let _g = lock.lock().unwrap();
                let mut items = load();
                let target = args.get(1).copied().unwrap_or("");
                for t in items.iter_mut().filter(|t| t["address"] == target) {
                    if cmd == "label" {
                        for pair in &args[2..] {
                            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                            if !t.get("labels").is_some_and(Value::is_object) {
                                t["labels"] = json!({});
                            }
                            let labels = t["labels"].as_object_mut().unwrap();
                            if value.is_empty() {
                                labels.shift_remove(key);
                            } else {
                                labels.insert(key.to_string(), json!(value));
                            }
                        }
                    } else if cmd == "kill" {
                        t["state"] = json!("exited");
                    }
                }
                if cmd == "rm" {
                    items.retain(|t| t["address"] != target);
                }
                save(&items);
                Reply::default()
            }
            _ => Reply::fail(2, "unsupported\n"),
        }
    })
}

// ---- 假 Herdr socket ----

/// 假 Herdr socket：每个会话一个 home/run/<会话>.sock。
/// 快照来自 home/herdr/<会话>.snapshot.json，按 home/herdr/<会话>.events.json 推送 pane.closed（并从快照里拿掉窗格），
/// pane.get 带上 home/herdr/<会话>.official.json 里早期 hb 代报的会话归属；全部请求（去掉 seq）记入 home/herdr-requests。
pub struct HerdrServer {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

struct HerdrCtx {
    home: PathBuf,
    lock: Mutex<()>,
    start: Instant,
    stop: Arc<AtomicBool>,
}

impl HerdrCtx {
    fn path(&self, name: &str, kind: &str) -> PathBuf {
        self.home.join("herdr").join(format!("{name}.{kind}.json"))
    }
    fn read(&self, name: &str, kind: &str, default: Value) -> Value {
        fs::read_to_string(self.path(name, kind)).ok().map(|t| serde_json::from_str(&t).unwrap()).unwrap_or(default)
    }
    fn write(&self, name: &str, kind: &str, value: &Value) {
        fs::write(self.path(name, kind), py_dumps(value)).unwrap();
    }

    fn record(&self, name: &str, req: &Value) {
        let mut params = req.get("params").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
        params.as_object_mut().unwrap().shift_remove("seq");
        let _g = self.lock.lock().unwrap();
        let mut f = OpenOptions::new().create(true).append(true).open(self.home.join("herdr-requests")).unwrap();
        writeln!(f, "{}", py_dumps_sorted(&json!([name, req.get("method").cloned().unwrap_or(Value::Null), params]))).unwrap();
    }

    fn answer(&self, name: &str, req: &Value) -> Value {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
        let _g = self.lock.lock().unwrap();
        let mut snap = self.read(name, "snapshot", json!({}));
        let mut official = self.read(name, "official", json!({}));
        let pane_id = params.get("pane_id").cloned().unwrap_or(Value::Null);
        let panes = snap.get("panes").and_then(Value::as_array).cloned().unwrap_or_default();
        let not_found = || {
            let id = match &pane_id {
                Value::String(s) => s.clone(),
                Value::Null => "None".into(),
                v => v.to_string(),
            };
            json!({"error": {"code": "pane_not_found", "message": format!("pane {id} not found")}})
        };
        match method {
            "session.snapshot" => return json!({"snapshot": snap}),
            "pane.get" => {
                let Some(mut pane) = panes.iter().find(|p| p.get("pane_id") == Some(&pane_id)).cloned() else { return not_found() };
                if let Some(entry) = pane_id.as_str().and_then(|id| official.get(id)) {
                    pane["agent_session"] = entry.clone();
                }
                return json!({"pane": pane});
            }
            "pane.clear_agent_authority" => {
                if let Some(id) = pane_id.as_str()
                    && let Some(entry) = official.get(id)
                    && !entry.get("sticky").is_some_and(|s| s.as_bool().unwrap_or(true))
                {
                    official.as_object_mut().unwrap().shift_remove(id);
                    self.write(name, "official", &official);
                }
                return json!({});
            }
            "pane.report_agent" | "pane.release_agent" | "pane.report_metadata" => {
                if !panes.iter().any(|p| p.get("pane_id").cloned().unwrap_or(Value::Null) == pane_id) {
                    return not_found();
                }
            }
            "tab.rename" => {
                if let Some(tabs) = snap.get_mut("tabs").and_then(Value::as_array_mut) {
                    let want = params.get("tab_id").unwrap_or(&Value::Null);
                    for tab in tabs.iter_mut().filter(|t| t.get("tab_id").unwrap_or(&Value::Null) == want) {
                        tab["label"] = params.get("label").cloned().unwrap_or(Value::Null);
                    }
                }
                self.write(name, "snapshot", &snap);
            }
            _ => {}
        }
        json!({})
    }

    fn events(&self, name: &str, conn: &mut UnixStream) {
        let steps = self.read(name, "events", json!([]));
        for step in steps.as_array().unwrap() {
            let at = Duration::from_secs_f64(step["at"].as_f64().unwrap());
            if !sleep_until(&self.stop, self.start + at) {
                return;
            }
            if step.get("remove").is_some_and(|r| r.as_bool().unwrap_or(false)) {
                let _g = self.lock.lock().unwrap();
                let mut snap = self.read(name, "snapshot", json!({}));
                let panes: Vec<Value> = snap.get("panes").and_then(Value::as_array).cloned().unwrap_or_default();
                snap["panes"] = json!(panes.into_iter().filter(|p| p.get("pane_id") != Some(&step["pane"])).collect::<Vec<_>>());
                self.write(name, "snapshot", &snap);
            }
            let msg = py_dumps(&json!({"event": "pane.closed", "data": {"pane_id": step["pane"]}})) + "\n";
            if conn.write_all(msg.as_bytes()).is_err() {
                return;
            }
        }
        while !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn handle(&self, name: &str, mut conn: UnixStream) {
        let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
        let mut line = String::new();
        if BufReader::new(conn.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else { return };
        self.record(name, &req);
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        if req.get("method").and_then(Value::as_str) == Some("events.subscribe") {
            if conn.write_all((py_dumps(&json!({"id": id, "result": {}})) + "\n").as_bytes()).is_ok() {
                self.events(name, &mut conn);
            }
            return;
        }
        let result = self.answer(name, &req);
        let payload = match result.get("error") {
            Some(e) => json!({"id": id, "error": e}),
            None => json!({"id": id, "result": result}),
        };
        let _ = conn.write_all((py_dumps(&payload) + "\n").as_bytes());
    }
}

impl HerdrServer {
    /// 为 names 里每个会话起一个 socket，返回时都已在监听。
    pub fn start(home: &Path, names: &[String]) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(HerdrCtx { home: home.to_path_buf(), lock: Mutex::new(()), start: Instant::now(), stop: stop.clone() });
        let mut threads = vec![];
        for name in names {
            let listener = UnixListener::bind(home.join("run").join(format!("{name}.sock"))).unwrap();
            listener.set_nonblocking(true).unwrap();
            let (ctx, name) = (ctx.clone(), name.clone());
            threads.push(std::thread::spawn(move || {
                let mut conns = vec![];
                while !ctx.stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            conn.set_nonblocking(false).unwrap();
                            let (ctx, name) = (ctx.clone(), name.clone());
                            conns.push(std::thread::spawn(move || ctx.handle(&name, conn)));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
                for c in conns {
                    let _ = c.join();
                }
            }));
        }
        Self { stop, threads }
    }
}

impl Drop for HerdrServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---- TCP 假服务 ----

/// 非阻塞 accept 循环，直到 stop；每个连接一个线程，结束时全部收掉。
fn serve_tcp(listener: TcpListener, stop: Arc<AtomicBool>, handle: Arc<dyn Fn(TcpStream) + Send + Sync>) -> JoinHandle<()> {
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut conns = vec![];
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((conn, _)) => {
                    conn.set_nonblocking(false).unwrap();
                    let handle = handle.clone();
                    conns.push(std::thread::spawn(move || handle(conn)));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        for c in conns {
            let _ = c.join();
        }
    })
}

/// 只说 SSH 标识：读到客户端标识后回一点数据，收满大包或连接关闭后断开。
pub struct FakeSshd {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeSshd {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = serve_tcp(
            listener,
            stop.clone(),
            Arc::new(|mut conn: TcpStream| {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
                let _ = (|| -> std::io::Result<()> {
                    conn.write_all(b"SSH-2.0-fake\r\n")?;
                    let mut got = vec![];
                    let mut buf = [0u8; 4096];
                    while !got.contains(&b'\n') {
                        let n = conn.read(&mut buf[..256])?;
                        if n == 0 {
                            return Ok(());
                        }
                        got.extend_from_slice(&buf[..n]);
                    }
                    conn.write_all(b"\x00\x00\x00\x0c\x0a\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00")?;
                    let nl = got.iter().position(|b| *b == b'\n').unwrap();
                    let mut total = got.len() - nl - 1;
                    while total < 1800 {
                        let n = conn.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        total += n;
                    }
                    Ok(())
                })();
                let _ = conn.shutdown(Shutdown::Both);
            }),
        );
        Self { port, stop, thread: Some(thread) }
    }
}

impl Drop for FakeSshd {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 订阅下载的固定回答：状态码、响应头、正文。
#[derive(Clone)]
pub struct SubReply {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// 记账的 HTTP 服务（HTTP/1.0，每个连接一个请求）：Mihomo 控制接口（/proxies/…、/rules）与订阅下载（/sub）。
pub struct FakeHttp {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeHttp {
    pub fn start(rules: Vec<Value>, sub: Option<SubReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(vec![]));
        let now = Arc::new(Mutex::new(String::from("home")));
        let reqs = requests.clone();
        let thread = serve_tcp(
            listener,
            stop.clone(),
            Arc::new(move |conn: TcpStream| {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = http_handle(conn, &reqs, &now, &rules, sub.as_ref());
            }),
        );
        Self { port, requests, stop, thread: Some(thread) }
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        404 => "Not Found",
        500 => "Internal Server Error",
        501 => "Unsupported method",
        _ => "",
    }
}

fn http_handle(
    conn: TcpStream,
    requests: &Mutex<Vec<String>>,
    now: &Mutex<String>,
    rules: &[Value],
    sub: Option<&SubReply>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut w = conn;
    let mut reply = |code: u16, data: &[u8], headers: &[(String, String)]| -> std::io::Result<()> {
        let mut head = format!("HTTP/1.0 {code} {}\r\n", reason(code));
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", data.len()));
        w.write_all(head.as_bytes())?;
        w.write_all(data)?;
        w.flush()
    };
    if method != "GET" && method != "PUT" {
        return reply(501, b"", &[]);
    }
    requests.lock().unwrap().push(format!("{method} {path} {body}").trim().to_string());
    if path == "/sub"
        && let Some(s) = sub
    {
        reply(s.code, s.body.as_bytes(), &s.headers)
    } else if path.starts_with("/proxies/") {
        if method == "PUT" {
            let name = serde_json::from_str::<Value>(&body).ok().and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string));
            *now.lock().unwrap() = name.unwrap_or_default();
            reply(204, b"", &[])
        } else {
            let cur = now.lock().unwrap().clone();
            reply(200, py_dumps(&json!({"now": cur})).as_bytes(), &[])
        }
    } else if path == "/rules" {
        reply(200, py_dumps(&json!({"rules": rules})).as_bytes(), &[])
    } else {
        reply(404, br#"{"message": "not found"}"#, &[])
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

// ---- 假 sh ----

/// 假 sh：认出局域网网关的探测、状态与部署脚本，
/// 记下脚本摘要与部署的标准输入（十六进制，读取时由 [`gateway_calls`] 还原为带引号的文本），其余交给真正的 sh。
pub const FAKE_SH: &str = r#"#!/bin/sh
script=
[ "$1" = -c ] && script=$2
kind=
case "$script" in
  *HostConfig.NetworkMode*) kind=status;;
  *'docker run -d --name hf-tailnet-gw'*) kind=deploy;;
  *'ip -4 route show table main default'*) kind=detect;;
esac
[ -n "$kind" ] || exec /bin/sh "$@"
data=
[ "$kind" = deploy ] && data=$(od -An -tx1 -v | tr -d ' \n')
sum=$(printf '%s' "$script" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-16)
echo "sh $kind $sum hex:$data" >> "$HOME/tick-calls"
base="$HOME/gw/$kind"
[ -f "$base.out" ] && cat "$base.out"
[ -f "$base.err" ] && cat "$base.err" >&2
[ -f "$base.code" ] && exit "$(cat "$base.code")"
exit 0
"#;

/// 调用记录里假 sh 的十六进制标准输入还原成带引号的文本（见 [`py_repr`]）。
pub fn gateway_calls(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = lines
        .into_iter()
        .map(|line| match line.split_once(" hex:") {
            Some((head, hex)) if line.starts_with("sh ") => {
                let bytes: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect();
                format!("{head} {}", py_repr(&String::from_utf8_lossy(&bytes)))
            }
            _ => line,
        })
        .collect();
    out.sort();
    out
}

// ---- 用例文件 ----

/// 读取 cases/<名>.json。
pub fn load(name: &str) -> Value {
    let path = crate::harness::data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// 用例里的文件表：[[相对路径, 内容或 null], …]。
pub fn file_pairs(case: &Value) -> Vec<(String, Option<String>)> {
    case["files"].as_array().unwrap().iter().map(|p| (p[0].as_str().unwrap().to_string(), p[1].as_str().map(str::to_string))).collect()
}

/// 沙盒里真实存在的文件（不进入指向目录的符号链接），相对 base 的路径排序后返回。
pub fn walk(base: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![base.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.is_dir() {
                stack.push(p);
            } else if fs::metadata(&p).is_ok_and(|m| m.is_file()) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// 在沙盒里持有 flock 排他锁（模拟“已有守护进程持锁”），离开作用域时释放。
pub struct HeldLock(#[allow(dead_code)] File);

pub fn hold_lock(path: &Path) -> HeldLock {
    let f = OpenOptions::new().create(true).append(true).open(path).unwrap();
    assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
    HeldLock(f)
}
