// Herdr 套接字客户端与 hc 到 Herdr 的状态映射移植自 herdr-bridge 的 herdr_client.py、mapper.py
// （https://github.com/awu5425/herdr-bridge），用 Rust 改写；其余部分是本项目的代码。
// MIT，Copyright (c) 2026 awu5425。许可证全文见仓库根目录的 LICENSE.herdr-bridge。

//! 守护进程主循环。
//!
//! 桥接部分（非控制端只运行这部分）：
//! - 一个线程读取 `hc events`，另一个线程合并事件后逐个 `hc get`，把绑定终端的 agent 状态上报到 Herdr 窗格；
//! - 每个运行中的 Herdr 会话订阅布局与关闭事件，节点唯一的镜像线程串行核对共享终端；
//! - 每 10 秒核对 hc 终端、同步 TUI 命名与 herdr-app 的 space/tab，每分钟核对失效的窗格绑定；
//! - 配置变化后对齐本机各窗口的远程入口；Linux 上声明 agent 角色时运行工作台采集。
//!
//! 控制端另外运行挂载与配置分发的消费线程，以及选路探测、Clash、巡检、DERP、残留、资源采样、余量、流量、
//! 局域网网关、机器网格、维护与备份等定时任务（daemon_ticks.rs、daemon_ctl.rs）。
//! 写出的状态文件（naming.json、app-names.json、work.sqlite）格式要与已有的文件兼容。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, truthy};
use crate::pyos::{py_repr, py_str};
use crate::{hc, paths, pyjson, pyos, sessions, session_write, util, work, work_scan};

const SOURCE: &str = "hf";
const ORPHAN_CHECK_SECONDS: f64 = 60.0;
const ORPHAN_GRACE_SECONDS: f64 = 300.0;
const WINDOWS_CHECK_SECONDS: u64 = 15;
const WINDOWS_RETRY_SECONDS: f64 = 300.0;
const COLLECT_INTERVAL: f64 = 30.0;

fn info(msg: &str) {
    util::log("INFO", msg);
}

fn warning(msg: &str) {
    util::log("WARNING", msg);
}

/// 只在 `hb -v daemon` 时输出。
fn debug(msg: &str) {
    util::debug(msg);
}

/// 记一条错误，说明写在下一行。
fn exception(msg: &str, detail: &str) {
    util::log("ERROR", &format!("{msg}\n{detail}"));
}

fn now() -> f64 {
    util::now()
}

fn sleep(seconds: f64) {
    thread::sleep(Duration::from_secs_f64(seconds));
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `value or default` 取对象：不是真值或不是对象时为空表。
fn table<'a>(v: Option<&'a Value>, empty: &'a Map<String, Value>) -> &'a Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m,
        _ => empty,
    }
}

/// 返回第一个真值。
fn first_truthy<'a>(items: &[Option<&'a Value>]) -> Option<&'a Value> {
    items.iter().flatten().copied().find(|v| truthy(v))
}

/// str 的前 n 个字符（s[:n]，n 可为负数）。
fn head(s: &str, n: i64) -> String {
    let count = s.chars().count() as i64;
    let end = if n < 0 { (count + n).max(0) } else { n.min(count) };
    s.chars().take(end as usize).collect()
}

fn atomic_json(path: &Path, value: &Value) -> std::io::Result<()> {
    util::atomic_write(path, pyjson::dumps(value).as_bytes(), 0o644)
}

// ---- Herdr socket 客户端 ----

#[derive(Debug)]
enum HerdrError {
    /// Herdr 回复的错误（code: message）。
    Api { code: String, message: String },
    /// 连接、超时等系统错误。
    Os(String),
}

impl std::fmt::Display for HerdrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HerdrError::Api { code, message } => write!(f, "{code}: {message}"),
            HerdrError::Os(text) => f.write_str(text),
        }
    }
}

fn os_err(e: std::io::Error) -> HerdrError {
    HerdrError::Os(util::os_error(&e, None))
}

fn request(method: &str, params: Value) -> String {
    let id = pyos::uuid4_hex()[..12].to_string();
    pyjson::dumps(&json!({"id": id, "method": method, "params": params})) + "\n"
}

fn decode(line: &[u8]) -> Result<Value, HerdrError> {
    let payload: Value = serde_json::from_slice(line).map_err(|e| HerdrError::Os(e.to_string()))?;
    if let Some(err) = payload.get("error") {
        let code = err.get("code").map(py_str).unwrap_or_else(|| "unknown".into());
        let message = err.get("message").map(py_str).unwrap_or_default();
        return Err(HerdrError::Api { code, message });
    }
    Ok(payload.get("result").cloned().unwrap_or_else(|| json!({})))
}

fn herdr_call(socket: &str, method: &str, params: Value, timeout: f64) -> Result<Value, HerdrError> {
    let mut stream = UnixStream::connect(socket).map_err(os_err)?;
    let limit = Some(Duration::from_secs_f64(timeout));
    stream.set_read_timeout(limit).map_err(os_err)?;
    stream.set_write_timeout(limit).map_err(os_err)?;
    stream.write_all(request(method, params).as_bytes()).map_err(os_err)?;
    let mut line = Vec::new();
    BufReader::new(stream).read_until(b'\n', &mut line).map_err(os_err)?;
    if !line.ends_with(b"\n") {
        return Err(HerdrError::Api { code: "eof".into(), message: format!("Herdr 在响应 {method} 前关闭了连接") });
    }
    decode(&line[..line.len() - 1])
}

fn snapshot(socket: &str, timeout: f64) -> Result<Value, HerdrError> {
    let res = herdr_call(socket, "session.snapshot", json!({}), timeout)?;
    Ok(res.get("snapshot").cloned().unwrap_or(res))
}

fn snapshot_panes(snap: &Value) -> Vec<Value> {
    snap.get("panes").and_then(Value::as_array).cloned().unwrap_or_default()
}

#[derive(Clone)]
struct Session {
    name: String,
    socket_path: String,
    running: bool,
}

// ---- 映射 ----

const SHELLS: [&str; 11] = ["bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh", "nu", "login", "-bash", "-zsh"];
const REPORT_FALLBACK: [&str; 3] = ["agy", "antigravity", "antigravity-cli"];

#[derive(Clone, PartialEq, Debug)]
struct Report {
    agent: Option<String>,
    state: String,
    message: Option<String>,
}

impl Report {
    fn none() -> Report {
        Report { agent: None, state: "unknown".into(), message: None }
    }
}

fn dict_field<'a>(terminal: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    terminal.get(key).and_then(Value::as_object)
}

fn agent_name(terminal: &Value, aliases: &HashMap<String, String>) -> Option<String> {
    let status = dict_field(terminal, "status");
    let fg = dict_field(terminal, "foreground");
    let name = first_truthy(&[status.and_then(|s| s.get("app")), fg.and_then(|f| f.get("name")), terminal.get("agent")])?;
    let name = py_str(name);
    if SHELLS.contains(&name.as_str()) {
        return None;
    }
    Some(aliases.get(&name).cloned().unwrap_or(name))
}

fn map_terminal(terminal: &Value, aliases: &HashMap<String, String>) -> Report {
    if terminal.get("state").and_then(Value::as_str) != Some("live") {
        return Report::none();
    }
    let Some(agent) = agent_name(terminal, aliases) else { return Report::none() };
    let empty = Map::new();
    let status = dict_field(terminal, "status").unwrap_or(&empty);
    let raw = status.get("state").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let state = match raw.as_str() {
        "error" => "blocked",
        "idle" | "done" => "idle",
        "working" => "working",
        "blocked" => "blocked",
        _ => "unknown",
    };
    let alpha = agent.chars().next().is_some_and(char::is_alphabetic);
    let report_as = if REPORT_FALLBACK.contains(&agent.as_str()) || !alpha { "hc".to_string() } else { agent };
    let message = first_truthy(&[status.get("msg"), status.get("message")]).map(py_str);
    Report { agent: Some(head(&report_as, 32)), state: state.into(), message }
}

fn label_text(labels: &Map<String, Value>, key: &str) -> String {
    labels.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default()
}

/// 让 whip.transcript.* 跟随 hf.session 需要写入的标签。
fn transcript_label_changes(terminal: &Value) -> Vec<(&'static str, String)> {
    let empty = Map::new();
    let labels = dict_field(terminal, "labels").unwrap_or(&empty);
    let agent = labels.get("hf.agent");
    if terminal.get("state").and_then(Value::as_str) != Some("live") || !agent.is_some_and(truthy) {
        return vec![];
    }
    let agent = py_str(agent.unwrap());
    let session = label_text(labels, "hf.session");
    let want = crate::hook::transcript_labels(&agent, Some(&session).filter(|s| !s.is_empty()).map(String::as_str));
    want.into_iter().filter(|(k, v)| label_text(labels, k) != *v).collect()
}

fn is_idle_shell(terminal: &Value) -> bool {
    let fg = dict_field(terminal, "foreground");
    let name = first_truthy(&[fg.and_then(|f| f.get("name")), terminal.get("agent")]);
    terminal.get("state").and_then(Value::as_str) == Some("live") && name.is_none_or(|n| SHELLS.contains(&py_str(n).as_str()))
}

// ---- TUI 命名 ----

const MAX_LEN: i64 = 40;

fn git_root(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut p = pyos::pure_path(path);
    while !p.is_empty() && p != "/" {
        if Path::new(&p).join(".git").exists() {
            return Some(p);
        }
        let parent = pyos::pure_path(&pyos::dirname(&p));
        let parent = if parent.is_empty() { ".".to_string() } else { parent };
        if parent == p {
            return None;
        }
        p = parent;
    }
    None
}

fn repo_label(cwd: &str, aliases: &[(String, String)]) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    let root = git_root(cwd).unwrap_or_else(|| cwd.to_string());
    let name = pyos::path_name(&root);
    for key in [root.clone(), pyos::realpath(&root), name.clone()] {
        if let Some((_, v)) = aliases.iter().find(|(k, _)| *k == key) {
            return Some(v.clone());
        }
    }
    Some(name).filter(|n| !n.is_empty())
}

/// int(value)：整数、布尔、浮点（截断）与十进制文本。
fn py_int(value: &Value) -> Result<i64, String> {
    match value {
        Value::Bool(b) => Ok(*b as i64),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)).ok_or_else(|| format!("int() 无法转换 {n}")),
        Value::String(s) => s.trim().replace('_', "").parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: {}", py_repr(value))),
        other => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", type_name(other))),
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// 命名同步的失败：Herdr 不可用（只记调试日志）或其他异常（交给上层记录）。
enum NameError {
    Herdr(#[allow(dead_code)] HerdrError),
    Other(String),
}

impl From<HerdrError> for NameError {
    fn from(e: HerdrError) -> Self {
        NameError::Herdr(e)
    }
}

struct Namer {
    enabled: bool,
    limit: i64,
    aliases: Vec<(String, String)>,
    state_path: PathBuf,
    state: Map<String, Value>,
}

impl Namer {
    fn new(raw: &Map<String, Value>) -> Result<Namer, String> {
        let empty = Map::new();
        let cfg = match raw.get("naming") {
            Some(v) if truthy(v) => v.as_object().ok_or("'naming' 不是表")?,
            _ => &empty,
        };
        let enabled = cfg.get("enabled").is_none_or(truthy);
        let limit = match cfg.get("max") {
            Some(v) => py_int(v)?,
            None => MAX_LEN,
        };
        let aliases = match cfg.get("aliases") {
            Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), py_str(v))).collect(),
            Some(v) if truthy(v) => return Err("'aliases' 不是表".into()),
            _ => vec![],
        };
        let state_path = paths::state_dir().join("naming.json");
        let mut state = match std::fs::read(&state_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(Value::Object(m)) => m,
            Some(_) => return Err("naming.json 不是对象".into()),
            None => Map::new(),
        };
        for (key, default) in [("tabs", json!({})), ("pinned", json!([])), ("tokens", json!({}))] {
            if !state.contains_key(key) {
                state.insert(key.into(), default);
            }
        }
        Ok(Namer { enabled, limit, aliases, state_path, state })
    }

    fn save(&self) {
        let _ = atomic_json(&self.state_path, &Value::Object(self.state.clone()));
    }

    fn pane_facts(&self, pane: &Value, terminal: Option<&Value>) -> (Option<String>, String) {
        let agent = pane.get("agent").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        if let Some(t) = terminal {
            let fg = t.get("foreground").filter(|v| truthy(v));
            let cwd = first_truthy(&[fg.and_then(|f| f.get("cwd")), t.get("cwd")]).map(py_str).unwrap_or_default();
            let title = t.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            return (work_scan::topic_of(&title, &agent, &cwd), cwd);
        }
        let cwd = first_truthy(&[pane.get("foreground_cwd"), pane.get("cwd")]).map(py_str).unwrap_or_default();
        let title = pane.get("terminal_title_stripped").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        (work_scan::topic_of(&title, &agent, &cwd), cwd)
    }

    /// terminal_of：窗格 ID → 绑定的 hc 终端。返回状态是否有变化。
    fn sync_session(&mut self, name: &str, session: &Session, terminal_of: &HashMap<String, Value>) -> Result<bool, NameError> {
        // 中途出错时 tabs 与 tokens 已做的修改仍写回；pinned 只在成功时写回。
        let mut tabs = self.state.get("tabs").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut tokens = self.state.get("tokens").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut pinned: Vec<String> = self.state.get("pinned").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        let result = self.sync_inner(name, session, terminal_of, &mut tabs, &mut tokens, &mut pinned);
        self.state.insert("tabs".into(), Value::Object(tabs));
        self.state.insert("tokens".into(), Value::Object(tokens));
        if result.is_ok() {
            pinned.sort();
            pinned.dedup();
            self.state.insert("pinned".into(), json!(pinned));
        }
        result
    }

    fn sync_inner(&self, name: &str, session: &Session, terminal_of: &HashMap<String, Value>, tabs: &mut Map<String, Value>, tokens: &mut Map<String, Value>, pinned: &mut Vec<String>) -> Result<bool, NameError> {
        let socket = &session.socket_path;
        let snap = snapshot(socket, 5.0)?;
        let agents: Vec<Value> = snapshot_panes(&snap).into_iter().filter(|p| p.get("agent").is_some_and(truthy)).collect();
        let pane_key = |p: &Value| -> Result<String, NameError> { p.get("pane_id").map(py_str).ok_or_else(|| NameError::Other("KeyError: 'pane_id'".into())) };
        let mut facts: HashMap<String, (Option<String>, String)> = HashMap::new();
        for p in &agents {
            let id = pane_key(p)?;
            let fact = self.pane_facts(p, terminal_of.get(&id));
            facts.insert(id, fact);
        }
        let mut changed = false;
        let mut names: HashMap<String, Value> = HashMap::new();
        let snap_tabs = snap.get("tabs").and_then(Value::as_array).cloned().unwrap_or_default();
        for tab in &snap_tabs {
            let tab_id_value = tab.get("tab_id").ok_or_else(|| NameError::Other("KeyError: 'tab_id'".into()))?;
            let tab_id = py_str(tab_id_value);
            let current = tab.get("label").filter(|v| truthy(v)).cloned().unwrap_or(json!(""));
            let key = format!("{name}|{tab_id}");
            names.insert(tab_id.clone(), current.clone());
            let mut entry = tabs.get(&key).cloned();
            if let Some(e) = &entry {
                if Some(&current) != e.get("set") {
                    if !pinned.contains(&key) {
                        pinned.push(key.clone());
                    }
                    tabs.shift_remove(&key);
                    entry = None;
                    changed = true;
                }
            }
            if pinned.contains(&key) {
                continue;
            }
            let mut inside: Vec<&Value> = agents.iter().filter(|p| p.get("tab_id") == Some(tab_id_value)).collect();
            inside.sort_by_key(|p| !p.get("focused").is_some_and(truthy));
            let topic = if self.enabled {
                inside.iter().find_map(|p| facts.get(&p.get("pane_id").map(py_str).unwrap_or_default()).and_then(|f| f.0.clone()).filter(|t| !t.is_empty()))
            } else {
                None
            };
            let want = if let Some(topic) = topic {
                json!(head(&crate::out::clean_line(&topic), self.limit))
            } else if let Some(e) = entry.as_ref().filter(|_| inside.is_empty() || !self.enabled) {
                e.get("original").cloned().unwrap_or(Value::Null)
            } else {
                continue;
            };
            let is_original = |e: &Option<Value>| e.as_ref().is_some_and(|e| e.get("original") == Some(&want));
            if want == current {
                if is_original(&entry) {
                    tabs.shift_remove(&key);
                    changed = true;
                }
                continue;
            }
            match herdr_call(socket, "tab.rename", json!({"tab_id": tab_id_value, "label": want}), 5.0) {
                Ok(_) => {}
                Err(HerdrError::Api { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
            names.insert(tab_id.clone(), want.clone());
            if is_original(&entry) {
                tabs.shift_remove(&key);
            } else {
                let original = entry.as_ref().and_then(|e| e.get("original").cloned()).unwrap_or(current.clone());
                tabs.insert(key.clone(), json!({"set": want, "original": original}));
            }
            changed = true;
        }
        // 侧栏令牌
        let tab_key = |p: &Value| p.get("tab_id").cloned().unwrap_or(Value::Null);
        let mut alive: HashSet<String> = HashSet::new();
        for pane in &agents {
            let pane_id = pane_key(pane)?;
            let (topic, cwd) = facts.get(&pane_id).cloned().unwrap_or((None, String::new()));
            let tab = tab_key(pane);
            let per_tab = agents.iter().filter(|p| tab_key(p) == tab).count();
            let tab_name = names.get(&py_str(&tab)).cloned().unwrap_or(json!(""));
            let title = if self.enabled {
                let source = match &topic {
                    Some(t) if per_tab > 1 && !t.is_empty() => t.clone(),
                    _ => py_str(&tab_name),
                };
                Some(head(&source, self.limit)).filter(|t| !t.is_empty())
            } else {
                None
            };
            let repo = if self.enabled { repo_label(&cwd, &self.aliases) } else { None };
            let terminal_id = pane.get("terminal_id").map(py_str).unwrap_or_default();
            let tkey = format!("{name}|{pane_id}|{terminal_id}");
            alive.insert(tkey.clone());
            let want = json!({"hf_title": title, "hf_repo": repo.filter(|r| !r.is_empty())});
            if tokens.get(&tkey) == Some(&want) {
                continue;
            }
            let params = json!({"pane_id": pane.get("pane_id"), "source": SOURCE, "tokens": want});
            match herdr_call(socket, "pane.report_metadata", params, 5.0) {
                Ok(_) => {
                    tokens.insert(tkey, want);
                    changed = true;
                }
                Err(HerdrError::Api { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let prefix = format!("{name}|");
        let stale: Vec<String> = tokens.keys().filter(|k| k.starts_with(&prefix) && !alive.contains(*k)).cloned().collect();
        for k in stale {
            tokens.shift_remove(&k);
            changed = true;
        }
        let live_tabs: HashSet<String> = snap_tabs.iter().map(|t| format!("{name}|{}", t.get("tab_id").map(py_str).unwrap_or_default())).collect();
        let mut gone: Vec<String> = tabs.keys().cloned().chain(pinned.iter().cloned()).filter(|k| k.starts_with(&prefix) && !live_tabs.contains(k)).collect();
        gone.dedup();
        for k in gone {
            tabs.shift_remove(&k);
            pinned.retain(|p| *p != k);
            changed = true;
        }
        Ok(changed)
    }
}

// ---- herdr-app 命名 ----

fn app_layout(exe: &str) -> Option<Vec<(String, String)>> {
    let out = hc::run(&[exe.to_string(), "ls".into()], Duration::from_secs(10), None).filter(|o| o.status.success())?;
    let data: Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut names = Vec::new();
    for space in data.get("spaces").and_then(Value::as_array).into_iter().flatten() {
        names.push((space.get("id").map(py_str).unwrap_or_default(), space.get("name").filter(|v| truthy(v)).map(py_str).unwrap_or_default()));
        for tab in space.get("tabs").and_then(Value::as_array).into_iter().flatten() {
            names.push((tab.get("id").map(py_str).unwrap_or_default(), tab.get("name").filter(|v| truthy(v)).map(py_str).unwrap_or_default()));
        }
    }
    Some(names)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_numeric())
}

// ---- 守护进程 ----

#[derive(Clone)]
struct Cfg {
    raw: Map<String, Value>,
    aliases: HashMap<String, String>,
    legacy_mirror: String,
}

fn load_cfg() -> Result<Cfg, String> {
    let fleet = config::load_fleet()?;
    let mut aliases = HashMap::new();
    for agent in &fleet.agents {
        for ep in agent.all_entrypoints() {
            aliases.entry(ep).or_insert_with(|| agent.name.clone());
        }
    }
    let legacy_mirror = match fleet.raw.get("mirror") {
        Some(Value::Object(m)) => m.get("session").map(py_str).unwrap_or_else(|| "fleet".into()),
        _ => "fleet".into(),
    };
    Ok(Cfg { raw: fleet.raw.clone(), aliases, legacy_mirror })
}

type Bound = (String, String);

struct Wake {
    flag: Mutex<bool>,
    cond: Condvar,
}

impl Wake {
    fn set(&self) {
        *lock(&self.flag) = true;
        self.cond.notify_all();
    }

    fn wait(&self) {
        let mut flag = lock(&self.flag);
        while !*flag {
            flag = self.cond.wait(flag).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn clear(&self) {
        *lock(&self.flag) = false;
    }
}

/// 正在运行的 `hc events` 子进程，SIGTERM 时结束它。
static EVENTS_PID: AtomicI32 = AtomicI32::new(0);
/// 是否启动过事件流。
static EVENTS_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Daemon {
    node: String,
    prefix: String,
    cfg: Mutex<Cfg>,
    terminals: Mutex<Map<String, Value>>,
    reported: Mutex<HashMap<Bound, Report>>,
    sessions: Mutex<Vec<Session>>,
    session_threads: Mutex<HashMap<String, JoinHandle<()>>>,
    pending: Mutex<Vec<String>>,
    wake: Wake,
    core_pid: Mutex<Option<Value>>,
    orphan_seen: Mutex<Vec<(Bound, f64)>>,
    signals: Mutex<crate::mirror::Signals>,
    mirroring: std::sync::atomic::AtomicBool,
    last_orphan_check: Mutex<f64>,
}

fn add_pending(pending: &mut Vec<String>, address: String) {
    if !pending.contains(&address) {
        pending.push(address);
    }
}

fn machine_of(address: &str) -> &str {
    address.split_once('/').map(|(m, _)| m).unwrap_or("")
}

fn core_pid() -> Option<Value> {
    let data = hc::call(&["server", "status"], Duration::from_secs(5)).ok()?;
    data.get("pid").cloned().filter(|v| !v.is_null())
}

/// 失败或没有输出时为 None。
fn hc_get(address: &str, timeout: u64) -> Option<Value> {
    hc::call(&["get", address], Duration::from_secs(timeout)).ok().filter(|v| !v.is_null())
}

fn report_seq() -> u64 {
    crate::work::now_nanos() / 1000
}

impl Daemon {
    fn new(node: String, cfg: Cfg) -> Daemon {
        Daemon {
            prefix: format!("hf.pane.{node}."),
            node,
            cfg: Mutex::new(cfg),
            terminals: Mutex::new(Map::new()),
            reported: Mutex::new(HashMap::new()),
            sessions: Mutex::new(Vec::new()),
            session_threads: Mutex::new(HashMap::new()),
            pending: Mutex::new(Vec::new()),
            wake: Wake { flag: Mutex::new(false), cond: Condvar::new() },
            core_pid: Mutex::new(None),
            orphan_seen: Mutex::new(Vec::new()),
            signals: Mutex::default(),
            mirroring: std::sync::atomic::AtomicBool::new(false),
            last_orphan_check: Mutex::new(0.0),
        }
    }

    fn cfg(&self) -> Cfg {
        lock(&self.cfg).clone()
    }

    fn session(&self, name: &str) -> Option<Session> {
        lock(&self.sessions).iter().find(|s| s.name == name).cloned()
    }

    fn terminals(&self) -> Vec<Value> {
        lock(&self.terminals).values().cloned().collect()
    }

    // ---- hc 侧 ----

    fn watch_hc(self: &Arc<Self>) {
        loop {
            *lock(&self.core_pid) = core_pid();
            if let Err(e) = self.read_events() {
                exception("hc events 中断", &e);
            }
            sleep(3.0);
        }
    }

    fn read_events(self: &Arc<Self>) -> Result<(), String> {
        let exe = hc::find_tool("hc").ok_or("hf.hc.HcError: 找不到 hc，请先安装 herdr-core")?;
        let mut child = Command::new(exe).args(["events", "--json"]).stdout(Stdio::piped()).spawn().map_err(|e| util::os_error(&e, None))?;
        EVENTS_PID.store(child.id() as i32, Ordering::SeqCst);
        EVENTS_STARTED.store(true, Ordering::SeqCst);
        let result = self.consume_events(&mut child);
        // 发 SIGTERM，后台回收。
        EVENTS_PID.store(0, Ordering::SeqCst);
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        thread::spawn(move || {
            let _ = child.wait();
        });
        result
    }

    fn consume_events(self: &Arc<Self>, child: &mut Child) -> Result<(), String> {
        let stdout = child.stdout.take().ok_or("没有 hc events 输出")?;
        let mut reader = BufReader::new(stdout);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            if reader.read_until(b'\n', &mut raw).map_err(|e| util::os_error(&e, None))? == 0 {
                return Ok(());
            }
            let line = String::from_utf8(raw.clone()).map_err(|_| "UnicodeDecodeError: 'utf-8' codec can't decode hc events 输出".to_string())?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => {
                    warning(&format!("无法解析 hc 事件：{}", head(line, 200)));
                    continue;
                }
            };
            let Some(map) = event.as_object() else {
                return Err(format!("AttributeError: '{}' object has no attribute 'get'", type_name(&event)));
            };
            if event["params"]["type"] == "doc" && event["params"]["data"]["name"] == "herdr-app" {
                lock(&self.signals).app();
            }
            if let Some(list) = map.get("terminals") {
                let mut terminals = Map::new();
                for t in list.as_array().into_iter().flatten() {
                    if t.get("state").and_then(Value::as_str) == Some("live") {
                        let address = t.get("address").map(py_str).ok_or("KeyError: 'address'")?;
                        terminals.insert(address, t.clone());
                    }
                }
                let keys: Vec<String> = terminals.keys().cloned().collect();
                *lock(&self.terminals) = terminals;
                let mut pending = lock(&self.pending);
                for k in keys {
                    add_pending(&mut pending, k);
                }
            } else {
                let empty = Map::new();
                let params = table(map.get("params").filter(|v| truthy(v)), &empty);
                let data = table(params.get("data").filter(|v| truthy(v)), &empty);
                if let Some(address) = first_truthy(&[params.get("terminal"), data.get("address")]) {
                    add_pending(&mut lock(&self.pending), py_str(address));
                }
            }
            self.wake.set();
        }
    }

    /// 合并短时间内的多次事件，再逐个 hc get 获取完整状态。
    fn refresh_loop(self: &Arc<Self>) {
        loop {
            self.wake.wait();
            sleep(0.3);
            self.wake.clear();
            let batch = std::mem::take(&mut *lock(&self.pending));
            // 并发读取（最多 8 个）：某台机器网络慢时不拖住其他机器；读取失败时保留旧状态。
            let mut results: Vec<(String, Option<Value>)> = Vec::new();
            for chunk in batch.chunks(8) {
                let handles: Vec<_> = chunk.iter().map(|a| {
                    let a = a.clone();
                    thread::spawn(move || {
                        let info = hc_get(&a, 8);
                        (a, info)
                    })
                }).collect();
                results.extend(handles.into_iter().filter_map(|h| h.join().ok()));
            }
            for (address, info) in results {
                let Some(info) = info else {
                    let mut terminals = lock(&self.terminals);
                    if terminals.contains_key(&address) && !machine_of(&address).is_empty() {
                        continue;
                    }
                    terminals.shift_remove(&address);
                    continue;
                };
                {
                    let mut terminals = lock(&self.terminals);
                    if info.get("state").and_then(Value::as_str) != Some("live") {
                        terminals.shift_remove(&address);
                    } else {
                        terminals.insert(address.clone(), info.clone());
                    }
                }
                self.sync_terminal(&info, false);
                self.sync_transcript_labels(&info);
            }
        }
    }

    fn sync_names(&self) -> Result<(), String> {
        let cfg = self.cfg();
        let mut namer = Namer::new(&cfg.raw)?;
        let terminals = self.terminals();
        let mut changed = false;
        let sessions: Vec<Session> = lock(&self.sessions).clone();
        for session in sessions.iter().filter(|s| s.running) {
            let mut terminal_of = HashMap::new();
            for t in &terminals {
                for (s, pane) in self.bindings(t) {
                    if s == session.name {
                        terminal_of.insert(pane, t.clone());
                    }
                }
            }
            match namer.sync_session(&session.name, session, &terminal_of) {
                Ok(c) => changed |= c,
                Err(NameError::Herdr(e)) => debug(&format!("命名同步 {} 失败：{e}", session.name)),
                Err(NameError::Other(e)) => return Err(e),
            }
        }
        if changed {
            namer.save();
        }
        Ok(())
    }

    /// hc core 重启后旧的事件连接可能挂住不退出，pid 变化时结束它，让 watch_hc 重连。
    fn check_core(&self) {
        let pid = core_pid();
        let previous = lock(&self.core_pid).clone();
        if let (Some(pid), Some(previous)) = (pid.filter(truthy), previous.filter(truthy)) {
            if pid != previous && EVENTS_STARTED.load(Ordering::SeqCst) {
                info(&format!("hc core 已重启（{} → {}），重建事件流", py_str(&previous), py_str(&pid)));
                let proc = EVENTS_PID.load(Ordering::SeqCst);
                if proc > 0 {
                    unsafe {
                        libc::kill(proc, libc::SIGKILL);
                    }
                }
            }
        }
    }

    /// 兜底：定期用 hc ls 核对，补上漏掉的事件（新增或消失的终端）。
    fn resync(&self) -> Result<(), String> {
        let data = match hc::call(&["ls"], Duration::from_secs(20)) {
            Ok(d) => d,
            Err(e) => {
                debug(&format!("hc ls 失败：{e}"));
                return Ok(());
            }
        };
        let map = data.as_object().ok_or_else(|| format!("AttributeError: '{}' object has no attribute 'get'", type_name(&data)))?;
        let mut listed: Vec<String> = Vec::new();
        for t in map.get("terminals").and_then(Value::as_array).into_iter().flatten() {
            listed.push(t.get("address").map(py_str).ok_or("KeyError: 'address'")?);
        }
        let changed = {
            let mut terminals = lock(&self.terminals);
            let gone: Vec<String> = terminals.keys().filter(|k| !listed.contains(k)).cloned().collect();
            for k in gone {
                terminals.shift_remove(&k);
            }
            let changed: Vec<String> = listed.iter().filter(|a| !terminals.contains_key(*a)).cloned().collect();
            let mut pending = lock(&self.pending);
            for a in &changed {
                add_pending(&mut pending, a.clone());
            }
            !changed.is_empty()
        };
        if changed {
            self.wake.set();
        }
        Ok(())
    }

    /// 该终端在本控制端各 Herdr 会话中绑定的窗格：[(会话, 窗格)]。
    fn bindings(&self, terminal: &Value) -> Vec<Bound> {
        let mut out = Vec::new();
        if let Some(labels) = terminal.get("labels").and_then(Value::as_object) {
            for (key, pane) in labels {
                if let Some(session) = key.strip_prefix(&self.prefix) {
                    if truthy(pane) {
                        out.push((session.to_string(), py_str(pane)));
                    }
                }
            }
        }
        out
    }

    fn sync_terminal(&self, terminal: &Value, force: bool) {
        for bound in self.bindings(terminal) {
            self.report(terminal, &bound, force);
        }
    }

    fn report(&self, terminal: &Value, bound: &Bound, force: bool) {
        let Some(session) = self.session(&bound.0).filter(|s| s.running) else { return };
        let cfg = self.cfg();
        let report = map_terminal(terminal, &cfg.aliases);
        let previous = lock(&self.reported).get(bound).cloned();
        if previous.as_ref() == Some(&report) && !force {
            return;
        }
        let socket = session.socket_path.as_str();
        let pane = bound.1.as_str();
        let result = (|| -> Result<(), HerdrError> {
            if previous.is_none() || force {
                self.release_official_session(socket, bound)?;
            }
            match &report.agent {
                None => {
                    if let Some(old) = previous.as_ref().and_then(|p| p.agent.clone()).filter(|a| !a.is_empty()) {
                        herdr_call(socket, "pane.release_agent", json!({"pane_id": pane, "source": SOURCE, "agent": old, "seq": report_seq()}), 5.0)?;
                    }
                }
                Some(agent) => {
                    let params = json!({"pane_id": pane, "source": SOURCE, "agent": agent, "state": report.state, "message": crate::out::clean_value(json!(report.message)), "seq": report_seq()});
                    herdr_call(socket, "pane.report_agent", params, 5.0)?;
                    // 同一终端可能同时显示在多个会话里，旧镜像会话不发通知，避免重复提醒。
                    let newly = previous.as_ref().is_none_or(|p| p.state != "blocked");
                    if report.state == "blocked" && newly && bound.0 != cfg.legacy_mirror {
                        let title = terminal.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                        let address = terminal.get("address").map(py_str).unwrap_or_default();
                        let body = crate::out::clean_line(format!("{address} {title}").trim()).chars().take(300).collect::<String>();
                        herdr_call(socket, "notification.show", json!({"title": format!("{agent} 需要处理"), "body": body, "sound": "request"}), 5.0)?;
                    }
                }
            }
            lock(&self.reported).insert(bound.clone(), report.clone());
            Ok(())
        })();
        match result {
            Err(HerdrError::Api { code, .. }) if code == "pane_not_found" => {
                lock(&self.reported).remove(bound);
            }
            Err(e @ HerdrError::Api { .. }) => {
                let address = terminal.get("address").map(py_str).unwrap_or_default();
                warning(&format!("上报 {address} 到 ({}, {}) 失败：{e}", py_repr(&json!(bound.0)), py_repr(&json!(bound.1))));
            }
            Err(e) => debug(&format!("Herdr 会话 {} 不可用：{e}", bound.0)),
            Ok(()) => {}
        }
    }

    /// 清掉旧版 hb 以官方来源 herdr:<agent> 代报的会话，让 hb 的状态上报重新生效。
    fn release_official_session(&self, socket: &str, bound: &Bound) -> Result<(), HerdrError> {
        let official = || -> Result<Map<String, Value>, HerdrError> {
            let res = herdr_call(socket, "pane.get", json!({"pane_id": bound.1}), 5.0)?;
            let empty = Map::new();
            let pane = table(res.get("pane").filter(|v| truthy(v)), &empty);
            let session = table(pane.get("agent_session").filter(|v| truthy(v)), &empty);
            let source = session.get("source").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            Ok(if source.starts_with("herdr:") { session.clone() } else { Map::new() })
        };
        let attempt = (|| -> Result<(), HerdrError> {
            let session = official()?;
            if session.is_empty() {
                return Ok(());
            }
            herdr_call(socket, "pane.clear_agent_authority", json!({"pane_id": bound.1, "seq": report_seq()}), 5.0)?;
            let source = session.get("source").cloned().unwrap_or(Value::Null);
            if !official()?.is_empty() {
                let agent = session.get("agent").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                herdr_call(socket, "pane.release_agent", json!({"pane_id": bound.1, "source": source, "agent": agent, "seq": report_seq()}), 5.0)?;
            }
            info(&format!("已清除窗格 {}:{} 的 {} 会话归属，恢复 hb 状态上报", bound.0, bound.1, py_str(&source)));
            Ok(())
        })();
        match attempt {
            Err(e @ HerdrError::Api { .. }) => {
                debug(&format!("检查窗格 ({}, {}) 的会话归属失败：{e}", py_repr(&json!(bound.0)), py_repr(&json!(bound.1))));
                Ok(())
            }
            Ok(()) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn sync_transcript_labels(&self, terminal: &Value) {
        let changes = transcript_label_changes(terminal);
        if changes.is_empty() {
            return;
        }
        let address = terminal.get("address").map(py_str).unwrap_or_default();
        if let Err(e) = hc::label(&address, &changes) {
            debug(&format!("同步 {address} 的转录标签失败：{e}"));
        }
    }

    // ---- Herdr 侧 ----

    fn discover_sessions(self: &Arc<Self>) -> Result<(), String> {
        let found = sessions::herdr_sessions().map_err(|e| format!("KeyError: {e}"))?;
        if !found.is_empty() {
            let names: HashSet<String> = found.iter().map(|s| s.name.clone()).collect();
            lock(&self.sessions).retain(|x| names.contains(&x.name));
        }
        for s in found {
            let session = Session { name: s.name, socket_path: s.socket_path, running: s.running };
            {
                let mut list = lock(&self.sessions);
                match list.iter_mut().find(|x| x.name == session.name) {
                    Some(x) => *x = session.clone(),
                    None => list.push(session.clone()),
                }
            }
            let mut threads = lock(&self.session_threads);
            let alive = threads.get(&session.name).is_some_and(|h| !h.is_finished());
            if session.running && !alive {
                let me = Arc::clone(self);
                let name = session.name.clone();
                let handle = thread::Builder::new().name(format!("herdr-{name}")).spawn(move || me.watch_session(session)).map_err(|e| e.to_string())?;
                threads.insert(name, handle);
            }
        }
        Ok(())
    }

    fn watch_session(self: Arc<Self>, session: Session) {
        if let Err(e) = self.watch_session_inner(&session) {
            info(&format!("Herdr 会话 {} 断开：{e}", session.name));
        }
    }

    fn watch_session_inner(&self, session: &Session) -> Result<(), HerdrError> {
        // 连接（或 Herdr 重启后重连）时，重新上报该会话的全部绑定终端。
        let terminals = self.terminals();
        lock(&self.reported).retain(|k, _| k.0 != session.name);
        for t in &terminals {
            for bound in self.bindings(t) {
                if bound.0 == session.name {
                    self.report(t, &bound, true);
                }
            }
        }
        info(&format!("已订阅 Herdr 会话 {}", session.name));
        let mut stream = UnixStream::connect(&session.socket_path).map_err(os_err)?;
        let extended = crate::mirror::board(None).is_ok();
        let mut events = vec!["pane.closed", "tab.closed", "workspace.closed"];
        if extended {
            events.extend([
                "pane.created",
                "pane.moved",
                "pane.exited",
                "tab.created",
                "tab.renamed",
                "tab.moved",
                "workspace.created",
                "workspace.renamed",
                "workspace.moved",
                "layout.updated",
            ]);
        }
        let mut members = HashMap::new();
        let subs = json!({"subscriptions": events.iter().map(|k|json!({"type":k})).collect::<Vec<_>>()});
        stream.write_all(request("events.subscribe", subs).as_bytes()).map_err(os_err)?;
        let mut reader = BufReader::new(stream);
        let mut first = true;
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).map_err(os_err)? == 0 {
                return Ok(());
            }
            if first {
                first = false;
                decode(line.strip_suffix(b"\n").unwrap_or(&line))?; // 订阅确认；出错时抛出
                if extended {
                    for p in snapshot_panes(&snapshot(&session.socket_path, 3.)?) {
                        if let Some(id) = p["pane_id"].as_str() {
                            members.insert(id.to_owned(), p);
                        }
                    }
                }
                continue;
            }
            let Ok(event) = serde_json::from_slice::<Value>(&line) else { continue };
            debug(&format!("Herdr 事件：{}", py_repr(&event)));
            let kind = event["event"].as_str().or_else(|| event["data"]["type"].as_str()).unwrap_or("").replace('.', "_");
            let data = &event["data"];
            lock(&self.signals).tui(&session.name);
            match kind.as_str() {
                "pane_created" | "pane_moved" => {
                    if let Some(old) = data["previous_pane_id"].as_str() {
                        members.remove(old);
                    }
                    if let Some(id) = data["pane"]["pane_id"].as_str() {
                        members.insert(id.to_owned(), data["pane"].clone());
                    }
                }
                "pane_exited" => {
                    if let Some(id) = data["pane_id"].as_str() {
                        members.remove(id);
                    }
                }
                "pane_closed" | "tab_closed" | "workspace_closed" => {
                    let field = match kind.as_str() {
                        "pane_closed" => "pane_id",
                        "tab_closed" => "tab_id",
                        _ => "workspace_id",
                    };
                    let Some(id) = data[field].as_str().filter(|s| !s.is_empty()) else { continue };
                    let mut gone: Vec<_> = members.iter().filter(|(_, p)| p[field] == id).map(|(k, _)| k.clone()).collect();
                    if !extended && field == "pane_id" {
                        gone = vec![id.to_owned()];
                    }
                    for pane in gone {
                        let old = members.remove(&pane);
                        if extended {
                            let Ok(snap) = snapshot(&session.socket_path, 2.) else { continue };
                            let Some(stable) = old.as_ref().and_then(|v| v["terminal_id"].as_str()) else { continue };
                            if !snap["panes"].as_array().is_some_and(|ps| ps.iter().all(|p| p["pane_id"] != pane && p["terminal_id"] != stable)) {
                                continue;
                            }
                        }
                        self.on_pane_closed(&session.name, &pane, extended, old.as_ref().and_then(|v| v["terminal_id"].as_str()));
                    }
                }
                _ => {}
            }
        }
    }

    /// 只有明确关闭事件才允许结束镜像终端，缺失快照仅供非镜像旧终端回收。
    fn on_pane_closed(&self, session: &str, pane: &str, confirmed: bool, stable: Option<&str>) {
        lock(&self.reported).remove(&(session.to_string(), pane.to_string()));
        let key = format!("{}{session}", self.prefix);
        let filter = format!("{key}={pane}");
        let data = match hc::call(&["ls", "--label", &filter], Duration::from_secs(20)) {
            Ok(d) => d,
            Err(e) => {
                warning(&format!("查找窗格 {session}:{pane} 的终端失败：{e}"));
                return;
            }
        };
        let legacy = self.cfg().legacy_mirror;
        if let Some([t]) = data["terminals"].as_array().map(Vec::as_slice) {
            let address = t.get("address").map(py_str).unwrap_or_default();
            let Some(info_value) = hc_get(&address, 20).filter(truthy) else { return };
            if info_value["labels"][&key] != pane {
                return;
            }
            let mirrored = info_value["labels"]["herdr.space"].is_string();
            let clear = [(key.as_str(), String::new())];
            if mirrored {
                use crate::mirror::Close;
                let Some(stable) = stable else { return };
                match crate::mirror::closing(&self.node, session, &address, &info_value, stable) {
                    Close::Keep => return,
                    Close::Unbind => {
                        if let Err(e) = hc::label(&address, &clear) {
                            warning(&format!("解除旧窗格 {session}:{pane} 绑定失败：{e}"));
                        }
                        return;
                    }
                    Close::End => {}
                }
            }
            let others: Vec<Bound> = self.bindings(&info_value).into_iter().filter(|b| !(b.0 == session && b.1 == pane) && b.0 != legacy).collect();
            let idle = is_idle_shell(&info_value);
            let result = (|| -> Result<(), String> {
                if session == legacy {
                    hc::label(&address, &clear)?;
                    info(&format!("旧镜像窗格 {pane} 已关闭，保留终端 {address}"));
                } else if !mirrored && !others.is_empty() {
                    hc::label(&address, &clear)?;
                    info(&format!("窗格 {session}:{pane} 已关闭，终端 {address} 仍显示在其他会话"));
                } else if idle || confirmed || self.pane_gone(session, pane) {
                    hc::label(&address, &clear)?;
                    hc::call(&["kill", &address], Duration::from_secs(20))?;
                    hc::call(&["rm", &address], Duration::from_secs(20))?;
                    info(&format!("窗格 {session}:{pane} 已关闭，结束{}终端 {address}", if idle { "空闲" } else { " agent " }));
                } else {
                    // 保留绑定：reap_orphans 会在窗格持续缺失后再按关闭处理。
                    info(&format!("窗格 {session}:{pane} 关闭事件无法核实（Herdr 可能正在退出），暂留终端 {address}"));
                }
                Ok(())
            })();
            if let Err(e) = result {
                warning(&format!("处理终端 {address} 失败：{e}"));
            }
        }
    }

    /// 会话仍在运行、快照里确实没有这个窗格时才算关闭。
    fn pane_gone(&self, session: &str, pane: &str) -> bool {
        let Some(sess) = self.session(session).filter(|s| s.running) else { return false };
        match snapshot(&sess.socket_path, 5.0) {
            Ok(snap) => !snapshot_panes(&snap).iter().any(|p| p.get("pane_id").map(py_str).as_deref() == Some(pane)),
            Err(e) => {
                debug(&format!("核对会话 {session} 的窗格失败：{e}"));
                false
            }
        }
    }

    /// 仅回收旧版未接入 App 的孤立终端，镜像和待关联终端不能根据缺失快照回收。
    fn reap_orphans(&self) {
        let now = now();
        let mut panes: HashMap<String, HashSet<String>> = HashMap::new();
        let sessions: Vec<Session> = lock(&self.sessions).clone();
        let known: HashSet<String> = sessions.iter().map(|s| s.name.clone()).collect();
        for s in sessions.iter().filter(|s| s.running) {
            match snapshot(&s.socket_path, 5.0) {
                Ok(snap) => {
                    panes.insert(s.name.clone(), snapshot_panes(&snap).iter().map(|p| p.get("pane_id").map(py_str).unwrap_or_else(|| "None".into())).collect());
                }
                Err(e) => debug(&format!("核对会话 {} 的窗格失败：{e}", s.name)),
            }
        }
        let terminals = self.terminals();
        let legacy = self.cfg().legacy_mirror;
        let mut missing: Vec<Bound> = Vec::new();
        for t in &terminals {
            if t["labels"]["herdr.space"].is_string() {
                continue;
            }
            for bound in self.bindings(t) {
                let gone_in_running = panes.get(&bound.0).is_some_and(|set| !set.contains(&bound.1));
                let deleted_session = !panes.is_empty() && !known.contains(&bound.0) && bound.0 != "default" && bound.0 != legacy;
                if (gone_in_running || deleted_session) && !missing.contains(&bound) {
                    missing.push(bound);
                }
            }
        }
        let due: Vec<Bound> = {
            let mut seen = lock(&self.orphan_seen);
            let next: Vec<(Bound, f64)> = missing.iter().map(|b| (b.clone(), seen.iter().find(|(k, _)| k == b).map(|(_, t)| *t).unwrap_or(now))).collect();
            *seen = next;
            seen.iter().filter(|(_, since)| now - since >= ORPHAN_GRACE_SECONDS).map(|(b, _)| b.clone()).collect()
        };
        for bound in due {
            info(&format!("窗格 {}:{} 已不存在（关闭事件可能丢失），按关闭处理", bound.0, bound.1));
            self.on_pane_closed(&bound.0, &bound.1, true, None);
            lock(&self.orphan_seen).retain(|(k, _)| *k != bound);
        }
    }

    /// herdr-app 里由 hb 建出的 space/tab 跟随 TUI 的命名（appnames.sync）。
    fn sync_app_names(&self) -> Result<(), String> {
        let Some(exe) = hc::find_tool("herdr-app") else { return Ok(()) };
        let exe = exe.to_string_lossy().into_owned();
        let want = self.app_desired();
        if want.is_empty() {
            return Ok(());
        }
        let Some(current) = app_layout(&exe) else { return Ok(()) };
        let record_path = paths::state_dir().join("app-names.json");
        let mut record = match std::fs::read(&record_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(Value::Object(m)) => m,
            Some(_) => return Err("app-names.json 不是对象".into()),
            None => Map::new(),
        };
        let mut changed = false;
        for (target, name) in want {
            let Some(now_name) = current.iter().rev().find(|(id, _)| *id == target).map(|(_, n)| n.clone()) else { continue };
            if now_name == name {
                continue;
            }
            if record.get(&target).is_some_and(|r| py_str(r) != now_name || !r.is_string()) {
                continue; // 用户在 herdr-app 里改过名
            }
            let command = if target.contains("/sphf") || target.starts_with("sphf") { "space.rename" } else { "tab.rename" };
            let argv: Vec<String> = [exe.as_str(), "do", command, "--id", &target, "--name", &name].iter().map(|s| s.to_string()).collect();
            let r = hc::run(&argv, Duration::from_secs(10), None);
            if r.as_ref().is_some_and(|o| o.status.success()) {
                record.insert(target.clone(), json!(name));
                changed = true;
                info(&format!("herdr-app：{command} {target} → {name}"));
            }
        }
        if changed {
            let _ = atomic_json(&record_path, &Value::Object(record));
        }
        Ok(())
    }

    fn app_desired(&self) -> Vec<(String, String)> {
        let mut snaps: HashMap<String, Option<Value>> = HashMap::new();
        let mut out: Vec<(String, String)> = Vec::new();
        let put = |out: &mut Vec<(String, String)>, k: String, v: String| match out.iter_mut().find(|(x, _)| *x == k) {
            Some(e) => e.1 = v,
            None => out.push((k, v)),
        };
        for t in self.terminals() {
            let empty = Map::new();
            let labels = table(t.get("labels").filter(|v| truthy(v)), &empty);
            let space = labels.get("herdr.space").map(py_str).unwrap_or_default();
            let tab = labels.get("herdr.tab").map(py_str).unwrap_or_default();
            if !space.starts_with("sphf") || !tab.starts_with("tbhf") {
                continue;
            }
            let address = t.get("address").map(py_str).unwrap_or_default();
            let prefix = if address.contains('/') { format!("{}/", machine_of(&address)) } else { String::new() };
            for (session_name, pane_id) in self.bindings(&t) {
                let Some(session) = self.session(&session_name).filter(|s| s.running) else { continue };
                let snap = snaps.entry(session_name.clone()).or_insert_with(|| snapshot(&session.socket_path, 3.0).ok()).clone();
                let Some(snap) = snap.filter(truthy) else { continue };
                let list = |key: &str| snap.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
                let Some(pane) = list("panes").into_iter().find(|p| p.get("pane_id").and_then(Value::as_str) == Some(pane_id.as_str())) else { continue };
                let ws = list("workspaces").into_iter().find(|w| w.get("workspace_id") == pane.get("workspace_id")).unwrap_or(json!({}));
                let tb = list("tabs").into_iter().find(|x| x.get("tab_id") == pane.get("tab_id")).unwrap_or(json!({}));
                let ws_label = ws.get("label").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                let space_name = if ws_label.is_empty() { session_name.clone() } else { format!("{session_name} · {ws_label}") };
                put(&mut out, format!("{prefix}{space}"), space_name);
                let tab_label = tb.get("label").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                if !tab_label.is_empty() && !is_digits(&tab_label) {
                    put(&mut out, format!("{prefix}{tab}"), tab_label);
                }
                break;
            }
        }
        out
    }

    // ---- 主循环 ----

    /// 每 10 秒：核对 hc 终端、同步 TUI 命名与 herdr-app 的 space/tab；每分钟核对失效的窗格绑定。
    fn sync_views(&self) -> Result<(), String> {
        self.check_core();
        self.resync()?;
        self.sync_names()?;
        let due = {
            let mut last = lock(&self.last_orphan_check);
            let due = now() - *last > ORPHAN_CHECK_SECONDS;
            if due {
                *last = now();
            }
            due
        };
        if due {
            self.reap_orphans();
        }
        let raw = self.cfg().raw;
        let link = match raw.get("app") {
            Some(v) if truthy(v) => v.as_object().ok_or("AttributeError: 'app' 不是表")?.get("link").is_none_or(truthy),
            _ => true,
        };
        if link && !self.mirroring.load(Ordering::Relaxed) {
            self.sync_app_names()?;
        }
        Ok(())
    }

    /// 非控制端：只把本机 hc 终端的 agent 状态上报到本机 Herdr 会话。
    fn run_bridge(self: &Arc<Self>) -> ! {
        let mut last_resync = now();
        let mut last_reload = now();
        loop {
            let result = (|| -> Result<(), String> {
                self.discover_sessions()?;
                if now() - last_resync > 10.0 {
                    last_resync = now();
                    self.sync_views()?;
                }
                if now() - last_reload > 3600.0 {
                    last_reload = now();
                    *lock(&self.cfg) = load_cfg()?;
                }
                Ok(())
            })();
            if let Err(e) = result {
                exception("后台任务失败", &e);
            }
            sleep(3.0);
        }
    }
}

impl Daemon {
    /// 控制端主循环（Daemon.run 的控制端分支）：消费线程之外，按间隔在后台线程里运行各定时任务。
    fn run_controller(self: &Arc<Self>) -> ! {
        use crate::{daemon_ctl as ctl, daemon_ticks as ticks};
        thread::Builder::new().name("mount_once".into()).spawn(ticks::mount_once_consume).ok();
        thread::Builder::new().name("distribute_once".into()).spawn(ticks::distribute_once_consume).ok();
        thread::Builder::new().name("configsync.consume".into()).spawn(ticks::configsync_consume).ok();
        let mut fleet = match config::load_fleet() {
            Ok(f) => Arc::new(f),
            Err(e) => {
                // 读取舰队配置失败时退出；load_cfg 已在之前成功，这里只是兜底。
                eprintln!("hb: {e}");
                unsafe { libc::_exit(1) }
            }
        };
        let (mut last_maintenance, mut last_clash, mut last_probe, mut last_patrol, mut last_monitor) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let mut last_quality = now(); // 先让第一轮探测积累健康记录，再重测质量
        let mut last_resync = now();
        let mut last_machines = now();
        let mut last_gateway = 0.0; // 启动时立即检查：局域网地址通常在开机或重连时变化
        let spawn = |name: &str, work: Box<dyn FnOnce() + Send>| {
            thread::Builder::new().name(name.into()).spawn(work).ok();
        };
        loop {
            let result = (|| -> Result<(), String> {
                self.discover_sessions()?;
                if now() - last_probe > 60.0 {
                    last_probe = now();
                    let f = Arc::clone(&fleet);
                    spawn("probe", Box::new(move || ctl::probe_routes(&f)));
                }
                if now() - last_quality > ctl::QUALITY_SECONDS {
                    last_quality = now();
                    let f = Arc::clone(&fleet);
                    spawn("route-quality", Box::new(move || ctl::quality_routes(&f)));
                }
                if now() - last_resync > 10.0 {
                    last_resync = now();
                    self.sync_views()?;
                }
                if now() - last_clash > 300.0 {
                    last_clash = now();
                    spawn("clash-auto", Box::new(ctl::clash_tick));
                }
                if now() - last_patrol > 300.0 {
                    last_patrol = now();
                    spawn("role-patrol", Box::new(ctl::patrol_tick_thread));
                    spawn("derp-allow", Box::new(ticks::derp_tick));
                    spawn("role-residue", Box::new(ctl::residue_tick_thread));
                }
                if now() - last_monitor > 30.0 {
                    last_monitor = now();
                    spawn("monitor", Box::new(|| {
                        ticks::monitor_tick();
                    }));
                    spawn("traffic", Box::new(|| {
                        ctl::traffic_tick();
                    }));
                    spawn("ssh-logins", Box::new(crate::ssh_logins::tick));
                }
                if now() - last_gateway > ctl::GATEWAY_SECONDS {
                    last_gateway = now();
                    spawn("tailnet-gateway", Box::new(ctl::gateway_tick));
                }
                if now() - last_machines > ctl::MACHINES_SECONDS {
                    last_machines = now();
                    if config::load_node().controller {
                        spawn("hc-machines", Box::new(ticks::machines_tick));
                    }
                }
                if now() - last_maintenance > 3600.0 {
                    last_maintenance = now();
                    ticks::maintenance()?;
                    let cfg = load_cfg()?;
                    fleet = Arc::new(config::load_fleet()?);
                    *lock(&self.cfg) = cfg;
                }
                Ok(())
            })();
            if let Err(e) = result {
                exception("后台任务失败", &e);
            }
            sleep(3.0);
        }
    }
}

// ---- 窗口挂载对齐 ----

fn config_fingerprint() -> Option<String> {
    let bytes = std::fs::read(paths::fleet_file()).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

fn resync_windows() -> Result<(bool, Vec<String>), String> {
    if hc::find_tool("herdr").is_none() {
        return Ok((true, vec![]));
    }
    let root = paths::state_dir().join("herdr-clients");
    if !root.is_dir() {
        return Ok((true, vec![]));
    }
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let mut ok = true;
    let mut notes = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&root).map_err(|e| util::os_error(&e, Some(&root)))?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for base in entries {
        let name = base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !base.is_dir() || !sessions::is_named_session(&name) {
            continue;
        }
        // 同名窗口的配置可能属于别的节点；旧配置推断不出归属时不自动改动
        if !sessions::owns_window(&name, &fleet, &me, false) {
            continue;
        }
        match session_write::sync(&name, None, &fleet) {
            Ok((success, changes)) => {
                ok = ok && success;
                notes.extend(changes.iter().map(|line| format!("窗口 {name}：{line}")));
            }
            Err(e) => {
                ok = false;
                notes.push(format!("窗口 {name}：同步挂载失败：{}", e.text()));
            }
        }
    }
    Ok((ok, notes))
}

fn windows_consume() {
    let mut synced: Option<String> = None;
    let mut failed: Option<String> = None;
    let mut failed_at = 0.0;
    loop {
        let version = config_fingerprint();
        let due = version.is_some() && version != synced && !(version == failed && now() - failed_at < WINDOWS_RETRY_SECONDS);
        if due {
            match resync_windows() {
                Ok((ok, notes)) => {
                    if ok {
                        synced = version;
                        failed = None;
                    } else {
                        failed = version;
                        failed_at = now();
                    }
                    for note in notes {
                        info(&format!("窗口挂载：{note}"));
                    }
                }
                Err(e) => exception("对齐本机窗口挂载失败", &e),
            }
        }
        thread::sleep(Duration::from_secs(WINDOWS_CHECK_SECONDS));
    }
}

// ---- 工作台采集（work/collect.serve）----

fn refresh_processes(settings: &work::Settings) -> Result<(), String> {
    let now = pyos::now();
    let procs = work_scan::proc_scan();
    let c = work::connect().map_err(|e| e.to_string())?;
    let mut items: Vec<Map<String, Value>> = work_scan::records(&c, "trees").iter().map(work_scan::obj).collect();
    let previous: HashMap<String, Map<String, Value>> = items.iter().map(|t| (t.get("id").map(py_str).unwrap_or_default(), t.clone())).collect();
    work_scan::apply_processes(&mut items, &procs, &previous, now, &settings.build_processes);
    c.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
    let result = (|| -> rusqlite::Result<()> {
        let mut refreshed = Vec::new();
        for t in &items {
            let id = t.get("id").map(py_str).unwrap_or_default();
            let row: Option<String> = c.query_row("SELECT data FROM trees WHERE id=?", [&id], |r| r.get(0)).ok();
            let Some(row) = row else { continue };
            let Ok(Value::Object(mut current)) = serde_json::from_str::<Value>(&row) else { continue };
            for k in ["processes", "process_unknown", "process_at"] {
                current.insert(k.into(), t.get(k).cloned().unwrap_or(Value::Null));
            }
            // 占用解除后也要清掉旧标记，全部更新完再判断嵌套关系。
            for k in ["open_file_pid", "file_check_failed"] {
                current.remove(k);
                if let Some(v) = t.get(k) {
                    current.insert(k.into(), v.clone());
                }
            }
            work_scan::derive(&mut current, now, settings.get("active_minutes"), settings.get("reclaim_hours"));
            refreshed.push(current);
        }
        work_scan::usage::protect_nested(&mut refreshed);
        for current in refreshed {
            let id = current.get("id").map(py_str).unwrap_or_default();
            work_scan::put(&c, "trees", &id, &Value::Object(current))?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => c.execute_batch("COMMIT").map_err(|e| e.to_string()),
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e.to_string())
        }
    }
}

/// 非阻塞的 flock，以追加方式打开（不改动已有内容与权限）。
fn try_lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().append(true).create(true).mode(0o666).open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(file))
}

fn collect_serve() {
    let home = paths::state_dir().join("work");
    if !home.exists() {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&home);
    }
    let _guard = match try_lock(&home.join("collector.lock")) {
        Ok(Some(file)) => file,
        Ok(None) => {
            info("工作台采集器已在别处运行，跳过");
            return;
        }
        Err(e) => {
            exception("工作台采集失败", &util::os_error(&e, None));
            return;
        }
    };
    let disk_busy = Arc::new(Mutex::new(()));
    let (mut last_collect, mut last_disk) = (0.0, 0.0);
    loop {
        let settings = work::Settings::load();
        let result = if now() - last_collect >= COLLECT_INTERVAL {
            last_collect = now();
            work_scan::collect(&settings, false).map(|_| ())
        } else {
            refresh_processes(&settings)
        };
        if let Err(e) = result {
            exception("工作台采集失败", &e);
        }
        if now() - last_disk >= 60.0 {
            last_disk = now();
            let busy = Arc::clone(&disk_busy);
            thread::spawn(move || {
                if let Ok(_held) = busy.try_lock() {
                    work_scan::sample_disk(false, &work::Settings::load());
                }
            });
        }
        sleep(settings.get("process_interval").max(0.0));
    }
}

// ---- 入口 ----

extern "C" fn on_term(_: libc::c_int) {
    // 只结束事件流；挂载等需要跨重启保留的子进程不动。
    let pid = EVENTS_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    unsafe { libc::_exit(0) }
}

extern "C" fn on_usr1(_: libc::c_int) {}

/// 守护进程：控制端运行全部定时任务，非控制端只运行桥接部分。
pub fn serve() -> i32 {
    unsafe {
        // 收到 SIGUSR1 时不退出。
        libc::signal(libc::SIGUSR1, on_usr1 as *const () as libc::sighandler_t);
    }
    let lock_path = paths::state_dir().join("daemon.lock");
    let guard = match try_lock(&lock_path) {
        Ok(Some(file)) => file,
        Ok(None) => {
            info("守护进程已在运行");
            return 0;
        }
        Err(e) => {
            eprintln!("hb: {}", util::os_error(&e, Some(&lock_path)));
            return 1;
        }
    };
    let node = config::load_node().name;
    let cfg = match load_cfg() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let daemon = Arc::new(Daemon::new(node, cfg));
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
    }
    let controller = config::load_node().controller;
    info(&format!("hb 守护进程启动，节点 {}（{}）", daemon.node, if controller { "控制端" } else { "仅桥接" }));
    let d = Arc::clone(&daemon);
    thread::Builder::new().name("watch_hc".into()).spawn(move || d.watch_hc()).ok();
    let d = Arc::clone(&daemon);
    thread::Builder::new().name("refresh_loop".into()).spawn(move || d.refresh_loop()).ok();
    let d = Arc::clone(&daemon);
    thread::Builder::new()
        .name("mirror".into())
        .spawn(move || {
            let mut last = String::new();
            loop {
                let cfg = lock(&d.cfg);
                if cfg.raw.get("app").and_then(|v| v.get("link")).is_some_and(|x| !truthy(x)) {
                    drop(cfg);
                    sleep(3.);
                    continue;
                }
                let sessions = lock(&d.sessions)
                    .iter()
                    .filter(|s| s.running && s.name != cfg.legacy_mirror)
                    .map(|s| (s.name.clone(), s.socket_path.clone()))
                    .collect::<Vec<_>>();
                drop(cfg);
                match crate::mirror::tick(&d.node, &sessions, &d.signals) {
                    Ok(()) => {
                        d.mirroring.store(true, Ordering::Relaxed);
                        last.clear();
                        sleep(0.28);
                    }
                    Err(e) => {
                        if last != e {
                            debug(&format!("镜像暂缓：{e}"));
                            last = e;
                        }
                        sleep(1.);
                    }
                }
            }
        })
        .ok();
    thread::Builder::new().name("windows_consume".into()).spawn(windows_consume).ok();
    start_work(&daemon);
    crate::ext_daemon::start();
    let _guard = guard;
    if !controller {
        daemon.run_bridge()
    }
    daemon.run_controller()
}

/// 工作台采集：只在运行 agent 的 Linux 节点上启动（进程归属依赖 /proc）。
fn start_work(daemon: &Daemon) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let wants = match config::load_fleet() {
        Ok(fleet) => crate::apply::wants_agent_hooks(&fleet, &daemon.node),
        Err(e) => {
            exception("判断是否启动工作台采集失败", &e);
            return;
        }
    };
    if wants {
        thread::Builder::new().name("work-collect".into()).spawn(collect_serve).ok();
    }
}
