//! `hb internal ssh-logins-agent <run|status|install|uninstall> [--json]`：设备上的 SSH 登录次数与内存占用累计。
//!
//! 在设备上以 root 运行，只读取、统计，不改 sshd、防火墙或授权，也不限制登录：
//!
//! - 登录：优先读 journald（按游标续读），没有时读 auth.log（按 inode 与偏移续读），macOS 读统一日志；
//!   重复执行、日志轮转和重启都不会重复计数。读不到日志时标明原因，不当作 0。
//! - 内存分三项：sshd 进程（PSS）、会话内程序（PSS）、登录残留（未释放的 cgroup 数与内核 Percpu，后者不全来自 SSH）。
//! - 只存按天与按 5 分钟的汇总，保留约 70 天；不记录执行的命令，公钥只存指纹。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::internal_agent::{self as agent, AgentError};
use crate::pyos::strftime_local;
use crate::traffic::days_from_civil;

pub const NAME: &str = "ssh-logins-agent";
const CONFIG_PATH: &str = "/etc/hf-ssh-logins.json";
const STATE_PATH: &str = "/var/lib/hf-ssh-logins/state.json";
const LOCK_PATH: &str = "/var/lib/hf-ssh-logins/lock";
const SERVICE_PATH: &str = "/etc/systemd/system/hf-ssh-logins.service";
const TIMER_PATH: &str = "/etc/systemd/system/hf-ssh-logins.timer";
const TIMER_NAME: &str = "hf-ssh-logins.timer";
const AUTH_LOGS: [&str; 2] = ["/var/log/auth.log", "/var/log/secure"];
const KEEP_DAYS: i64 = 70;
/// 来源明细汇总的天数。
pub const RECENT_DAYS: usize = 14;
const BUCKET: i64 = 60;
const HOUR: i64 = 3600;
/// 首次运行回看的时长。
const BACKFILL: f64 = 86400.0;
/// 每天最多保留的“密钥 + 来源”组合，超出的合并为一项。
const MAX_PAIRS: usize = 200;
const MAX_SESSIONS: usize = 20;
/// 首次读 auth.log 时最多读取的字节数。
const MAX_READ: u64 = 64 * 1024 * 1024;

type R<T> = Result<T, AgentError>;

fn err(text: impl Into<String>) -> AgentError {
    AgentError(text.into())
}

fn service_source(hf: &str) -> String {
    format!(
        "[Unit]\nDescription=hb SSH 登录与内存统计（只读）\n\n[Service]\nType=oneshot\nNice=10\nExecStart={} internal {NAME} run\n",
        agent::exec_path(hf)
    )
}

const TIMER_SOURCE: &str = "[Unit]
Description=定时统计 SSH 登录与内存

[Timer]
OnBootSec=1min
OnUnitActiveSec=5min
AccuracySec=30s

[Install]
WantedBy=timers.target
";

// ---- 日志解析 ----

/// 一行 sshd 日志：时间、进程号、正文。
#[derive(Debug, Clone, PartialEq)]
struct Line {
    at: f64,
    pid: i64,
    text: String,
}

/// `sshd[123]: 正文` 或 `sshd-session[123]: 正文`；其他程序返回 None。
fn tagged(rest: &str) -> Option<(i64, &str)> {
    let (tag, text) = rest.split_once("]: ")?;
    let (name, pid) = tag.split_once('[')?;
    matches!(name, "sshd" | "sshd-session" | "sshd-auth").then_some(())?;
    Some((pid.parse().ok()?, text))
}

/// journalctl -o short-unix --no-hostname 的一行：`<秒.微秒> sshd[pid]: 正文`。
fn journal_line(line: &str) -> Option<Line> {
    let (at, rest) = line.split_once(' ')?;
    let (pid, text) = tagged(rest)?;
    Some(Line { at: at.parse().ok()?, pid, text: text.into() })
}

fn month(text: &str) -> Option<i64> {
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == text).map(|i| i as i64 + 1)
}

fn hms(text: &str) -> Option<(i64, i64, f64)> {
    let mut parts = text.split(':');
    let out = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then_some(out)
}

/// 本地时间换成时间戳。
fn local_time(y: i64, m: i64, d: i64, clock: (i64, i64, f64)) -> f64 {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = (y - 1900) as i32;
    tm.tm_mon = (m - 1) as i32;
    tm.tm_mday = d as i32;
    tm.tm_hour = clock.0 as i32;
    tm.tm_min = clock.1 as i32;
    tm.tm_sec = clock.2 as i32;
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as f64 }
}

/// `2026-01-02T11:04:05.123+08:00`（空格分隔、时区不带冒号也认）。
fn iso_time(text: &str) -> Option<f64> {
    let (date, rest) = text.split_once(['T', ' '])?;
    let mut ymd = date.split('-').map(str::parse::<i64>);
    let (y, m, d) = (ymd.next()?.ok()?, ymd.next()?.ok()?, ymd.next()?.ok()?);
    let (clock, offset) = if let Some(clock) = rest.strip_suffix('Z') {
        (clock, 0)
    } else {
        let at = rest.rfind(['+', '-'])?;
        let zone = rest[at + 1..].replace(':', "");
        let minutes = zone.get(..2)?.parse::<i64>().ok()? * 60 + zone.get(2..4)?.parse::<i64>().ok()?;
        (&rest[..at], if rest.as_bytes()[at] == b'-' { -minutes } else { minutes })
    };
    let (h, min, s) = hms(clock)?;
    Some((days_from_civil(y, m, d) * 86400 + h * 3600 + (min - offset) * 60) as f64 + s)
}

/// auth.log 的一行：传统格式没有年份，按不晚于当前时间的最近一年推算。
fn syslog_line(line: &str, now: f64) -> Option<Line> {
    if line.as_bytes().first()?.is_ascii_digit() {
        let (at, rest) = line.split_once(' ')?;
        let (pid, text) = tagged(rest.split_once(' ')?.1)?;
        return Some(Line { at: iso_time(at)?, pid, text: text.into() });
    }
    let (mon, rest) = line.split_once(' ')?;
    let (day, rest) = rest.trim_start().split_once(' ')?;
    let (clock, rest) = rest.split_once(' ')?;
    let (pid, text) = tagged(rest.split_once(' ')?.1)?;
    let (mon, day, clock) = (month(mon)?, day.parse().ok()?, hms(clock)?);
    let year: i64 = strftime_local("%Y", now).parse().ok()?;
    let at = local_time(year, mon, day, clock);
    let at = if at > now + 86400.0 { local_time(year - 1, mon, day, clock) } else { at };
    Some(Line { at, pid, text: text.into() })
}

/// macOS `log show --style ndjson` 的一行。
fn unified_line(line: &str) -> Option<Line> {
    let v: Value = serde_json::from_str(line).ok()?;
    Some(Line { at: iso_time(v["timestamp"].as_str()?)?, pid: v["processID"].as_i64()?, text: v["eventMessage"].as_str()?.into() })
}

#[derive(Debug, PartialEq)]
enum Event {
    /// 登录成功：方式或公钥指纹、来源地址。
    Accepted(String, String),
    Failed,
}

fn event(text: &str) -> Option<Event> {
    if let Some(rest) = text.strip_prefix("Accepted ") {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let from = words.iter().position(|w| *w == "from")?;
        let key = words.iter().rev().find(|w| w.starts_with("SHA256:")).unwrap_or(words.first()?);
        return Some(Event::Accepted(key.to_string(), words.get(from + 1)?.to_string()));
    }
    let failed = text.starts_with("Failed ") || text.starts_with("Invalid user ")
        || text.starts_with("Disconnected from authenticating user ") || text.starts_with("Disconnected from invalid user ")
        || text.starts_with("Connection ") && (text.contains(" by authenticating user ") || text.contains(" by invalid user "));
    failed.then_some(Event::Failed)
}

// ---- 日志读取 ----

/// 读到的新日志行；续读位置已写回 state。
fn read_logs(state: &mut Map<String, Value>, now: f64) -> Result<Vec<Line>, String> {
    if cfg!(target_os = "macos") {
        return unified(state, now);
    }
    if let Some(lines) = journal(state, now)? {
        return Ok(lines);
    }
    match AUTH_LOGS.iter().find(|p| Path::new(p).exists()) {
        Some(path) => auth_log(state, path, now),
        None => Err("没有可读的 sshd 日志（journald、auth.log 都没有）".into()),
    }
}

fn last_at(state: &Map<String, Value>, now: f64) -> f64 {
    state.get("last_at").and_then(Value::as_f64).unwrap_or(now - BACKFILL)
}

/// journald 不可用（没有 journalctl 或没有任何日志）时返回 None。
fn journal(state: &mut Map<String, Value>, now: f64) -> Result<Option<Vec<Line>>, String> {
    let query = |position: &str| {
        agent::run(&["journalctl", "-q", "SYSLOG_IDENTIFIER=sshd", "SYSLOG_IDENTIFIER=sshd-session", "SYSLOG_IDENTIFIER=sshd-auth",
            "-o", "short-unix", "--no-hostname", "--no-pager", "--show-cursor", position], 60)
    };
    let cursor = state.get("cursor").and_then(Value::as_str).map(str::to_string);
    let since = last_at(state, now);
    let mut done = cursor.as_ref().and_then(|c| query(&format!("--after-cursor={c}")));
    let resumed = done.as_ref().is_some_and(|o| o.code == 0);
    if !resumed {
        // 首次运行或游标失效：按时间读，丢掉已经统计过的时刻。
        done = query(&format!("--since=@{}", since.floor() as i64));
    }
    let Some(out) = done.filter(|o| o.code == 0) else { return Ok(None) };
    let mut lines: Vec<Line> = out.stdout.lines().filter_map(journal_line).collect();
    if !resumed {
        lines.retain(|l| l.at > since);
    }
    match out.stdout.lines().rev().find_map(|l| l.strip_prefix("-- cursor: ")) {
        Some(c) => {
            state.insert("cursor".into(), json!(c));
        }
        None if !resumed && lines.is_empty() => {
            // 没有 sshd 记录：区分“还没有人登录”和“这里没有 journald”。
            let any = agent::run(&["journalctl", "-q", "-n", "1", "-o", "cat", "--no-pager"], 20);
            if any.is_none_or(|o| o.code != 0 || o.stdout.trim().is_empty()) {
                return Ok(None);
            }
        }
        None => {}
    }
    Ok(Some(lines))
}

/// 从 offset 起读到最后一个完整行，返回（文本, 新偏移）。
fn read_from(path: &Path, offset: u64) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = if size < offset { 0 } else { offset }.max(size.saturating_sub(MAX_READ));
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    file.take(size.saturating_sub(start)).read_to_end(&mut data)?;
    let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    data.truncate(end);
    Ok((String::from_utf8_lossy(&data).into_owned(), start + end as u64))
}

fn auth_log(state: &mut Map<String, Value>, path: &str, now: f64) -> Result<Vec<Line>, String> {
    use std::os::unix::fs::MetadataExt;
    let current = Path::new(path);
    let inode = |p: &Path| std::fs::metadata(p).map(|m| m.ino()).ok();
    let failed = |e: std::io::Error| format!("读取 {path} 失败：{e}");
    let seen = state.get("file").filter(|f| f["path"] == path).and_then(|f| Some((f["inode"].as_u64()?, f["offset"].as_u64()?)));
    let since = last_at(state, now);
    let now_inode = std::fs::metadata(current).map_err(failed)?.ino();
    let mut text = String::new();
    let offset = match seen {
        Some((old, offset)) if old == now_inode => offset,
        Some((old, offset)) => {
            // 已轮转：先读完旧文件剩下的部分（通常改名为 .1）。
            let rotated = std::path::PathBuf::from(format!("{path}.1"));
            if inode(&rotated) == Some(old) {
                text = read_from(&rotated, offset).map_err(failed)?.0;
            }
            0
        }
        None => 0,
    };
    let (rest, end) = read_from(current, offset).map_err(failed)?;
    text.push_str(&rest);
    state.insert("file".into(), json!({"path": path, "inode": now_inode, "offset": end}));
    let mut lines: Vec<Line> = text.lines().filter_map(|l| syslog_line(l, now)).collect();
    if seen.is_none() {
        lines.retain(|l| l.at > since);
    }
    Ok(lines)
}

fn unified(state: &Map<String, Value>, now: f64) -> Result<Vec<Line>, String> {
    let since = last_at(state, now);
    let start = strftime_local("%Y-%m-%d %H:%M:%S", since.floor());
    let out = agent::run(&["log", "show", "--style", "ndjson", "--info", "--start", &start, "--predicate", "process BEGINSWITH \"sshd\""], 60)
        .filter(|o| o.code == 0)
        .ok_or("读取系统日志失败")?;
    Ok(out.stdout.lines().filter_map(unified_line).filter(|l| l.at > since).collect())
}

// ---- 登录累计 ----

fn day_key(moment: f64) -> String {
    strftime_local("%Y-%m-%d", moment)
}

fn object<'a>(parent: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = parent.entry(key.to_string()).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().unwrap()
}

fn bump(map: &mut Map<String, Value>, key: &str, n: i64) {
    let old = map.get(key).and_then(Value::as_i64).unwrap_or(0);
    map.insert(key.into(), json!(old + n));
}

/// 把新日志行并入 state。同一连接的多条失败记录只算一次失败。
fn accumulate(state: &mut Map<String, Value>, lines: &[Line], now: f64) {
    let accepted: BTreeSet<i64> = lines.iter().filter(|l| matches!(event(&l.text), Some(Event::Accepted(..)))).map(|l| l.pid).collect();
    let mut failed: BTreeSet<i64> = state.get("failed_pids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let mut fresh = Vec::new();
    for line in lines {
        let last = state.get("last_at").and_then(Value::as_f64).unwrap_or(0.0);
        if line.at > last {
            state.insert("last_at".into(), json!(line.at));
        }
        let Some(event) = event(&line.text) else { continue };
        let day = object(object(state, "days"), &day_key(line.at));
        match event {
            Event::Accepted(key, source) => {
                bump(day, "ok", 1);
                let by = object(day, "by");
                let pair = format!("{key} {source}");
                let slot = if by.contains_key(&pair) || by.len() < MAX_PAIRS { pair } else { "其他 其他".into() };
                bump(by, &slot, 1);
                let bucket = (line.at as i64).div_euclid(BUCKET) * BUCKET;
                let recent = object(state, "recent");
                bump(object(recent, &bucket.to_string()), &format!("{key} {source}"), 1);
                object(state, "live").insert(line.pid.to_string(), json!({"key": key, "source": source, "at": line.at}));
            }
            Event::Failed => {
                if !accepted.contains(&line.pid) && failed.insert(line.pid) {
                    bump(day, "failed", 1);
                    fresh.push(line.pid);
                }
            }
        }
    }
    // 只留本轮的进程号：连接最多跨两次读取，留久了会与重复使用的进程号混淆。
    state.insert("failed_pids".into(), json!(fresh));
    let first = day_key(now - (KEEP_DAYS as f64) * 86400.0);
    object(state, "days").retain(|day, _| *day >= first);
    let oldest = now as i64 - HOUR - BUCKET;
    object(state, "recent").retain(|at, _| at.parse::<i64>().is_ok_and(|at| at >= oldest));
}

// ---- 内存 ----

/// 一个进程；字节数只对与 SSH 有关的进程读取。
#[derive(Clone, Debug, Default)]
struct Proc {
    pid: i64,
    ppid: i64,
    sshd: bool,
    /// logind 会话号（所在 cgroup 为 session-N.scope）。
    session: String,
}

fn is_sshd(comm: &str) -> bool {
    matches!(comm, "sshd" | "sshd-session" | "sshd-auth")
}

/// /proc/<pid>/cgroup 中的 logind 会话号。
fn session_of(cgroup: &str) -> String {
    cgroup
        .split(['/', '\n'])
        .find_map(|p| p.strip_prefix("session-").and_then(|p| p.strip_suffix(".scope")))
        .unwrap_or("")
        .to_string()
}

/// 与 SSH 有关的进程归到会话：键是 logind 会话号，没有 logind 时用会话 sshd 的进程号；监听进程归到空键。
/// ssh_sessions 是由 sshd 建立的 logind 会话。
fn group(procs: &[Proc], ssh_sessions: &BTreeSet<String>) -> BTreeMap<String, Vec<Proc>> {
    let by_pid: BTreeMap<i64, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut out: BTreeMap<String, Vec<Proc>> = BTreeMap::new();
    for p in procs {
        // 最靠近监听进程的 sshd 祖先（含自身）就是这个连接的会话进程。
        let mut chain = Vec::new();
        let (mut at, mut depth) = (Some(p), 0);
        while let Some(q) = at.filter(|_| depth < 64) {
            if q.sshd {
                chain.push(q.pid);
            }
            at = by_pid.get(&q.ppid).copied();
            depth += 1;
        }
        let key = if ssh_sessions.contains(&p.session) {
            p.session.clone()
        } else if p.session.is_empty() && !chain.is_empty() {
            // 链的末尾是监听进程，前一个才是会话；监听进程直接启动的其他程序（如容器入口脚本）不是 SSH 登录。
            match chain.len() {
                1 if p.sshd => String::new(),
                1 => continue,
                n => chain[n - 2].to_string(),
            }
        } else if p.sshd {
            String::new()
        } else {
            continue;
        };
        out.entry(key).or_default().push(p.clone());
    }
    out
}

fn field(text: &str, name: &str) -> Option<i64> {
    text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse().ok())
}

/// 进程占用：PSS（共享内存按比例分摊）；读不到时退回 RSS。
fn proc_bytes(pid: i64) -> i64 {
    let kib = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .ok()
        .and_then(|t| field(&t, "Pss"))
        .or_else(|| std::fs::read_to_string(format!("/proc/{pid}/status")).ok().and_then(|t| field(&t, "VmRSS")));
    kib.unwrap_or(0) * 1024
}

/// 本 PID 命名空间内的进程；宿主机上不计入容器里的 sshd。
fn scan() -> Vec<Proc> {
    let own = std::fs::read_link("/proc/self/ns/pid").ok();
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else { continue };
        let base = entry.path();
        if std::fs::read_link(base.join("ns/pid")).ok() != own {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(base.join("comm")) else { continue };
        let status = std::fs::read_to_string(base.join("status")).unwrap_or_default();
        let cgroup = std::fs::read_to_string(base.join("cgroup")).unwrap_or_default();
        out.push(Proc { pid, ppid: field(&status, "PPid").unwrap_or(0), sshd: is_sshd(comm.trim()), session: session_of(&cgroup) });
    }
    out
}

/// logind 的会话文件：会话号 → 字段（只取由 sshd 建立的）。
fn logind() -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir("/run/systemd/sessions").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".ref") {
            continue;
        }
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let fields: BTreeMap<String, String> = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        if fields.get("SERVICE").is_some_and(|s| s == "sshd") {
            out.insert(name, fields);
        }
    }
    out
}

fn dying(path: &str) -> Option<i64> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| l.strip_prefix("nr_dying_descendants ")?.trim().parse().ok())
}

fn in_container() -> bool {
    Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
}

/// 当前内存占用。live 是登录日志中的进程号 → 密钥与来源，用来给会话标明来源。
fn memory(live: &mut Map<String, Value>) -> Value {
    if cfg!(target_os = "macos") {
        return memory_ps();
    }
    let sessions = logind();
    let procs = scan();
    let alive: BTreeSet<String> = procs.iter().filter(|p| p.sshd).map(|p| p.pid.to_string()).collect();
    live.retain(|pid, _| alive.contains(pid));
    let (mut sshd, mut programs) = (0, 0);
    let mut rows: Vec<Value> = Vec::new();
    for (key, members) in group(&procs, &sessions.keys().cloned().collect()) {
        let (mut own, mut inside, mut count) = (0, 0, 0);
        for p in &members {
            let bytes = proc_bytes(p.pid);
            if p.sshd {
                own += bytes;
            } else {
                inside += bytes;
                count += 1;
            }
        }
        sshd += own;
        programs += inside;
        if key.is_empty() {
            continue;
        }
        let info = sessions.get(&key);
        let text = |f: &str| info.and_then(|i| i.get(f)).cloned().unwrap_or_default();
        let login = members.iter().find_map(|p| live.get(&p.pid.to_string())).cloned().unwrap_or(Value::Null);
        // 有 logind 时，对不上会话也没有登录记录的是尚未完成认证的连接，只计内存，不算会话。
        if info.is_none() && login.is_null() && !sessions.is_empty() {
            continue;
        }
        let since = info.and_then(|i| i.get("REALTIME")).and_then(|r| r.parse::<f64>().ok()).map(|us| us / 1e6).or(login["at"].as_f64());
        rows.push(json!({
            "id": key, "user": text("USER"), "key": login["key"], "since": since, "sshd": own, "programs": inside, "processes": count,
            "source": login["source"].as_str().map(str::to_string).unwrap_or_else(|| text("REMOTE_HOST")),
        }));
    }
    let count = rows.len();
    rows.sort_by_key(|r| std::cmp::Reverse(r["sshd"].as_i64().unwrap_or(0) + r["programs"].as_i64().unwrap_or(0)));
    rows.truncate(MAX_SESSIONS);
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    // 容器里看到的是宿主机的 Percpu，不能算到容器头上。
    let kib = |name: &str| if in_container() { None } else { field(&meminfo, name).map(|k| k * 1024) };
    json!({
        "sshd": sshd, "programs": programs, "sessions": count, "rows": rows,
        "percpu": kib("Percpu"), "total": kib("MemTotal"),
        "dying": dying("/sys/fs/cgroup/cgroup.stat"), "dying_login": dying("/sys/fs/cgroup/user.slice/cgroup.stat"),
    })
}

/// macOS：没有 PSS、cgroup 与 Percpu，只按 RSS 统计 sshd 及其子进程。
fn memory_ps() -> Value {
    let Some(out) = agent::run(&["ps", "-axo", "pid=,ppid=,rss=,comm="], 20).filter(|o| o.code == 0) else { return Value::Null };
    let mut rss = BTreeMap::new();
    let mut procs = Vec::new();
    for line in out.stdout.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [pid, ppid, kib, comm, ..] = words.as_slice() else { continue };
        let (Ok(pid), Ok(ppid), Ok(kib)) = (pid.parse::<i64>(), ppid.parse::<i64>(), kib.parse::<i64>()) else { continue };
        let name = comm.trim_end_matches(':').rsplit('/').next().unwrap_or("");
        rss.insert(pid, kib * 1024);
        procs.push(Proc { pid, ppid, sshd: is_sshd(name), session: String::new() });
    }
    let groups = group(&procs, &BTreeSet::new());
    let sum = |sshd: bool| groups.values().flatten().filter(|p| p.sshd == sshd).map(|p| rss[&p.pid]).sum::<i64>();
    json!({
        "sshd": sum(true), "programs": sum(false), "sessions": groups.keys().filter(|k| !k.is_empty()).count(), "rows": [],
        "percpu": null, "total": null, "dying": null, "dying_login": null, "rss": true,
    })
}

const PEAKS: [&str; 4] = ["sshd", "programs", "percpu", "dying"];

/// 记下当天的采样峰值。
fn peak(state: &mut Map<String, Value>, memory: &Value, now: f64) {
    let peaks = object(object(object(state, "days"), &day_key(now)), "peak");
    for key in PEAKS {
        if let Some(value) = memory[key].as_i64() {
            let old = peaks.get(key).and_then(Value::as_i64).unwrap_or(value);
            peaks.insert(key.into(), json!(old.max(value)));
        }
    }
}

// ---- 回执 ----

/// 本机账户 authorized_keys 里的公钥备注：指纹 → 备注。
fn key_names() -> BTreeMap<String, String> {
    let homes = std::fs::read_dir(if cfg!(target_os = "macos") { "/Users" } else { "/home" }).into_iter().flatten().flatten().map(|e| e.path());
    let mut out = BTreeMap::new();
    for home in homes.chain([std::path::PathBuf::from("/root")]) {
        let text = std::fs::read_to_string(home.join(".ssh/authorized_keys")).unwrap_or_default();
        out.extend(text.lines().filter_map(key_name));
    }
    out
}

/// authorized_keys 的一行（前面可能有选项）：（指纹, 备注）。
fn key_name(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let at = ["ssh-ed25519 ", "ssh-rsa ", "ecdsa-sha2-", "sk-ssh-ed25519@", "sk-ecdsa-sha2-"].iter().filter_map(|k| line.find(k)).min()?;
    let key = &line[at..];
    let name = key.splitn(3, ' ').nth(2)?.trim();
    (!name.is_empty()).then(|| (crate::ssh_access::fingerprint(key), name.to_string()))
}

/// `密钥 来源` → 次数，按次数从多到少。
fn ranked(counts: BTreeMap<String, i64>) -> Vec<Value> {
    let mut rows: Vec<(String, i64)> = counts.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.into_iter()
        .map(|(pair, n)| {
            let (key, source) = pair.split_once(' ').unwrap_or((&pair, ""));
            json!({"key": key, "source": source, "count": n})
        })
        .collect()
}

fn add<'a>(counts: &mut BTreeMap<String, i64>, by: impl IntoIterator<Item = (&'a String, &'a Value)>) {
    for (pair, n) in by {
        *counts.entry(pair.clone()).or_default() += n.as_i64().unwrap_or(0);
    }
}

fn summary(state: &Map<String, Value>, now: f64, names: &BTreeMap<String, String>) -> Value {
    let empty = Map::new();
    let days = state.get("days").and_then(Value::as_object).unwrap_or(&empty);
    let mut dates: Vec<&String> = days.keys().collect();
    dates.sort();
    let daily: Vec<Value> = dates.iter().map(|d| {
        let row = &days[*d];
        json!({"day": d, "ok": row["ok"].as_i64().unwrap_or(0), "failed": row["failed"].as_i64().unwrap_or(0), "peak": row["peak"]})
    }).collect();
    let today = days.get(&day_key(now)).unwrap_or(&Value::Null);
    let first = day_key(now - (RECENT_DAYS as f64 - 1.0) * 86400.0);
    let (mut hour, mut recent, mut of_today) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    add(&mut of_today, today["by"].as_object().unwrap_or(&empty));
    for date in dates.iter().filter(|d| ***d >= first) {
        add(&mut recent, days[*date]["by"].as_object().unwrap_or(&empty));
    }
    // 只算整桶落在 1 小时内的：最多少算 1 分钟，不会多算而误触提醒。
    for (at, by) in state.get("recent").and_then(Value::as_object).unwrap_or(&empty) {
        if at.parse::<i64>().is_ok_and(|at| at >= now as i64 - HOUR && at <= now as i64) {
            add(&mut hour, by.as_object().unwrap_or(&empty));
        }
    }
    let used: BTreeSet<&str> = recent.keys().chain(hour.keys()).filter_map(|p| p.split(' ').next()).collect();
    let names: BTreeMap<&String, &String> = names.iter().filter(|(k, _)| used.contains(k.as_str())).collect();
    json!({
        "today": {"ok": today["ok"].as_i64().unwrap_or(0), "failed": today["failed"].as_i64().unwrap_or(0), "by": ranked(of_today), "peak": today["peak"]},
        "hour": {"ok": hour.values().sum::<i64>(), "by": ranked(hour)},
        "recent": {"days": RECENT_DAYS, "by": ranked(recent)},
        "daily": daily, "names": names,
        "log_error": state.get("log_error").cloned().unwrap_or(Value::Null),
        "memory": state.get("memory").cloned().unwrap_or(Value::Null),
        "updated": state.get("updated").cloned().unwrap_or(Value::Null),
        "tz": strftime_local("%Z", now),
    })
}

/// 读一次日志与内存并累计；定时器和控制端可能同时执行，用文件锁串行。
fn run_once() -> R<Value> {
    let (state, now) = {
        let _lock = agent::Lock::acquire(LOCK_PATH)?;
        let mut state = agent::load_json(STATE_PATH);
        let now = crate::util::now();
        match read_logs(&mut state, now) {
            Ok(lines) => {
                accumulate(&mut state, &lines, now);
                state.insert("log_error".into(), Value::Null);
            }
            Err(e) => {
                state.insert("log_error".into(), json!(e));
            }
        }
        // 没有新登录时也从当前时刻续读，避免游标失效后重读旧日志。
        if state.get("last_at").is_none() {
            state.insert("last_at".into(), json!(now - BACKFILL));
        }
        let memory = memory(object(&mut state, "live"));
        peak(&mut state, &memory, now);
        state.insert("memory".into(), memory);
        state.insert("updated".into(), json!(now));
        agent::atomic_write(STATE_PATH, &Value::Object(state.clone()).to_string(), 0o600)?;
        (state, now)
    };
    Ok(summary(&state, now, &key_names()))
}

pub fn installed() -> bool {
    Path::new(CONFIG_PATH).exists()
}

/// 供流量读取顺带回传：已安装时返回本次统计；任何失败都不影响流量读取。
pub fn piggyback() -> Option<Value> {
    installed().then(run_once)?.ok()
}

fn has_systemd() -> bool {
    Path::new("/run/systemd/system").exists()
}

fn install() -> R<Value> {
    agent::atomic_write(CONFIG_PATH, "{\"version\": 1}\n", 0o644)?;
    // 没有 systemd 的容器与 macOS 不装定时器，由控制端每次读取时累计。
    if has_systemd() {
        agent::atomic_write(SERVICE_PATH, &service_source(&agent::self_path()), 0o644)?;
        agent::atomic_write(TIMER_PATH, TIMER_SOURCE, 0o644)?;
        for args in [vec!["daemon-reload"], vec!["enable", "--now", TIMER_NAME]] {
            agent::systemctl_ok(&args)?;
        }
    }
    Ok(json!({"installed": true, "timer": has_systemd(), "usage": run_once()?}))
}

/// 停用定时器并删除单元和配置；累计数据保留，重新安装后接着用。
fn uninstall() -> R<Value> {
    if has_systemd() {
        agent::systemctl(&["disable", "--now", TIMER_NAME]);
    }
    for path in [TIMER_PATH, SERVICE_PATH, CONFIG_PATH] {
        let _ = std::fs::remove_file(path);
    }
    if has_systemd() {
        agent::systemctl(&["daemon-reload"]);
    }
    Ok(json!({"installed": false, "kept": STATE_PATH}))
}

fn act(action: &str, _task: &Map<String, Value>, as_json: bool) -> R<Value> {
    match action {
        "install" => install(),
        "uninstall" => uninstall(),
        _ if !installed() => Ok(json!({"installed": false})),
        "status" => {
            let timer = agent::systemctl(&["is-active", TIMER_NAME]).map(|o| o.stdout.trim().to_string());
            let usage = summary(&agent::load_json(STATE_PATH), crate::util::now(), &key_names());
            Ok(json!({"installed": true, "timer": timer, "usage": usage}))
        }
        "run" => {
            let usage = run_once()?;
            if !as_json {
                agent::log(&format!("今日登录 {} 次，失败 {} 次；近 1 小时 {} 次", usage["today"]["ok"], usage["today"]["failed"], usage["hour"]["ok"]));
            }
            Ok(json!({"installed": true, "usage": usage}))
        }
        other => Err(err(format!("未知操作 {other}"))),
    }
}

pub fn main(args: &[String]) -> i32 {
    agent::main("ssh_logins_agent", &["run", "status", "install", "uninstall"], args, act)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "SHA256:0qrXzWHg/x/G6TErU9hzHlwFbN9CeBwyWdUaoTsReGk";

    fn ok(at: f64, pid: i64, ip: &str) -> Line {
        Line { at, pid, text: format!("Accepted publickey for root from {ip} port 50001 ssh2: ED25519 {KEY}") }
    }

    fn bad(at: f64, pid: i64, text: &str) -> Line {
        Line { at, pid, text: text.into() }
    }

    #[test]
    fn journal_lines() {
        let line = journal_line("1767323045.123456 sshd[1234]: Accepted publickey for root from 10.0.0.7 port 5 ssh2: ED25519 SHA256:abc").unwrap();
        assert_eq!((line.at, line.pid), (1767323045.123456, 1234));
        assert_eq!(event(&line.text), Some(Event::Accepted("SHA256:abc".into(), "10.0.0.7".into())));
        assert!(journal_line("1767323045.4 sshd-session[1]: x").is_some());
        assert!(journal_line("1767323045.4 cron[1]: x").is_none());
        assert!(journal_line("-- cursor: s=ab12;i=34").is_none());
    }

    #[test]
    fn events() {
        assert_eq!(event("Accepted password for u from ::1 port 2 ssh2"), Some(Event::Accepted("password".into(), "::1".into())));
        for text in [
            "Invalid user bob from 10.0.0.1 port 50002",
            "Failed password for root from 10.0.0.1 port 1 ssh2",
            "Connection closed by authenticating user root 10.0.0.1 port 50003 [preauth]",
            "Connection reset by authenticating user root 10.0.0.1 port 50004 [preauth]",
            "Connection closed by invalid user bob 10.0.0.1 port 50002 [preauth]",
        ] {
            assert_eq!(event(text), Some(Event::Failed), "{text}");
        }
        // hb 的线路探测和正常断开都不是登录。
        for text in ["Received disconnect from 10.0.0.1 port 50005:11: hb route probe [preauth]", "Connection closed by 10.0.0.1 port 5", "Server listening on :: port 22."] {
            assert_eq!(event(text), None, "{text}");
        }
    }

    #[test]
    fn times() {
        assert_eq!(iso_time("1970-01-02T00:00:00Z"), Some(86400.0));
        assert_eq!(iso_time("2026-01-02T11:04:05.5+08:00"), Some(1767323045.5));
        assert_eq!(iso_time("2026-01-02 03:04:05.500000+0000"), Some(1767323045.5));
        assert_eq!(iso_time("2026-01-01T22:04:05-05:00"), Some(1767323045.0));
        assert_eq!(iso_time("昨天"), None);
        // 传统格式按本地时间解析，年份取不晚于当前时间的最近一年。
        let now = local_time(2027, 1, 1, (0, 5, 0.0));
        let line = syslog_line("Dec 31 23:59:58 host sshd[12]: Invalid user a from b port 1", now).unwrap();
        assert_eq!((line.at, line.pid), (local_time(2026, 12, 31, (23, 59, 58.0)), 12));
        assert_eq!(syslog_line("Jan  1 00:01:02 host sshd[12]: x", now).unwrap().at, local_time(2027, 1, 1, (0, 1, 2.0)));
        assert!(syslog_line("2026-01-02T11:04:05+08:00 host sshd-session[9]: x", now).is_some());
        assert!(syslog_line("Jan  1 00:01:02 host sudo: x", now).is_none());
        let mac = r#"{"timestamp":"2026-01-02 03:04:05.500000+0000","processID":7,"eventMessage":"Accepted publickey for u from h port 1 ssh2: ED25519 SHA256:x"}"#;
        assert_eq!(unified_line(mac).unwrap().at, 1767323045.5);
    }

    #[test]
    fn counts_by_day_hour_and_source() {
        let now = local_time(2026, 1, 2, (12, 0, 0.0));
        let mut state = Map::new();
        accumulate(&mut state, &[ok(now - 86400.0, 1, "a"), ok(now - 7200.0, 2, "a"), ok(now - 60.0, 3, "a"), ok(now - 30.0, 4, "b")], now);
        accumulate(&mut state, &[ok(now - 10.0, 5, "a")], now);
        let s = summary(&state, now, &BTreeMap::from([(KEY.to_string(), "hf:x".to_string()), ("SHA256:unused".into(), "y".into())]));
        assert_eq!((s["today"]["ok"].clone(), s["hour"]["ok"].clone()), (json!(4), json!(3)));
        assert_eq!(s["today"]["by"][0], json!({"key": KEY, "source": "a", "count": 3}));
        assert_eq!(s["recent"]["by"][0]["count"], 4);
        assert_eq!(s["daily"].as_array().unwrap().iter().map(|d| d["ok"].as_i64().unwrap()).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(s["names"], json!({KEY: "hf:x"}));
        assert_eq!(state["last_at"], json!(now - 10.0));
    }

    /// 一次连接的多条失败只算一次，跨两次读取也不重复；最终登录成功的不算失败。
    /// 近 1 小时不多算窗口外的登录；认证途中断开也算失败。
    #[test]
    fn hour_window_and_disconnects() {
        let now = 1767323356.0;
        let lines = [ok(now - 3700.0, 1, "192.0.2.1"), ok(now - 3601.0, 2, "192.0.2.1"), ok(now - 3500.0, 3, "192.0.2.1"), ok(now - 1.0, 4, "192.0.2.1"),
            bad(now - 5.0, 5, "Disconnected from authenticating user root 192.0.2.9 port 1 [preauth]"),
            bad(now - 4.0, 6, "Disconnected from 192.0.2.9 port 1 [preauth]"), bad(now - 3.0, 4, "Disconnected from user root 192.0.2.1 port 1")];
        let mut state = Map::new();
        accumulate(&mut state, &lines, now);
        let got = summary(&state, now, &BTreeMap::new());
        assert_eq!(got["hour"]["ok"], 2);
        assert_eq!(got["daily"].as_array().unwrap().iter().map(|d| d["failed"].as_i64().unwrap()).sum::<i64>(), 1);
    }

    #[test]
    fn failures_once_per_connection() {
        let now = local_time(2026, 1, 2, (12, 0, 0.0));
        let mut state = Map::new();
        accumulate(&mut state, &[
            bad(now - 9.0, 7, "Invalid user bob from h port 1"), bad(now - 8.0, 8, "Failed password for root from h port 1 ssh2"), ok(now - 7.0, 8, "h"),
        ], now);
        accumulate(&mut state, &[bad(now - 6.0, 7, "Connection closed by invalid user bob h port 1 [preauth]")], now);
        let s = summary(&state, now, &BTreeMap::new());
        assert_eq!((s["today"]["ok"].clone(), s["today"]["failed"].clone()), (json!(1), json!(1)));
        accumulate(&mut state, &[], now);
        accumulate(&mut state, &[bad(now - 5.0, 7, "Invalid user x from h port 1")], now);
        assert_eq!(summary(&state, now, &BTreeMap::new())["today"]["failed"], 2);
    }

    #[test]
    fn old_data_is_dropped_and_pairs_capped() {
        let now = local_time(2026, 1, 2, (12, 0, 0.0));
        let mut state = Map::new();
        state.insert("days".into(), json!({"2000-01-01": {"ok": 1}}));
        let lines: Vec<Line> = (0..MAX_PAIRS as i64 + 50).map(|i| ok(now - 100.0, i, &format!("ip{i}"))).collect();
        accumulate(&mut state, &lines, now);
        assert!(state["days"].get("2000-01-01").is_none());
        let s = summary(&state, now, &BTreeMap::new());
        assert_eq!(s["today"]["ok"], MAX_PAIRS as i64 + 50);
        assert_eq!(s["today"]["by"][0], json!({"key": "其他", "source": "其他", "count": 50}));
        accumulate(&mut state, &[], now + 2.0 * HOUR as f64);
        assert!(state["recent"].as_object().unwrap().is_empty());
    }

    /// auth.log：重复读取、写到一半的行、改名轮转和截断都不重复也不遗漏。
    #[test]
    fn auth_log_resumes() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("hf-ssh-logins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.log");
        let p = path.to_str().unwrap().to_string();
        let now = 1767323055.0;
        let row = |n: i64| format!("2026-01-02T03:04:05Z host sshd[{n}]: Accepted publickey for u from h port 1 ssh2: ED25519 SHA256:x\n");
        let pids = |lines: Vec<Line>| lines.iter().map(|l| l.pid).collect::<Vec<_>>();
        let append = |text: &str| std::fs::OpenOptions::new().append(true).create(true).open(&path).unwrap().write_all(text.as_bytes()).unwrap();
        let mut state = Map::new();
        // 首次只取最近一天。
        append(&format!("2025-12-01T00:00:00Z host sshd[9]: x\n{}{}", row(1), row(2).trim_end()));
        assert_eq!(pids(auth_log(&mut state, &p, now).unwrap()), [1]);
        append("\n");
        assert_eq!(pids(auth_log(&mut state, &p, now).unwrap()), [2]);
        assert!(auth_log(&mut state, &p, now).unwrap().is_empty());
        append(&row(3));
        std::fs::rename(&path, dir.join("auth.log.1")).unwrap();
        append(&row(4));
        assert_eq!(pids(auth_log(&mut state, &p, now).unwrap()), [3, 4]);
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
        assert!(auth_log(&mut state, &p, now).unwrap().is_empty());
        append(&row(5));
        assert_eq!(pids(auth_log(&mut state, &p, now).unwrap()), [5]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn grouping() {
        let p = |pid, ppid, sshd, session: &str| Proc { pid, ppid, sshd, session: session.into() };
        // 有 logind：监听 10；会话 3 是 sshd 20 → sshd 21 → bash 22；会话 4 的 sshd 已退出，留下后台程序 30；会话 9 是本地登录。
        let procs = [p(1, 0, false, ""), p(10, 1, true, ""), p(20, 10, true, "3"), p(21, 20, true, "3"), p(22, 21, false, "3"),
            p(30, 1, false, "4"), p(40, 1, false, "9"), p(50, 1, false, "")];
        let got = group(&procs, &BTreeSet::from(["3".to_string(), "4".to_string()]));
        let ids = |k: &str| got[k].iter().map(|p| p.pid).collect::<Vec<_>>();
        assert_eq!(got.keys().collect::<Vec<_>>(), ["", "3", "4"]);
        assert_eq!((ids(""), ids("3"), ids("4")), (vec![10], vec![20, 21, 22], vec![30]));
        // 没有 logind（容器）：按会话 sshd 的进程号分组。
        let procs = [p(7, 1, true, ""), p(8, 7, true, ""), p(9, 8, true, ""), p(11, 9, false, ""), p(12, 11, false, ""), p(13, 7, false, ""), p(14, 13, false, "")];
        let got = group(&procs, &BTreeSet::new());
        assert_eq!(got.keys().collect::<Vec<_>>(), ["", "8"]);
        assert_eq!(got["8"].len(), 4);
        assert_eq!(session_of("0::/user.slice/user-0.slice/session-12.scope\n"), "12");
        assert_eq!(session_of("0::/system.slice/ssh.service\n"), "");
    }

    #[test]
    fn peaks_and_fields() {
        let now = 1767323055.0;
        let mut state = Map::new();
        for (sshd, percpu) in [(5, json!(9)), (8, json!(null)), (2, json!(3))] {
            peak(&mut state, &json!({"sshd": sshd, "programs": 1, "percpu": percpu, "dying": null}), now);
        }
        assert_eq!(state["days"][&day_key(now)]["peak"], json!({"sshd": 8, "programs": 1, "percpu": 9}));
        assert_eq!(field("Rss:   4000 kB\nPss:   1500 kB\nPss_Anon: 500 kB\n", "Pss"), Some(1500));
        assert_eq!(field("", "Pss"), None);
    }

    #[test]
    fn names_from_authorized_keys() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let want = crate::ssh_access::fingerprint(key);
        assert_eq!(key_name(&format!("{key} hf:a b")), Some((want.clone(), "hf:a b".into())));
        assert_eq!(key_name(&format!("restrict,command=\"x y\" {key} probe")), Some((want, "probe".into())));
        assert_eq!(key_name(key), None);
        assert_eq!(key_name(&format!("# {key} off")), None);
    }

    /// 读不到日志时保留原因，不冒充 0 次登录。
    #[test]
    fn log_error_is_reported() {
        let state = json!({"log_error": "没有可读的 sshd 日志"}).as_object().unwrap().clone();
        assert_eq!(summary(&state, 1767323055.0, &BTreeMap::new())["log_error"], "没有可读的 sshd 日志");
    }

    #[test]
    fn unit() {
        assert!(service_source("/root/.local/bin/hb").contains("ExecStart=/root/.local/bin/hb internal ssh-logins-agent run\n"));
    }
}
