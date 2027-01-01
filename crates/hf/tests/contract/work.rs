//! 约定：hb work 在真实的临时 Git 仓库上的输出与状态库。
//!
//! 沙盒里建一个本地裸仓库作远端、一个主仓库和几种附属工作树（已合入、未合入、有改动、游离、补丁等价、锁定、目录缺失、中文名），
//! 再放一份 Claude 会话记录和一个 Codex 状态库。每组命令都从同一份状态目录出发，记录 stdout、stderr、退出码、
//! work.sqlite 的内容与工作树目录；会删除工作树的场景每次都从同一份模板恢复仓库目录。时间戳、票据号和回收区路径不参与比较。
//! 期望值在 golden/snapshots/work.json。
//!
//! 只读命令用的状态由被测程序自己采集。

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, hf_bin, run_command};
use crate::session::{has_part, rglob, sorted_json};

/// 每次运行都会变化的字段：时间、票据号、回收区路径、CPU 采样，以及随宿主进程变化的进程信息。
const VOLATILE: &[&str] = &[
    "observed_at",
    "process_at",
    "expires",
    "token",
    "last_seen",
    "disk_at",
    "trash",
    "time",
    "cpu_percent",
    "cpu_seconds",
    "started",
    "pid",
    "ppid",
    "rss",
    "pss",
    "unreadable_ignored",
    "process_unknown",
];
const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@x"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@x"),
    ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

/// 进程扫描会看到宿主上的全部进程，正在退出的进程读不到工作目录和命令行时会让清理判断随时序变化。
/// 有可用的 bwrap 时在新的 PID 命名空间里运行，只看得到测试自己的进程。
fn isolate() -> &'static [String] {
    static PREFIX: OnceLock<Vec<String>> = OnceLock::new();
    PREFIX.get_or_init(|| {
        let Some(bwrap) = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("bwrap")).find(|p| p.is_file()))
        else {
            return vec![];
        };
        let prefix: Vec<String> = [bwrap.display().to_string()]
            .into_iter()
            .chain(["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc"].map(String::from))
            .collect();
        let mut c = Command::new(&prefix[0]);
        c.args(&prefix[1..]).arg("true");
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_command(&mut c, None, Duration::from_secs(20)).code == 0))
            .unwrap_or(false);
        if ok { prefix } else { vec![] }
    })
}

fn scrub(value: &Value, key: &str) -> Value {
    if VOLATILE.contains(&key) {
        return json!("<V>");
    }
    match value {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), scrub(v, k))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|v| scrub(v, key)).collect()),
        _ => value.clone(),
    }
}

/// JSON 输出按结构抹掉易变字段（宿主进程列表会随时变化）；其余文本按正则处理。
fn scrub_text(text: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return serde_json::to_string_pretty(&scrub(&v, "")).unwrap() + "\n";
    }
    static FIELDS: OnceLock<Regex> = OnceLock::new();
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let fields = FIELDS.get_or_init(|| {
        let mut keys = VOLATILE.to_vec();
        keys.sort();
        Regex::new(&format!(r#""({})": [^,\n\]]+"#, keys.join("|"))).unwrap()
    });
    let text = fields.replace_all(text, "\"$1\": <V>");
    TOKEN.get_or_init(|| Regex::new(r"\b[0-9a-f]{32}\b").unwrap()).replace_all(&text, "<TOKEN>").into_owned()
}

/// 默认分隔符（`, ` 与 `: `）的 JSON，非 ASCII 原样写出，保留键的顺序。
fn py_dumps(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let items: Vec<String> = m.iter().map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap(), py_dumps(v))).collect();
            format!("{{{}}}", items.join(", "))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_dumps).collect::<Vec<_>>().join(", ")),
        _ => serde_json::to_string(v).unwrap(),
    }
}

fn git(b: &Sandbox, cwd: &Path, args: &[&str], extra: &[(&str, &str)]) -> String {
    let mut c = Command::new("git");
    c.arg("-C").arg(cwd).args(args).env_clear().envs(&b.env).envs(GIT_ENV.iter().copied()).envs(extra.iter().copied());
    // 模板里的示例钩子随 git 版本增减，会影响文件列表和目录大小。目录不存在时 git 只警告，不用模板。
    c.env("GIT_TEMPLATE_DIR", b.root.join("no-template"));
    let out = c.output().unwrap();
    assert!(out.status.success(), "git {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// 等到下一秒开始。工作树的创建时间取私有 git 目录的诞生时间（整秒），按创建时间排序时同一秒内的先后不确定；
/// 每个工作树各占一秒，排序结果才固定。
fn next_second() {
    let frac = now().fract();
    std::thread::sleep(Duration::from_secs_f64(1.0 - frac + 0.02));
}

/// 远端、主仓库与各种附属工作树。
fn build(b: &Sandbox, work: &Path) {
    fs::create_dir_all(work).unwrap();
    let remote = work.join("remote.git");
    git(b, work, &["init", "-q", "--bare", "-b", "main", p(&remote)], &[]);
    let proj = work.join("proj");
    git(b, work, &["clone", "-q", p(&remote), p(&proj)], &[]);
    git(b, &proj, &["checkout", "-q", "-b", "main"], &[]);
    fs::write(proj.join("a.txt"), "a\n").unwrap();
    fs::write(proj.join(".gitignore"), "build/\n").unwrap();
    git(b, &proj, &["add", "."], &[]);
    git(b, &proj, &["commit", "-q", "-m", "初始"], &[]);
    git(b, &proj, &["push", "-q", "-u", "origin", "main"], &[]);
    git(b, &proj, &["remote", "set-head", "origin", "main"], &[]);
    let wt = work.join("wt");
    // 已合入：分支的提交合并进 main 并推送
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-merged", p(&wt.join("merged"))], &[]);
    fs::write(wt.join("merged/m.txt"), "m\n").unwrap();
    git(b, &wt.join("merged"), &["add", "."], &[]);
    git(b, &wt.join("merged"), &["commit", "-q", "-m", "TASK-7 合并的功能"], &[]);
    git(b, &proj, &["merge", "-q", "--ff-only", "feat-merged"], &[]);
    git(b, &proj, &["push", "-q", "origin", "main"], &[]);
    fs::create_dir(wt.join("merged/build")).unwrap();
    fs::write(wt.join("merged/build/out.bin"), vec![b'x'; 5000]).unwrap();
    // 未合入、无上游
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-open", p(&wt.join("open"))], &[]);
    fs::write(wt.join("open/o.txt"), "o\n").unwrap();
    git(b, &wt.join("open"), &["add", "."], &[]);
    git(b, &wt.join("open"), &["commit", "-q", "-m", "未合入"], &[]);
    // 未合入且已推送（有上游，未推送 0）
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-pushed", p(&wt.join("pushed"))], &[]);
    fs::write(wt.join("pushed/p.txt"), "p\n").unwrap();
    git(b, &wt.join("pushed"), &["add", "."], &[]);
    git(b, &wt.join("pushed"), &["commit", "-q", "-m", "已推送"], &[]);
    git(b, &wt.join("pushed"), &["push", "-q", "-u", "origin", "feat-pushed"], &[]);
    // 有改动
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-dirty", p(&wt.join("dirty")), "main"], &[]);
    fs::write(wt.join("dirty/new.txt"), "n\n").unwrap();
    fs::write(wt.join("dirty/a.txt"), "changed\n").unwrap();
    // 游离 HEAD
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "--detach", p(&wt.join("detached")), "main"], &[]);
    // 补丁等价：在 main 上 cherry-pick
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-equiv", p(&wt.join("equiv"))], &[]);
    fs::write(wt.join("equiv/e.txt"), "e\n").unwrap();
    git(b, &wt.join("equiv"), &["add", "."], &[]);
    git(b, &wt.join("equiv"), &["commit", "-q", "-m", "等价"], &[]);
    let sha = git(b, &wt.join("equiv"), &["rev-parse", "HEAD"], &[]).trim().to_string();
    git(b, &proj, &["cherry-pick", &sha], &[("GIT_COMMITTER_DATE", "2026-01-02T04:00:00Z")]);
    git(b, &proj, &["push", "-q", "origin", "main"], &[]);
    // 锁定
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-locked", p(&wt.join("locked")), "main"], &[]);
    git(b, &proj, &["worktree", "lock", p(&wt.join("locked"))], &[]);
    // 中文名、已合入
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-中文", p(&wt.join("中文树")), "main"], &[]);
    // 目录缺失
    next_second();
    git(b, &proj, &["worktree", "add", "-q", "-b", "feat-gone", p(&wt.join("gone")), "main"], &[]);
    fs::remove_dir_all(wt.join("gone")).unwrap();
    // 孤立目录
    fs::create_dir(wt.join("stray")).unwrap();
    // 外部登记表
    let registry = json!({
        "k1": {"worktree": p(&wt.join("open")), "iid": 12, "status": "retained", "note": "保留"},
        "k2": {"worktree": p(&work.join("nowhere")), "status": "open"},
        "k3": {"worktree": p(&wt.join("pushed")), "status": "cleaned"},
    });
    fs::write(work.join("registry.json"), py_dumps(&registry)).unwrap();
}

const FLEET: &str = r#"[nodes.ctl-linux]
user = "alice"
platform = "linux"

[work]
roots = ["{work}"]
retain_registries = ["{work}/registry.json"]
reclaim_hours = 0
active_minutes = 0
build_processes = ["Xcode"]
requirements = [{prefix = "TASK", short = "t", side = "T"}]
"#;

/// Claude 会话记录（含写文件与 cd 操作）和 Codex 状态库。
fn seed_native(b: &Sandbox, work: &Path) {
    let w = |rel: &str| p(&work.join(rel)).to_string();
    let project = b.home.join(".claude/projects/p1");
    fs::create_dir_all(&project).unwrap();
    let lines = [
        json!({"type": "user", "cwd": w("proj"), "sessionId": "c1"}),
        json!({"type": "assistant", "timestamp": "2026-01-02T03:04:05.250Z", "sessionId": "c1", "cwd": w("proj"),
               "message": {"content": [{"type": "tool_use", "name": "Write", "input": {"file_path": w("wt/merged/x.py")}},
                                       {"type": "tool_use", "name": "Bash",
                                        "input": {"command": format!("cd ../wt/open && ls; git -C \"{}\" status", w("wt/中文树"))}}]}}),
        json!({"type": "assistant", "timestamp": "2026-01-03T00:00:00+08:00", "sessionId": "c1", "cwd": w("proj"),
               "message": {"content": [{"type": "tool_use", "name": "Edit", "input": {"file_path": "rel/y.py"}}]}}),
    ];
    let text: String = lines.iter().map(|x| py_dumps(x) + "\n").collect();
    fs::write(project.join("c1.jsonl"), text + "{\"partial\":").unwrap();
    fs::write(project.join("c2.jsonl"), py_dumps(&json!({"cwd": w("wt/open")})) + "\n").unwrap();
    let codex = b.home.join(".codex");
    fs::create_dir(&codex).unwrap();
    let rollout = codex.join("r1.jsonl");
    let items = [
        json!({"type": "session_meta", "payload": {"id": "x1", "cwd": w("wt/dirty")}}),
        json!({"type": "response_item", "timestamp": "2026-01-04T00:00:00Z",
               "payload": {"type": "function_call", "arguments": py_dumps(&json!({"cmd": ["bash", "-lc", "cd sub"], "workdir": w("wt/dirty")}))}}),
        json!({"type": "response_item", "timestamp": "2026-01-04T00:00:01Z",
               "payload": {"type": "custom_tool_call", "input": format!("*** Begin Patch\n*** Update File: {}\n", w("wt/equiv/e.txt"))}}),
    ];
    fs::write(&rollout, items.iter().map(py_dumps).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    let c = rusqlite::Connection::open(codex.join("state_5.sqlite")).unwrap();
    c.execute("CREATE TABLE threads(id TEXT, cwd TEXT, updated_at INTEGER, title TEXT, name TEXT, rollout_path TEXT)", []).unwrap();
    c.execute(
        "INSERT INTO threads VALUES (?,?,?,?,?,?)",
        rusqlite::params!["x1", w("wt/dirty"), 1767225600, "修复\n标题", "", p(&rollout)],
    )
    .unwrap();
    c.execute("INSERT INTO threads VALUES (?,?,?,?,?,?)", rusqlite::params!["x2", "", 1767225600, "t", "", ""]).unwrap();
    drop(c);
    fs::write(codex.join("session_index.jsonl"), py_dumps(&json!({"id": "x1", "thread_name": "索引里的名字"})) + "\n").unwrap();
}

/// 登记的会话：需求、MR、标题与工作树。
fn seed_sessions(b: &Sandbox, work: &Path) {
    let w = |rel: &str| p(&work.join(rel)).to_string();
    let db = b.state.join("work/work.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut activity = serde_json::Map::new();
    activity.insert(w("wt/dirty"), json!([1, 2, 1.0e12, 0.0]));
    let rows = [
        json!({"id": "claude:c1", "agent": "claude", "reqs": ["TASK-007", "TASK-008", "TASK-009"], "cwd": w("proj"),
               "mrs": [{"url": "https://g.x/a/b/-/merge_requests/3", "number": "3"}, {"url": "https://github.com/a/b/pull/4", "number": "4"}],
               "worktrees": [w("wt/merged")], "history": [], "title": "实现 TASK-008 的功能", "last_seen": 1.0e12, "active": true}),
        json!({"id": "codex:x9", "agent": "codex", "reqs": [], "mrs": [], "worktrees": [], "history": [], "cwd": "",
               "last_seen": 1000.0, "active": false}),
        json!({"id": "codex:x8", "agent": "codex", "reqs": [], "mrs": [], "worktrees": [], "history": [], "cwd": w("wt/dirty"),
               "last_seen": 1.0e12 - 5.0, "active": false, "activity": activity}),
    ];
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, data TEXT NOT NULL);").unwrap();
    for r in rows {
        c.execute("INSERT INTO sessions VALUES (?,?)", rusqlite::params![s(&r["id"]), py_dumps(&r)]).unwrap();
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn sql_value(v: rusqlite::types::ValueRef) -> Value {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) | ValueRef::Blob(t) => {
            let t = String::from_utf8_lossy(t).into_owned();
            if t.starts_with('[') || t.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    return scrub(&v, "");
                }
            }
            json!(t)
        }
    }
}

fn dump_db(b: &Sandbox, start: f64) -> Vec<String> {
    let db = b.state.join("work/work.sqlite");
    if !db.exists() {
        return vec![];
    }
    let c = rusqlite::Connection::open(&db).unwrap();
    let mut out: Vec<Value> = vec![];
    for (table, order) in [
        ("trees", "id"),
        ("sessions", "id"),
        ("cache", "key"),
        ("previews", "json_extract(data, '$.tree.path')"),
        ("evidence", "session, dir"),
        ("transcripts", "path"),
    ] {
        let mut stmt = c.prepare(&format!("SELECT * FROM {table} ORDER BY {order}")).unwrap();
        let n = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let mut values: Vec<Value> = (0..n).map(|i| sql_value(row.get_ref(i).unwrap())).collect();
            if table == "previews" {
                values[0] = json!("<TOKEN>");
            }
            out.push(json!([table, values]));
        }
    }
    // 删除是并行的，事件先后不固定，按内容排序。
    let mut events: Vec<Value> = vec![];
    let mut stmt = c.prepare("SELECT kind, data FROM events").unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let kind: String = row.get(0).unwrap();
        let data: String = row.get(1).unwrap();
        events.push(json!(["events", kind, scrub(&serde_json::from_str(&data).unwrap(), "")]));
    }
    let neutral = |x: &Value| now_neutral(&b.normalize(&sorted_json(x)), start);
    let mut events: Vec<String> = events.iter().map(neutral).collect();
    events.sort();
    out.iter().map(neutral).chain(events).collect()
}

/// 复制目录树：保留符号链接、权限与访问/修改时间。
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let src = e.path();
        let dest = to.join(e.file_name());
        let meta = fs::symlink_metadata(&src).unwrap();
        if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&src).unwrap(), &dest).unwrap();
            continue;
        }
        if meta.is_dir() {
            copy_tree(&src, &dest);
        } else {
            fs::copy(&src, &dest).unwrap();
        }
        copy_times(&src, &dest);
    }
    copy_times(from, to);
}

fn copy_times(src: &Path, dest: &Path) {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(src).unwrap();
    let times = [
        libc::timespec { tv_sec: m.atime() as _, tv_nsec: m.atime_nsec() as _ },
        libc::timespec { tv_sec: m.mtime() as _, tv_nsec: m.mtime_nsec() as _ },
    ];
    let c = std::ffi::CString::new(dest.as_os_str().as_bytes()).unwrap();
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
}

/// 从 1970-01-01 起的天数 → (年, 月, 日)（公历，UTC）。
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// 测试运行期间产生的时间：工作树的创建时间、reflog 与文件修改时间等都取自建仓库的时刻，每次运行都不同。
/// 比较前把落在本次运行时间窗内的时间戳、
/// “月-日 时:分”（沙盒 TZ=UTC）和由它们算出的删除指纹换成占位符。时间窗外的时间（例如固定的提交时间）照原样比较。
fn now_neutral(text: &str, start: f64) -> String {
    static EPOCH: OnceLock<Regex> = OnceLock::new();
    static MINUTE: OnceLock<Regex> = OnceLock::new();
    static FP: OnceLock<Regex> = OnceLock::new();
    let (lo, hi) = (start - 120.0, now() + 120.0);
    let text = EPOCH.get_or_init(|| Regex::new(r"\b1\d{9}(\.\d+)?\b").unwrap()).replace_all(text, |c: &regex::Captures| {
        let v: f64 = c[0].parse().unwrap();
        if (lo..=hi).contains(&v) { "<NOW>".to_string() } else { c[0].to_string() }
    });
    let text = MINUTE.get_or_init(|| Regex::new(r"\b(\d\d)-(\d\d) (\d\d):(\d\d)\b").unwrap()).replace_all(&text, |c: &regex::Captures| {
        let mut t = (lo as i64) / 60 * 60;
        while t <= hi as i64 {
            let (_, m, d) = civil(t.div_euclid(86400));
            let secs = t.rem_euclid(86400);
            if format!("{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60) == c[0] {
                return "<NOW>".to_string();
            }
            t += 60;
        }
        c[0].to_string()
    });
    let text = FP.get_or_init(|| Regex::new(r#"("fingerprint\\?": ?\\?")[0-9a-f]{64}"#).unwrap()).replace_all(&text, "${1}<FP>");
    // 固定的提交、会话时间到现在的天数每天加一。
    static DAYS: OnceLock<Regex> = OnceLock::new();
    DAYS.get_or_init(|| Regex::new(r"\b\d+天前").unwrap()).replace_all(&text, "<N>天前").into_owned()
}

struct Work {
    start: f64,
    b: Sandbox,
    work: PathBuf,
    template: PathBuf,
    home0: PathBuf,
}

/// 只统计文件占用的 du 桩：目录本身在 tmpfs 上不占空间，在 ext4 上每个占 4 KiB，快照不能随 /tmp 的文件系统变化。
const DU: &str = r#"#!/bin/sh
depth=1
for path; do [ "$path" = -s ] && depth=0; done
size() { printf '%s\t%s\n' "$(find "$1" ! -type d -printf '%i %b\n' | sort -u | awk '{ s += $2 * 512 } END { printf "%d", s }')" "$1"; }
if [ "$depth" = 1 ]; then for dir in "$path"/* "$path"/.[!.]*; do [ -d "$dir" ] && [ ! -L "$dir" ] && size "$dir"; done; fi
[ -d "$path" ] && size "$path"
"#;

impl Work {
    fn setup() -> Self {
        let start = now();
        let b = Sandbox::new();
        let work = b.root.join("work");
        let template = b.root.join("template");
        build(&b, &work);
        fs::write(b.config.join("fleet/fleet.toml"), FLEET.replace("{work}", p(&work))).unwrap();
        seed_native(&b, &work);
        seed_sessions(&b, &work);
        // hc 可用且没有终端时，清理才不会因为“hc 不可访问”被阻止。
        b.write("bin/hc", "#!/bin/sh\n[ \"$1\" = ls ] && { echo '{\"terminals\": []}'; exit 0; }\nexit 1\n");
        if cfg!(target_os = "linux") {
            crate::harness::write_exec(&b.bin.join("du"), DU);
        }
        copy_tree(&work, &template);
        copy_tree(&b.state, &b.root.join("state0"));
        let home0 = b.root.join("home0");
        copy_tree(&b.home, &home0);
        Self { start, b, work, template, home0 }
    }

    fn restore(&self, state: &Path, repos: bool) {
        fs::remove_dir_all(&self.b.state).unwrap();
        copy_tree(state, &self.b.state);
        fs::remove_dir_all(&self.b.home).unwrap();
        copy_tree(&self.home0, &self.b.home);
        if repos {
            fs::remove_dir_all(&self.work).unwrap();
            copy_tree(&self.template, &self.work);
        }
    }

    fn hf(&self, argv: &[String], stdin: &str) -> crate::harness::Output {
        let iso = isolate();
        let mut c = Command::new(if iso.is_empty() { hf_bin() } else { iso[0].clone() });
        if !iso.is_empty() {
            c.args(&iso[1..]).arg(hf_bin());
        }
        c.args(argv).env_clear().envs(&self.b.env).current_dir(&self.b.home);
        run_command(&mut c, Some(stdin), Duration::from_secs(120))
    }

    /// 从 `state` 出发依次运行各步，记录输出、work.sqlite 与工作树目录。
    /// unordered：删除并行执行，进度行的先后不固定，比较前排序。
    fn run(&self, steps: &[&[&str]], state: &Path, repos: bool, stdin: &str, unordered: bool) -> Value {
        static TOKEN: OnceLock<Regex> = OnceLock::new();
        let token = TOKEN.get_or_init(|| Regex::new(r#""token": "([0-9a-f]{32})""#).unwrap());
        self.restore(state, repos);
        let mut outs = vec![];
        let mut last_stdout = String::new();
        for step in steps {
            let mut argv: Vec<String> = step.iter().map(|a| a.to_string()).collect();
            if argv.first().map(String::as_str) == Some("@apply") {
                // 用上一步预览得到的票据执行删除
                let tokens = token.captures_iter(&last_stdout).map(|c| c[1].to_string());
                argv =
                    ["work".to_string(), "cleanup-apply".to_string()].into_iter().chain(tokens).chain(argv[1..].iter().cloned()).collect();
            }
            let r = self.hf(&argv, stdin);
            let norm = |t: &str| now_neutral(&scrub_text(&self.b.normalize(t)), self.start);
            let mut stdout = norm(&r.stdout);
            if unordered {
                let mut lines: Vec<&str> = stdout.split('\n').collect();
                lines.sort();
                stdout = lines.join("\n");
            }
            outs.push(json!([r.code, stdout, argparse_neutral(&norm(&r.stderr))]));
            last_stdout = r.stdout;
        }
        let mut exists: Vec<String> = rglob(&self.work)
            .into_iter()
            .filter(|x| !has_part(x, ".git"))
            .map(|x| x.strip_prefix(&self.work).unwrap().display().to_string())
            .collect();
        exists.sort();
        json!({"steps": outs, "db": dump_db(&self.b, self.start), "exists": exists})
    }
}

#[test]
fn work() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("跳过：需要 git");
        return;
    }
    let w = Work::setup();
    let mut snap = Snapshots::open("work");
    let mut compare = |title: &str, steps: &[&[&str]], state: &Path, repos: bool, stdin: &str, unordered: bool| {
        snap.check(title, w.run(steps, state, repos, stdin, unordered));
    };
    let initial = w.b.root.join("state0");
    // 采集：都从同一份初始状态出发
    compare("scan", &[&["work", "scan"]], &initial, false, "", false);
    compare("scan json", &[&["work", "scan", "--json", "--disk"]], &initial, false, "", false);
    compare("trees 空库", &[&["work", "trees"], &["work", "trees", "--json"], &["work", "show", "x"]], &initial, false, "", false);
    // 之后的只读命令都基于同一份采集结果
    w.restore(&initial, false);
    let r = w.hf(&["work".into(), "scan".into(), "--disk".into()], "");
    assert_eq!(r.code, 0, "work scan --disk 失败：{}", r.stderr);
    let scanned = w.b.root.join("state1");
    copy_tree(&w.b.state, &scanned);
    let reads: &[&[&str]] = &[
        &["work", "trees"],
        &["work", "trees", "-a"],
        &["work", "trees", "--json"],
        &["work", "trees", "--unmerged"],
        &["work", "trees", "--sort", "name"],
        &["work", "trees", "--sort=size", "-a"],
        &["work", "trees", "--sort", "mem"],
        &["work", "trees", "--sort", "created"],
        &["work", "trees", "--repo", "PROJ"],
        &["work", "trees", "--idle", "0"],
        &["work", "trees", "--idle", "-1", "--json"],
        &["work", "trees", "--repo", "none"],
        &["work", "show", "merged"],
        &["work", "show", "--json", "中文"],
        &["work", "show", "wt"],
        &["work", "show", "nomatch"],
        &["work", "show", "gone"],
        &["work", "show", "dirty"],
        &["work", "sessions"],
        &["work", "sessions", "--json"],
        &["work", "sessions", "--all"],
    ];
    for argv in reads {
        compare(&argv.join(" "), &[argv], &scanned, false, "", false);
    }
    // 二次采集沿用上次结果（闲置工作树不重新检查）
    compare("再次采集", &[&["work", "scan", "--json"], &["work", "trees", "-a", "--json"]], &scanned, false, "", false);
    // 删除预览与执行
    let wt = |rel: &str| p(&w.work.join(rel)).to_string();
    let (merged, cn) = (wt("wt/merged"), wt("wt/中文树"));
    let (open, proj, locked, gone, equiv, dirty) =
        (wt("wt/open"), wt("proj"), wt("wt/locked"), wt("wt/gone"), wt("wt/equiv"), wt("wt/dirty"));
    compare("预览", &[&["work", "cleanup-preview", &merged]], &scanned, false, "", false);
    compare(
        "预览多个",
        &[&["work", "cleanup-preview", &merged, &open, "/nonexistent", &proj, &locked, &gone, &equiv]],
        &scanned,
        false,
        "",
        false,
    );
    compare("预览可回收", &[&["work", "cleanup-preview", "--reclaimable"]], &scanned, false, "", false);
    compare("预览缺参数", &[&["work", "cleanup-preview"]], &scanned, false, "", false);
    compare("预览后删除", &[&["work", "cleanup-preview", &merged, &cn], &["@apply"]], &scanned, true, "", false);
    compare("票据重复使用", &[&["work", "cleanup-preview", &cn], &["@apply"], &["@apply"]], &scanned, true, "", false);
    compare("无效票据", &[&["work", "cleanup-apply", "nope", "nope2"]], &scanned, false, "", false);
    compare("被阻止的删除", &[&["work", "cleanup-preview", &dirty], &["@apply"]], &scanned, true, "", false);
    // 一键回收
    compare("回收预演", &[&["work", "reclaim", "--dry-run"]], &scanned, false, "", false);
    compare("回收排除", &[&["work", "reclaim", "--dry-run", "--exclude", "中文", "--ex=detached"]], &scanned, false, "", false);
    compare("回收取消", &[&["work", "reclaim"]], &scanned, false, "n\n", false);
    compare("回收执行", &[&["work", "reclaim", "-y", "--no-fetch"], &["work", "trees", "-a"]], &scanned, true, "", true);
    // 用法错误
    let usage: &[&[&str]] = &[
        &["work"],
        &["work", "bogus"],
        &["work", "--bogus"],
        &["work", "trees", "--bogus"],
        &["work", "trees", "x"],
        &["work", "show"],
        &["work", "show", "a", "b"],
        &["work", "trees", "--sort", "x"],
        &["work", "trees", "--idle", "abc"],
        &["work", "trees", "--idle"],
        &["work", "trees", "--json=1"],
        &["work", "cleanup-apply"],
        &["work", "cleanup-preview", "a", "--fetch", "b"],
        &["work", "reclaim", "--exclude"],
        &["work", "trees", "--"],
        &["work", "-h"],
        &["work", "trees", "-h"],
        &["work", "reclaim", "--help"],
        &["work", "scan", "--he"],
        &["work", "trees", "--s"],
        &["work", "show", "-x"],
        &["work", "sessions", "-aa"],
    ];
    for argv in usage {
        compare(&argv.join(" "), &[argv], &scanned, false, "", false);
    }
    snap.finish();
}

/// 用真实票据覆盖预览与执行之间的变动，任何保护命中都不能移走目录。
#[test]
fn cleanup_rechecks_local_guards() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let w = Work::setup();
    let tree = w.work.join("wt/中文树");
    let registry = w.work.join("registry.json");
    let preview = || {
        let out = w.hf(&["work".into(), "cleanup-preview".into(), p(&tree).into()], "");
        assert_eq!(out.code, 0, "{}", out.stderr);
        serde_json::from_str::<Value>(&out.stdout).unwrap()
    };
    let ticket = || {
        let result = preview();
        assert_eq!(result["reasons"], json!([]), "{result}");
        result["token"].as_str().unwrap().to_string()
    };
    let blocked = |token: String, why: &str| {
        let out = w.hf(&["work".into(), "cleanup-apply".into(), token], "");
        assert_eq!(out.code, 1, "{}", out.stdout);
        assert!(out.stdout.contains(why), "{}", out.stdout);
        assert!(tree.join("a.txt").is_file());
    };

    let token = ticket();
    // 同一个路径的普通登记不能覆盖保留记录。
    let data = json!({"a": {"worktree": tree, "status": "retained"}, "b": {"worktree": tree, "status": "open"}});
    fs::write(&registry, data.to_string()).unwrap();
    assert!(preview()["reasons"].to_string().contains("登记保留"));
    blocked(token, "登记保留");
    fs::write(&registry, "{").unwrap();
    assert!(preview()["reasons"].to_string().contains("无法解析保留登记表"));
    fs::write(&registry, "{}").unwrap();

    let token = ticket();
    git(&w.b, &w.work.join("proj"), &["worktree", "lock", p(&tree)], &[]);
    blocked(token, "已锁定");
    git(&w.b, &w.work.join("proj"), &["worktree", "unlock", p(&tree)], &[]);

    let token = ticket();
    fs::create_dir(tree.join("build")).unwrap();
    let note = tree.join("build/手写 记录.txt");
    fs::write(&note, b"").unwrap();
    let result = preview();
    assert_eq!(result["tree"]["ignored_summary"], json!({"count": 1, "bytes": 0, "examples": ["build/手写 记录.txt"]}));
    blocked(token, "Git 忽略项");
    assert!(note.exists());
}
