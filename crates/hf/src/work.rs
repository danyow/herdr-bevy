//! 工作台：hook 用到的部分。
//! 从 Claude/Codex 钩子事件提取确定的关联：会话所在工作树、写入的需求文档、创建的 MR。

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::{paths, pyjson};

// ---- 设置 ----

#[derive(Clone, Debug)]
pub struct Requirement {
    pub prefix: String,
    pub short: String,
    pub dir: String,
    pub side: Option<String>,
    pub width: i64,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub key: String,
    pub alias: Option<String>,
    pub mr_prefix: Option<String>,
    pub target: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub requirements: Vec<Requirement>,
    pub projects: Vec<(String, Project)>,
    pub roots: Vec<String>,
    pub retain_registries: Vec<String>,
    pub build_processes: Vec<String>,
    pub containers: Option<String>,
    pub containers_requirement: Option<String>,
    pub targets: Vec<(String, String)>,
    /// 覆盖 DEFAULTS 的数值项（保留原值的整数/浮点类型，打印时写法不变）。
    pub numbers: Vec<(String, Value)>,
}

/// settings.DEFAULTS
pub const DEFAULTS: [(&str, i64); 6] = [
    ("active_minutes", 30),
    ("reclaim_hours", 12),
    ("stale_session_hours", 24),
    ("disk_interval", 1800),
    ("process_interval", 10),
    ("idle_status_interval", 300),
];

fn nonempty(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(v) if crate::config::truthy(v) => Some(v.to_string()),
        _ => None,
    }
}

impl Settings {
    pub fn from_raw(raw: &Map<String, Value>, node: Option<&str>) -> Settings {
        let mut base = raw.get("work").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(node) = node {
            let local = raw.get("nodes").and_then(|n| n.get(node)).and_then(|n| n.get("work")).and_then(Value::as_object);
            for (k, v) in local.into_iter().flatten() {
                if k != "projects" {
                    base.insert(k.clone(), v.clone());
                }
            }
        }
        let mut s = Settings::default();
        for item in base.get("requirements").and_then(Value::as_array).into_iter().flatten() {
            let Some(prefix) = item.get("prefix").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) else { continue };
            s.requirements.push(Requirement {
                prefix: prefix.to_string(),
                short: nonempty(item.get("short")).unwrap_or_default(),
                dir: nonempty(item.get("dir")).unwrap_or_else(|| "docs/requirements".into()),
                side: nonempty(item.get("side")),
                width: item.get("width").and_then(Value::as_i64).unwrap_or(3),
            });
        }
        for (key, p) in base.get("projects").and_then(Value::as_object).into_iter().flatten() {
            if !p.is_object() {
                continue;
            }
            let k = key.to_lowercase();
            let k = k.trim_matches('/');
            let k = k.strip_suffix(".git").unwrap_or(k).to_string();
            let project = Project {
                key: k.clone(),
                alias: nonempty(p.get("alias")),
                mr_prefix: nonempty(p.get("mr_prefix")),
                target: nonempty(p.get("target")),
            };
            match s.projects.iter_mut().find(|(name, _)| *name == k) {
                Some(entry) => entry.1 = project,
                None => s.projects.push((k, project)),
            }
        }
        let text = |v: &Value| match v {
            Value::String(t) => t.clone(),
            other => crate::pyos::py_str(other),
        };
        let list = |key: &str| base.get(key).filter(|v| crate::config::truthy(v)).and_then(Value::as_array).cloned().unwrap_or_default();
        s.roots = list("roots").iter().map(|r| crate::pyos::realpath(&crate::pyos::expanduser(&text(r)))).collect();
        s.retain_registries = list("retain_registries").iter().map(|r| crate::pyos::expanduser(&text(r))).collect();
        for x in list("build_processes") {
            let x = text(&x);
            if !s.build_processes.contains(&x) {
                s.build_processes.push(x);
            }
        }
        for (k, v) in base.get("targets").and_then(Value::as_object).into_iter().flatten() {
            if crate::config::truthy(v) {
                let key = crate::pyos::realpath(&crate::pyos::expanduser(k));
                match s.targets.iter_mut().find(|(p, _)| *p == key) {
                    Some(entry) => entry.1 = text(v),
                    None => s.targets.push((key, text(v))),
                }
            }
        }
        s.containers = base.get("containers").filter(|v| crate::config::truthy(v)).map(&text);
        s.containers_requirement = base.get("containers_requirement").filter(|v| crate::config::truthy(v)).map(&text);
        for (k, _) in DEFAULTS {
            match base.get(k) {
                Some(v @ (Value::Number(_) | Value::Bool(_))) => s.numbers.push((k.to_string(), v.clone())),
                _ => {}
            }
        }
        s
    }

    /// settings.get：数值项（浮点）。
    pub fn get(&self, key: &str) -> f64 {
        let v = self.get_value(key);
        match v {
            Value::Bool(b) => b as i64 as f64,
            other => other.as_f64().unwrap_or(0.0),
        }
    }

    /// settings.get 的原值（打印时保留整数与浮点之分）。
    pub fn get_value(&self, key: &str) -> Value {
        if let Some((_, v)) = self.numbers.iter().find(|(k, _)| k == key) {
            return v.clone();
        }
        DEFAULTS.iter().find(|(k, _)| *k == key).map(|(_, v)| json!(v)).unwrap_or(Value::Null)
    }

    pub fn rule_of(&self, req: &str) -> Option<&Requirement> {
        self.requirements.iter().find(|r| {
            req.strip_prefix(&format!("{}-", r.prefix)).is_some_and(|n| !n.is_empty() && n.chars().all(is_digit))
        })
    }

    pub fn req_label(&self, req: &str) -> String {
        match self.rule_of(req) {
            Some(rule) if !rule.short.is_empty() => format!("{}{}", rule.short, &req[rule.prefix.len() + 1..]),
            _ => req.to_string(),
        }
    }

    /// 文本里的需求编号；前面不能是字母，ABC 不会命中 XABC（settings.reqs_in）。
    pub fn reqs_in(&self, text: &str) -> Vec<String> {
        let mut found: Vec<(usize, String)> = Vec::new();
        for rule in &self.requirements {
            let rx = Regex::new(&format!(r"(?i){}-?(\d+)", regex::escape(&rule.prefix))).unwrap();
            let mut at = 0;
            while let Some(c) = rx.captures_at(text, at) {
                let m = c.get(0).unwrap();
                let before = text[..m.start()].chars().next_back();
                if before.is_some_and(|ch| ch.is_ascii_alphabetic() || ch.to_lowercase().any(|l| l.is_ascii_alphabetic())) {
                    at = m.start() + text[m.start()..].chars().next().map(char::len_utf8).unwrap_or(1);
                    continue;
                }
                let start = text[..m.start()].chars().count();
                let width = rule.width.max(0) as usize;
                let n: String = c[1].to_string();
                let number = n.trim_start_matches('0');
                let number = if number.is_empty() { "0" } else { number };
                found.push((start, format!("{}-{:0>width$}", rule.prefix, number)));
                at = m.end().max(m.start() + 1);
            }
        }
        found.sort();
        let mut out: Vec<String> = Vec::new();
        for (_, x) in found {
            if !out.contains(&x) {
                out.push(x);
            }
        }
        out
    }

    /// 编号所属的一端（settings.side）：MR 看 role，需求看规则的 side。
    fn side(&self, item: &Value) -> Option<String> {
        match item {
            Value::Object(o) => o.get("role").filter(|v| crate::config::truthy(v)).map(crate::pyos::py_str),
            Value::String(s) => self.rule_of(s).and_then(|r| r.side.clone()),
            _ => None,
        }
    }

    /// 名额有限时每端先保证最近一项，再按新近补齐；当前端在前（settings.pick）。
    pub fn pick(&self, items: &[Value], limit: usize, current: Option<&str>) -> Vec<Value> {
        let newest: Vec<&Value> = items.iter().rev().collect();
        let sides: Vec<Option<String>> = newest.iter().map(|x| self.side(x)).collect();
        let mut first: Vec<&Value> = Vec::new();
        for (i, x) in newest.iter().enumerate() {
            if !sides[..i].contains(&sides[i]) {
                first.push(x);
            }
        }
        let mut chosen: Vec<&Value> = first.clone();
        chosen.extend(newest.iter().filter(|x| !first.contains(x)).copied());
        chosen.truncate(limit);
        let index = |x: &Value| newest.iter().position(|y| *y == x).unwrap_or(0);
        let mut keyed: Vec<(bool, usize, &Value)> =
            chosen.into_iter().map(|x| (self.side(x).as_deref() != current, index(x), x)).collect();
        keyed.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        keyed.into_iter().map(|(_, _, x)| x.clone()).collect()
    }

    pub fn mr_label(mr: &Value) -> String {
        let number = mr.get("number").map(crate::pyos::py_str).unwrap_or_default();
        if let Some(role) = mr.get("role").filter(|v| crate::config::truthy(v)) {
            return format!("{}{number}", crate::pyos::py_str(role));
        }
        let url = mr.get("url").and_then(Value::as_str).unwrap_or("");
        format!("{}{number}", if url.contains("/-/merge_requests/") { '!' } else { '#' })
    }

    /// 文本里是否提到某个需求编号（前面不是字母、后面不是数字）。
    pub fn mentions(text: &str, req: &str) -> bool {
        let mut at = 0;
        while let Some(i) = text[at..].find(req).map(|i| i + at) {
            let before = text[..i].chars().next_back();
            let after = text[i + req.len()..].chars().next();
            if !before.is_some_and(|c| c.is_ascii_alphabetic()) && !after.is_some_and(is_digit) {
                return true;
            }
            at = i + text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        }
        false
    }

    /// 编号｜主题｜MR（settings.title）。
    pub fn title(&self, s: &Value) -> String {
        let pick_text = |k: &str| s.get(k).filter(|v| crate::config::truthy(v)).map(crate::pyos::py_str);
        let topic = pick_text("locked_title").or_else(|| pick_text("title")).unwrap_or_else(|| {
            let cwd = s.get("cwd").filter(|v| crate::config::truthy(v)).map(crate::pyos::py_str).unwrap_or_else(|| "项目".into());
            crate::pyos::basename(&cwd)
        });
        let reqs: Vec<Value> = s
            .get("reqs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| !Settings::mentions(&topic, &crate::pyos::py_str(r)))
            .cloned()
            .collect();
        let mrs: Vec<Value> = s.get("mrs").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut parts: Vec<String> = self.pick(&reqs, 2, None).iter().map(|r| self.req_label(&crate::pyos::py_str(r))).collect();
        parts.push(topic.chars().take(30).collect());
        parts.extend(self.pick(&mrs, 3, None).iter().map(Settings::mr_label));
        let extra = reqs.len().saturating_sub(2) + mrs.len().saturating_sub(3);
        if extra > 0 {
            parts.push(format!("另{extra}项"));
        }
        parts.join("｜")
    }

    pub fn project_for(&self, remotes: &[String]) -> Option<&Project> {
        for url in remotes {
            if let Some(key) = repository_key(url) {
                let key = key.to_lowercase();
                if let Some((_, p)) = self.projects.iter().find(|(k, _)| *k == key) {
                    return Some(p);
                }
            }
        }
        None
    }

    /// 配置不可读时按通用规则工作（settings.load）。
    pub fn load() -> Settings {
        let node = crate::config::load_node().name;
        match crate::config::load_fleet() {
            Ok(fleet) => Settings::from_raw(&fleet.raw, Some(&node)),
            Err(_) => Settings::default(),
        }
    }

    fn dirs(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for r in &self.requirements {
            let d = r.dir.trim_matches('/').to_string();
            if !out.contains(&d) {
                out.push(d);
            }
        }
        out
    }

    pub fn doc_pattern(&self) -> Option<Regex> {
        if self.requirements.is_empty() {
            return None;
        }
        let dirs = self.dirs().iter().map(|d| regex::escape(d)).collect::<Vec<_>>().join("|");
        let names = self.requirements.iter().map(|r| regex::escape(&r.prefix)).collect::<Vec<_>>().join("|");
        Regex::new(&format!(r"(?:^|/)(?:{dirs})/((?:{names})-\d+)\.md$")).ok()
    }

    pub fn doc_name(&self) -> Option<Regex> {
        if self.requirements.is_empty() {
            return None;
        }
        let names = self.requirements.iter().map(|r| regex::escape(&r.prefix)).collect::<Vec<_>>().join("|");
        Regex::new(&format!(r"(?:^|/)((?:{names})-\d+)\.md$")).ok()
    }

    pub fn req_dirs(&self) -> Vec<String> {
        self.dirs()
    }

    pub fn mr_role(&self, url: &str) -> Option<String> {
        let key = repository_key(url)?.to_lowercase();
        self.projects.iter().find(|(k, _)| *k == key).and_then(|(_, p)| p.mr_prefix.clone())
    }

    /// 按 URL 去重并按当前配置校正标签，保留最近一次平台查询。
    pub fn normalize_mrs(&self, mrs: &[Value]) -> Vec<Value> {
        let mut found: Vec<(String, Map<String, Value>)> = Vec::new();
        for mr in mrs {
            let Some(obj) = mr.as_object() else { continue };
            let url = obj.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let previous = found.iter().find(|(u, _)| *u == url).map(|(_, m)| m.clone()).unwrap_or_default();
            let mut item = previous.clone();
            for (k, v) in obj {
                item.insert(k.clone(), v.clone());
            }
            match self.mr_role(&url) {
                Some(role) => {
                    item.insert("role".into(), Value::String(role));
                }
                None => {
                    item.shift_remove("role");
                }
            }
            let checked = |m: &Map<String, Value>| m.get("platform").and_then(|p| p.get("checked_at")).and_then(Value::as_f64).unwrap_or(0.0);
            if checked(&previous) > checked(obj) {
                item.insert("platform".into(), previous["platform"].clone());
            }
            match found.iter_mut().find(|(u, _)| *u == url) {
                Some(entry) => entry.1 = item,
                None => found.push((url, item)),
            }
        }
        found.into_iter().map(|(_, m)| Value::Object(m)).collect()
    }
}

/// Unicode 十进制数字（这里覆盖 ASCII 与全角数字）。
fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || ('０'..='９').contains(&c)
}

/// 仓库的全部 remote URL（含 pushurl），origin 在前（settings.remotes_of）。
pub fn remotes_of(repo: &str) -> Vec<String> {
    let mut argv = safe_git(repo);
    argv.extend(["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"].map(str::to_string));
    let Some(out) = crate::hc::run(&argv, std::time::Duration::from_secs(10), None) else { return vec![] };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut items: Vec<(bool, String)> = Vec::new();
    for line in text.lines() {
        let (name, url) = line.split_once(' ').unwrap_or((line, ""));
        if !url.is_empty() {
            items.push((!name.starts_with("remote.origin."), url.trim().to_string()));
        }
    }
    items.sort_by_key(|x| x.0);
    items.into_iter().map(|(_, u)| u).collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// MR 链接或 git remote → “主机/仓库路径”（settings.repository_key）。
pub fn repository_key(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let url = if url.contains("://") {
        url.to_string()
    } else {
        let re = Regex::new(r"^(?:[^/@:]+@)?([^/:]+):(.+)$").unwrap();
        let m = re.captures(url)?;
        format!("ssh://{}/{}", &m[1], &m[2])
    };
    let rest = url.split_once("://")?.1;
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    if host.is_empty() {
        return None;
    }
    let decoded = percent_decode(path);
    let trimmed = decoded.trim_end_matches('/');
    let re = Regex::new(r"/(?:pull|pulls|-/pulls|-/merge_requests)/\d+$").unwrap();
    let path = re.replace(trimmed, "").to_string();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty() { None } else { Some(format!("{}/{path}", host.to_lowercase())) }
}

// ---- 本机数据库 ----

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trees(id TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, time REAL, kind TEXT, data TEXT);
CREATE TABLE IF NOT EXISTS previews(token TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS cache(key TEXT PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS evidence(session TEXT, dir TEXT, writes INTEGER, execs INTEGER, wlast REAL, xlast REAL,
                                    PRIMARY KEY(session, dir));
CREATE TABLE IF NOT EXISTS transcripts(path TEXT PRIMARY KEY, offset INTEGER, session TEXT, cwd TEXT, agent TEXT);
";

pub fn db_path() -> PathBuf {
    paths::state_dir().join("work").join("work.sqlite")
}

pub fn connect() -> rusqlite::Result<Connection> {
    // 单元测试不碰真实家目录里的库。
    if cfg!(test) {
        let c = Connection::open_in_memory()?;
        c.execute_batch(SCHEMA)?;
        return Ok(c);
    }
    let dir = paths::state_dir().join("work");
    if !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let c = Connection::open(db_path())?;
    c.busy_timeout(std::time::Duration::from_secs(20))?;
    // 与 store.connect 一样，建表与 WAL 设置每个进程每个文件只做一次（并行复核时反复设置会撞上写锁）。
    static READY: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
    if !ready.contains(&db_path()) {
        c.execute_batch(SCHEMA)?;
        ready.push(db_path());
    }
    Ok(c)
}

fn records(c: &Connection, table: &str) -> Vec<Value> {
    let Ok(mut stmt) = c.prepare(&format!("SELECT data FROM {table} ORDER BY id")) else { return vec![] };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| rows.filter_map(Result::ok).filter_map(|t| serde_json::from_str(&t).ok()).collect())
        .unwrap_or_default()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ---- 原生会话标题 ----

fn codex_titles() -> HashMap<String, String> {
    let path = paths::home().join(".codex/session_index.jsonl");
    let mut names = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines() {
            if let Ok(r) = serde_json::from_str::<Value>(line) {
                if let (Some(id), Some(name)) = (r.get("id").and_then(Value::as_str), r.get("thread_name").and_then(Value::as_str)) {
                    if !id.is_empty() && !name.is_empty() {
                        names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }
    names
}

pub fn cached_title(agent: &str, sid: &str) -> Option<String> {
    if agent == "codex" {
        if let Some(found) = codex_titles().get(sid) {
            return Some(found.clone());
        }
        let dir = paths::home().join(".codex");
        let mut dbs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite")))
            .collect();
        dbs.sort();
        dbs.reverse();
        for db in dbs {
            let Ok(c) = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { continue };
            let _ = c.busy_timeout(std::time::Duration::from_millis(100));
            let columns: Vec<String> = c
                .prepare("PRAGMA table_info(threads)")
                .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(1)).map(|rows| rows.filter_map(Result::ok).collect()))
                .unwrap_or_default();
            let expr = if columns.iter().any(|c| c == "name") { "COALESCE(NULLIF(name,''),title)" } else { "title" };
            let title: Option<String> = c
                .query_row(&format!("SELECT {expr} FROM threads WHERE id=?"), [sid], |r| r.get::<_, Option<String>>(0))
                .optional()
                .ok()
                .flatten()
                .flatten();
            if let Some(t) = title.filter(|t| !t.is_empty()) {
                return Some(t);
            }
        }
    } else {
        let projects = paths::home().join(".claude/projects");
        for entry in std::fs::read_dir(projects).into_iter().flatten().filter_map(Result::ok) {
            let index = entry.path().join("sessions-index.json");
            let Ok(text) = std::fs::read_to_string(&index) else { continue };
            let Ok(data) = serde_json::from_str::<Value>(&text) else { continue };
            for r in data.get("entries").and_then(Value::as_array).into_iter().flatten() {
                if r.get("sessionId").and_then(Value::as_str) == Some(sid) {
                    let title = [r.get("customTitle"), r.get("summary")]
                        .into_iter()
                        .flatten()
                        .find(|v| crate::config::truthy(v))
                        .and_then(|v| v.as_str().map(str::to_string));
                    if title.is_some() {
                        return title;
                    }
                }
            }
        }
    }
    None
}

// ---- Git ----

/// 自动执行的 git 命令的开头。仓库的 .git/config 可以指定 git 要运行的程序，这里关掉其中的 fsmonitor 和钩子；
/// filter 关不掉，所以由别的机器提供内容的目录整个跳过（见 `foreign_mount`）。
pub(crate) fn safe_git(path: &str) -> Vec<String> {
    ["git", "--no-optional-locks", "-c", "core.quotepath=false", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-C", path]
        .map(str::to_string)
        .to_vec()
}

pub(crate) const FOREIGN: &str = "目录由 sshfs 从另一台机器挂载，不在这里执行 git";

/// 路径是否在 sshfs 挂载里：内容（包括 .git/config）由另一台机器决定，在那里执行 git 等于执行对方指定的命令。
/// 读不到挂载信息时按“在”处理。
#[cfg(not(target_os = "macos"))]
pub(crate) fn foreign_mount(path: &str) -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else { return true };
    let points = sshfs_points(&mounts);
    !points.is_empty() && points.iter().any(|p| Path::new(&resolve(path)).starts_with(p))
}

/// macOS 没有 /proc：看路径所在文件系统的类型（macFUSE 是 macfuse 或 osxfuse）。
#[cfg(target_os = "macos")]
pub(crate) fn foreign_mount(path: &str) -> bool {
    let Ok(path) = std::ffi::CString::new(resolve(path)) else { return true };
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut info) } != 0 {
        // 目录不存在时交给 git 报错；其余情况无法判断，跳过。
        return std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT);
    }
    let kind = unsafe { std::ffi::CStr::from_ptr(info.f_fstypename.as_ptr()) }.to_string_lossy().to_lowercase();
    kind.contains("fuse") || kind.contains("sshfs")
}

#[cfg(any(test, not(target_os = "macos")))]
fn sshfs_points(mounts: &str) -> Vec<String> {
    let rows = mounts.lines().filter_map(|l| {
        let mut f = l.split(' ');
        let (_, point, kind) = (f.next()?, f.next()?, f.next()?);
        (kind == "fuse.sshfs").then(|| point.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\"))
    });
    rows.collect()
}

fn git(path: &str, args: &[&str], timeout: u64) -> Result<String, String> {
    if foreign_mount(path) {
        return Err(FOREIGN.into());
    }
    let mut argv = safe_git(path);
    argv.extend(args.iter().map(|s| s.to_string()));
    let output = crate::hc::run(&argv, std::time::Duration::from_secs(timeout), None).ok_or("git 超时")?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn resolve(path: &str) -> String {
    std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string())
}

/// 目录所在工作树的根与主工作树路径；不在 Git 仓库内时返回 None。
pub fn toplevel(path: &str) -> Option<(String, String)> {
    let root = resolve(git(path, &["rev-parse", "--show-toplevel"], 5).ok()?.trim());
    let common = resolve(git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], 5).ok()?.trim());
    let common_path = Path::new(&common);
    let main = if common_path.file_name().is_some_and(|n| n == ".git") {
        common_path.parent().map(|p| p.to_string_lossy().into_owned())?
    } else {
        let out = git(&root, &["worktree", "list", "--porcelain", "-z"], 15).ok()?;
        let first = out.split('\0').find_map(|f| f.strip_prefix("worktree "))?.to_string();
        resolve(&first)
    };
    Some((root, main))
}

// ---- 钩子事件解析 ----

const SEPARATORS: &str = ";&|\n";
const WRAPPERS: [&str; 6] = ["sudo", "env", "command", "nohup", "exec", "time"];
const DATA_FLAGS: [&str; 5] = ["-d", "--data", "-F", "--form", "--json"];
const WRITE_TOOLS: [&str; 6] = ["write", "edit", "multiedit", "notebookedit", "write_file", "edit_file"];
const MR_URL: &str = r#"https://[^\s"'<>\\]+?/(?:pull|pulls|-/pulls|-/merge_requests)/\d+"#;

/// 按 ; & | 换行切分命令段（POSIX shell 的引号规则）；引号不匹配时返回 Err。
pub fn segments(command: &str) -> Result<Vec<Vec<String>>, ()> {
    let mut tokens: Vec<String> = Vec::new();
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    let mut token = String::new();
    let mut in_token = false;
    let flush = |token: &mut String, in_token: &mut bool, tokens: &mut Vec<String>| {
        if *in_token {
            tokens.push(std::mem::take(token));
            *in_token = false;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '#' {
            flush(&mut token, &mut in_token, &mut tokens);
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            i += 1; // 注释连同行尾换行一起跳过
            continue;
        }
        if " \t\r".contains(c) {
            flush(&mut token, &mut in_token, &mut tokens);
            i += 1;
            continue;
        }
        if SEPARATORS.contains(c) {
            flush(&mut token, &mut in_token, &mut tokens);
            let mut run = String::new();
            while i < chars.len() && SEPARATORS.contains(chars[i]) {
                run.push(chars[i]);
                i += 1;
            }
            tokens.push(run);
            continue;
        }
        in_token = true;
        match c {
            '\'' => {
                i += 1;
                loop {
                    if i >= chars.len() {
                        return Err(());
                    }
                    if chars[i] == '\'' {
                        break;
                    }
                    token.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                i += 1;
                loop {
                    if i >= chars.len() {
                        return Err(());
                    }
                    match chars[i] {
                        '"' => break,
                        '\\' if i + 1 < chars.len() && (chars[i + 1] == '"' || chars[i + 1] == '\\') => {
                            token.push(chars[i + 1]);
                            i += 2;
                        }
                        ch => {
                            token.push(ch);
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
            '\\' => {
                if i + 1 >= chars.len() {
                    return Err(());
                }
                token.push(chars[i + 1]);
                i += 2;
            }
            ch => {
                token.push(ch);
                i += 1;
            }
        }
    }
    flush(&mut token, &mut in_token, &mut tokens);
    let mut result: Vec<Vec<String>> = vec![vec![]];
    for t in tokens {
        if !t.is_empty() && t.chars().all(|c| SEPARATORS.contains(c)) {
            result.push(vec![]);
        } else {
            result.last_mut().unwrap().push(t);
        }
    }
    Ok(result.into_iter().filter(|s| !s.is_empty()).collect())
}

fn base_name(word: &str) -> String {
    Path::new(word).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// 跳过环境变量赋值和包装命令，返回实际程序名与参数。
fn program(segment: &[String]) -> (String, Vec<String>) {
    let assign = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap();
    let mut i = 0;
    while i < segment.len() && (assign.is_match(&segment[i]) || WRAPPERS.contains(&base_name(&segment[i]).as_str())) {
        i += 1;
    }
    if i < segment.len() { (base_name(&segment[i]), segment[i + 1..].to_vec()) } else { (String::new(), vec![]) }
}

fn posts_merge_request(name: &str, args: &[String]) -> bool {
    let api = Regex::new(r"/api/v4/projects/[^/\s]+/merge_requests/?(?:\?.*)?$").unwrap();
    if !args.iter().any(|a| api.is_match(a)) {
        return false;
    }
    match name {
        "curl" => {
            let explicit = args.iter().enumerate().any(|(i, a)| {
                ((a == "-X" || a == "--request") && args.get(i + 1).is_some_and(|n| n.to_uppercase() == "POST"))
                    || a.to_uppercase() == "-XPOST"
                    || a.to_uppercase() == "--REQUEST=POST"
            });
            explicit || args.iter().any(|a| DATA_FLAGS.contains(&a.as_str()) || a.starts_with("--data") || a.starts_with("--form"))
        }
        "wget" => args.iter().any(|a| a.starts_with("--post-data") || a.starts_with("--post-file") || a.to_uppercase() == "--METHOD=POST"),
        "http" | "https" | "xh" => args.first().is_some_and(|a| a.to_uppercase() == "POST"),
        _ => false,
    }
}

/// 只认命令段实际执行的程序：gh/glab/cnb 的 pr|mr create、git push -o merge_request.create、POST GitLab 接口。
pub fn is_creation(command: &str) -> bool {
    let Ok(parts) = segments(command) else { return false };
    let script = Regex::new(r"create.*(?:pull|merge)_?request").unwrap();
    let post = Regex::new(r"\bPOST\b|\.post\(").unwrap();
    for segment in parts {
        let (name, args) = program(&segment);
        if ["gh", "glab", "cnb"].contains(&name.as_str())
            && args.len() >= 2
            && ["pr", "mr", "pull"].contains(&args[0].as_str())
            && args[1] == "create"
        {
            return true;
        }
        if name.starts_with("python") {
            if args.first().is_some_and(|a| script.is_match(&base_name(a))) {
                return true;
            }
            if command.contains("/merge_requests") && post.is_match(command) {
                return true;
            }
        }
        if name == "git" && args.iter().any(|a| a == "push") {
            for (i, a) in args.iter().enumerate() {
                let value = if (a == "-o" || a == "--push-option") && i + 1 < args.len() {
                    args[i + 1].clone()
                } else {
                    let v = a.strip_prefix("--push-option=").unwrap_or(a);
                    v.strip_prefix("-o").unwrap_or(v).to_string()
                };
                if value.starts_with("merge_request.create") {
                    return true;
                }
            }
        }
        if posts_merge_request(&name, &args) {
            return true;
        }
    }
    false
}

fn response_text(response: &Value) -> String {
    match response {
        Value::String(s) => return s.clone(),
        Value::Object(o) => {
            let mut parts: Vec<&Value> = ["stdout", "stderr", "output", "result"].iter().filter_map(|k| o.get(*k)).collect();
            match o.get("content") {
                Some(Value::Array(items)) => parts.extend(items.iter().filter_map(|x| x.get("text"))),
                Some(other) => parts.push(other),
                None => {}
            }
            let text = parts.iter().filter_map(|p| p.as_str()).collect::<Vec<_>>().join("\n");
            if !text.is_empty() {
                return text;
            }
        }
        _ => {}
    }
    pyjson::dumps(response)
}

/// MR/PR 链接与编号；接口 JSON 只取 web_url。
fn mr_links(text: &str) -> Vec<(String, String)> {
    // regex 不支持 (?!\d)：先宽松匹配，再丢掉后面紧跟数字的结果。
    let digits_after = |end: usize| text[end..].chars().next().is_some_and(|c| c.is_ascii_digit());
    let web = Regex::new(&format!(r#""web_url"\s*:\s*"({MR_URL})"#)).unwrap();
    let mut urls: Vec<String> = web
        .captures_iter(text)
        .filter_map(|c| c.get(1))
        .filter(|m| !digits_after(m.end()))
        .map(|m| m.as_str().to_string())
        .collect();
    if urls.is_empty() {
        let plain = Regex::new(&format!("({MR_URL})")).unwrap();
        urls = plain.find_iter(text).filter(|m| !digits_after(m.end())).map(|m| m.as_str().to_string()).collect();
    }
    let mut seen = Vec::new();
    let number = Regex::new(r"(\d+)$").unwrap();
    for url in urls {
        if !seen.iter().any(|(u, _): &(String, String)| *u == url) {
            let n = number.captures(&url).map(|c| c[1].to_string()).unwrap_or_default();
            seen.push((url, n));
        }
    }
    seen
}

fn requirement_ids(tool: &str, inp: &Map<String, Value>, settings: &Settings) -> Vec<String> {
    let Some(pattern) = settings.doc_pattern() else { return vec![] };
    let lower = tool.to_lowercase();
    let mut candidates: Vec<String> = Vec::new();
    let as_text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    if WRITE_TOOLS.contains(&lower.as_str()) {
        let first = ["file_path", "notebook_path"].iter().map(|k| inp.get(*k)).find(|v| v.is_some_and(crate::config::truthy)).flatten();
        candidates = vec![as_text(first.or(inp.get("path")))];
    }
    if lower == "apply_patch" {
        let body = inp.get("command").or(inp.get("patch")).or(inp.get("input"));
        let body = as_text(body);
        let re = Regex::new(r"\*\*\* (?:Add|Update) File: (.+)").unwrap();
        candidates = re.captures_iter(&body).map(|c| c[1].to_string()).collect();
    }
    candidates.iter().filter_map(|p| pattern.captures(p.trim()).map(|c| c[1].to_string())).collect()
}

fn changed_requirements(root: &str, settings: &Settings) -> Vec<String> {
    let Some(name) = settings.doc_name() else { return vec![] };
    let mut found = Vec::new();
    for d in settings.req_dirs() {
        let Ok(out) = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--", &d], 15) else { continue };
        found.extend(out.split('\0').filter_map(|e| name.captures(e).map(|c| c[1].to_string())));
    }
    found
}

fn tree_of(c: &Connection, path: &str) -> (Option<String>, bool) {
    let mut best: Option<Value> = None;
    for t in records(c, "trees") {
        let p = t.get("path").and_then(Value::as_str).unwrap_or("");
        if !p.is_empty()
            && (path == p || path.starts_with(&format!("{p}/")))
            && best.as_ref().is_none_or(|b| p.len() > b["path"].as_str().unwrap_or("").len())
        {
            best = Some(t);
        }
    }
    if let Some(b) = best {
        return (b["path"].as_str().map(str::to_string), b.get("main").is_some_and(crate::config::truthy));
    }
    match toplevel(path) {
        Some((root, main)) => {
            let is_main = root == main;
            (Some(root), is_main)
        }
        None => (None, false),
    }
}

fn facts(s: &Value) -> Value {
    let mut out = Map::new();
    for k in ["mrs", "reqs", "terminal", "title", "worktrees"] {
        out.insert(k.into(), s.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(out)
}

/// 登记一次钩子事件，返回关联是否有变化（capture.handle）。
pub fn handle(agent: &str, payload: &Map<String, Value>, terminal: Option<&str>, settings: &Settings) -> Result<bool, String> {
    let sid = match payload.get("session_id") {
        Some(v) if crate::config::truthy(v) => v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
        _ => return Ok(false),
    };
    if payload.get("agent_id").is_some_and(crate::config::truthy) {
        return Ok(false); // 子代理事件不单独登记
    }
    let key = format!("{agent}:{sid}");
    let s_of = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) if !crate::config::truthy(v) => String::new(),
        Some(v) => v.to_string(),
    };
    let name = s_of(payload.get("hook_event_name"));
    let tool = s_of(payload.get("tool_name"));
    let empty = Map::new();
    let inp = payload.get("tool_input").and_then(Value::as_object).unwrap_or(&empty);
    let response = payload.get("tool_response");
    let cwd = s_of(payload.get("cwd"));
    let where_ = ["cwd", "workdir"]
        .iter()
        .map(|k| inp.get(*k))
        .find(|v| v.is_some_and(crate::config::truthy))
        .flatten()
        .cloned()
        .unwrap_or(Value::String(cwd.clone()));
    let mut c = connect().map_err(|e| e.to_string())?;
    let (root, main) = match where_.as_str() {
        Some(w) if w.starts_with('/') => tree_of(&c, w),
        _ => (None, false),
    };
    let mut reqs: Vec<String> = Vec::new();
    let mut mrs: Vec<Value> = Vec::new();
    let failed = response.and_then(Value::as_object).is_some_and(|r| {
        r.get("isError").is_some_and(crate::config::truthy)
            || r.get("is_error").is_some_and(crate::config::truthy)
            || r.get("exit_code").is_some_and(|code| *code != json!(0))
    });
    if name == "PostToolUse" && response.is_some_and(|r| !r.is_null()) && !failed {
        reqs = requirement_ids(&tool, inp, settings);
        let command = match inp.get("command").or(inp.get("cmd")) {
            Some(Value::Array(items)) => items.iter().map(|x| shell_quote(&x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))).collect::<Vec<_>>().join(" "),
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => String::new(),
        };
        let create_tool = Regex::new(r"create.*(?:pull_request|merge_request)").unwrap();
        if is_creation(&command) || create_tool.is_match(&tool) {
            mrs = mr_links(&response_text(response.unwrap())).into_iter().map(|(u, n)| json!({"url": u, "number": n})).collect();
        }
    }
    if name == "Stop" {
        if let Some(root) = &root {
            if !main {
                reqs = changed_requirements(root, settings);
            }
        }
    }
    let title = cached_title(agent, &sid);
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    let row: Option<String> = tx
        .query_row("SELECT data FROM sessions WHERE id=?", [&key], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;
    let mut s: Value = match &row {
        Some(text) => serde_json::from_str(text).map_err(|e| e.to_string())?,
        None => json!({"id": key, "reqs": [], "mrs": [], "worktrees": [], "history": []}),
    };
    let before = row.as_ref().map(|_| facts(&s));
    let obj = s.as_object_mut().ok_or("会话记录格式错误")?;
    obj.insert("agent".into(), json!(agent));
    let previous_cwd = obj.get("cwd").cloned().unwrap_or(json!(""));
    obj.insert("cwd".into(), if cwd.is_empty() { previous_cwd } else { json!(cwd) });
    obj.insert("last_seen".into(), json!(now()));
    if let Some(t) = terminal {
        obj.insert("terminal".into(), json!(t));
    }
    if let Some(t) = payload.get("transcript_path").filter(|v| crate::config::truthy(v)) {
        obj.insert("transcript".into(), t.clone());
    }
    if let Some(t) = title {
        obj.insert("title".into(), json!(t));
    }
    if let Some(root) = &root {
        let trees = obj.entry("worktrees").or_insert(json!([]));
        if let Some(list) = trees.as_array_mut() {
            if !list.iter().any(|x| x == root) {
                list.push(json!(root));
            }
        }
    }
    {
        let list = obj.entry("reqs").or_insert(json!([])).as_array_mut().ok_or("reqs 格式错误")?;
        for r in reqs {
            if !list.iter().any(|x| *x == json!(r)) {
                list.push(json!(r));
            }
        }
    }
    if !mrs.is_empty() {
        let mut all = obj.get("mrs").and_then(Value::as_array).cloned().unwrap_or_default();
        all.extend(mrs);
        obj.insert("mrs".into(), Value::Array(settings.normalize_mrs(&all)));
    }
    let changed = before.as_ref() != Some(&facts(&s));
    tx.execute("INSERT OR REPLACE INTO sessions VALUES (?,?)", params![key, pyjson::dumps(&s)]).map_err(|e| e.to_string())?;
    if changed {
        let data = json!({"session": key, "event": name, "reqs": s["reqs"], "mrs": s["mrs"]});
        tx.execute("INSERT INTO events(time,kind,data) VALUES (?,?,?)", params![now(), "会话更新", pyjson::dumps(&data)])
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(changed)
}

/// 给 shell 参数加引号。
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sshfs_mounts() {
        let text = "/dev/sda1 / ext4 rw 0 0\nbox:/w /home/a/box\\040one fuse.sshfs rw 0 0\nportal /run/doc fuse.portal rw 0 0\n";
        assert_eq!(sshfs_points(text), vec!["/home/a/box one".to_string()]);
    }

    /// 仓库配置里的 fsmonitor 不会被自动采集执行。
    #[test]
    fn repo_config_cannot_run_commands() {
        let dir = crate::util::TempDir::new().unwrap();
        let repo = dir.0.join("r");
        let mark = dir.0.join("ran");
        let run = |args: &[&str]| assert!(std::process::Command::new("git").args(args).output().unwrap().status.success());
        run(&["init", "-q", repo.to_str().unwrap()]);
        run(&["-C", repo.to_str().unwrap(), "config", "core.fsmonitor", &format!("touch {}; false", mark.display())]);
        git(repo.to_str().unwrap(), &["status", "--porcelain=v1"], 15).unwrap();
        assert!(!mark.exists());
    }

    fn seg(c: &str) -> Vec<Vec<String>> {
        segments(c).unwrap()
    }

    #[test]
    fn shlex_like_python() {
        assert_eq!(seg("echo a#b c"), vec![vec!["echo", "a"]]);
        assert_eq!(seg("echo a #b c\nx"), vec![vec!["echo", "a", "x"]]);
        assert_eq!(seg("a&&b|c;d"), vec![vec!["a"], vec!["b"], vec!["c"], vec!["d"]]);
        assert_eq!(seg("a \"b c\" d\\ e"), vec![vec!["a", "b c", "d e"]]);
        assert!(segments("a \"b").is_err());
    }

    #[test]
    fn creation_and_links() {
        assert!(is_creation("cd x && gh pr create --fill"));
        assert!(is_creation("git push -o merge_request.create origin HEAD"));
        assert!(is_creation("curl -X POST https://g/api/v4/projects/1/merge_requests"));
        assert!(!is_creation("echo gh pr create"));
        let text = r#"{"web_url": "https://g.x/a/b/-/merge_requests/12", "x": "https://g.x/a/b/-/merge_requests/99"}"#;
        assert_eq!(mr_links(text), vec![("https://g.x/a/b/-/merge_requests/12".to_string(), "12".to_string())]);
    }

    #[test]
    fn repo_keys() {
        assert_eq!(repository_key("git@github.com:alice/herdr-bevy.git").as_deref(), Some("github.com/alice/herdr-bevy"));
        assert_eq!(repository_key("https://u:p@GitLab.X:8443/g/p/-/merge_requests/3").as_deref(), Some("gitlab.x/g/p"));
        assert_eq!(repository_key("ssh://git@h/a%20b.git/").as_deref(), Some("h/a b"));
        assert_eq!(repository_key(""), None);
    }
}

pub fn now_nanos() -> u64 {
    crate::util::nanos()
}

/// URL 百分号解码。
pub fn percent_decode_pub(text: &str) -> String {
    percent_decode(text)
}
