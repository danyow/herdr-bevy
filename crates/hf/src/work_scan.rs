//! 工作台采集。
//!
//! 只读检查 Git 工作树：不刷新远端，不修改 Git 状态；所有 Git 命令带 --no-optional-locks。
//! 采集结果写入 state_dir()/work/work.sqlite，记录的字段与键顺序固定。

pub(crate) mod usage;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::config::truthy;
use crate::pyos::{self, py_str};
use crate::work::{self, Settings};
use crate::work_report::num;
use crate::{hc, pyjson};

const CHERRY_LIMIT: i64 = 500;
const FILE_TIME_LIMIT: usize = 3000;
pub const PROCESS_KEYS: [&str; 9] = ["pid", "started", "name", "command", "rss", "pss", "cpu_seconds", "kind", "test"];
const DISK_KEYS: [&str; 7] = ["disk_bytes", "disk_at", "disk_error", "shared_git_path", "shared_git_bytes", "ignored_bytes", "disk_detail"];
const NATIVE_DAYS: f64 = 30.0;
const AGENTS: [&str; 2] = ["claude", "codex"];

pub type Obj = Map<String, Value>;

pub fn obj(v: &Value) -> Obj {
    v.as_object().cloned().unwrap_or_default()
}

fn flag(t: &Obj, key: &str) -> bool {
    t.get(key).is_some_and(truthy)
}

fn text(t: &Obj, key: &str) -> String {
    t.get(key).map(py_str).unwrap_or_default()
}

// ---- 运行外部命令 ----

/// 命令行写成带引号的列表，用在超时说明里。
fn list_repr(argv: &[String]) -> String {
    format!("[{}]", argv.iter().map(|a| pyos::py_repr(&Value::String(a.clone()))).collect::<Vec<_>>().join(", "))
}

fn seconds(timeout: f64) -> String {
    if timeout.fract() == 0.0 { format!("{}", timeout as i64) } else { pyjson::float_repr(timeout) }
}

/// 执行命令；失败时返回说明。
pub fn run(argv: &[String], timeout: f64, input: Option<&str>) -> Result<String, String> {
    run_checked(argv, timeout, input, false)
}

/// Git 在无法遍历目录时可能成功退出并只写警告，清理检查不能把这种情况当作干净。
fn run_checked(argv: &[String], timeout: f64, input: Option<&str>, strict: bool) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::inherit() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Err(crate::util::os_error(&e, Some(Path::new(&argv[0])))),
    };
    if let Some(data) = input {
        let mut stdin = child.stdin.take().expect("stdin");
        let data = data.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = match rx.recv_timeout(Duration::from_secs_f64(timeout)) {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(crate::util::os_error(&e, None)),
        Err(_) => {
            unsafe {
                libc::kill(id as i32, libc::SIGKILL);
            }
            return Err(format!("Command '{}' timed out after {} seconds", list_repr(argv), seconds(timeout)));
        }
    };
    if !output.status.success() || (strict && !output.stderr.is_empty()) {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "命令失败".into()
        };
        return Err(msg.chars().take(1000).collect());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// run 的错误是否为超时（不按命令失败处理）。
pub fn is_timeout(e: &str) -> bool {
    e.starts_with("Command '[") && e.contains("' timed out after ")
}

pub fn git(path: &str, args: &[&str], timeout: f64) -> Result<String, String> {
    if work::foreign_mount(path) {
        return Err(work::FOREIGN.into());
    }
    let mut argv = work::safe_git(path);
    argv.extend(args.iter().map(|s| s.to_string()));
    run(&argv, timeout, None)
}

/// 解析十进制整数：去掉首尾空白，允许正负号。
fn py_int(text: &str) -> Result<i64, String> {
    let t = text.trim();
    t.parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: {}", pyos::py_repr(&Value::String(text.to_string()))))
}

fn py_float(text: &str) -> Result<f64, String> {
    text.trim().parse::<f64>().map_err(|_| format!("could not convert string to float: {}", pyos::py_repr(&Value::String(text.to_string()))))
}

// ---- 工作树 ----

/// 按 NUL 字段解析工作树；第一条是主工作树。值为空的字段记为 true。
pub fn worktrees(repo: &str) -> Result<Vec<Obj>, String> {
    let out = git(repo, &["worktree", "list", "--porcelain", "-z"], 15.0)?;
    let mut items = Vec::new();
    let mut item = Obj::new();
    for f in out.split('\0') {
        if f.is_empty() {
            if !item.is_empty() {
                items.push(std::mem::take(&mut item));
            }
            continue;
        }
        let (key, value) = f.split_once(' ').unwrap_or((f, ""));
        item.insert(key.to_string(), if value.is_empty() { Value::Bool(true) } else { Value::String(value.to_string()) });
    }
    if !item.is_empty() {
        items.push(item);
    }
    Ok(items)
}

pub fn entry_path(e: &Obj) -> Result<String, String> {
    match e.get("worktree") {
        Some(v) => Ok(py_str(v)),
        None => Err("'worktree'".into()),
    }
}

/// 目录所在工作树的根与主工作树路径。
pub fn toplevel(path: &str) -> Option<(String, String)> {
    let root = pyos::resolve(git(path, &["rev-parse", "--show-toplevel"], 5.0).ok()?.trim());
    let common = pyos::resolve(git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], 5.0).ok()?.trim());
    if pyos::path_name(&common) == ".git" {
        return Some((root, pyos::dirname(&common)));
    }
    let first = worktrees(&root).ok()?.into_iter().next()?;
    Some((root, pyos::resolve(&entry_path(&first).ok()?)))
}

/// 工作树的私有 Git 目录；链接工作树的 .git 是指向 worktrees/<名> 的文件。
pub fn gitdir_of(path: &str) -> Option<String> {
    let dot = pyos::pure_path(&pyos::join(path, ".git"));
    if Path::new(&dot).is_dir() {
        return Some(dot);
    }
    let text = std::fs::read(&dot).ok()?;
    let text = String::from_utf8_lossy(&text).trim().to_string();
    let found = text.strip_prefix("gitdir:")?.trim().to_string();
    Some(if found.starts_with('/') { pyos::pure_path(&found) } else { pyos::resolve(&pyos::join(path, &found)) })
}

/// 文件系统记录的创建时间；不支持时返回 None。
fn birth(path: &str) -> Option<f64> {
    let format: &[&str] = if cfg!(target_os = "macos") { &["-f", "%B"] } else { &["-c", "%W"] };
    let argv: Vec<String> = [&["stat"], format, &["--", path]].concat().iter().map(|s| s.to_string()).collect();
    let value: i64 = run(&argv, 15.0, None).ok()?.trim().parse().ok()?;
    (value > 0).then_some(value as f64)
}

/// 目标分支：优先 origin/HEAD，其次其他远端的 HEAD，再试常见主干名；没有远端时用本地主干。
pub fn remote_head(repo: &str) -> Option<String> {
    let mut remotes: Vec<String> = git(repo, &["remote"], 15.0).ok()?.split_whitespace().map(str::to_string).collect();
    remotes.sort_by(|a, b| (a != "origin", a).cmp(&(b != "origin", b)));
    for remote in &remotes {
        if let Ok(out) = git(repo, &["symbolic-ref", "--short", &format!("refs/remotes/{remote}/HEAD")], 15.0) {
            return Some(out.trim().to_string());
        }
    }
    let mut candidates: Vec<String> =
        remotes.iter().flat_map(|r| ["main", "master", "develop"].iter().map(move |b| format!("{r}/{b}"))).collect();
    if candidates.is_empty() {
        candidates = vec!["main".into(), "master".into()];
    }
    candidates.into_iter().find(|c| git(repo, &["rev-parse", "--verify", "-q", &format!("{c}^{{commit}}")], 15.0).is_ok())
}

/// 严格祖先之外，再用补丁等价识别 squash/cherry-pick；HEAD 与目标未变时沿用上次结果。
fn merge_facts(repo: &str, head: &str, target_head: &str, previous: &Obj) -> Result<Vec<(String, Value)>, String> {
    let key = json!([head, target_head]);
    if previous.get("merge_key") == Some(&key) {
        return Ok(["merged", "merge_state", "merge_evidence", "ahead", "unique", "merge_key"]
            .iter()
            .map(|k| (k.to_string(), previous.get(*k).cloned().unwrap_or(Value::Null)))
            .collect());
    }
    let done = |ahead: Value, unique: Value, merged: bool, state: &str, evidence: String| {
        vec![
            ("merge_key".to_string(), key.clone()),
            ("ahead".into(), ahead),
            ("unique".into(), unique),
            ("merged".into(), json!(merged)),
            ("merge_state".into(), json!(state)),
            ("merge_evidence".into(), json!(evidence)),
        ]
    };
    match git(repo, &["merge-base", "--is-ancestor", head, target_head], 15.0) {
        Ok(_) => return Ok(done(json!(0), json!(0), true, "merged", "本地目标引用包含 HEAD；不代表远端已刷新".into())),
        Err(e) if is_timeout(&e) => return Err(e),
        Err(_) => {}
    }
    let count = git(repo, &["rev-list", "--count", &format!("{target_head}..{head}")], 15.0)?;
    let ahead = if count.trim().is_empty() { 0 } else { py_int(count.trim())? };
    if ahead > CHERRY_LIMIT {
        return Ok(done(json!(ahead), Value::Null, false, "unmerged", format!("领先目标 {ahead} 个提交，未做补丁等价检查")));
    }
    let unique = git(repo, &["cherry", target_head, head], 15.0)?.lines().filter(|l| l.starts_with('+')).count();
    if unique == 0 {
        return Ok(done(json!(ahead), json!(0), false, "equivalent", "本地目标引用未包含 HEAD，但全部补丁已在目标中（squash/cherry-pick）".into()));
    }
    Ok(done(json!(ahead), json!(unique), false, "unmerged", "本地目标引用未包含 HEAD；MR 状态需另查".into()))
}

/// 每个仓库每轮只查询一次：目标提交、最后 fetch 时间、全部分支及其上游。
#[derive(Clone, Debug)]
pub struct RepoContext {
    pub target_head: Option<String>,
    pub last_fetch: Option<f64>,
    /// 本地分支 → 上游（短名）
    pub upstream: Vec<(String, Option<String>)>,
    /// 分支短名 → 提交
    pub refs: Vec<(String, String)>,
}

pub fn repo_context(repo: &str, target: Option<&str>) -> Result<RepoContext, String> {
    let mut ctx = RepoContext { target_head: None, last_fetch: None, upstream: vec![], refs: vec![] };
    if let Some(target) = target.filter(|t| !t.is_empty()) {
        ctx.target_head = Some(git(repo, &["rev-parse", "--verify", &format!("{target}^{{commit}}")], 15.0)?.trim().to_string());
    }
    let fetch_head = git(repo, &["rev-parse", "--git-path", "FETCH_HEAD"], 15.0)?.trim().to_string();
    let fetch_head = if fetch_head.starts_with('/') { fetch_head } else { pyos::join(repo, &fetch_head) };
    if Path::new(&fetch_head).exists() {
        let meta = std::fs::metadata(&fetch_head).map_err(|e| crate::util::os_error(&e, Some(Path::new(&fetch_head))))?;
        ctx.last_fetch = Some(pyos::mtime_of(&meta));
    }
    let out = git(repo, &["for-each-ref", "--format=%(refname)%09%(objectname)%09%(upstream:short)", "refs/heads", "refs/remotes"], 15.0)?;
    for line in out.lines() {
        let mut parts = line.split('\t').map(str::to_string).chain(["".to_string(), "".to_string()]);
        let (name, sha, upstream) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
        let short = name.strip_prefix("refs/heads/").unwrap_or(&name);
        let short = short.strip_prefix("refs/remotes/").unwrap_or(short).to_string();
        set_pair(&mut ctx.refs, short.clone(), sha);
        if name.starts_with("refs/heads/") {
            let up = if upstream.is_empty() { None } else { Some(upstream) };
            match ctx.upstream.iter_mut().find(|(k, _)| *k == short) {
                Some(e) => e.1 = up,
                None => ctx.upstream.push((short, up)),
            }
        }
    }
    Ok(ctx)
}

fn set_pair(list: &mut Vec<(String, String)>, key: String, value: String) {
    match list.iter_mut().find(|(k, _)| *k == key) {
        Some(e) => e.1 = value,
        None => list.push((key, value)),
    }
}

impl RepoContext {
    fn reference(&self, name: &str) -> Option<&String> {
        self.refs.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
    fn has_upstream_key(&self, name: &str) -> bool {
        self.upstream.iter().any(|(k, _)| k == name)
    }
}

/// 配置的上游（远端分支须仍存在）；没有时取任一远端上的同名分支。
fn upstream_of(branch: &str, ctx: &RepoContext) -> Option<String> {
    if let Some((_, Some(up))) = ctx.upstream.iter().find(|(k, _)| k == branch) {
        if ctx.reference(up).is_some() {
            return Some(up.clone());
        }
    }
    let mut names: Vec<&String> = ctx.refs.iter().map(|(k, _)| k).collect();
    names.sort();
    names
        .into_iter()
        .find(|r| r.ends_with(&format!("/{branch}")) && r.contains('/') && !ctx.has_upstream_key(r) && !r.ends_with("/HEAD"))
        .cloned()
}

/// 仓库描述：{'repo', 'name', 'alias', 'target'}。
#[derive(Clone, Debug)]
pub struct RepoInfo {
    pub repo: String,
    pub name: String,
    pub alias: Option<String>,
    pub target: Option<String>,
}

fn opt(v: &Option<String>) -> Value {
    v.as_ref().map(|s| json!(s)).unwrap_or(Value::Null)
}

/// 检查改动、时间与合并证据；进程与磁盘由调用方另行填充（trees.inspect_tree）。
pub fn inspect_tree(repo: &RepoInfo, entry: &Obj, main_path: &str, previous: Option<&Obj>, ctx: Option<&RepoContext>) -> Obj {
    let empty = Obj::new();
    let previous = previous.unwrap_or(&empty);
    let path = pyos::resolve(&entry_path(entry).unwrap_or_default());
    let exists = pyos::isdir(&path);
    let branch = match entry.get("branch") {
        Some(v) => py_str(v),
        None => "detached".into(),
    };
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(&branch).to_string();
    let mut t = Obj::new();
    t.insert("id".into(), json!(path));
    t.insert("repo".into(), json!(repo.repo));
    t.insert("path".into(), json!(path));
    t.insert("project".into(), json!(repo.name));
    t.insert("alias".into(), opt(&repo.alias));
    t.insert("head".into(), entry.get("HEAD").cloned().unwrap_or(Value::Null));
    t.insert("branch".into(), json!(branch));
    t.insert("main".into(), json!(path == main_path));
    t.insert("locked".into(), json!(flag(entry, "locked")));
    t.insert("missing".into(), json!(!exists));
    t.insert("prunable".into(), json!(flag(entry, "prunable")));
    t.insert("registered".into(), json!(true));
    t.insert("target".into(), opt(&repo.target));
    t.insert("observed_at".into(), json!(pyos::now()));
    t.insert("merged".into(), json!(false));
    t.insert("merge_state".into(), json!("unknown"));
    t.insert("merge_evidence".into(), json!("未知"));
    t.insert("files".into(), json!([]));
    t.insert("error".into(), Value::Null);
    t.insert("created_at".into(), previous.get("created_at").cloned().unwrap_or(Value::Null));
    if !exists {
        return t;
    }
    if let Err(e) = inspect_more(&mut t, repo, &path, previous, ctx) {
        t.insert("error".into(), json!(e));
    }
    t
}

/// 仅列出直接匹配的忽略项，大型构建目录不在每次采集时逐文件展开。
pub(crate) fn tree_status(path: &str) -> Result<String, String> {
    if work::foreign_mount(path) {
        return Err(work::FOREIGN.into());
    }
    let mut argv = work::safe_git(path);
    argv.extend(["status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignored=matching"].map(str::to_owned));
    run_checked(&argv, 15.0, None, true)
}

fn inspect_more(t: &mut Obj, repo: &RepoInfo, path: &str, previous: &Obj, ctx: Option<&RepoContext>) -> Result<(), String> {
    let owned;
    let ctx = match ctx {
        Some(c) => c,
        None => {
            owned = repo_context(&repo.repo, repo.target.as_deref())?;
            &owned
        }
    };
    let raw = tree_status(path)?;
    let raw: Vec<&str> = raw.split('\0').collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let x = raw[i];
        i += 1;
        if x.is_empty() {
            continue;
        }
        let status: String = x.chars().take(2).collect();
        let rest: String = x.chars().skip(3).collect();
        if status == "!!" {
            // 只保留少量示例，忽略文件与普通未提交改动分开统计。
            let examples = t.entry("ignored_paths").or_insert_with(|| json!([])).as_array_mut().unwrap();
            if examples.len() < 3 {
                examples.push(json!(rest));
            }
            continue;
        }
        if status.contains('R') || status.contains('C') {
            i += 1;
        }
        files.push(json!({"status": status, "path": rest}));
    }
    let times: Vec<Option<f64>> = files
        .iter()
        .take(FILE_TIME_LIMIT)
        .map(|f| pyos::lmtime(&pyos::join(path, f["path"].as_str().unwrap_or(""))))
        .collect();
    let files_at = times.iter().flatten().filter(|x| **x != 0.0).copied().fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| if x > m { x } else { m })));
    t.insert("files".into(), Value::Array(files));
    t.insert("files_at".into(), files_at.map(Value::from).unwrap_or(Value::Null));
    let private = gitdir_of(path);
    let reflog = private.as_ref().and_then(|p| pyos::lmtime(&pyos::join(&pyos::join(p, "logs"), "HEAD")));
    t.insert("reflog_at".into(), reflog.map(Value::from).unwrap_or(Value::Null));
    if !flag(t, "created_at") {
        let anchor = if flag(t, "main") || private.is_none() { path.to_string() } else { private.clone().unwrap() };
        let created = birth(&anchor).filter(|x| *x != 0.0).or_else(|| pyos::lmtime(&anchor));
        t.insert("created_at".into(), created.map(Value::from).unwrap_or(Value::Null));
    }
    let head = t.get("head").filter(|v| truthy(v)).map(py_str);
    if head.is_some() && previous.get("head").map(py_str) == head && previous.contains_key("commit_at") {
        t.insert("commit_at".into(), previous["commit_at"].clone());
        t.insert("last_commit".into(), previous.get("last_commit").cloned().unwrap_or(Value::Null));
    } else if let Some(head) = &head {
        let out = git(&repo.repo, &["log", "-1", "--format=%ct%x09%an%x09%s", head], 15.0)?;
        let out = out.trim();
        let (when, rest) = out.split_once('\t').unwrap_or((out, ""));
        if when.is_empty() {
            t.insert("commit_at".into(), Value::Null);
            t.insert("last_commit".into(), Value::Null);
        } else {
            t.insert("commit_at".into(), json!(py_float(when)?));
            t.insert("last_commit".into(), json!(rest.replacen('\t', ": ", 1)));
        }
    }
    t.insert("target_head".into(), opt(&ctx.target_head));
    t.insert("last_fetch".into(), ctx.last_fetch.map(Value::from).unwrap_or(Value::Null));
    match (&head, &ctx.target_head) {
        (Some(h), Some(target_head)) => {
            for (k, v) in merge_facts(&repo.repo, h, target_head, previous)? {
                t.insert(k, v);
            }
        }
        (_, None) => {
            t.insert("merge_evidence".into(), json!("没有可用的目标分支（无远端默认分支，可在 [work.projects] 指定 target）"));
        }
        _ => {}
    }
    let branch = text(t, "branch");
    if branch != "detached" {
        let upstream = upstream_of(&branch, ctx);
        t.insert("upstream".into(), opt(&upstream));
        if let Some(up) = &upstream {
            let key = json!([t.get("head").cloned().unwrap_or(Value::Null), opt(&ctx.reference(up).cloned())]);
            if previous.get("unpushed_key") == Some(&key) && previous.contains_key("unpushed") {
                t.insert("unpushed".into(), previous["unpushed"].clone());
                t.insert("unpushed_key".into(), key);
            } else if let Some(h) = &head {
                let out = git(&repo.repo, &["rev-list", "--count", &format!("{up}..{h}")], 15.0)?;
                let n = if out.trim().is_empty() { 0 } else { py_int(out.trim())? };
                t.insert("unpushed".into(), json!(n));
                t.insert("unpushed_key".into(), key);
            }
        }
    }
    Ok(())
}

/// 可清理的合并证据：严格祖先；或补丁全部在目标中且分支保留（游离 HEAD 不认可）。
pub fn eligible(t: &Obj) -> bool {
    flag(t, "merged")
        || (t.get("merge_state").and_then(Value::as_str) == Some("equivalent")
            && !matches!(t.get("branch"), None | Some(Value::Null))
            && t.get("branch").and_then(Value::as_str) != Some("detached"))
}

/// 处理建议，仅供浏览；清理仍以实时复核为准。
fn advise(t: &Obj, now: f64, reclaim_hours: f64) -> &'static str {
    if t.get("registered").is_some_and(|v| !truthy(v)) {
        return "登记已移除";
    }
    if flag(t, "missing") {
        return "目录缺失";
    }
    if flag(t, "main") {
        return "主工作树";
    }
    if flag(t, "active_now") {
        return "进行中";
    }
    let ok = eligible(t);
    if flag(t, "locked") {
        return "已锁定";
    }
    if flag(t, "registry_error") || flag(t, "error") || flag(t, "process_unknown") {
        return "检查失败";
    }
    if t.get("retained").is_some_and(is_retained) {
        return "登记保留";
    }
    if flag(t, "files") {
        return if ok { "有未提交(已合入)" } else { "有未提交!" };
    }
    if !ok {
        if matches!(t.get("merge_state"), None | Some(Value::Null)) || t.get("merge_state").and_then(Value::as_str) == Some("unknown") {
            return "合并未知";
        }
        if flag(t, "unpushed") || !flag(t, "upstream") {
            return "未合入且未推送!";
        }
        return "待合并/已放弃?";
    }
    if flag(t, "ignored_paths") {
        return "有忽略项";
    }
    let last = t.get("last_active_at").filter(|v| truthy(v)).and_then(|v| num(Some(v))).unwrap_or(0.0);
    if now - last >= reclaim_hours * 3600.0 { "可回收" } else { "已合入" }
}

/// 最近活跃时间、当前是否活跃与处理建议（trees.derive）。
pub fn derive(t: &mut Obj, now: f64, active_minutes: f64, reclaim_hours: f64) {
    let sources = [("改动", "files_at"), ("git操作", "reflog_at"), ("提交", "commit_at"), ("会话操作", "session_at")];
    let mut best: Option<(f64, &str, Value)> = None;
    for (name, key) in sources {
        let Some(v) = t.get(key).filter(|v| truthy(v)) else { continue };
        let at = num(Some(v)).unwrap_or(0.0);
        let better = match &best {
            None => true,
            Some((b, bn, _)) => at > *b || (at == *b && name > *bn),
        };
        if better {
            best = Some((at, name, v.clone()));
        }
    }
    let (last, src) = match &best {
        Some((_, name, v)) => (v.clone(), json!(name)),
        None => (Value::Null, Value::Null),
    };
    t.insert("last_active_at".into(), last.clone());
    t.insert("last_active_src".into(), src);
    // 普通服务也会持有工作树，建议与删除复核使用同一保护范围。
    let busy = flag(t, "processes");
    let recent = truthy(&last) && now - num(Some(&last)).unwrap_or(0.0) <= active_minutes * 60.0;
    let why = if busy {
        json!("进程")
    } else if flag(t, "open_file_pid") {
        json!("文件占用")
    } else if flag(t, "file_check_failed") {
        json!("文件占用未知")
    } else if flag(t, "pane_active") {
        json!("窗格")
    } else if recent {
        json!("近期活动")
    } else {
        Value::Null
    };
    t.insert("active_why".into(), why.clone());
    t.insert("active_now".into(), json!(truthy(&why)));
    let advice = advise(t, now, reclaim_hours);
    t.insert("advice".into(), json!(advice));
}

/// 只有显式保留的记录会阻止清理，普通未结案记录仍用于展示。
pub(crate) fn is_retained(record: &Value) -> bool {
    record.get("status").and_then(Value::as_str) == Some("retained")
}

/// 外部工具（如 mr-agent）的临时工作树登记表，按规范路径索引未结案记录。
pub fn registry(paths: &[String]) -> Result<Vec<(String, Value)>, String> {
    let mut found: Vec<(String, Value)> = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(pyos::expanduser(path)).map_err(|e| format!("无法读取保留登记表 {path}：{e}"))?;
        let data = serde_json::from_str::<Obj>(&text).map_err(|e| format!("无法解析保留登记表 {path}：{e}"))?;
        for (key, v) in data {
            let Some(o) = v.as_object() else { continue };
            if is_retained(&v) && o.get("worktree").and_then(Value::as_str).is_none_or(str::is_empty) {
                return Err(format!("保留登记表 {path} 中的 {key} 缺少工作树路径"));
            }
            if !o.get("worktree").is_some_and(truthy) || o.get("status").and_then(Value::as_str) == Some("cleaned") {
                continue;
            }
            let g = |k: &str| o.get(k).cloned().unwrap_or(Value::Null);
            let note = o.get("error").filter(|v| truthy(v)).cloned().unwrap_or_else(|| g("note"));
            let item = json!({"key": key, "iid": g("iid"), "status": g("status"), "url": g("project_url"), "branch": g("branch"), "note": note});
            let real = pyos::resolve(&py_str(&o["worktree"]));
            match found.iter_mut().find(|(p, _)| *p == real) {
                // 同一路径可能由多个工具登记，任一保留记录优先。
                Some(e) if !is_retained(&e.1) => e.1 = item,
                Some(_) => {}
                None => found.push((real, item)),
            }
        }
    }
    Ok(found)
}

/// 扫描根下不含任何已登记工作树的目录，以及登记表里目录已不存在的记录。
fn orphans(roots: &[String], registered: &[String], listed: &[(String, Value)]) -> Vec<Value> {
    let known: Vec<String> = registered.iter().map(|p| pyos::resolve(p)).collect();
    let mut found = Vec::new();
    fn walk(folder: &str, depth: u32, known: &[String], found: &mut Vec<Value>) {
        let Ok(entries) = std::fs::read_dir(folder) else { return };
        let mut children: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.is_symlink())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        children.sort();
        for d in children {
            let real = pyos::resolve(&d);
            if known.contains(&real) || pyos::path_name(&d).starts_with('.') {
                continue;
            }
            if known.iter().any(|r| r.starts_with(&format!("{real}/"))) {
                if depth < 3 {
                    walk(&d, depth + 1, known, found);
                }
            } else {
                found.push(json!({"path": real, "reason": "不含已登记工作树"}));
            }
        }
    }
    for root in roots {
        walk(root, 1, &known, &mut found);
    }
    for (path, v) in listed {
        if !pyos::exists(path) {
            let id = v.get("iid").filter(|x| truthy(x)).or(v.get("key")).map(py_str).unwrap_or_else(|| "None".into());
            found.push(json!({"path": path, "reason": format!("登记表 {id} 的目录已不存在")}));
        }
    }
    found
}

fn nice(command: Vec<String>) -> Vec<String> {
    let mut command = command;
    if hc::which("ionice").is_some() {
        command.splice(0..0, ["ionice".to_string(), "-c3".to_string()]);
    }
    let mut out = vec!["nice".to_string(), "-n".into(), "19".into()];
    out.extend(command);
    out
}

/// 按字节统计；macOS 的 du 不支持 -B1，按 KiB 统计再换算。
const DU: &[&str] = if cfg!(target_os = "macos") { &["du", "-k"] } else { &["du", "-B1"] };
const DU_UNIT: i64 = if cfg!(target_os = "macos") { 1024 } else { 1 };

/// 最低 CPU 与 IO 优先级统计实际块占用。
fn du(path: &str) -> Result<i64, String> {
    let out = run(&nice([DU, &["-s", "--", path]].concat().into_iter().map(String::from).collect()), 1800.0, None)?;
    let first = out.split_whitespace().next().ok_or("list index out of range")?;
    Ok(py_int(first)? * DU_UNIT)
}

/// 总量与顶层目录明细，标出被 gitignore 忽略的条目。
fn disk_detail(path: &str) -> Result<(i64, Vec<(String, i64, bool)>), String> {
    let depth = if cfg!(target_os = "macos") { "-d1" } else { "--max-depth=1" };
    let out = run(&nice([DU, &[depth, "--", path]].concat().into_iter().map(String::from).collect()), 1800.0, None)?;
    let mut total = 0;
    let mut entries: Vec<(String, i64, bool)> = Vec::new();
    for line in out.lines() {
        let (size, name) = line.split_once('\t').unwrap_or((line, ""));
        if name == path {
            total = py_int(size)? * DU_UNIT;
        } else if !size.is_empty() && size.chars().all(|c| c.is_ascii_digit()) {
            entries.push((pyos::basename(name), py_int(size)? * DU_UNIT, false));
        }
    }
    if !entries.is_empty() {
        let input: String = entries.iter().map(|e| format!("{}/", e.0)).collect::<Vec<_>>().join("\0") + "\0";
        let mut argv = work::safe_git(path);
        argv.extend(["check-ignore", "--stdin", "-z"].map(str::to_string));
        let out = hc::run(&argv, Duration::from_secs(3600), Some(&input)).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let ignored: Vec<String> = out.split('\0').filter(|x| !x.is_empty()).map(|x| x.trim_end_matches('/').to_string()).collect();
        for e in entries.iter_mut() {
            e.2 = ignored.contains(&e.0);
        }
    }
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    Ok((total, entries))
}

// ---- 进程扫描 ----

const HOST_NAMES: [&str; 6] = ["herdr", "systemd", "tmux: server", "sshd", "login", "(sd-pam)"];
/// 命令行里出现这些字样的进程视为正在跑测试，比较前转成小写。
const TEST_MARKERS: [&str; 10] = ["pytest", "cargo test", "go test", "vitest", "jest", "mvn test", "gradle test", "dotnet test", "xcodebuild test", "-runtests"];

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: i64,
    pub ppid: i64,
    pub name: String,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub readable: bool,
    pub rss: i64,
    pub cpu_seconds: f64,
    pub started: f64,
}

fn boot_time() -> f64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse().ok())))
        .unwrap_or(0.0)
}

/// 遍历当前用户的全部进程；工作目录不可读时记为 None，不中断扫描。
pub fn proc_scan() -> Vec<Proc> {
    use std::os::unix::fs::MetadataExt;
    if !Path::new("/proc").is_dir() {
        return vec![];
    }
    let uid = unsafe { libc::getuid() };
    let me = std::process::id() as i64;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as i64;
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let boot = boot_time();
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return vec![] };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid == me {
            continue;
        }
        let base = format!("/proc/{name}");
        let Ok(meta) = std::fs::metadata(&base) else { continue };
        if meta.uid() != uid {
            continue;
        }
        let Ok(stat) = std::fs::read(format!("{base}/stat")) else { continue };
        let stat = String::from_utf8_lossy(&stat).into_owned();
        let Some(rss) = std::fs::read_to_string(format!("{base}/statm"))
            .ok()
            .and_then(|t| t.split_whitespace().nth(1).and_then(|v| v.parse::<i64>().ok()))
        else {
            continue;
        };
        let rss = rss * page;
        let (Some(right), Some(left)) = (stat.rfind(')'), stat.find('(')) else { continue };
        let fields: Vec<&str> = stat.get(right + 2..).unwrap_or("").split_whitespace().collect();
        if fields.len() < 20 {
            continue;
        }
        let (cwd, command, readable);
        if fields[0] == "Z" {
            if fields[17] == "1" {
                continue;
            }
            cwd = None;
            command = vec![];
            readable = false;
        } else {
            cwd = match std::fs::read_link(format!("{base}/cwd")) {
                Ok(p) => Some(p.to_string_lossy().into_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
                Err(_) => continue,
            };
            match std::fs::read(format!("{base}/cmdline")) {
                Ok(raw) => {
                    command = raw.split(|b| *b == 0).filter(|x| !x.is_empty()).map(|x| String::from_utf8_lossy(x).into_owned()).collect();
                    readable = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    command = vec![];
                    readable = false;
                }
                Err(_) => continue,
            }
        }
        let field = |i: usize| fields[i].parse::<i64>().unwrap_or(0);
        result.push(Proc {
            pid,
            ppid: field(1),
            name: stat[left + 1..right].to_string(),
            cwd,
            command,
            readable,
            rss,
            cpu_seconds: (field(11) + field(12)) as f64 / tick,
            started: boot + field(19) as f64 / tick,
        });
    }
    result
}

fn pss(pid: i64) -> Value {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) else { return Value::Null };
    for line in text.lines() {
        if line.starts_with("Pss:") {
            return line.split_whitespace().nth(1).and_then(|v| v.parse::<i64>().ok()).map(|v| json!(v * 1024)).unwrap_or(Value::Null);
        }
    }
    Value::Null
}

fn kind(p: &Proc, build: &[String]) -> &'static str {
    let mut names = vec![p.name.clone()];
    names.extend(p.command.iter().take(3).map(|x| pyos::basename(x)));
    if names.iter().any(|n| {
        let l = n.to_lowercase();
        AGENTS.iter().any(|a| l.starts_with(a))
    }) {
        return "agent";
    }
    if build.contains(&p.name) { "build" } else { "other" }
}

fn path_args(command: &[String]) -> Vec<String> {
    command
        .iter()
        .map(|t| t.split_once('=').map(|(_, v)| v).unwrap_or(t).to_string())
        .filter(|v| v.starts_with('/'))
        .collect()
}

pub struct Attribution {
    /// 路径 → 进程（含 kind、test、pss）
    pub trees: HashMap<String, Vec<Obj>>,
    pub unknown: Vec<Value>,
    pub ignored: Vec<Value>,
}

/// 按最长路径前缀归属进程；子进程跟随最近的已归属祖先（procscan.attribute）。
pub fn attribute(procs: &[Proc], paths: &[String], build: &[String]) -> Attribution {
    let mut ordered: Vec<String> = paths.to_vec();
    ordered.sort();
    ordered.dedup();
    ordered.sort_by(|a, b| b.len().cmp(&a.len()));
    let matcher = |value: &str| -> Option<String> {
        ordered.iter().find(|p| value == p.as_str() || value.starts_with(&format!("{p}/"))).cloned()
    };
    let by_pid: HashMap<i64, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut mine: Vec<i64> = Vec::new();
    let mut parent = by_pid.get(&(unsafe { libc::getppid() } as i64)).copied();
    while let Some(p) = parent {
        if mine.contains(&p.pid) {
            break;
        }
        mine.push(p.pid);
        parent = by_pid.get(&p.ppid).copied();
    }
    let mut owner: Vec<(i64, String)> = Vec::new();
    let owner_of = |owner: &Vec<(i64, String)>, pid: i64| owner.iter().find(|(p, _)| *p == pid).map(|(_, path)| path.clone());
    let (mut unknown, mut ignored) = (Vec::new(), Vec::new());
    for p in procs {
        let mut hits: Vec<Option<String>> = match &p.cwd {
            Some(cwd) => vec![matcher(cwd)],
            None => vec![],
        };
        if !mine.contains(&p.pid) {
            hits.extend(path_args(&p.command).iter().map(|x| matcher(x)));
        }
        let hits: Vec<String> = hits.into_iter().flatten().collect();
        if !hits.is_empty() {
            let mut best = hits[0].clone();
            for h in &hits[1..] {
                if h.len() > best.len() {
                    best = h.clone();
                }
            }
            match owner.iter_mut().find(|(pid, _)| *pid == p.pid) {
                Some(e) => e.1 = best,
                None => owner.push((p.pid, best)),
            }
        } else if p.cwd.is_none() {
            if p.readable && !p.command.is_empty() {
                ignored.push(p);
            } else {
                unknown.push(p);
            }
        }
    }
    for p in procs {
        if owner_of(&owner, p.pid).is_some() || p.cwd.is_none() {
            continue;
        }
        let mut parent = by_pid.get(&p.ppid).copied();
        let mut depth = 0;
        while let Some(par) = parent {
            if depth >= 64 || HOST_NAMES.contains(&par.name.as_str()) {
                break;
            }
            if let Some(path) = owner_of(&owner, par.pid) {
                owner.push((p.pid, path));
                break;
            }
            parent = by_pid.get(&par.ppid).copied();
            depth += 1;
        }
    }
    let mut trees: HashMap<String, Vec<Obj>> = ordered.iter().map(|p| (p.clone(), Vec::new())).collect();
    for (pid, path) in &owner {
        let p = by_pid[pid];
        let mut item = Obj::new();
        item.insert("pid".into(), json!(p.pid));
        item.insert("ppid".into(), json!(p.ppid));
        item.insert("name".into(), json!(p.name));
        item.insert("cwd".into(), opt(&p.cwd));
        item.insert("command".into(), json!(p.command));
        item.insert("command_readable".into(), json!(p.readable));
        item.insert("rss".into(), json!(p.rss));
        item.insert("cpu_seconds".into(), json!(p.cpu_seconds));
        item.insert("started".into(), json!(p.started));
        item.insert("kind".into(), json!(kind(p, build)));
        let joined = p.command.join(" ").to_lowercase();
        item.insert("test".into(), json!(TEST_MARKERS.iter().any(|m| joined.contains(m))));
        item.insert("pss".into(), pss(*pid));
        trees.entry(path.clone()).or_default().push(item);
    }
    let brief = |p: &&Proc| json!({"pid": p.pid, "name": p.name});
    Attribution { trees, unknown: unknown.iter().map(brief).collect(), ignored: ignored.iter().map(brief).collect() }
}

/// 只保留 PROCESS_KEYS 的进程记录。
pub fn process_keys(p: &Obj) -> Obj {
    PROCESS_KEYS.iter().map(|k| (k.to_string(), p.get(*k).cloned().unwrap_or(Value::Null))).collect()
}

// ---- 原生会话 ----

fn glob_children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).collect()
}

/// 列出 ~/.claude/projects/*/*.jsonl
pub fn claude_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in glob_children(&crate::paths::home().join(".claude/projects")) {
        if !d.is_dir() {
            continue;
        }
        for f in glob_children(&d) {
            if f.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".jsonl")) {
                out.push(f);
            }
        }
    }
    out
}

/// 读取会话文件开头记录的工作目录。
pub fn claude_cwd(path: &Path) -> Value {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else { return Value::Null };
    let mut reader = std::io::BufReader::new(f);
    for _ in 0..50 {
        let mut buf = Vec::new();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&line) {
            if let Some(cwd) = o.get("cwd").filter(|v| truthy(v)) {
                return cwd.clone();
            }
        }
    }
    Value::Null
}

pub fn cached(c: &Connection, key: &str) -> Option<Value> {
    c.query_row("SELECT data FROM cache WHERE key=?", [key], |r| r.get::<_, String>(0))
        .optional()
        .ok()
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
}

pub fn put_cache(c: &Connection, key: &str, data: &Value) -> rusqlite::Result<()> {
    c.execute("INSERT OR REPLACE INTO cache VALUES (?,?)", params![key, pyjson::dumps(data)]).map(|_| ())
}

#[derive(Clone, Debug)]
pub struct NativeSession {
    pub agent: &'static str,
    pub id: String,
    pub cwd: String,
    pub at: Value,
    pub title: Value,
}

impl NativeSession {
    fn to_json(&self) -> Value {
        json!({"agent": self.agent, "id": self.id, "cwd": self.cwd, "at": self.at, "title": self.title})
    }
    fn at(&self) -> f64 {
        num(Some(&self.at)).unwrap_or(0.0)
    }
}

/// 列出 Claude 主会话；工作目录按文件缓存，已知后不再重读。
pub fn claude_sessions() -> Vec<NativeSession> {
    let Ok(c) = work::connect() else { return vec![] };
    let mut known = cached(&c, "claude_cwd").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let mut found = Vec::new();
    let mut changed = false;
    for f in claude_files() {
        let Ok(meta) = std::fs::metadata(&f) else { continue };
        let mtime = pyos::mtime_of(&meta);
        let key = f.to_string_lossy().into_owned();
        if !known.contains_key(&key) {
            known.insert(key.clone(), claude_cwd(&f));
            changed = true;
        }
        if truthy(&known[&key]) {
            let stem = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            found.push(NativeSession { agent: "claude", id: stem, cwd: py_str(&known[&key]), at: json!(mtime), title: Value::Null });
        }
    }
    if changed {
        let _ = put_cache(&c, "claude_cwd", &Value::Object(known));
    }
    found
}

/// 编号最大的 Codex 状态库。
pub fn codex_database() -> Option<PathBuf> {
    let mut dbs: Vec<(i64, PathBuf)> = glob_children(&crate::paths::home().join(".codex"))
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite")))
        .map(|p| {
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let last = stem.rsplit('_').next().unwrap_or("").to_string();
            let n = if !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()) { last.parse().unwrap_or(i64::MAX) } else { -1 };
            (n, p)
        })
        .collect();
    dbs.sort_by_key(|x| x.0);
    dbs.pop().map(|x| x.1)
}

fn open_ro(path: &Path, timeout: Duration) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(timeout)?;
    Ok(c)
}

fn sql_value(v: rusqlite::types::ValueRef) -> Value {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
    }
}

fn codex_titles() -> HashMap<String, String> {
    let mut names = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(crate::paths::home().join(".codex/session_index.jsonl")) {
        for line in text.lines() {
            if let Ok(Value::Object(r)) = serde_json::from_str::<Value>(line) {
                if let (Some(id), Some(name)) = (r.get("id").filter(|v| truthy(v)), r.get("thread_name").filter(|v| truthy(v))) {
                    names.insert(py_str(id), py_str(name));
                }
            }
        }
    }
    names
}

/// 只读打开最新状态库，名称索引优先。
pub fn codex_sessions() -> Vec<NativeSession> {
    let Some(db) = codex_database() else { return vec![] };
    let rows = (|| -> rusqlite::Result<Vec<(Value, Value, Value, Value)>> {
        let c = open_ro(&db, Duration::from_secs(1))?;
        let columns: Vec<String> = c.prepare("PRAGMA table_info(threads)")?.query_map([], |r| r.get::<_, String>(1))?.filter_map(Result::ok).collect();
        let name = if columns.iter().any(|c| c == "name") { "COALESCE(NULLIF(name,''),title)" } else { "title" };
        let mut stmt = c.prepare(&format!("SELECT id, cwd, updated_at, {name} FROM threads"))?;
        let rows = stmt
            .query_map([], |r| Ok((sql_value(r.get_ref(0)?), sql_value(r.get_ref(1)?), sql_value(r.get_ref(2)?), sql_value(r.get_ref(3)?))))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })();
    let Ok(rows) = rows else { return vec![] };
    let titles = codex_titles();
    rows.into_iter()
        .filter(|r| truthy(&r.1))
        .map(|(id, cwd, at, title)| {
            let id = py_str(&id);
            let t = titles.get(&id).cloned().filter(|t| !t.is_empty()).or_else(|| Some(title).filter(truthy).map(|v| py_str(&v))).unwrap_or_default();
            NativeSession { agent: "codex", id, cwd: py_str(&cwd), at, title: json!(t.replace('\n', " ").trim()) }
        })
        .collect()
}

/// 按最长路径前缀把原生会话归属到工作树，返回数量、最近时间与最近会话（native.by_tree）。
fn native_by_tree(paths: &[String]) -> HashMap<String, Value> {
    let mut ordered: Vec<String> = paths.to_vec();
    ordered.sort();
    ordered.dedup();
    ordered.sort_by(|a, b| b.len().cmp(&a.len()));
    struct Acc {
        claude: i64,
        codex: i64,
        last_at: Value,
        recent: Vec<NativeSession>,
    }
    let mut result: HashMap<String, Acc> =
        ordered.iter().map(|p| (p.clone(), Acc { claude: 0, codex: 0, last_at: Value::Null, recent: vec![] })).collect();
    for s in claude_sessions().into_iter().chain(codex_sessions()) {
        let Some(hit) = ordered.iter().find(|p| s.cwd == **p || s.cwd.starts_with(&format!("{p}/"))) else { continue };
        let r = result.get_mut(hit).unwrap();
        if s.agent == "claude" {
            r.claude += 1;
        } else {
            r.codex += 1;
        }
        let previous = if truthy(&r.last_at) { r.last_at.clone() } else { json!(0) };
        let bigger = if s.at() > num(Some(&previous)).unwrap_or(0.0) { s.at.clone() } else { previous };
        r.last_at = if truthy(&bigger) { bigger } else { Value::Null };
        r.recent.push(s);
    }
    result
        .into_iter()
        .map(|(k, mut r)| {
            r.recent.sort_by(|a, b| b.at().partial_cmp(&a.at()).unwrap_or(std::cmp::Ordering::Equal));
            r.recent.truncate(5);
            let recent: Vec<Value> = r.recent.iter().map(NativeSession::to_json).collect();
            (k, json!({"claude": r.claude, "codex": r.codex, "last_at": r.last_at, "recent": recent}))
        })
        .collect()
}

// ---- 活动记录 ----

const EVIDENCE_VERSION: i64 = 2;
const CLAUDE_WRITE_TOOLS: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];
const TARGET: &str = r#"(?:"([^"]+)"|'([^']+)'|([^\s;&|)"'\\$`]+))"#;

struct Patterns {
    enter: [Regex; 2],
    workdir: Regex,
    patch: Regex,
}

fn patterns() -> &'static Patterns {
    static CELL: std::sync::OnceLock<Patterns> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Patterns {
        enter: [
            Regex::new(&format!(r#"(?:^|[\s;&|("'])(?:cd|pushd)\s+{TARGET}"#)).unwrap(),
            Regex::new(&format!(r"\bgit\s+-C\s+{TARGET}")).unwrap(),
        ],
        workdir: Regex::new(r#"\bworkdir["']?\s*[:=]\s*["']([^"']+)"#).unwrap(),
        patch: Regex::new(r#"\*\*\* (?:Add|Update|Delete) File: ([^\n\r"]+)"#).unwrap(),
    })
}

/// ISO 时间 → Unix 秒（datetime.fromisoformat(...).timestamp()）；无法解析时 None。
pub fn iso_stamp(value: &Value) -> Option<f64> {
    if !truthy(value) {
        return None;
    }
    let s = py_str(value).replace('Z', "+00:00");
    let re = Regex::new(
        r"^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2})(?::?(\d{2})(?::?(\d{2})(?:[.,](\d{1,9}))?)?)?)?(?:([+-])(\d{2}):?(\d{2})(?::?(\d{2})(?:\.(\d{1,6}))?)?)?$",
    )
    .unwrap();
    let c = re.captures(&s)?;
    let g = |i: usize| c.get(i).map(|m| m.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(0);
    let (y, mo, d) = (g(1), g(2), g(3));
    if !(1..=12).contains(&mo) || d < 1 || d > 31 || g(4) > 23 || g(5) > 59 || g(6) > 59 {
        return None;
    }
    let micros: i64 = c.get(7).map(|m| {
        let digits: String = m.as_str().chars().chain(std::iter::repeat('0')).take(6).collect();
        digits.parse().unwrap_or(0)
    }).unwrap_or(0);
    // 公历日期 → 自 1970-01-01 起的天数
    let days = {
        let (y, m) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * m + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    };
    let local_secs = days * 86400 + g(4) * 3600 + g(5) * 60 + g(6);
    let offset = if c.get(8).is_some() {
        let sign = if &c[8] == "-" { -1 } else { 1 };
        Some(sign * (g(9) * 3600 + g(10) * 60 + g(11)))
    } else {
        None
    };
    let secs = match offset {
        Some(off) => local_secs - off,
        None => {
            // 无时区：按本地时间（mktime）。
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            tm.tm_year = (y - 1900) as i32;
            tm.tm_mon = (mo - 1) as i32;
            tm.tm_mday = d as i32;
            tm.tm_hour = g(4) as i32;
            tm.tm_min = g(5) as i32;
            tm.tm_sec = g(6) as i32;
            tm.tm_isdst = -1;
            (unsafe { libc::mktime(&mut tm) }) as i64
        }
    };
    Some((secs as f64 * 1e6 + micros as f64) / 1e6)
}

/// 展开 ~ 与相对路径；无法确定基准目录的相对路径丢弃。
fn absolute(path: &str, base: Option<&str>) -> Option<String> {
    let trimmed = path.trim();
    let trimmed = trimmed.trim_end_matches('/');
    let mut path = if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() };
    if path.starts_with('~') {
        path = pyos::expanduser(&path);
    }
    if !path.starts_with('/') {
        let base = base.filter(|b| !b.is_empty())?;
        path = pyos::join(base, &path);
    }
    Some(pyos::normpath(&path))
}

fn from_command(command: &str, base: Option<&str>) -> Vec<(String, char)> {
    let mut out = Vec::new();
    for rx in &patterns().enter {
        for c in rx.captures_iter(command) {
            let m = (1..=3).find_map(|i| c.get(i).map(|m| m.as_str()).filter(|s| !s.is_empty())).unwrap_or("");
            if let Some(p) = absolute(m, base) {
                out.push((p, 'x'));
            }
        }
    }
    out
}

fn value_text(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(v) => py_str(v),
    }
}

fn from_claude(name: &str, inp: &Obj, cwd: Option<&str>) -> Vec<(String, char)> {
    if CLAUDE_WRITE_TOOLS.contains(&name) {
        let target = inp.get("file_path").filter(|v| truthy(v)).or(inp.get("notebook_path")).filter(|v| truthy(v));
        return target.and_then(|t| absolute(&py_str(t), cwd)).map(|p| vec![(pyos::dirname(&p), 'w')]).unwrap_or_default();
    }
    if name == "Bash" {
        return from_command(&value_text(Some(inp.get("command").unwrap_or(&json!("")))), cwd);
    }
    vec![]
}

fn from_codex(text: &str, cwd: Option<&str>) -> Vec<(String, char)> {
    let p = patterns();
    if let Ok(Value::Object(args)) = serde_json::from_str::<Value>(text) {
        let command = args.get("cmd").filter(|v| truthy(v)).or(args.get("command")).filter(|v| truthy(v)).cloned().unwrap_or(json!(""));
        let command = match &command {
            Value::Array(items) => items.iter().map(py_str).collect::<Vec<_>>().join(" "),
            other => py_str(other),
        };
        let workdir = args.get("workdir").and_then(Value::as_str).and_then(|w| absolute(w, cwd));
        let base = workdir.clone().or(cwd.map(str::to_string));
        let mut found: Vec<(String, char)> = workdir.iter().map(|w| (w.clone(), 'x')).collect();
        found.extend(from_command(&command, base.as_deref()));
        let patch = args.get("input").filter(|v| truthy(v)).or(args.get("patch")).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        for c in p.patch.captures_iter(&patch) {
            if let Some(x) = absolute(&c[1], base.as_deref()) {
                found.push((pyos::dirname(&x), 'w'));
            }
        }
        return found;
    }
    let text = text.replace("\\\"", "\"").replace("\\n", "\n");
    let workdirs: Vec<String> = p.workdir.captures_iter(&text).filter_map(|c| absolute(&c[1], cwd)).collect();
    let mut found: Vec<(String, char)> = workdirs.iter().map(|w| (w.clone(), 'x')).collect();
    let base = workdirs.first().cloned().or(cwd.map(str::to_string));
    found.extend(from_command(&text, base.as_deref()));
    for c in p.patch.captures_iter(&text) {
        if let Some(x) = absolute(&c[1], base.as_deref()) {
            found.push((pyos::dirname(&x), 'w'));
        }
    }
    found
}

fn within(path: &str, roots: &[String]) -> bool {
    roots.iter().any(|r| path == r || path.starts_with(&format!("{r}/")))
}

fn codex_files(roots: &[String]) -> Vec<PathBuf> {
    let Some(db) = codex_database() else { return vec![] };
    let rows = (|| -> rusqlite::Result<Vec<(Value, Value)>> {
        let c = open_ro(&db, Duration::from_secs(1))?;
        let mut stmt = c.prepare("SELECT rollout_path, cwd FROM threads")?;
        let rows = stmt.query_map([], |r| Ok((sql_value(r.get_ref(0)?), sql_value(r.get_ref(1)?))))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })();
    rows.unwrap_or_default()
        .into_iter()
        .filter(|(p, cwd)| truthy(p) && truthy(cwd) && within(&pyos::normpath(&py_str(cwd)), roots))
        .map(|(p, _)| PathBuf::from(py_str(&p)))
        .collect()
}

struct FileState {
    offset: i64,
    session: Value,
    cwd: Value,
}

type Counts = Vec<((String, String), [f64; 4])>;

fn add(line: &str, path: &Path, agent: &str, state: &mut FileState, roots: &[String], counts: &mut Counts) -> Result<(), String> {
    if agent == "codex" && state.session.is_null() && line.contains("\"session_meta\"") {
        let o: Value = serde_json::from_str(line).map_err(|e| pyjson::loads_error(line, &e))?;
        let payload = o.get("payload").cloned().unwrap_or(json!({}));
        let id = payload.get("id").filter(|v| truthy(v)).or(payload.get("session_id")).cloned().unwrap_or(Value::Null);
        state.session = json!(format!("codex:{}", py_str(&id)));
        state.cwd = payload.get("cwd").cloned().unwrap_or(Value::Null);
        return Ok(());
    }
    if (agent == "claude" && !line.contains("\"tool_use\""))
        || (agent == "codex" && !line.contains("\"function_call\"") && !line.contains("\"custom_tool_call\""))
    {
        return Ok(());
    }
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(line) else { return Ok(()) };
    let kind = o.get("type").and_then(Value::as_str);
    if (agent == "claude" && kind != Some("assistant")) || (agent == "codex" && kind != Some("response_item")) {
        return Ok(());
    }
    let Some(at) = o.get("timestamp").and_then(iso_stamp) else { return Ok(()) };
    let mut found = Vec::new();
    if agent == "claude" {
        if !truthy(&state.session) {
            let sid = o.get("sessionId").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| {
                path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
            });
            state.session = json!(format!("claude:{sid}"));
        }
        let cwd = o.get("cwd").filter(|v| !v.is_null()).map(py_str);
        for item in o.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).into_iter().flatten() {
            if let Some(item) = item.as_object() {
                if item.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let name = item.get("name").map(py_str).unwrap_or_default();
                    let inp = item.get("input").and_then(Value::as_object).cloned().unwrap_or_default();
                    found.extend(from_claude(&name, &inp, cwd.as_deref()));
                }
            }
        }
    } else {
        let payload = o.get("payload").cloned().unwrap_or(json!({}));
        let args = payload.get("arguments").filter(|v| truthy(v)).or(payload.get("input")).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let cwd = if state.cwd.is_null() { None } else { Some(py_str(&state.cwd)) };
        found = from_codex(&args, cwd.as_deref());
    }
    if !truthy(&state.session) {
        return Ok(());
    }
    let session = py_str(&state.session);
    for (directory, kind) in found {
        if !within(&directory, roots) {
            continue;
        }
        let key = (session.clone(), directory);
        let i = match counts.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                counts.push((key, [0.0, 0.0, 0.0, 0.0]));
                counts.len() - 1
            }
        };
        let c = &mut counts[i].1;
        if kind == 'w' {
            c[0] += 1.0;
            c[2] = c[2].max(at);
        } else {
            c[1] += 1.0;
            c[3] = c[3].max(at);
        }
    }
    Ok(())
}

/// 增量扫描全部会话记录（activity.scan）；返回处理的文件数。
fn activity_scan(roots: &[String], budget: Option<f64>) -> Result<usize, String> {
    let started = std::time::Instant::now();
    let mut c = work::connect().map_err(|e| e.to_string())?;
    let known: HashMap<String, FileState> = {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        let version = cached(&tx, "evidence_version");
        if version != Some(json!(EVIDENCE_VERSION)) {
            tx.execute("DELETE FROM evidence", []).map_err(|e| e.to_string())?;
            tx.execute("DELETE FROM transcripts", []).map_err(|e| e.to_string())?;
            tx.execute("INSERT OR REPLACE INTO cache VALUES ('evidence_version', ?)", [EVIDENCE_VERSION.to_string()]).map_err(|e| e.to_string())?;
        }
        let known = {
            let mut stmt = tx.prepare("SELECT path, offset, session, cwd FROM transcripts").map_err(|e| e.to_string())?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    FileState { offset: r.get::<_, Option<i64>>(1)?.unwrap_or(0), session: sql_value(r.get_ref(2)?), cwd: sql_value(r.get_ref(3)?) },
                ))
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect()
        };
        tx.commit().map_err(|e| e.to_string())?;
        known
    };
    let files: Vec<(PathBuf, &str)> =
        claude_files().into_iter().map(|f| (f, "claude")).chain(codex_files(roots).into_iter().map(|f| (f, "codex"))).collect();
    let mut done = 0;
    for (path, agent) in files {
        if budget.is_some_and(|b| started.elapsed().as_secs_f64() > b) {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let size = meta.len() as i64;
        let key = path.to_string_lossy().into_owned();
        let mut state = match known.get(&key) {
            Some(s) => FileState { offset: s.offset, session: s.session.clone(), cwd: s.cwd.clone() },
            None => FileState { offset: 0, session: Value::Null, cwd: Value::Null },
        };
        if size == state.offset {
            continue;
        }
        let reset = size < state.offset;
        if reset {
            state = FileState { offset: 0, session: state.session, cwd: Value::Null };
        }
        let mut counts: Counts = Vec::new();
        {
            use std::io::{BufRead, Seek};
            let Ok(f) = std::fs::File::open(&path) else { continue };
            let mut reader = std::io::BufReader::new(f);
            if reader.seek(std::io::SeekFrom::Start(state.offset as u64)).is_err() {
                continue;
            }
            loop {
                let mut raw = Vec::new();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                if !raw.ends_with(b"\n") {
                    break;
                }
                state.offset += raw.len() as i64;
                add(&String::from_utf8_lossy(&raw), &path, agent, &mut state, roots, &mut counts)?;
            }
        }
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        if reset && truthy(&state.session) {
            tx.execute("DELETE FROM evidence WHERE session=?", [py_str(&state.session)]).map_err(|e| e.to_string())?;
        }
        for ((s, d), v) in &counts {
            tx.execute(
                "INSERT INTO evidence(session, dir, writes, execs, wlast, xlast) VALUES (?,?,?,?,?,?)
                ON CONFLICT(session, dir) DO UPDATE SET writes=writes+excluded.writes, execs=execs+excluded.execs,
                wlast=max(wlast, excluded.wlast), xlast=max(xlast, excluded.xlast)",
                params![s, d, v[0] as i64, v[1] as i64, v[2], v[3]],
            )
            .map_err(|e| e.to_string())?;
        }
        let as_sql = |v: &Value| -> Option<String> { if v.is_null() { None } else { Some(py_str(v)) } };
        tx.execute(
            "INSERT OR REPLACE INTO transcripts VALUES (?,?,?,?,?)",
            params![key, state.offset, as_sql(&state.session), as_sql(&state.cwd), agent],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        done += 1;
    }
    Ok(done)
}

/// 每个会话在每个工作树上的证据：[写入, 执行, 最后写入, 最后执行]。
#[derive(Clone, Copy, Debug)]
pub struct Evidence {
    pub writes: i64,
    pub execs: i64,
    pub wlast: f64,
    pub xlast: f64,
}

impl Evidence {
    fn to_json(self) -> Value {
        json!([self.writes, self.execs, self.wlast, self.xlast])
    }
    fn last(&self) -> f64 {
        self.wlast.max(self.xlast)
    }
}

type Nested = Vec<(String, Vec<(String, Evidence)>)>;

fn nested_add(outer: &mut Nested, a: &str, b: &str, e: Evidence) {
    let i = match outer.iter().position(|(k, _)| k == a) {
        Some(i) => i,
        None => {
            outer.push((a.to_string(), vec![]));
            outer.len() - 1
        }
    };
    let inner = &mut outer[i].1;
    let j = match inner.iter().position(|(k, _)| k == b) {
        Some(j) => j,
        None => {
            inner.push((b.to_string(), Evidence { writes: 0, execs: 0, wlast: 0.0, xlast: 0.0 }));
            inner.len() - 1
        }
    };
    let v = &mut inner[j].1;
    v.writes += e.writes;
    v.execs += e.execs;
    v.wlast = if e.wlast > v.wlast { e.wlast } else { v.wlast };
    v.xlast = if e.xlast > v.xlast { e.xlast } else { v.xlast };
}

/// 把目录证据按最长路径归属工作树（activity.summarize）。
fn summarize(trees: &[String]) -> (Nested, Nested) {
    let mut ordered: Vec<String> = trees.to_vec();
    ordered.sort();
    ordered.dedup();
    ordered.sort_by(|a, b| b.len().cmp(&a.len()));
    let (mut by_tree, mut by_session): (Nested, Nested) = (vec![], vec![]);
    let Ok(c) = work::connect() else { return (by_tree, by_session) };
    let rows: Vec<(String, String, Evidence)> = c
        .prepare("SELECT session, dir, writes, execs, wlast, xlast FROM evidence")
        .and_then(|mut s| {
            s.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    Evidence {
                        writes: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        execs: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        wlast: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                        xlast: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
                    },
                ))
            })
            .map(|rows| rows.filter_map(Result::ok).collect())
        })
        .unwrap_or_default();
    for (session, directory, e) in rows {
        let Some(tree) = ordered.iter().find(|t| directory == **t || directory.starts_with(&format!("{t}/"))) else { continue };
        nested_add(&mut by_tree, tree, &session, e);
        nested_add(&mut by_session, &session, tree, e);
    }
    (by_tree, by_session)
}

/// 会话的主要工作树（activity.primary）。
fn primary(activity: &[(String, Evidence)], start: Option<&str>) -> Value {
    let written: Vec<(f64, &String)> = activity.iter().filter(|(_, v)| v.writes != 0).map(|(t, v)| (v.wlast, t)).collect();
    if let Some(best) = written.iter().copied().reduce(|a, b| if (b.0, b.1) > (a.0, a.1) { b } else { a }) {
        return json!(best.1);
    }
    let others: Vec<(i64, f64, &String)> =
        activity.iter().filter(|(t, _)| Some(t.as_str()) != start).map(|(t, v)| (v.execs, v.xlast, t)).collect();
    if let Some(best) = others.iter().copied().reduce(|a, b| {
        let greater = b.0 > a.0 || (b.0 == a.0 && (b.1 > a.1 || (b.1 == a.1 && b.2 > a.2)));
        if greater { b } else { a }
    }) {
        return json!(best.2);
    }
    start.map(|s| json!(s)).unwrap_or(Value::Null)
}

// ---- 容器 ----

fn container_memory(id: &str) -> Value {
    for path in [format!("/sys/fs/cgroup/system.slice/docker-{id}.scope/memory.current"), format!("/sys/fs/cgroup/docker/{id}/memory.current")] {
        if let Some(v) = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse::<i64>().ok()) {
            return json!(v);
        }
    }
    Value::Null
}

fn container_canonical(settings: &Settings, number: &str) -> String {
    match settings.requirements.iter().find(|r| Some(&r.prefix) == settings.containers_requirement.as_ref()) {
        Some(rule) => {
            let n = number.trim_start_matches('0');
            let n = if n.is_empty() { "0" } else { n };
            let width = rule.width.max(0) as usize;
            format!("{}-{:0>width$}", rule.prefix, n)
        }
        None => number.to_string(),
    }
}

/// 匹配规则的全部容器（含已停止的）；没有规则、没有 docker 或无权限时返回空列表。
pub fn containers_scan(settings: &Settings) -> Vec<Value> {
    let Some(rule) = settings.containers.as_ref() else { return vec![] };
    if hc::which("docker").is_none() {
        return vec![];
    }
    let Ok(pattern) = Regex::new(&format!("^(?:{rule})")) else { return vec![] };
    let argv: Vec<String> = ["docker", "ps", "-a", "--no-trunc", "--format", "{{.ID}}|{{.Names}}|{{.State}}|{{.Status}}|{{.Image}}"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let Ok(out) = run(&argv, 10.0, None) else { return vec![] };
    let mut found = Vec::new();
    for line in out.lines() {
        let mut parts: Vec<&str> = line.split('|').collect();
        parts.resize(parts.len().max(5), "");
        let (cid, name, state, status, image) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
        let Some(m) = pattern.captures(name) else { continue };
        if pattern.captures_len() - 1 < 2 {
            continue;
        }
        let Some(number) = m.get(2).map(|x| x.as_str()).filter(|x| !x.is_empty()) else { continue };
        found.push(json!({
            "id": cid, "name": name, "prefix": m.get(1).map(|x| x.as_str()).unwrap_or(""), "req": container_canonical(settings, number),
            "state": state, "status": status, "image": image,
            "memory": if state == "running" { container_memory(cid) } else { json!(0) },
        }));
    }
    found.sort_by(|a, b| py_str(&a["name"]).cmp(&py_str(&b["name"])));
    found
}

/// 任务目录名里属于容器需求规则的编号。
pub fn container_req_of(task: &str, settings: &Settings) -> Option<String> {
    settings.reqs_in(task).into_iter().find(|req| {
        settings.rule_of(req).is_some_and(|rule| Some(&rule.prefix) == settings.containers_requirement.as_ref())
    })
}

/// 停止并删除容器；容器内的测试数据随之删除。
pub fn containers_remove(names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let mut argv = vec!["docker".to_string(), "rm".into(), "-f".into()];
    argv.extend(names.iter().cloned());
    run(&argv, 120.0, None).map(|_| ())
}

// ---- 汇总采集 ----

const GENERIC: [&str; 7] = ["", "claude", "claude code", "codex", "bash", "zsh", "sh"];

/// agent 设置的终端标题作为主题。
pub fn topic_of(title: &str, agent: &str, cwd: &str) -> Option<String> {
    let spinner = Regex::new(r"^[\s⠀-⣿✳✻✽✶✢·•*⠁-⣿]+").unwrap();
    let mut title = spinner.replace(title.trim(), "").trim().to_string();
    if agent == "codex" {
        title = Regex::new(r"\s+\|\s+[^|]*$").unwrap().replace_all(&title, "").into_owned();
    }
    if GENERIC.contains(&title.to_lowercase().as_str()) || title == pyos::basename(cwd) {
        return None;
    }
    Some(title)
}

/// 实时视图：活动目录、活动会话、标题与错误（collect.live_view）。
pub struct LiveView {
    pub dirs: Vec<String>,
    pub active: Vec<(String, Obj)>,
    pub titles: Vec<(String, String)>,
    pub errors: Vec<String>,
}

fn herdr_sessions() -> Vec<(String, String, bool)> {
    let Some(exe) = hc::find_tool("herdr") else { return vec![] };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["session", "list", "--json"]).stdin(std::process::Stdio::null());
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(&k);
        }
    }
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let Ok(child) = cmd.spawn() else { return vec![] };
    let (tx, rx) = std::sync::mpsc::channel();
    let id = child.id();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(o)) if o.status.success() => o,
        Ok(_) => return vec![],
        Err(_) => {
            unsafe {
                libc::kill(id as i32, libc::SIGKILL);
            }
            return vec![];
        }
    };
    let Ok(data) = serde_json::from_slice::<Value>(&out.stdout) else { return vec![] };
    let mut list: Vec<(String, String, bool)> = data
        .get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| (py_str(&s["name"]), py_str(&s["socket_path"]), s.get("running").is_some_and(truthy)))
        .collect();
    crate::apply::mark_aliases(&mut list, |s| &s.1, |s| &mut s.2);
    list
}

fn set_entry<T>(list: &mut Vec<(String, T)>, key: &str, value: T, overwrite: bool) {
    match list.iter_mut().find(|(k, _)| k == key) {
        Some(e) if overwrite => e.1 = value,
        Some(_) => {}
        None => list.push((key.to_string(), value)),
    }
}

pub fn live_view() -> LiveView {
    let mut view = LiveView { dirs: vec![], active: vec![], titles: vec![], errors: vec![] };
    let terminals: Vec<Value> = match hc::call(&["ls"], Duration::from_secs(20)) {
        Ok(v) => v.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|t| t.get("state").and_then(Value::as_str) == Some("live")).collect(),
        Err(e) => {
            view.errors.push(format!("hc: {e}"));
            vec![]
        }
    };
    for t in terminals.iter().filter(|t| !t.get("address").map(py_str).unwrap_or_default().contains('/')) {
        if let Some(cwd) = t.get("cwd").filter(|v| truthy(v)) {
            view.dirs.push(py_str(cwd));
        }
        let agent = t.get("agent").and_then(Value::as_str).unwrap_or("");
        if !AGENTS.contains(&agent) {
            continue;
        }
        let address = t.get("address").map(py_str).unwrap_or_default();
        let info = hc::call(&["get", &address], Duration::from_secs(5)).ok().filter(truthy).unwrap_or(json!({}));
        let labels = info.get("labels").filter(|v| truthy(v)).cloned().unwrap_or(json!({}));
        let cwd_raw = info
            .get("foreground")
            .filter(|v| truthy(v))
            .and_then(|f| f.get("cwd"))
            .filter(|v| truthy(v))
            .or(info.get("cwd"))
            .cloned()
            .unwrap_or(Value::Null);
        let cwd = Some(&cwd_raw).filter(|v| truthy(v)).map(py_str);
        if let Some(c) = &cwd {
            view.dirs.push(c.clone());
        }
        if let Some(session) = labels.get(hc::L_SESSION).filter(|v| truthy(v)) {
            let a = labels.get(hc::L_AGENT).filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| agent.to_string());
            let sid = format!("{a}:{}", py_str(session));
            let mut bind = Obj::new();
            bind.insert("terminal".into(), json!(address));
            bind.insert("cwd".into(), cwd_raw.clone());
            bind.insert("status".into(), info.get("status").cloned().unwrap_or(Value::Null));
            set_entry(&mut view.active, &sid, bind, true);
            let title = info.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            if let Some(topic) = topic_of(&title, agent, cwd.as_deref().unwrap_or("")).filter(|t| !t.is_empty()) {
                set_entry(&mut view.titles, &sid, topic, true);
            }
        }
    }
    for (name, socket, running) in herdr_sessions() {
        if !running {
            continue;
        }
        let snap = match herdr_snapshot(&socket) {
            Ok(s) => s,
            Err(e) => {
                view.errors.push(format!("herdr {name}: {e}"));
                continue;
            }
        };
        for pane in snap.get("panes").and_then(Value::as_array).into_iter().flatten() {
            let cwd_raw = pane.get("foreground_cwd").filter(|v| truthy(v)).or(pane.get("cwd")).cloned().unwrap_or(Value::Null);
            let cwd = Some(&cwd_raw).filter(|v| truthy(v)).map(py_str);
            if let Some(c) = &cwd {
                view.dirs.push(c.clone());
            }
            let value = pane.get("agent_session").and_then(|s| s.get("value")).filter(|v| truthy(v));
            let agent = pane.get("agent").and_then(Value::as_str).unwrap_or("");
            if let Some(value) = value.filter(|_| AGENTS.contains(&agent)) {
                let sid = format!("{agent}:{}", py_str(value));
                let mut bind = Obj::new();
                bind.insert("socket".into(), json!(socket));
                bind.insert("session".into(), json!(name));
                bind.insert("pane".into(), pane.get("pane_id").cloned().unwrap_or(Value::Null));
                bind.insert("cwd".into(), cwd_raw.clone());
                bind.insert("status".into(), pane.get("agent_status").cloned().unwrap_or(Value::Null));
                set_entry(&mut view.active, &sid, bind, false);
                let title = pane.get("terminal_title_stripped").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
                if let Some(topic) = topic_of(&title, agent, cwd.as_deref().unwrap_or("")).filter(|t| !t.is_empty()) {
                    set_entry(&mut view.titles, &sid, topic, false);
                }
            }
        }
    }
    view
}

fn herdr_snapshot(socket: &str) -> Result<Value, String> {
    let res = crate::pane::herdr_call(socket, "session.snapshot", json!({}), Duration::from_secs(5)).map_err(|e| {
        if e.contains("[Errno 11]") || e.contains("Resource temporarily unavailable") { "timed out".to_string() } else { e }
    })?;
    Ok(res.get("snapshot").cloned().unwrap_or(res))
}

/// 常规扫描止于两层，遇到专用工作树目录时再检查其中的任务和仓库两级。
fn scan_roots(roots: &[String]) -> Vec<String> {
    fn walk(folder: &Path, level: u8, limit: u8, found: &mut Vec<String>) {
        if work::foreign_mount(&folder.to_string_lossy()) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                || name == "node_modules"
                || !entry.file_type().is_ok_and(|k| k.is_dir())
            {
                continue;
            }
            let d = entry.path();
            if d.join(".git").exists() {
                found.push(d.to_string_lossy().into_owned());
            } else if level <= 2 && matches!(name.as_ref(), "wt" | "worktrees") {
                walk(&d, level + 1, level + 2, found);
            } else if level < limit {
                walk(&d, level + 1, limit, found);
            }
        }
    }
    let mut found = Vec::new();
    for r in roots {
        let root = Path::new(r);
        if root.is_symlink() || work::foreign_mount(r) {
            continue;
        }
        if root.join(".git").exists() {
            found.push(r.clone());
        }
        walk(root, 1, 2, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

/// 从本机活动终端向上寻找邻近的工作树集合，覆盖未配置扫描根的独立验证目录。
fn live_roots(dirs: &[String]) -> Vec<String> {
    let mut roots = Vec::new();
    for dir in dirs {
        if !Path::new(dir).is_absolute() || work::foreign_mount(dir) {
            continue;
        }
        for parent in Path::new(dir)
            .ancestors()
            .take(4)
            .filter(|p| p.parent().is_some())
        {
            for name in ["wt", "worktrees"] {
                let root = parent.join(name);
                if !root.is_symlink() && root.is_dir() {
                    roots.push(root.to_string_lossy().into_owned());
                }
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// 缺失记录可供追溯，旧容量只放入历史字段，避免报表把它算在当前磁盘上。
fn normalize_disk(t: &mut Obj) {
    if flag(t, "missing") {
        if let Some(bytes) = t.get("disk_bytes").filter(|v| v.is_number()).cloned() {
            t.insert("last_disk_bytes".into(), bytes);
        }
        for key in DISK_KEYS {
            t.remove(key);
        }
    }
}

pub fn records(c: &Connection, table: &str) -> Vec<Value> {
    let Ok(mut stmt) = c.prepare(&format!("SELECT data FROM {table} ORDER BY id")) else { return vec![] };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| rows.filter_map(Result::ok).filter_map(|t| serde_json::from_str::<Value>(&t).ok()).map(|mut v| {
            if table == "trees" {
                if let Some(t) = v.as_object_mut() {
                    normalize_disk(t);
                }
            }
            v
        }).collect())
        .unwrap_or_default()
}

/// 本轮要检查的主工作树列表（collect.discover）。
fn discover(c: &Connection, settings: &Settings, live_dirs: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = live_dirs.to_vec();
    let cutoff = pyos::now() - NATIVE_DAYS * 86400.0;
    for s in claude_sessions().into_iter().chain(codex_sessions()) {
        if s.at() >= cutoff && !s.cwd.is_empty() {
            candidates.push(s.cwd.clone());
        }
    }
    for s in records(c, "sessions") {
        if crate::work_report::num_or0(s.get("last_seen").filter(|v| truthy(v))) >= cutoff {
            let mut items = vec![s.get("cwd").cloned().unwrap_or(Value::Null)];
            items.extend(s.get("worktrees").and_then(Value::as_array).cloned().unwrap_or_default());
            candidates.extend(items.iter().filter(|v| truthy(v)).map(py_str));
        }
    }
    let mut roots = settings.roots.clone();
    roots.extend(live_roots(live_dirs));
    roots.sort();
    roots.dedup();
    candidates.extend(scan_roots(&roots));
    candidates.extend(cached(c, "repos").and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(py_str));
    candidates.sort();
    candidates.dedup();
    let home = crate::paths::home().to_string_lossy().into_owned();
    let mut mains: Vec<String> = Vec::new();
    for p in candidates.iter().filter(|p| p.starts_with('/')) {
        if !pyos::isdir(p) {
            continue;
        }
        if let Some((_, main)) = toplevel(p) {
            if main != home && !mains.contains(&main) {
                mains.push(main);
            }
        }
    }
    mains.retain(|m| pyos::isdir(m));
    mains.sort();
    mains
}

/// 仓库显示名、别名与目标分支：配置（按 remote 匹配）优先，否则自动探测。
pub fn describe(main: &str, settings: &Settings) -> RepoInfo {
    let project = settings.project_for(&work::remotes_of(main)).cloned();
    let target = settings
        .targets
        .iter()
        .find(|(k, _)| k == main)
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| project.as_ref().and_then(|p| p.target.clone()))
        .or_else(|| remote_head(main));
    RepoInfo { repo: main.to_string(), name: pyos::path_name(main), alias: project.and_then(|p| p.alias), target }
}

/// 把一次扫描结果分配到全部工作树；CPU 百分比来自相邻采样差值。
pub fn apply_processes(items: &mut [Obj], procs: &[Proc], previous: &HashMap<String, Obj>, now: f64, build: &[String]) {
    let paths: Vec<String> = items.iter().map(|t| text(t, "path")).collect();
    if items.is_empty() {
        return;
    }
    let files = usage::OpenFiles::collect(procs);
    let found = attribute(procs, &paths, build);
    let empty = Obj::new();
    for t in items.iter_mut() {
        t.remove("open_file_pid");
        t.remove("file_check_failed");
        match &files {
            Ok(snapshot) => {
                if let Some(pid) = snapshot.holder(&text(t, "path")) {
                    t.insert("open_file_pid".into(), json!(pid));
                }
            }
            Err(_) => {
                t.insert("file_check_failed".into(), true.into());
            }
        }
        let before = previous.get(&text(t, "id")).unwrap_or(&empty);
        let last: Vec<&Value> = before.get("processes").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
        let since = before.get("process_at").or(before.get("observed_at")).and_then(|v| num(Some(v))).unwrap_or(now);
        let elapsed = now - since;
        let mut list = Vec::new();
        for p in found.trees.get(&text(t, "path")).into_iter().flatten() {
            let mut item = process_keys(p);
            let b = last.iter().rev().find(|x| x.get("pid") == p.get("pid"));
            let cpu = match b {
                Some(b) if elapsed > 0.0 && b.get("started") == p.get("started") => {
                    let prev = num(b.get("cpu_seconds")).unwrap_or(0.0);
                    json!(100.0 * (num(p.get("cpu_seconds")).unwrap_or(0.0) - prev) / elapsed)
                }
                _ => Value::Null,
            };
            item.insert("cpu_percent".into(), cpu);
            list.push(Value::Object(item));
        }
        t.insert("processes".into(), Value::Array(list));
        t.insert("process_unknown".into(), json!(!found.unknown.is_empty()));
        t.insert("process_at".into(), json!(now));
    }
}

/// 本轮是否重新检查（collect.hot）。
fn hot(previous: &Obj, entry: &Obj, now: f64, idle: f64) -> bool {
    let branch = match entry.get("branch") {
        Some(v) => py_str(v),
        None => "detached".into(),
    };
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    let session_at = previous.get("session_at").filter(|v| truthy(v)).and_then(|v| num(Some(v)));
    // 旧版本缓存没有核查忽略项，候选树每轮重新确认，避免复用过时的可回收结论。
    previous.get("advice").and_then(Value::as_str) == Some("可回收")
        || flag(previous, "active_now")
        || flag(previous, "pane_active")
        || flag(previous, "processes")
        || flag(previous, "files")
        || session_at.is_some_and(|s| now - s < 3600.0)
        || entry.get("HEAD").unwrap_or(&Value::Null) != previous.get("head").unwrap_or(&Value::Null)
        || Some(&json!(branch)) != previous.get("branch")
        || now - previous.get("observed_at").filter(|v| truthy(v)).and_then(|v| num(Some(v))).unwrap_or(0.0) >= idle
}

/// 会话证据的扫描范围：各仓库的上级目录与 roots，去掉被包含的子目录。
fn evidence_roots(repos: &[String], settings: &Settings) -> Vec<String> {
    let mut found: Vec<String> = repos.iter().map(|r| pyos::dirname(r)).chain(settings.roots.iter().cloned()).collect();
    found.sort();
    found.dedup();
    let home_parent = pyos::dirname(&pyos::pure_path(&crate::paths::home().to_string_lossy()));
    found.retain(|r| r != "/" && *r != home_parent);
    let all = found.clone();
    found.retain(|r| !all.iter().any(|o| o != r && r.starts_with(&format!("{o}/"))));
    found
}

pub struct CollectResult {
    pub repos: usize,
    pub trees: usize,
    pub errors: Vec<String>,
}

fn event(c: &Connection, kind: &str, data: &Value) -> rusqlite::Result<()> {
    c.execute("INSERT INTO events(time,kind,data) VALUES (?,?,?)", params![pyos::now(), kind, pyjson::dumps(data)]).map(|_| ())
}

pub fn prune(c: &Connection) -> rusqlite::Result<()> {
    let now = pyos::now();
    c.execute("DELETE FROM events WHERE time < ?", [now - 30.0 * 86400.0])?;
    c.execute("DELETE FROM events WHERE id <= (SELECT id FROM events ORDER BY id DESC LIMIT 1 OFFSET ?)", [10000])?;
    c.execute("DELETE FROM previews WHERE json_extract(data, '$.expires') < ?", [now])?;
    Ok(())
}

pub fn store_event(kind: &str, data: &Value) -> Result<(), String> {
    let c = work::connect().map_err(|e| e.to_string())?;
    event(&c, kind, data).map_err(|e| e.to_string())
}

pub fn put(c: &Connection, table: &str, key: &str, data: &Value) -> rusqlite::Result<()> {
    c.execute(&format!("INSERT OR REPLACE INTO {table} VALUES (?,?)"), params![key, pyjson::dumps(data)]).map(|_| ())
}

/// 校准全部工作树与会话，保留失联及历史记录（collect.collect）。
pub fn collect(settings: &Settings, disk: bool) -> Result<CollectResult, String> {
    let now = pyos::now();
    let view = live_view();
    let mut errors = view.errors.clone();
    let mut c = work::connect().map_err(|e| e.to_string())?;
    let repos = discover(&c, settings, &view.dirs);
    let old_list: Vec<Obj> = records(&c, "trees").iter().map(obj).collect();
    let old: HashMap<String, Obj> = old_list.iter().map(|t| (text(t, "id"), t.clone())).collect();
    let mut items: Vec<Obj> = Vec::new();
    let mut scanned: Vec<String> = Vec::new();
    let idle = settings.get("idle_status_interval");
    for main in &repos {
        let attempt = (|| -> Result<(), String> {
            let info = describe(main, settings);
            let entries = worktrees(main)?;
            let first = entries.first().ok_or("list index out of range")?;
            let main_path = pyos::resolve(&entry_path(first)?);
            let ctx = repo_context(main, info.target.as_deref())?;
            for e in &entries {
                let previous = old.get(&pyos::resolve(&entry_path(e)?));
                match previous {
                    Some(p) if !hot(p, e, now, idle) && p.get("target").unwrap_or(&Value::Null) == &opt(&info.target) => {
                        let mut t = p.clone();
                        t.insert("registered".into(), json!(true));
                        t.insert("alias".into(), opt(&info.alias));
                        t.insert("missing".into(), json!(!pyos::isdir(&text(p, "path"))));
                        t.insert("locked".into(), json!(flag(e, "locked")));
                        t.insert("prunable".into(), json!(flag(e, "prunable")));
                        items.push(t);
                    }
                    _ => items.push(inspect_tree(&info, e, &main_path, previous, Some(&ctx))),
                }
            }
            Ok(())
        })();
        match attempt {
            Ok(()) => scanned.push(main.clone()),
            Err(e) => errors.push(format!("{main}: {e}")),
        }
    }
    let observed: Vec<String> = items.iter().map(|t| text(t, "id")).collect();
    let mut everything = items.clone();
    for previous in &old_list {
        let key = text(previous, "id");
        if observed.contains(&key) {
            continue;
        }
        let repo = text(previous, "repo");
        if scanned.contains(&repo) || !pyos::isdir(&repo) {
            let mut t = previous.clone();
            t.insert("registered".into(), json!(false));
            t.insert("missing".into(), json!(!pyos::exists(&text(previous, "path"))));
            everything.push(t);
        } else {
            everything.push(previous.clone());
        }
    }
    apply_processes(&mut everything, &proc_scan(), &old, now, &settings.build_processes);
    if let Err(e) = activity_scan(&evidence_roots(&repos, settings), Some(20.0)) {
        errors.push(format!("会话证据：{e}"));
    }
    let natives = native_by_tree(&everything.iter().map(|t| text(t, "path")).collect::<Vec<_>>());
    let live_paths: Vec<String> = items.iter().filter(|t| !flag(t, "missing")).map(|t| text(t, "path")).collect();
    let (by_tree, by_session) = summarize(&live_paths);
    let mut titles: Vec<(String, String)> = Vec::new();
    for x in codex_sessions() {
        let title = py_str(&x.title);
        if !title.is_empty() {
            set_entry(&mut titles, &format!("codex:{}", x.id), title, true);
        }
    }
    for (k, v) in &view.titles {
        set_entry(&mut titles, k, v.clone(), true);
    }
    let title_of = |k: &str| titles.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
    let registry = registry(&settings.retain_registries);
    if let Err(e) = &registry {
        errors.push(e.clone());
    }
    let listed = registry.as_deref().unwrap_or_default();
    let found_containers = containers_scan(settings);
    for t in everything.iter_mut() {
        let path = text(t, "path");
        t.insert("native".into(), natives.get(&path).cloned().unwrap_or(Value::Null));
        t.remove("registry_error");
        if let Err(e) = &registry {
            t.insert("registry_error".into(), json!(e));
        }
        t.insert("retained".into(), listed.iter().find(|(p, _)| *p == path).map(|(_, v)| v.clone()).unwrap_or(Value::Null));
        t.insert("pane_active".into(), json!(view.dirs.iter().any(|d| *d == path || d.starts_with(&format!("{path}/")))));
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    let current: HashMap<String, Obj> = {
        let mut stmt = tx.prepare("SELECT id, data FROM trees").map_err(|e| e.to_string())?;
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .filter_map(|(id, d)| serde_json::from_str::<Value>(&d).ok().map(|v| (id, obj(&v))))
            .collect()
    };
    for t in everything.iter_mut() {
        if let Some(cur) = current.get(&text(t, "id")) {
            for k in DISK_KEYS {
                if let Some(v) = cur.get(k) {
                    t.insert(k.into(), v.clone());
                }
            }
        }
    }
    let mut saved: Vec<(String, Obj)> = {
        let mut stmt = tx.prepare("SELECT data FROM sessions").map_err(|e| e.to_string())?;
        stmt.query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .filter_map(|d| serde_json::from_str::<Value>(&d).ok())
            .map(|v| (text(&obj(&v), "id"), obj(&v)))
            .collect()
    };
    for (sid, s) in saved.iter_mut() {
        let mut changed = false;
        let old_mrs = s.get("mrs").and_then(Value::as_array).cloned().unwrap_or_default();
        let mrs = settings.normalize_mrs(&old_mrs);
        if mrs != old_mrs {
            s.insert("mrs".into(), Value::Array(mrs));
            changed = true;
        }
        if let Some((_, live)) = view.active.iter().find(|(k, _)| k == sid) {
            s.insert("active".into(), json!(true));
            s.insert("status".into(), live.get("status").cloned().unwrap_or(Value::Null));
            s.insert("last_seen".into(), json!(now));
            for k in ["terminal", "socket", "pane", "session"] {
                if let Some(v) = live.get(k) {
                    s.insert(k.into(), v.clone());
                }
            }
            if let Some(cwd) = live.get("cwd").filter(|v| truthy(v)) {
                s.insert("cwd".into(), cwd.clone());
            }
            changed = true;
        } else if flag(s, "active") {
            s.insert("active".into(), json!(false));
            changed = true;
        }
        if let Some(title) = title_of(sid).filter(|t| !t.is_empty()) {
            let short: String = title.chars().take(100).collect();
            if s.get("title") != Some(&json!(short)) {
                s.insert("title".into(), json!(short));
                changed = true;
            }
        }
        let empty = Vec::new();
        let act = by_session.iter().find(|(k, _)| k == sid).map(|(_, v)| v).unwrap_or(&empty);
        if !act.is_empty() || flag(s, "activity") {
            let cwd = text(s, "cwd");
            let mut start: Option<String> = None;
            for t in &items {
                let p = text(t, "path");
                if (cwd == p || cwd.starts_with(&format!("{p}/"))) && start.as_ref().is_none_or(|b| p.len() > b.len()) {
                    start = Some(p);
                }
            }
            let mut sorted: Vec<&(String, Evidence)> = act.iter().collect();
            sorted.sort_by(|a, b| b.1.last().partial_cmp(&a.1.last()).unwrap_or(std::cmp::Ordering::Equal));
            let activity: Obj = sorted.iter().take(8).map(|(k, v)| (k.clone(), v.to_json())).collect();
            let update = [("activity", Value::Object(activity)), ("primary", primary(act, start.as_deref()))];
            if update.iter().any(|(k, v)| s.get(*k).unwrap_or(&Value::Null) != v) {
                for (k, v) in update {
                    s.insert(k.into(), v);
                }
                changed = true;
            }
        }
        if changed {
            put(&tx, "sessions", sid, &Value::Object(s.clone())).map_err(|e| e.to_string())?;
        }
    }
    for (sid, live) in &view.active {
        if saved.iter().any(|(k, _)| k == sid) {
            continue;
        }
        let agent = sid.split(':').next().unwrap_or("");
        let mut s = Obj::new();
        s.insert("id".into(), json!(sid));
        s.insert("agent".into(), json!(agent));
        for k in ["reqs", "mrs", "worktrees", "history"] {
            s.insert(k.into(), json!([]));
        }
        s.insert("cwd".into(), live.get("cwd").filter(|v| truthy(v)).cloned().unwrap_or(json!("")));
        s.insert("active".into(), json!(true));
        s.insert("status".into(), live.get("status").cloned().unwrap_or(Value::Null));
        s.insert("last_seen".into(), json!(now));
        let title: String = title_of(sid).unwrap_or_default().chars().take(100).collect();
        s.insert("title".into(), if title.is_empty() { Value::Null } else { json!(title) });
        for k in ["terminal", "socket", "pane", "session"] {
            if let Some(v) = live.get(k) {
                s.insert(k.into(), v.clone());
            }
        }
        put(&tx, "sessions", sid, &Value::Object(s.clone())).map_err(|e| e.to_string())?;
        saved.push((sid.clone(), s));
    }
    let active_minutes = settings.get("active_minutes");
    let reclaim_hours = settings.get("reclaim_hours");
    for t in everything.iter_mut() {
        let path = text(t, "path");
        let empty = Vec::new();
        let act = by_tree.iter().find(|(k, _)| *k == path).map(|(_, v)| v).unwrap_or(&empty);
        let mut recent: Vec<&(String, Evidence)> = act.iter().collect();
        recent.sort_by(|a, b| b.1.last().partial_cmp(&a.1.last()).unwrap_or(std::cmp::Ordering::Equal));
        let last_at = act.iter().map(|(_, v)| v.last()).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| if x > m { x } else { m })));
        let last_at = match last_at {
            Some(x) if x != 0.0 => json!(x),
            _ => Value::Null,
        };
        let saved_of = |k: &str| saved.iter().find(|(x, _)| x == k).map(|(_, s)| s.clone());
        let recent: Vec<Value> = recent
            .iter()
            .take(5)
            .map(|(k, v)| {
                let title = title_of(k).filter(|t| !t.is_empty()).map(|t| json!(t)).or_else(|| {
                    let s = saved_of(k).unwrap_or_default();
                    s.get("locked_title").filter(|v| truthy(v)).cloned().or_else(|| s.get("title").cloned())
                });
                json!({"session": k, "writes": v.writes, "execs": v.execs, "last": v.last(), "title": title.unwrap_or(Value::Null)})
            })
            .collect();
        let activity = json!({
            "sessions": act.len(), "writes": act.iter().map(|(_, v)| v.writes).sum::<i64>(),
            "execs": act.iter().map(|(_, v)| v.execs).sum::<i64>(), "last_at": last_at, "recent": recent,
        });
        t.insert("activity".into(), activity);
        t.insert("session_at".into(), last_at);
        normalize_disk(t);
        derive(t, now, active_minutes, reclaim_hours);
    }
    usage::protect_nested(&mut everything);
    for t in &everything {
        put(&tx, "trees", &text(t, "id"), &Value::Object(t.clone())).map_err(|e| e.to_string())?;
    }
    put_cache(&tx, "repos", &json!(repos)).map_err(|e| e.to_string())?;
    let registered: Vec<String> = items.iter().map(|t| text(t, "path")).collect();
    put_cache(&tx, "orphans", &Value::Array(orphans(&settings.roots, &registered, listed))).map_err(|e| e.to_string())?;
    put_cache(&tx, "containers", &Value::Array(found_containers)).map_err(|e| e.to_string())?;
    prune(&tx).map_err(|e| e.to_string())?;
    if !errors.is_empty() {
        event(&tx, "采集异常", &json!({"errors": errors})).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if disk {
        sample_disk(true, settings);
    }
    Ok(CollectResult { repos: repos.len(), trees: items.len(), errors })
}

/// 为到期的工作树统计磁盘；嵌套工作树从外层扣除，共享 Git 目录每个仓库只统计一次（collect.sample_disk）。
pub fn sample_disk(force: bool, settings: &Settings) -> usize {
    let interval = settings.get("disk_interval");
    let Ok(c) = work::connect() else { return 0 };
    let items: Vec<Obj> = records(&c, "trees").iter().map(obj).collect();
    let paths: Vec<String> = items.iter().filter(|t| !flag(t, "missing")).map(|t| text(t, "path")).collect();
    let mut shared: Vec<(String, i64)> = Vec::new();
    let mut done = 0;
    for t in &items {
        if flag(t, "missing") || t.get("registered").is_some_and(|v| !truthy(v)) {
            continue;
        }
        let disk_at = t.get("disk_at").filter(|v| truthy(v)).and_then(|v| num(Some(v)));
        if !force && disk_at.is_some_and(|d| pyos::now() - d < interval) {
            continue;
        }
        let path = text(t, "path");
        let mut patch = Obj::new();
        patch.insert("disk_error".into(), Value::Null);
        let attempt = (|| -> Result<(), String> {
            let (mut total, mut entries) = disk_detail(&path)?;
            let inside = |p: &String| p.starts_with(&format!("{path}/"));
            let nested: Vec<&String> =
                paths.iter().filter(|p| inside(p) && !paths.iter().any(|q| q != *p && p.starts_with(&format!("{q}/")) && inside(q))).collect();
            for inner in nested {
                let size = du(inner)?;
                total -= size;
                let top = pyos::relpath(inner, &path).split('/').next().unwrap_or("").to_string();
                for e in entries.iter_mut() {
                    if e.0 == top {
                        e.1 -= size;
                    }
                }
            }
            patch.insert("disk_bytes".into(), json!(total));
            patch.insert("ignored_bytes".into(), json!(entries.iter().filter(|e| e.2).map(|e| e.1).sum::<i64>()));
            patch.insert("disk_detail".into(), Value::Array(entries.iter().take(10).map(|e| json!([e.0, e.1, e.2])).collect()));
            let repo = text(t, "repo");
            let common = pyos::resolve(git(&repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"], 15.0)?.trim());
            let size = match shared.iter().find(|(k, _)| *k == common) {
                Some((_, s)) => *s,
                None => {
                    let s = du(&common)?;
                    shared.push((common.clone(), s));
                    s
                }
            };
            patch.insert("shared_git_path".into(), json!(common));
            patch.insert("shared_git_bytes".into(), json!(size));
            Ok(())
        })();
        if let Err(e) = attempt {
            patch.insert("disk_error".into(), json!(e));
        }
        patch.insert("disk_at".into(), json!(pyos::now()));
        let mut conn = match work::connect() {
            Ok(c) => c,
            Err(_) => continue,
        };
        if let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            let row: Option<String> = tx.query_row("SELECT data FROM trees WHERE id=?", [text(t, "id")], |r| r.get(0)).optional().ok().flatten();
            if let Some(row) = row.and_then(|r| serde_json::from_str::<Value>(&r).ok()) {
                let mut current = obj(&row);
                for (k, v) in &patch {
                    current.insert(k.clone(), v.clone());
                }
                // 目录可能在耗时的 du 期间已被另一轮扫描标为缺失。
                normalize_disk(&mut current);
                let _ = put(&tx, "trees", &text(t, "id"), &Value::Object(current));
            }
            let _ = tx.commit();
        }
        done += 1;
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 额外扫描仅对惯例目录扩展深度，不跟随链接或递归枚举一般构建产物。
    #[test]
    fn scoped_roots_and_live_siblings() {
        let tmp = crate::util::TempDir::new().unwrap();
        let root = &tmp.0;
        let tree = root.join("project/wt/task/repo");
        let live = root.join("project/output/run");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(".git"), "gitdir: ../meta").unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(root.join("project/cache/task/repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("project/wt/task/nested/repo/.git")).unwrap();
        std::os::unix::fs::symlink(root.join("project/cache"), root.join("worktrees")).unwrap();
        let expect = vec![tree.to_string_lossy().into_owned()];
        assert_eq!(scan_roots(&[root.to_string_lossy().into_owned()]), expect);
        let live = live.to_string_lossy().into_owned();
        let roots = live_roots(&[live.clone(), live]);
        assert!(roots.contains(&root.join("project/wt").to_string_lossy().into_owned()));
        assert!(scan_roots(&roots).contains(&expect[0]));
    }

    /// 旧数据库首次读取就排除缺失项的历史占用，失去登记但仍存在的目录保留实占。
    #[test]
    fn missing_disk_history_not_current() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE trees(id TEXT PRIMARY KEY, data TEXT)")
            .unwrap();
        for missing in [false, true] {
            let t = json!({"missing":missing, "registered":false,"disk_bytes":1024,"ignored_bytes":20,"shared_git_bytes":30,"disk_at":100});
            put(&c, "trees", &missing.to_string(), &t).unwrap();
        }
        let rows = records(&c, "trees");
        assert_eq!(rows[0]["disk_bytes"], 1024);
        assert_eq!(rows[1]["last_disk_bytes"], 1024);
        assert!(DISK_KEYS.iter().all(|key| rows[1].get(*key).is_none()));
    }

    /// 先处理子树也不能漏掉活跃父树，释放引用后下一轮可以正常恢复建议。
    #[test]
    fn file_activity_and_nested_advice() {
        let mut trees: Vec<Obj> = ["/repo/inner", "/repo-other", "/repo"]
            .iter()
            .map(|path| obj(&json!({"path":path,"registered":true,"merged":true})))
            .collect();
        trees[2].insert("open_file_pid".into(), json!(42));
        let update = |items: &mut [Obj]| {
            for t in items.iter_mut() {
                derive(t, 100000., 5., 1.);
            }
            usage::protect_nested(items);
        };
        update(&mut trees);
        assert_eq!(trees[0]["advice"], "进行中");
        assert_eq!(trees[1]["advice"], "可回收");
        assert_eq!(trees[2]["active_why"], "文件占用");
        trees[2].remove("open_file_pid");
        update(&mut trees);
        assert!(trees.iter().all(|t| t["advice"] == "可回收"));
    }

    #[test]
    fn iso_and_topics() {
        assert_eq!(iso_stamp(&json!("2026-01-02T03:04:05.5Z")), Some(1767323045.5));
        assert_eq!(iso_stamp(&json!("2026-01-02T03:04:05+08:00")), Some(1767294245.0));
        assert_eq!(iso_stamp(&json!("garbage")), None);
        assert_eq!(topic_of("⠋ 修复 | proj", "codex", "/x/proj").as_deref(), Some("修复"));
        assert_eq!(topic_of("claude", "claude", "/x"), None);
    }

    #[test]
    fn commands_enter_dirs() {
        let found = from_command("cd /a/b && git -C 'x y' status; pushd ../c", Some("/base"));
        assert_eq!(found.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["/a/b", "/c", "/base/x y"]);
        let codex = from_codex(r#"{"cmd": ["bash", "-lc", "cd sub"], "workdir": "/w"}"#, None);
        assert_eq!(codex.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["/w", "/w/sub"]);
    }
}
