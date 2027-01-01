//! 约定：看板的插件入口在伪终端中的键盘流程、屏幕文字、执行的命令与拖选复制。
//!
//! 覆盖 Herdr 插件直接打开的四个入口：工作台（`hb board --popup --tab work-trees/work-sessions`）、
//! 一键回收（`hb board --popup --reclaim`）和挂载远程会话（`hb session-picker`）。
//! 测试只通过被测程序的可执行文件调用，在伪终端里发送按键与 SGR 鼠标序列，用 ptyscreen 还原屏幕文字，
//! 读取程序发出的 OSC 52 剪贴板请求。按 AGENTS.md 的要求，全键盘流程与拖选复制的断言都在这里。
//!
//! 帮助与用法错误、固定桩数据下渲染的表格行记在快照 golden/snapshots/board.json。
//! 桩脚本与长常量在 cases/board.json（看板 A 组 board_a.rs 也用它）。
//! 本机会话的 unix socket 由测试线程里的 [`SnapshotServer`] 应答，每次连接回一次快照。
//!
//! 会删除工作树、保存挂载的操作都只发生在沙盒里：仓库、状态目录和配置仓库都是临时的，hc、herdr 是记账的桩。
//! 本模块的公共部分（BoardCase、table_rows 等）供 board_a.rs 复用。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, SubTests, argparse_neutral, hf_bin, squash};
use crate::ptyscreen::Pty;

pub const COLS: u16 = 160;
pub const ROWS: u16 = 45;

// ---- 导出的常量 ----

/// cases/board.json：桩脚本、舰队配置与期望的树行等。
pub fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        let path = crate::harness::data_dir().join("cases/board.json");
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    })
}

/// 导出的字符串常量。
pub fn s(key: &str) -> &'static str {
    data()[key].as_str().unwrap_or_else(|| panic!("cases/board.json 缺少字符串 {key}"))
}

/// 导出的字符串列表。
pub fn list(key: &str) -> Vec<String> {
    data()[key].as_array().unwrap_or_else(|| panic!("cases/board.json 缺少列表 {key}")).iter().map(|v| v.as_str().unwrap().into()).collect()
}

/// 导出的文件表：相对沙盒根的路径 → 内容。
pub fn files(key: &str) -> Vec<(String, String)> {
    data()[key].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

/// 提交时用的固定作者与时间，并忽略宿主的 git 配置。
pub fn git_env() -> Vec<(String, String)> {
    data()["git_env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

pub fn have_git() -> bool {
    static HAVE: OnceLock<bool> = OnceLock::new();
    *HAVE.get_or_init(|| Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success()))
}

/// 没有 git 时跳过。
pub fn skip_without_git() -> bool {
    if !have_git() {
        eprintln!("跳过：需要 git");
        return true;
    }
    false
}

// ---- 屏幕文字 ----

/// 弹层边框之间的文字；没有边框时原样返回。
pub fn inside(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let marks: Vec<usize> = chars.iter().enumerate().filter(|(_, c)| matches!(c, '┃' | '█')).map(|(i, _)| i).collect();
    if marks.len() >= 2 {
        return chars[marks[0] + 1..marks[marks.len() - 1]].iter().collect();
    }
    line.chars().map(|c| if matches!(c, '┃' | '█' | '▌' | '▏') { ' ' } else { c }).collect()
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 目录占用随文件系统不同（ext4 与 overlay 的块大小），大小一律折成 <S>。
/// 前后不能紧接字母、数字、下划线或点。
pub fn size_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?[KMG]").unwrap());
    let mut out = String::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        if before.is_some_and(|c| word_char(c) || c == '.') || after.is_some_and(word_char) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str("<S>");
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// 表头之后到第一个空行（或边框）之间的行，空白折叠；只取弹层边框内的文字。
pub fn table_rows(text: &str, header: &str) -> Vec<String> {
    let mut out = vec![];
    let mut started = false;
    for line in text.split('\n').map(inside) {
        if !started {
            started = line.contains(header);
            continue;
        }
        let t = line.trim();
        if t.is_empty() || t.starts_with(['─', '━', '▄', '┗']) {
            break;
        }
        out.push(size_neutral(&squash(&line)));
    }
    out
}

/// 去掉全部空白与通知边框（▌），用于找可能折行的通知文字。
pub fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && *c != '▌').collect()
}

/// 等 OSC 52 剪贴板请求累计到 `count` 条，最多等 `secs` 秒，返回全部请求。
pub fn wait_osc52(p: &Pty, count: usize, secs: f64) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs_f64(secs);
    while p.osc52().len() < count && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    p.osc52()
}

/// 拼成一行 shell 命令，必要时给参数加引号。
pub fn shlex_join(argv: &[&str]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
                a.to_string()
            } else {
                format!("'{}'", a.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---- 沙盒与伪终端 ----

/// 进程扫描会看到宿主上的全部进程；有可用的 bwrap 时在新的 PID 命名空间里运行。
pub fn isolate() -> Vec<String> {
    static PREFIX: OnceLock<Vec<String>> = OnceLock::new();
    PREFIX
        .get_or_init(|| {
            let prefix: Vec<String> =
                ["bwrap", "--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc"].iter().map(|s| s.to_string()).collect();
            let ok = Command::new(&prefix[0])
                .args(&prefix[1..])
                .arg("true")
                .stdin(std::process::Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success());
            if ok { prefix } else { vec![] }
        })
        .clone()
}

/// 看板用例的沙盒：记账的 hc（ls 没有终端、run 返回固定地址）与记下文字的 wl-copy。
pub struct BoardCase {
    pub b: Sandbox,
}

impl BoardCase {
    pub fn new() -> Self {
        let b = Sandbox::new();
        b.write("bin/hc", s("recording_hc"));
        b.write("bin/wl-copy", s("fake_wl_copy"));
        Self { b }
    }

    /// 在伪终端里打开被测程序（默认尺寸）。
    pub fn open(&self, argv: &[&str], env: &[(&str, &str)]) -> Pty {
        self.open_with(argv, env, None, false, ROWS)
    }

    /// `binary` 为 None 时用被测程序；`isolate` 时在新的 PID 命名空间里运行，避免宿主进程退出影响占用判断。
    pub fn open_with(&self, argv: &[&str], env: &[(&str, &str)], binary: Option<&str>, isolated: bool, rows: u16) -> Pty {
        let mut full: BTreeMap<String, String> = self.b.env.clone();
        full.insert("TERM".into(), "xterm-256color".into());
        full.insert("COLORTERM".into(), "truecolor".into());
        for (k, v) in env {
            full.insert(k.to_string(), v.to_string());
        }
        let bin = binary.map(str::to_string).unwrap_or_else(hf_bin);
        let prefix = if isolated { isolate() } else { vec![] };
        let mut cmd: Vec<&str> = prefix.iter().map(String::as_str).collect();
        cmd.push(&bin);
        cmd.extend_from_slice(argv);
        Pty::spawn_sized(&cmd, &full, &self.b.home, COLS, rows)
    }

    pub fn hc_log(&self) -> String {
        self.b.read("state/hc.log").unwrap_or_default()
    }

    /// state/ 下的记账日志，不存在时为空。
    pub fn state_log(&self, name: &str) -> String {
        self.b.read(&format!("state/{name}")).unwrap_or_default()
    }

    /// 把配置仓库 config/fleet 初始化成提交过一次的 git 仓库。
    pub fn init_fleet_repo(&self) {
        let repo = self.b.config.join("fleet");
        for argv in [&["init", "-q", "-b", "main"][..], &["add", "."], &["commit", "-q", "-m", "init"]] {
            git(&repo, argv, &[]);
        }
    }

    /// 配置仓库最近一次提交的标题。
    pub fn last_commit(&self) -> String {
        git(&self.b.config.join("fleet"), &["log", "-1", "--format=%s"], &[]).trim().to_string()
    }

    pub fn fleet_toml(&self) -> String {
        std::fs::read_to_string(self.b.config.join("fleet/fleet.toml")).unwrap()
    }

    /// 把导出的文件表写进沙盒（`bin/` 下的设为可执行）。
    pub fn write_files(&self, entries: &[(String, String)]) {
        for (rel, content) in entries {
            self.b.write(rel, content);
        }
    }
}

/// 运行 git（带固定的作者、时间并忽略宿主配置），失败时 panic，返回 stdout。
pub fn git(cwd: &Path, argv: &[&str], extra: &[(&str, &str)]) -> String {
    let mut c = Command::new("git");
    c.arg("-C").arg(cwd).args(argv).envs(git_env());
    for (k, v) in extra {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(out.status.success(), "git {argv:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 假 herdr 列出会话时给出的本机会话 socket：每次连接读一次请求、回一行快照。
pub struct SnapshotServer {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SnapshotServer {
    /// 在 `$HB_STATE_DIR/fake-herdr.sock` 上应答导出的 SNAPSHOT。
    pub fn start(b: &Sandbox) -> Self {
        let path = b.state.join("fake-herdr.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let snapshot: Value = serde_json::from_str(s("snapshot")).unwrap();
        let reply = serde_json::to_string(&json!({"id": "x", "result": {"snapshot": snapshot}})).unwrap() + "\n";
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let _ = conn.set_nonblocking(false);
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                        let mut buf = [0u8; 65536];
                        let _ = conn.read(&mut buf);
                        let _ = conn.write_all(reply.as_bytes());
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for SnapshotServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---- 工作台的桩数据 ----

/// 远端、主仓库与各种附属工作树。
fn build_work(work: &Path) {
    std::fs::create_dir_all(work).unwrap();
    let remote = work.join("remote.git");
    let proj = work.join("proj");
    let tmp = Path::new("/");
    git(tmp, &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()], &[]);
    git(tmp, &["clone", "-q", remote.to_str().unwrap(), proj.to_str().unwrap()], &[]);
    git(&proj, &["checkout", "-q", "-b", "main"], &[]);
    std::fs::write(proj.join("a.txt"), "a\n").unwrap();
    std::fs::write(proj.join(".gitignore"), "build/\n").unwrap();
    git(&proj, &["add", "."], &[]);
    git(&proj, &["commit", "-q", "-m", "初始"], &[]);
    git(&proj, &["push", "-q", "-u", "origin", "main"], &[]);
    git(&proj, &["remote", "set-head", "origin", "main"], &[]);
    let wt = work.join("wt");
    let p = |name: &str| wt.join(name).display().to_string();
    // 已合入：分支的提交合并进 main 并推送
    git(&proj, &["worktree", "add", "-q", "-b", "feat-merged", &p("merged")], &[]);
    std::fs::write(wt.join("merged/m.txt"), "m\n").unwrap();
    git(&wt.join("merged"), &["add", "."], &[]);
    git(&wt.join("merged"), &["commit", "-q", "-m", "TASK-7 合并的功能"], &[]);
    git(&proj, &["merge", "-q", "--ff-only", "feat-merged"], &[]);
    git(&proj, &["push", "-q", "origin", "main"], &[]);
    std::fs::create_dir_all(wt.join("merged/build")).unwrap();
    std::fs::write(wt.join("merged/build/out.bin"), vec![b'x'; 5000]).unwrap();
    // 未合入、无上游
    git(&proj, &["worktree", "add", "-q", "-b", "feat-open", &p("open")], &[]);
    std::fs::write(wt.join("open/o.txt"), "o\n").unwrap();
    git(&wt.join("open"), &["add", "."], &[]);
    git(&wt.join("open"), &["commit", "-q", "-m", "未合入"], &[]);
    // 未合入且已推送（有上游，未推送 0）
    git(&proj, &["worktree", "add", "-q", "-b", "feat-pushed", &p("pushed")], &[]);
    std::fs::write(wt.join("pushed/p.txt"), "p\n").unwrap();
    git(&wt.join("pushed"), &["add", "."], &[]);
    git(&wt.join("pushed"), &["commit", "-q", "-m", "已推送"], &[]);
    git(&wt.join("pushed"), &["push", "-q", "-u", "origin", "feat-pushed"], &[]);
    // 有改动
    git(&proj, &["worktree", "add", "-q", "-b", "feat-dirty", &p("dirty"), "main"], &[]);
    std::fs::write(wt.join("dirty/new.txt"), "n\n").unwrap();
    std::fs::write(wt.join("dirty/a.txt"), "changed\n").unwrap();
    // 游离 HEAD
    git(&proj, &["worktree", "add", "-q", "--detach", &p("detached"), "main"], &[]);
    // 补丁等价：在 main 上 cherry-pick
    git(&proj, &["worktree", "add", "-q", "-b", "feat-equiv", &p("equiv")], &[]);
    std::fs::write(wt.join("equiv/e.txt"), "e\n").unwrap();
    git(&wt.join("equiv"), &["add", "."], &[]);
    git(&wt.join("equiv"), &["commit", "-q", "-m", "等价"], &[]);
    let sha = git(&wt.join("equiv"), &["rev-parse", "HEAD"], &[]).trim().to_string();
    git(&proj, &["cherry-pick", &sha], &[("GIT_COMMITTER_DATE", "2026-01-02T04:00:00Z")]);
    git(&proj, &["push", "-q", "origin", "main"], &[]);
    // 锁定
    git(&proj, &["worktree", "add", "-q", "-b", "feat-locked", &p("locked"), "main"], &[]);
    git(&proj, &["worktree", "lock", &p("locked")], &[]);
    // 中文名、已合入
    git(&proj, &["worktree", "add", "-q", "-b", "feat-中文", &p("中文树"), "main"], &[]);
    // 目录缺失
    git(&proj, &["worktree", "add", "-q", "-b", "feat-gone", &p("gone"), "main"], &[]);
    std::fs::remove_dir_all(wt.join("gone")).unwrap();
    // 孤立目录
    std::fs::create_dir_all(wt.join("stray")).unwrap();
    // 外部登记表
    let registry = json!({
        "k1": {"worktree": p("open"), "iid": 12, "status": "retained", "note": "保留"},
        "k2": {"worktree": work.join("nowhere").display().to_string(), "status": "open"},
        "k3": {"worktree": p("pushed"), "status": "cleaned"},
    });
    std::fs::write(work.join("registry.json"), registry.to_string()).unwrap();
}

/// Claude 会话记录（含写文件与 cd 操作）和 Codex 状态库。
fn seed_native(b: &Sandbox, work: &Path) {
    let w = |rel: &str| work.join(rel).display().to_string();
    let project = b.home.join(".claude/projects/p1");
    std::fs::create_dir_all(&project).unwrap();
    let lines = [
        json!({"type": "user", "cwd": w("proj"), "sessionId": "c1"}),
        json!({"type": "assistant", "timestamp": "2026-01-02T03:04:05.250Z", "sessionId": "c1", "cwd": w("proj"),
               "message": {"content": [{"type": "tool_use", "name": "Write", "input": {"file_path": w("wt/merged/x.py")}},
                                       {"type": "tool_use", "name": "Bash",
                                        "input": {"command": format!("cd ../wt/open && ls; git -C \"{}\" status", w("wt/中文树"))}}]}}),
        json!({"type": "assistant", "timestamp": "2026-01-03T00:00:00+08:00", "sessionId": "c1", "cwd": w("proj"),
               "message": {"content": [{"type": "tool_use", "name": "Edit", "input": {"file_path": "rel/y.py"}}]}}),
    ];
    let body: String = lines.iter().map(|l| l.to_string() + "\n").collect::<String>() + "{\"partial\":";
    std::fs::write(project.join("c1.jsonl"), body).unwrap();
    std::fs::write(project.join("c2.jsonl"), json!({"cwd": w("wt/open")}).to_string() + "\n").unwrap();
    let codex = b.home.join(".codex");
    std::fs::create_dir_all(&codex).unwrap();
    let rollout = codex.join("r1.jsonl");
    let arguments = json!({"cmd": ["bash", "-lc", "cd sub"], "workdir": w("wt/dirty")}).to_string();
    let records = [
        json!({"type": "session_meta", "payload": {"id": "x1", "cwd": w("wt/dirty")}}),
        json!({"type": "response_item", "timestamp": "2026-01-04T00:00:00Z", "payload": {"type": "function_call", "arguments": arguments}}),
        json!({"type": "response_item", "timestamp": "2026-01-04T00:00:01Z",
               "payload": {"type": "custom_tool_call", "input": format!("*** Begin Patch\n*** Update File: {}\n", w("wt/equiv/e.txt"))}}),
    ];
    std::fs::write(&rollout, records.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    let c = rusqlite::Connection::open(codex.join("state_5.sqlite")).unwrap();
    c.execute_batch("CREATE TABLE threads(id TEXT, cwd TEXT, updated_at INTEGER, title TEXT, name TEXT, rollout_path TEXT)").unwrap();
    let insert = "INSERT INTO threads VALUES (?1,?2,?3,?4,?5,?6)";
    c.execute(insert, rusqlite::params!["x1", w("wt/dirty"), 1767225600i64, "修复\n标题", "", rollout.display().to_string()]).unwrap();
    c.execute(insert, rusqlite::params!["x2", "", 1767225600i64, "t", "", ""]).unwrap();
    drop(c);
    std::fs::write(codex.join("session_index.jsonl"), json!({"id": "x1", "thread_name": "索引里的名字"}).to_string() + "\n").unwrap();
}

/// 登记的会话：需求、MR、标题与工作树。
fn seed_work_sessions(b: &Sandbox, work: &Path) {
    let w = |rel: &str| work.join(rel).display().to_string();
    let db = b.state.join("work/work.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let rows = [
        json!({"id": "claude:c1", "agent": "claude", "reqs": ["TASK-007", "TASK-008", "TASK-009"], "cwd": w("proj"),
               "mrs": [{"url": "https://g.x/a/b/-/merge_requests/3", "number": "3"}, {"url": "https://github.com/a/b/pull/4", "number": "4"}],
               "worktrees": [w("wt/merged")], "history": [], "title": "实现 TASK-008 的功能", "last_seen": 1.0e12, "active": true}),
        json!({"id": "codex:x9", "agent": "codex", "reqs": [], "mrs": [], "worktrees": [], "history": [], "cwd": "",
               "last_seen": 1000.0, "active": false}),
        json!({"id": "codex:x8", "agent": "codex", "reqs": [], "mrs": [], "worktrees": [], "history": [], "cwd": w("wt/dirty"),
               "last_seen": 1.0e12 - 5.0, "active": false, "activity": {w("wt/dirty"): [1, 2, 1.0e12, 0.0]}}),
    ];
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, data TEXT NOT NULL);").unwrap();
    for r in rows {
        c.execute("INSERT INTO sessions VALUES (?1,?2)", rusqlite::params![r["id"].as_str().unwrap(), r.to_string()]).unwrap();
    }
}

/// 工作台的桩数据：临时仓库与会话，再用被测程序采集一次。
pub fn seed_work(b: &Sandbox) -> PathBuf {
    let work = b.root.join("work");
    build_work(&work);
    let fleet = s("work_fleet").replace("{work}", &work.display().to_string()).replace("{{", "{").replace("}}", "}");
    std::fs::write(b.config.join("fleet/fleet.toml"), fleet).unwrap();
    seed_native(b, &work);
    seed_work_sessions(b, &work);
    // 采集工作树时也隔离进程视图，避免生成受宿主进程时序影响的初始状态。
    let prefix = isolate();
    let bin = hf_bin();
    let mut argv: Vec<&str> = prefix.iter().map(String::as_str).collect();
    argv.extend([bin.as_str(), "work", "scan", "--disk"]);
    let mut c = Command::new(argv[0]);
    c.args(&argv[1..]);
    c.env_clear().envs(&b.env).current_dir(&b.home);
    let out = crate::harness::run_command(&mut c, None, Duration::from_secs(120));
    assert_eq!(out.code, 0, "work scan 失败：{}", out.stderr);
    // 采集会把找不到进程的会话标为不活动；保留一个活动会话供跳转用例使用。
    let c = rusqlite::Connection::open(b.state.join("work/work.sqlite")).unwrap();
    c.execute("UPDATE sessions SET data = json_set(data, '$.active', json('true')) WHERE id = 'claude:c1'", []).unwrap();
    work
}

fn work_case() -> Option<(BoardCase, PathBuf)> {
    if skip_without_git() {
        return None;
    }
    let t = BoardCase::new();
    let work = seed_work(&t.b);
    Some((t, work))
}

// ---- 工作台页签：键盘流程、搜索、排序、子页签与清理 ----

#[test]
fn work_trees_keyboard() {
    let Some((t, work)) = work_case() else { return };
    let mut p = t.open(&["board", "--popup", "--tab", "work-trees"], &[]);
    let text = p.wait("1 个仓库，9 个附属工作树");
    assert!(
        text.contains("↑↓ 选择  Enter 详情  / 搜索  c 预览清理  C 一键回收  o 批量询问  s 排序  r 采集  y 复制行  Y 复制全部  Esc 返回"),
        "{text}"
    );
    assert!(text.contains("按最近活跃排序"), "{text}");
    let rows = table_rows(&text, "名称");
    assert_eq!(
        rows[..3],
        [
            "附属工作树",
            "○ wt/中文树 feat-中文 已合入 0 无远端 <S> - 刚刚·git操作 可回收",
            "○ wt/locked feat-locked 已合入 0 无远端 <S> - 刚刚·git操作 已锁定"
        ]
    );
    assert!(rows.iter().any(|r| r == "主工作树"), "{rows:?}");
    assert!(rows.iter().any(|r| r == "孤立目录与容器"), "{rows:?}");
    // 详情区跟随光标
    let cn = format!("{}/wt/中文树", work.display());
    p.wait_for(&cn, |t| t.contains(&cn), 15.0);
    p.key("down");
    let locked = format!("{}/wt/locked", work.display());
    p.wait_for(&locked, |t| t.contains(&locked), 15.0);
    // Enter 打开详情弹层，Esc 关闭
    p.key("enter");
    p.wait("J 原始记录");
    p.key("escape");
    p.wait_for("详情关闭", |t| !t.contains("J 原始记录"), 15.0);
    // 排序
    p.key("s");
    p.wait("按磁盘排序");
    // 搜索：输入即过滤，Enter 完成，Esc 清除
    p.key("/");
    p.send("feat-merged", 0.5);
    p.wait("搜索“feat-merged”命中 1 行");
    p.key("enter");
    p.key("escape");
    p.wait_for("搜索清除", |t| !t.contains("搜索“"), 15.0);
    // 子页签
    p.key("]");
    p.wait("活动会话");
    p.key("[");
    p.wait("附属工作树");
    // Tab 切换顶层页签：机器页签下有设备角色等子页签
    p.key("tab");
    p.wait("设备角色");
    p.key("shift+tab");
    p.wait("代理会话");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn work_cleanup_delete() {
    let Some((t, work)) = work_case() else { return };
    let mut p = t.open_with(&["board", "--popup", "--tab", "work-trees"], &[], None, true, ROWS);
    p.wait("1 个仓库，9 个附属工作树");
    p.key("/");
    // 等搜索框实际打开后再输入，避免高负载时字符早于焦点丢失。
    p.wait("搜索：多个词用空格分开");
    p.send("feat-中文", 0.5);
    p.wait("命中 1 行");
    p.key("enter");
    p.key("c");
    p.wait("清理预览：");
    let text = p.wait("y 确认删除  Esc 取消");
    assert!(text.contains("可以删除：目录移入回收区后在后台删掉，只注销这一个工作树，分支保留。"), "{text}");
    assert!(work.join("wt/中文树").exists());
    p.key("y");
    // 沙盒路径较长，通知会折成两行：去掉空白与通知边框再找。
    let done = format!("已删除 {}/wt/中文树，分支保留", work.display());
    p.wait_for(&done, |t| compact(t).contains(&compact(&done)), 30.0);
    assert!(!work.join("wt/中文树").exists());
}

#[test]
fn work_blocked_cleanup() {
    let Some((t, work)) = work_case() else { return };
    let mut p = t.open(&["board", "--popup", "--tab", "work-trees"], &[]);
    p.wait("1 个仓库，9 个附属工作树");
    p.key("/");
    p.send("feat-dirty", 0.5);
    p.wait("命中 1 行");
    p.key("enter");
    p.key("c");
    let text = p.wait("不能删除：");
    assert!(text.contains("Esc 返回"), "{text}");
    p.key("y"); // 有阻止原因时 y 无效
    std::thread::sleep(Duration::from_secs(1));
    assert!(work.join("wt/dirty").exists());
    p.key("escape");
    p.wait_for("关闭预览", |t| !t.contains("不能删除"), 15.0);
}

#[test]
fn work_sessions_resume() {
    let Some((t, _work)) = work_case() else { return };
    let mut p = t.open(&["board", "--popup", "--tab", "work-sessions"], &[]);
    let text = p.wait("活动 1 个");
    assert!(
        text.contains("↑↓ 选择  Enter 跳转或恢复  / 搜索  m 查询 MR 状态  o 批量询问  r 采集  y 复制行  Y 复制全部  Esc 返回"),
        "{text}"
    );
    let rows = table_rows(&text, "标题");
    assert_eq!(rows[0], "活动会话");
    assert!(rows[1].starts_with("● 实现 TASK-008 的功能 claude"), "{}", rows[1]);
    // 活动会话没有终端或窗格：报错，不退出
    p.key("enter");
    p.wait("会话没有可跳转的终端或窗格");
    // 搜出原生 Codex 会话并恢复：经 hc 新开终端，弹窗模式下随后关闭看板
    p.key("/");
    p.send("codex:x1", 0.5);
    p.wait("命中 1 行");
    p.key("enter");
    p.key("enter");
    assert_eq!(p.exited(20.0), Some(0), "{}", p.text());
    let log = t.hc_log();
    // 会话标题含中文和空格，只作 Herdr 标签名；hc 终端名只接受 a-z 0-9 - _ .，不能传 --name
    assert!(Regex::new(r"run --bg --json --no-parent --keep --cwd \S+/wt/dirty -- ").unwrap().is_match(&log), "{log}");
    assert!(!log.contains("--name"), "{log}");
    assert!(log.contains("launch --in-hc codex resume x1"), "{log}");
}

#[test]
fn work_drag_copy_in_herdr() {
    let Some((t, _work)) = work_case() else { return };
    let mut p = t.open(&["board", "--popup", "--tab", "work-trees"], &[("HERDR_ENV", "1")]);
    p.wait("1 个仓库，9 个附属工作树");
    p.wait("○ wt/locked");
    let keys = p.find("↑↓ 选择  Enter 详情").unwrap();
    let row = p.find("○ wt/locked").unwrap_or_else(|| panic!("{}", p.text()));
    // 等画面画完再记下：高负载时会分几次输出，过早截取会只得到半行。
    let before = p.settle();
    // 拖选操作提示：松开即复制
    p.drag(keys, (keys.0 + 20, keys.1), true);
    let copied = wait_osc52(&p, 1, 5.0);
    assert!(!copied.is_empty(), "没有 OSC 52");
    assert!(copied.last().unwrap().starts_with("↑↓ 选择  Enter 详情"), "{copied:?}");
    // 跨两行拖选表格：只复制，不打开详情
    p.drag(row, (row.0 + 8, row.1 + 1), true);
    std::thread::sleep(Duration::from_millis(800));
    let copied = p.osc52().last().cloned().unwrap();
    assert!(copied.contains("wt/locked"), "{copied}");
    assert!(copied.contains('\n'), "{copied}");
    assert!(!p.text().contains("J 原始记录"));
    assert!(!p.text().contains("清理预览"));
    assert_eq!(table_rows(&before, "名称"), table_rows(&p.settle(), "名称"));
}

#[test]
fn work_copy_on_select_off() {
    let Some((t, _work)) = work_case() else { return };
    let config = t.b.write("herdr.toml", "[ui]\ncopy_on_select = false\n");
    let config = config.display().to_string();
    let mut p = t.open(&["board", "--popup", "--tab", "work-trees"], &[("HERDR_ENV", "1"), ("HERDR_CONFIG_PATH", &config)]);
    p.wait("1 个仓库，9 个附属工作树");
    let keys = p.find("↑↓ 选择  Enter 详情").unwrap();
    p.drag(keys, (keys.0 + 10, keys.1), true);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(p.osc52(), Vec::<String>::new());
    p.key("ctrl+c");
    let copied = wait_osc52(&p, 1, 5.0);
    assert!(copied.last().is_some_and(|c| c.starts_with("↑↓ 选择")), "{copied:?}");
}

#[test]
fn work_copy_outside_herdr() {
    let Some((t, _work)) = work_case() else { return };
    let mut p = t.open(&["board", "--popup", "--tab", "work-trees"], &[]);
    p.wait("1 个仓库，9 个附属工作树");
    let keys = p.find("↑↓ 选择  Enter 详情").unwrap();
    p.drag(keys, (keys.0 + 10, keys.1), true);
    std::thread::sleep(Duration::from_millis(800));
    assert!(t.b.read("state/clipboard.txt").is_none());
    p.key("ctrl+c");
    p.wait("（wl-copy）");
    assert!(t.b.read("state/clipboard.txt").unwrap().starts_with("↑↓ 选择"));
}

// ---- 一键回收 ----

#[test]
fn reclaim() {
    let Some((t, work)) = work_case() else { return };
    // 模拟旧版列表仍推荐已锁定和有忽略文件的工作树，批量复核必须跳过两者。
    let c = rusqlite::Connection::open(t.b.state.join("work/work.sqlite")).unwrap();
    let n = c.execute("UPDATE trees SET data = json_set(data, '$.advice', '可回收') WHERE id LIKE '%/wt/locked' OR id LIKE '%/wt/merged'", []).unwrap();
    assert_eq!(n, 2);
    drop(c);
    let mut p = t.open_with(&["board", "--popup", "--reclaim"], &[], None, true, ROWS);
    let text = p.wait_timeout("已选 3 个工作树，约 ", 60.0);
    assert!(text.contains("↑↓ 选择  空格 勾选  a 全选/全不选  Enter 查看原因  y 删除已勾选（执行前逐项再复核）  Esc 返回"), "{text}");
    let rows = table_rows(&text, "分支（保留）");
    let expected = [
        "[x] wt/detached 可删除 <S> detached",
        "[x] wt/equiv 可删除 <S> feat-equiv",
        "[-] wt/locked 跳过 <S> feat-locked",
        "[-] wt/merged 跳过 <S> feat-merged",
        "[x] wt/中文树 可删除 <S> feat-中文",
    ];
    // 名称可能是完整路径，只取末尾的 wt/…；要求勾选、名称与复核结果一致。
    let tail = Regex::new(r"^\S*?/?(wt/\S+)$").unwrap();
    let short: Vec<String> =
        rows.iter().map(|row| row.split(' ').take(3).map(|w| tail.replace(w, "$1").into_owned()).collect::<Vec<_>>().join(" ")).collect();
    let want: Vec<String> = expected.iter().map(|r| r.split(' ').take(3).collect::<Vec<_>>().join(" ")).collect();
    assert_eq!(short, want);
    if rows.iter().all(|row| row.split(' ').nth(3) != Some("-")) {
        assert_eq!(rows, expected);
    }
    // 空格取消勾选第一项，a 全不选再全选
    p.key("space");
    p.wait("已选 2 个工作树");
    p.key("a");
    p.wait("已选 3 个工作树");
    p.key("a");
    p.wait("已选 0 个工作树");
    p.key("y");
    p.wait("没有勾选可删除的项");
    p.key("a");
    // Enter 查看跳过原因
    p.key("down");
    p.key("down");
    p.key("enter");
    p.wait("跳过原因");
    p.key("escape");
    p.key("y");
    p.wait_timeout("已删除 3 个工作树", 60.0);
    for name in ["detached", "equiv", "中文树"] {
        assert!(!work.join("wt").join(name).exists(), "{name}");
    }
    assert!(work.join("wt/locked").exists());
    assert!(work.join("wt/merged/build/out.bin").is_file());
}

// ---- 挂载远程会话 ----

/// 会话选择器的沙盒：一个虚构舰队与假 herdr、假 hc，配置仓库是 git 仓库。
pub fn picker_case() -> Option<(BoardCase, Vec<(String, String)>)> {
    if skip_without_git() {
        return None;
    }
    let t = BoardCase::new();
    for (rel, content) in files("session_files") {
        t.b.write(&rel, &content);
    }
    // 远端会话列表经 `hb internal herdr-sessions`：假 hc 在本机执行，hf_find 要能找到 hb 桩（放在 ~/.cargo/bin，不进 PATH）。
    crate::harness::write_exec(&t.b.root.join("home/.cargo/bin/hb"), &crate::harness::internal_hf_stub());
    t.init_fleet_repo();
    let mut env = vec![("HERDR_SOCKET_PATH".to_string(), t.b.root.join("run/herdr/sessions/work/herdr.sock").display().to_string())];
    env.extend(git_env());
    Some((t, env))
}

pub fn env_ref(env: &[(String, String)]) -> Vec<(&str, &str)> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

#[test]
fn picker_flow() {
    let Some((t, env)) = picker_case() else { return };
    let mut p = t.open(&["session-picker"], &env_ref(&env));
    let text = p.wait("运行中");
    assert!(text.contains("挂载远程会话  到本机会话 work"), "{text}");
    assert!(text.contains("↑↓/jk 移动  空格 展开/勾选  r 线路与测速  Enter 保存  a 保存  Tab 结果  Esc 返回"), "{text}");
    let border = Regex::new("[┃█]").unwrap();
    let mac = Regex::new(r"^▼ (mac-arm|mac)\b").unwrap();
    let tree: Vec<String> = text
        .split('\n')
        .filter(|l| l.contains("──") || l.contains('▼'))
        .map(|l| squash(&border.replace_all(l, " ")))
        // 机器行按 AGENTS.md 显示别名（mac），快照里记的是登记名（mac-arm）。
        .map(|l| mac.replace(&l, "▼ <mac-arm>").into_owned())
        .collect();
    assert_eq!(
        tree,
        [
            "▼ box-mnt 已选 1",
            "└── [x] w2 未读取到 经 Tailscale",
            "▼ <mac-arm> 已选 1",
            "├── [ ] 开发 (dev) 运行中",
            "├── [ ] old 未运行",
            "└── [x] w 未读取到"
        ]
    );
    // 光标从第一台机器开始：下移到 w2，空格取消勾选
    p.key("down");
    p.key("space");
    p.wait_for("取消勾选 w2", |t| t.contains("[ ] w2") && !t.contains("▼ box-mnt  已选"), 15.0);
    // r 线路菜单：选“本机直连”
    p.key("r");
    let menu = p.wait("挂载 box-mnt/w2 · 挂载线路");
    assert!(menu.contains("自动选路 · agent@192.0.2.10:2322"), "{menu}");
    assert!(menu.contains("经本机 Clash · 不可用"), "{menu}");
    p.key("down");
    p.key("enter");
    p.wait("box-mnt/w2 线路改为 本机直连，按 a 保存");
    p.wait("[x] w2");
    // 下移到“开发”，空格勾选；a 保存：提交 fleet.toml，状态显示保存结果
    p.key("down");
    p.key("down");
    p.key("space");
    p.wait("[x] 开发");
    p.key("a");
    p.wait_timeout("已保存 ", 30.0);
    let fleet = t.fleet_toml();
    assert!(
        fleet.contains("[sessions.work]\nnode = \"ctl-linux\"\nmachines = [\"box-mnt/w2\", \"mac-arm/dev\", \"mac-arm/w\"]"),
        "{fleet}"
    );
    assert!(fleet.contains("routes = {\"box-mnt/w2\" = \"direct\"}"), "{fleet}");
    assert_eq!(t.last_commit(), "会话 work 挂载 box-mnt/w2, mac-arm/dev, mac-arm/w；线路 box-mnt/w2 → direct");
    // 拖选复制提示行，不改变勾选
    let checked = |text: &str| text.split('\n').filter(|l| l.contains("[x]")).map(str::to_string).collect::<Vec<_>>();
    let before = checked(&p.text());
    let keys = p.find("↑↓/jk 移动").unwrap();
    p.drag(keys, (keys.0 + 12, keys.1), true);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(before, checked(&p.text()));
    p.key("escape");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn picker_drag_copy() {
    let Some((t, mut env)) = picker_case() else { return };
    env.push(("HERDR_ENV".into(), "1".into()));
    let mut p = t.open(&["session-picker"], &env_ref(&env));
    p.wait("运行中");
    let keys = p.find("↑↓/jk 移动").unwrap();
    p.drag(keys, (keys.0 + 12, keys.1), true);
    let copied = wait_osc52(&p, 1, 5.0);
    assert!(copied.last().is_some_and(|c| c.starts_with("↑↓/jk 移动")), "{copied:?}");
    assert!(p.text().contains("[x] w2"));
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

// ---- 快照 ----

/// 两项共用一份快照，放在同一个测试里依次运行（并行写同一快照文件会互相覆盖）。
#[test]
fn parity() {
    let mut snap = Snapshots::open("board");
    let mut t = SubTests::default();
    t.run("帮助与用法错误", || parity_cli(&mut snap));
    t.run("工作台表格行", || parity_rows(&mut snap));
    t.finish();
    snap.finish();
}

/// 帮助与用法错误：退出码、stdout、stderr 逐字节。
fn parity_cli(snap: &mut Snapshots) {
    let t = BoardCase::new();
    for argv in [
        &["board", "--help"][..],
        &["session-picker", "--help"],
        &["board", "--tab"],
        &["board", "--bogus"],
        &["session-picker", "x"],
        &["board", "--tab", "x", "extra"],
    ] {
        let out = t.b.hf(argv);
        let stderr = argparse_neutral(&t.b.normalize(&out.stderr));
        snap.check(&format!("cli {}", argv.join(" ")), json!([out.code, t.b.normalize(&out.stdout), stderr]));
    }
}

/// 同样的桩数据下，工作树与代理会话两页列出的状态行与表格行（空白折叠后）。
fn parity_rows(snap: &mut Snapshots) {
    let Some((t, work)) = work_case() else { return };
    let ago = Regex::new(r"\d+(秒|分钟|小时|天)前").unwrap();
    for (tab, ready, row, header) in
        [("work-trees", "1 个仓库，9 个附属工作树", "nowhere", "名称"), ("work-sessions", "活动 1 个", "● 实现 TASK-008", "标题")]
    {
        let p = t.open(&["board", "--popup", "--tab", tab], &[]);
        p.wait_timeout(ready, 30.0);
        p.wait_timeout(row, 30.0);
        let text = p.settle();
        let status = text.split('\n').find(|l| l.contains(ready)).unwrap();
        // 状态行里的磁盘合计同样随文件系统变化。
        let mut got = vec![size_neutral(&squash(status))];
        got.extend(table_rows(&text, header));
        // 会话页的“最近”列是相对时间，按运行时刻计算，比较前抹平。
        let got: Vec<String> = got.iter().map(|r| t.b.normalize(&ago.replace_all(r, "<ago>"))).collect();
        snap.check(&format!("rows {tab}"), json!(got));
    }
    assert!(work.exists());
}
