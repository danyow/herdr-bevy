//! 工作树清理：可复查的删除预览，执行前重新读取全部阻止条件，规则不放宽。
//!
//! 阻止条件：主工作树、锁定、登记保留、忽略项、任何改动、检查失败、目录内嵌其他工作树、归属进程、无法判定的进程、
//! hc 或 Herdr 不可访问、活动窗格或终端停在目录里、活动会话近期在此操作、目录缺失、没有合并证据、
//! 目标不是远端跟踪分支、远端目标无法证明仍包含 HEAD。删除只移走目录并注销这一个工作树，分支保留。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::truthy;
use crate::pyos::{self, py_str};
use crate::work::{self, Settings};
use crate::work_scan::{self as scan, LiveView, Obj, Proc, RepoContext, RepoInfo, obj};
use crate::{pyjson, work_report};

const TICKET_SECONDS: f64 = 300.0;
const TRASH_GRACE: f64 = 3600.0;

fn text(t: &Obj, key: &str) -> String {
    t.get(key).map(py_str).unwrap_or_default()
}

const WORKERS: usize = 6;

/// 同一轮预览共用的工作树列表、进程扫描、实时视图与远端查询（cleanup.assess 的 shared）。
/// 由最多 6 个线程并行复核，缓存都加锁；查询失败不缓存。
#[derive(Default)]
pub struct Shared {
    listed: Mutex<Option<Vec<(String, Vec<Obj>)>>>,
    procs: OnceLock<Vec<Proc>>,
    files: OnceLock<Result<scan::usage::OpenFiles, &'static str>>,
    view: OnceLock<LiveView>,
    records: OnceLock<HashMap<String, Obj>>,
    info: Mutex<HashMap<String, RepoInfo>>,
    ctx: Mutex<HashMap<String, RepoContext>>,
    remote: Mutex<HashMap<(String, String), String>>,
    remote_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// 已刷新过目标分支的仓库；刷新期间持有此锁。
    fetched: Mutex<Vec<String>>,
}

impl Shared {
    /// 预先取好工作树列表、进程与实时视图（preview_many 与 reclaim_apply 的做法）。
    fn prepared() -> Shared {
        let shared = Shared::default();
        *shared.listed.lock().unwrap() = Some(listed_repos(&[]));
        let procs = scan::proc_scan();
        let _ = shared.files.set(scan::usage::OpenFiles::collect(&procs));
        let _ = shared.procs.set(procs);
        let _ = shared.view.set(scan::live_view());
        shared
    }
}

/// 最多 WORKERS 个线程并行处理，结果按输入顺序返回。
fn parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(item) = items.get(i) else { break };
                    let r = work(item);
                    results.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    results.into_inner().unwrap().into_iter().map(|r| r.expect("并行结果")).collect()
}

/// 只刷新目标远端跟踪分支，不拉取其他分支和标签。
fn fetch_target(repo: &str, target: &str) -> Result<(), String> {
    let Some((remote, branch)) = target.split_once('/') else { return Err(format!("目标不是远端跟踪分支，无法刷新：{target}")) };
    scan::git(repo, &["fetch", "--no-tags", remote, &format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}")], 120.0).map(|_| ())
}

fn known_repos() -> Vec<String> {
    let Ok(c) = work::connect() else { return vec![] };
    scan::cached(&c, "repos").and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().map(py_str).filter(|r| pyos::isdir(r)).collect()
}

/// 已知仓库的 git 工作树列表；读不到的仓库跳过。
fn listed_repos(extra: &[String]) -> Vec<(String, Vec<Obj>)> {
    let mut repos: Vec<String> = Vec::new();
    for r in known_repos().into_iter().chain(extra.iter().cloned()) {
        if !repos.contains(&r) {
            repos.push(r);
        }
    }
    repos.into_iter().filter_map(|r| scan::worktrees(&r).ok().map(|w| (r, w))).collect()
}

fn resolved(e: &Obj) -> String {
    pyos::resolve(&scan::entry_path(e).unwrap_or_default())
}

/// 远端已前进时，新提交本地已有且仍包含已证明的合并证据，则无需 fetch。
fn still_contains(repo: &str, remote_head: &str, t: &Obj) -> bool {
    let Some(target_head) = t.get("target_head").filter(|v| truthy(v)).map(py_str) else { return false };
    scan::git(repo, &["cat-file", "-e", &format!("{remote_head}^{{commit}}")], 15.0).is_ok()
        && scan::git(repo, &["merge-base", "--is-ancestor", &target_head, remote_head], 15.0).is_ok()
}

pub struct Assessment {
    pub tree: Obj,
    pub reasons: Vec<String>,
    pub fingerprint: String,
    pub ignored: Vec<Value>,
}

/// 预览只统计文件名和逻辑大小，不跟随符号链接。统计失败也不能解除保护。
fn ignored_summary(path: &str) -> Result<Value, String> {
    let raw = scan::git(path, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"], 15.0)?;
    let mut count = 0;
    let mut bytes = 0u64;
    let mut examples = Vec::new();
    for name in raw.split('\0').filter(|p| !p.is_empty()) {
        let meta = std::fs::symlink_metadata(Path::new(path).join(name)).map_err(|e| e.to_string())?;
        count += 1;
        bytes = bytes.saturating_add(meta.len());
        if examples.len() < 3 {
            examples.push(name);
        }
    }
    Ok(json!({"count": count, "bytes": bytes, "examples": examples}))
}

/// 一个路径可能有多份外部登记，按采集时相同的规范路径匹配。
fn retained(path: &str, settings: &Settings) -> Result<bool, String> {
    Ok(scan::registry(&settings.retain_registries)?.iter().any(|(p, record)| p == path && scan::is_retained(record)))
}

/// 读取即时证据，不用采集结果授权删除（cleanup.assess）。
pub fn assess(path: &str, fetch: bool, memo: &Shared, settings: &Settings) -> Result<Assessment, String> {
    let path = pyos::resolve(path);
    let top = if pyos::isdir(&path) { scan::toplevel(&path) } else { None };
    let needs_list = memo.listed.lock().unwrap().is_none();
    if needs_list {
        let extra: Vec<String> = top.iter().map(|t| t.1.clone()).collect();
        let found = listed_repos(&extra);
        memo.listed.lock().unwrap().get_or_insert(found);
    }
    let find = |listed: &Vec<(String, Vec<Obj>)>| listed.iter().find(|(_, es)| es.iter().any(|e| resolved(e) == path)).map(|(r, _)| r.clone());
    let snapshot = memo.listed.lock().unwrap().clone().unwrap_or_default();
    let mut repo = find(&snapshot);
    if repo.is_none() {
        if let Some((_, main)) = &top {
            if !snapshot.iter().any(|(r, _)| r == main) {
                let entries = scan::worktrees(main)?;
                let hit = entries.iter().any(|e| resolved(e) == path);
                let mut guard = memo.listed.lock().unwrap();
                let list = guard.get_or_insert_with(Vec::new);
                match list.iter_mut().find(|(r, _)| r == main) {
                    Some(item) => item.1 = entries,
                    None => list.push((main.clone(), entries)),
                }
                repo = hit.then(|| main.clone());
            }
        }
    }
    let Some(repo) = repo else { return Err("不是已知仓库登记的工作树".into()) };
    let listed = memo.listed.lock().unwrap().clone().unwrap_or_default();
    let entries = listed.iter().find(|(r, _)| *r == repo).map(|(_, e)| e.clone()).unwrap_or_default();
    let entry = entries.iter().find(|e| resolved(e) == path).cloned().unwrap_or_default();
    let others: Vec<String> = listed.iter().flat_map(|(_, es)| es.iter().map(resolved)).collect();
    let cached_info = memo.info.lock().unwrap().get(&repo).cloned();
    let info = cached_info.unwrap_or_else(|| {
        let found = scan::describe(&repo, settings);
        memo.info.lock().unwrap().entry(repo.clone()).or_insert(found).clone()
    });
    let cached_ctx = memo.ctx.lock().unwrap().get(&repo).cloned();
    let ctx = match cached_ctx {
        Some(c) => Some(c),
        None => scan::repo_context(&repo, info.target.as_deref()).ok().inspect(|c| {
            memo.ctx.lock().unwrap().insert(repo.clone(), c.clone());
        }),
    };
    let records = memo.records.get_or_init(|| {
        work::connect().map(|c| scan::records(&c, "trees").iter().map(|t| (text(&obj(t), "path"), obj(t))).collect()).unwrap_or_default()
    });
    let previous = records.get(&path).cloned();
    let main_path = entries.first().map(resolved).unwrap_or_default();
    let mut t = scan::inspect_tree(&info, &entry, &main_path, previous.as_ref(), ctx.as_ref());
    let mut nested: Vec<String> = others.iter().filter(|p| p.starts_with(&format!("{path}/"))).cloned().collect();
    nested.sort();
    let mut paths = vec![path.clone()];
    paths.extend(others.iter().cloned());
    let procs = memo.procs.get_or_init(scan::proc_scan);
    let files = memo.files.get_or_init(|| scan::usage::OpenFiles::collect(procs));
    let found = scan::attribute(procs, &paths, &settings.build_processes);
    let processes: Vec<Value> = found.trees.get(&path).into_iter().flatten().map(|p| Value::Object(scan::process_keys(p))).collect();
    t.insert("processes".into(), Value::Array(processes.clone()));
    t.insert("process_unknown".into(), json!(!found.unknown.is_empty()));
    let mut reasons: Vec<String> = Vec::new();
    match retained(&path, settings) {
        Ok(true) => {
            reasons.push("工作树已登记保留".into());
            t.insert("retained".into(), json!({"status": "retained"}));
        }
        Err(e) => reasons.push(e),
        Ok(false) => {}
    }
    if t.contains_key("ignored_paths") {
        match ignored_summary(&path) {
            Ok(summary) if summary["count"] != 0 => {
                reasons.push(format!("存在 Git 忽略项，共 {} 项，{}，例如 {}", summary["count"], work_report::size(summary.get("bytes")), summary["examples"]));
                t.insert("ignored_summary".into(), summary);
            }
            _ => reasons.push(format!("存在 Git 忽略项，无法完整统计，匹配路径 {}", t["ignored_paths"])),
        }
    }
    let flag = |k: &str| t.get(k).is_some_and(truthy);
    if flag("main") {
        reasons.push("主工作树".into());
    }
    if flag("locked") {
        reasons.push("工作树已锁定".into());
    }
    if flag("files") {
        reasons.push("存在已暂存、未暂存或未跟踪文件".into());
    }
    if flag("error") {
        reasons.push(format!("检查失败：{}", text(&t, "error")));
    }
    if !nested.is_empty() {
        reasons.push(format!("目录内含其他工作树：{}", nested.join("、")));
    }
    if !processes.is_empty() {
        let names: Vec<String> = processes.iter().take(5).map(|p| format!("{}({})", py_str(&p["name"]), py_str(&p["pid"]))).collect();
        reasons.push(format!("存在活动进程：{}", names.join("、")));
    }
    if flag("process_unknown") {
        reasons.push("有进程的工作目录与命令行都无法读取，不能排除其使用此目录".into());
    }
    // 打开文件与进程工作目录可以属于不同工作树，必须独立核对。
    match files {
        Ok(snapshot) => {
            if let Some(pid) = snapshot.holder(&path) {
                reasons.push(format!("进程 {pid} 仍在使用目录中的文件"));
            }
        }
        Err(reason) => reasons.push((*reason).into()),
    }
    let view = memo.view.get_or_init(scan::live_view);
    if !view.errors.is_empty() {
        reasons.push(format!("hc 或部分 Herdr 服务端不可访问：{}", view.errors.iter().take(3).cloned().collect::<Vec<_>>().join("；")));
    }
    if view.dirs.iter().any(|d| *d == path || d.starts_with(&format!("{path}/"))) {
        reasons.push("仍有活动窗格或终端使用此目录".into());
    }
    let window = settings.get("active_minutes") * 60.0;
    // 扫描出的活动父树和本轮新出现的父树占用都能阻止对子树的单独删除。
    for parent in others.iter().filter(|p| **p != path && Path::new(&path).starts_with(p)) {
        if found.trees.get(parent).is_some_and(|v| !v.is_empty())
            || files.as_ref().is_ok_and(|snapshot| snapshot.holder(parent).is_some())
            || view.dirs.iter().any(|dir| Path::new(dir).starts_with(parent))
            || records.get(parent).is_some_and(|t| t.get("active_now").is_some_and(truthy))
        {
            reasons.push(format!("上级工作树仍在使用：{parent}"));
            break;
        }
    }
    let sessions = work::connect().map(|c| scan::records(&c, "sessions")).unwrap_or_default();
    for s in &sessions {
        let Some(v) = s.get("activity").and_then(|a| a.get(&path)).filter(|v| truthy(v)) else { continue };
        let last = |i: usize| v.get(i).and_then(Value::as_f64).unwrap_or(0.0);
        if s.get("active").is_some_and(truthy) && pyos::now() - last(2).max(last(3)) <= window {
            let who = s.get("title").filter(|x| truthy(x)).map(py_str).unwrap_or_else(|| s.get("id").map(py_str).unwrap_or_default());
            reasons.push(format!("有活动会话最近在此目录操作：{who}"));
        }
    }
    if flag("missing") {
        reasons.push("目录已不存在；仅提供遗留登记审查，不执行批量 prune".into());
    }
    if !scan::eligible(&t) {
        reasons.push("没有目标分支包含当前 HEAD 的证据（补丁等价仅在分支保留时认可）".into());
    }
    let target = t.get("target").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    match target.split_once('/') {
        None => reasons.push(format!(
            "清理要求目标为远端跟踪分支{}",
            if target.is_empty() { "（此仓库没有可用的目标分支）" } else { "" }
        )),
        Some((remote, branch)) if flag("head") => {
            // 同一仓库的远端只查询一次；查询失败不缓存，下一个工作树会重试。
            let key = (repo.clone(), target.clone());
            let lock = memo.remote_locks.lock().unwrap().entry(repo.clone()).or_default().clone();
            let actual = {
                let _held = lock.lock().unwrap();
                let cached = memo.remote.lock().unwrap().get(&key).cloned();
                match cached {
                    Some(found) => Ok(found),
                    None => scan::git(&repo, &["ls-remote", "--exit-code", remote, &format!("refs/heads/{branch}")], 60.0)
                        .and_then(|out| out.split_whitespace().next().map(str::to_string).ok_or_else(|| "list index out of range".to_string()))
                        .inspect(|found| {
                            memo.remote.lock().unwrap().insert(key.clone(), found.clone());
                        }),
                }
            };
            match actual {
                Ok(actual) => {
                    let target_head = t.get("target_head").filter(|v| !v.is_null()).map(py_str);
                    let moved = |t: &Obj| Some(actual.clone()) != target_head && !still_contains(&repo, &actual, t);
                    let mut failed = None;
                    if moved(&t) && fetch {
                        let mut fetched = memo.fetched.lock().unwrap();
                        if !fetched.contains(&repo) {
                            match fetch_target(&repo, &target) {
                                Ok(()) => fetched.push(repo.clone()),
                                Err(e) => failed = Some(e),
                            }
                        }
                    }
                    match failed {
                        Some(e) => reasons.push(format!("无法核实远端目标分支：{}", e.trim().chars().take(200).collect::<String>())),
                        None if moved(&t) => reasons.push("远端目标已变化且无法证明仍包含 HEAD，请 fetch 后重新审查（--fetch）".into()),
                        None => {}
                    }
                }
                Err(e) => reasons.push(format!("无法核实远端目标分支：{}", e.trim().chars().take(200).collect::<String>())),
            }
        }
        Some(_) => {}
    }
    let mut finger = serde_json::Map::new();
    for k in ["path", "head", "branch", "files", "missing", "locked", "merge_state"] {
        finger.insert(k.into(), t.get(k).cloned().unwrap_or(Value::Null));
    }
    // 不把未设置的可选字段写进指纹，保留干净工作树的票据格式。
    for k in ["retained", "ignored_paths", "ignored_summary"] {
        if let Some(v) = t.get(k) {
            finger.insert(k.into(), v.clone());
        }
    }
    let digest = Sha256::digest(pyjson::dumps_ascii_sorted(&Value::Object(finger)).as_bytes());
    let fingerprint = digest.iter().map(|b| format!("{b:02x}")).collect();
    reasons.sort();
    reasons.dedup();
    Ok(Assessment { tree: t, reasons, fingerprint, ignored: found.ignored })
}

impl Assessment {
    fn to_json(&self) -> Obj {
        let mut out = Obj::new();
        out.insert("tree".into(), Value::Object(self.tree.clone()));
        out.insert("reasons".into(), json!(self.reasons));
        out.insert("fingerprint".into(), json!(self.fingerprint));
        out.insert("unreadable_ignored".into(), Value::Array(self.ignored.clone()));
        out
    }
}

/// 生成短时确认票据，不删除任何东西。
fn preview(path: &str, fetch: bool, memo: &Shared, settings: &Settings) -> Result<Obj, String> {
    let mut data = assess(path, fetch, memo, settings)?.to_json();
    data.insert("token".into(), json!(pyos::uuid4_hex()));
    data.insert("expires".into(), json!(pyos::now() + TICKET_SECONDS));
    let c = work::connect().map_err(|e| e.to_string())?;
    scan::prune(&c).map_err(|e| e.to_string())?;
    c.execute("INSERT INTO previews VALUES (?,?)", rusqlite::params![py_str(&data["token"]), pyjson::dumps(&Value::Object(data.clone()))])
        .map_err(|e| e.to_string())?;
    Ok(data)
}

pub fn reclaimable_paths() -> Vec<String> {
    let Ok(c) = work::connect() else { return vec![] };
    scan::records(&c, "trees")
        .iter()
        .filter(|t| t.get("advice").and_then(Value::as_str) == Some("可回收") && t.get("registered").is_none_or(truthy))
        .map(|t| t.get("path").map(py_str).unwrap_or_default())
        .collect()
}

/// 批量出票，同一轮共用工作树列表、进程扫描、实时视图与远端查询。
pub fn preview_many(paths: &[String], fetch: bool, settings: &Settings) -> Vec<Obj> {
    let memo = Shared::prepared();
    parallel(paths, |path| match preview(path, fetch, &memo, settings) {
        Ok(t) => t,
        Err(e) => {
            let mut t = Obj::new();
            t.insert("tree".into(), json!({"path": path}));
            t.insert("reasons".into(), json!([e]));
            t.insert("token".into(), Value::Null);
            t
        }
    })
}

/// 可回收的测试容器：同一需求的工作树全部可删时列为候选；找不到对应工作树的为孤立容器。
fn container_candidates(items: &[Value], ready: &[String], settings: &Settings) -> Vec<Value> {
    let found = scan::containers_scan(settings);
    if found.is_empty() {
        return vec![];
    }
    let registered: Vec<Value> = items.iter().filter(|t| t.get("registered").is_none_or(truthy)).cloned().collect();
    let keys = work_report::task_keys(&registered);
    let key_of = |p: &str| keys.iter().find(|(k, _)| k == p).map(|(_, v)| v.clone());
    let flag = |t: &Value, k: &str| t.get(k).is_some_and(truthy);
    let live: Vec<&Value> = items.iter().filter(|t| !flag(t, "main") && t.get("registered").is_none_or(truthy) && !flag(t, "missing")).collect();
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for c in found {
        let prefix = py_str(&c["prefix"]);
        match groups.iter_mut().find(|(p, _)| *p == prefix) {
            Some(g) => g.1.push(c),
            None => groups.push((prefix, vec![c])),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (prefix, members) in groups {
        let req = members[0]["req"].clone();
        let related: Vec<&&Value> = live
            .iter()
            .filter(|t| {
                let p = t.get("path").map(py_str).unwrap_or_default();
                key_of(&p).and_then(|k| scan::container_req_of(&k.1, settings)).map(Value::from) == Some(req.clone())
            })
            .collect();
        let paths: Vec<String> = related.iter().map(|t| t.get("path").map(py_str).unwrap_or_default()).collect();
        if !related.is_empty() && !paths.iter().all(|p| ready.contains(p)) {
            continue;
        }
        let memory: i64 = members.iter().map(|c| c.get("memory").and_then(Value::as_i64).unwrap_or(0)).sum();
        out.push(json!({
            "prefix": prefix, "req": req, "names": members.iter().map(|c| c["name"].clone()).collect::<Vec<_>>(),
            "memory": memory, "running": members.iter().filter(|c| c["state"] == "running").count(),
            "task": paths.first().and_then(|p| key_of(p)).map(|k| json!(k.0)).unwrap_or(Value::Null),
            "paths": paths, "orphan": related.is_empty(),
        }));
    }
    out
}

pub struct Plan {
    pub ready: Vec<Obj>,
    pub skipped: Vec<Obj>,
    pub containers: Vec<Value>,
}

/// 一键回收计划：建议可回收的工作树逐个复核，分为可删与跳过，附磁盘占用与可回收的测试容器。
pub fn reclaim_plan(fetch: bool, settings: &Settings) -> (Plan, Vec<Value>) {
    let items = work::connect().map(|c| scan::records(&c, "trees")).unwrap_or_default();
    let sizes: HashMap<String, Value> = items
        .iter()
        .map(|t| (t.get("path").map(py_str).unwrap_or_default(), t.get("disk_bytes").filter(|v| truthy(v)).cloned().unwrap_or(json!(0))))
        .collect();
    let mut tickets = preview_many(&reclaimable_paths(), fetch, settings);
    for t in tickets.iter_mut() {
        let path = t.get("tree").and_then(|x| x.get("path")).map(py_str).unwrap_or_default();
        let size = sizes.get(&path).cloned().unwrap_or(json!(0));
        if let Some(tree) = t.get_mut("tree").and_then(Value::as_object_mut) {
            tree.insert("disk_bytes".into(), size);
        }
    }
    let is_ready = |t: &Obj| t.get("token").is_some_and(truthy) && !t.get("reasons").is_some_and(truthy);
    let (ready, skipped): (Vec<Obj>, Vec<Obj>) = tickets.into_iter().partition(is_ready);
    let ready_paths: Vec<String> = ready.iter().map(|t| t["tree"].get("path").map(py_str).unwrap_or_default()).collect();
    let containers = container_candidates(&items, &ready_paths, settings);
    (Plan { ready, skipped, containers }, items)
}

/// 回收区：与工作树同一文件系统时用状态目录下的 trash，否则用工作树旁的隐藏目录。
fn trash_dir(src: &str) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let central = crate::paths::state_dir().join("work").join("trash");
    if let Err(e) = std::fs::create_dir(&central) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(crate::util::os_error(&e, Some(&central)));
        }
    }
    let name = format!("{}-{}", work::now_nanos(), pyos::path_name(src));
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).map_err(|e| crate::util::os_error(&e, Some(p)));
    if dev(&central)? == dev(Path::new(src))? {
        Ok(central.join(name).to_string_lossy().into_owned())
    } else {
        Ok(pyos::join(&pyos::dirname(src), &format!(".hf-trash-{name}")))
    }
}

/// 后台以最低 CPU 与 IO 优先级删除回收区中的目录。
fn purge(path: &str) {
    use std::process::{Command, Stdio};
    let mut command: Vec<String> = vec!["rm".into(), "-rf".into(), "--one-file-system".into(), "--".into(), path.into()];
    if crate::hc::which("ionice").is_some() {
        command.splice(0..0, ["ionice".to_string(), "-c3".to_string()]);
    }
    command.splice(0..0, ["nice".to_string(), "-n".to_string(), "19".to_string()]);
    if crate::hc::which("setsid").is_some() {
        let mut argv = vec!["setsid".to_string(), "-f".to_string()];
        argv.extend(command);
        let _ = scan::run(&argv, 10.0, None);
    } else {
        use std::os::unix::process::CommandExt;
        let _ = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
    }
}

/// 重新删除回收区中超过一小时仍在的目录。
fn sweep_trash() {
    let central = crate::paths::state_dir().join("work").join("trash");
    for entry in std::fs::read_dir(&central).into_iter().flatten().filter_map(Result::ok) {
        let Ok(meta) = std::fs::metadata(entry.path()) else { continue };
        if pyos::now() - pyos::mtime_of(&meta) > TRASH_GRACE {
            purge(&entry.path().to_string_lossy());
        }
    }
}

/// 工作树所在的任务目录（<任务>/<仓库>）：删除后变空才移除。
fn task_parent(repo: &str, path: &str, roots: &[String]) -> Option<String> {
    let parent = pyos::dirname(&pyos::pure_path(path));
    let mut protected: Vec<String> = roots.iter().map(|r| pyos::resolve(r)).collect();
    protected.push(pyos::dirname(&pyos::pure_path(repo)));
    protected.push(pyos::pure_path(&crate::paths::home().to_string_lossy()));
    protected.push("/".into());
    if pyos::path_name(&parent) == pyos::path_name(repo) || protected.contains(&parent) {
        return None;
    }
    Some(parent)
}

fn rename_error(e: &std::io::Error, src: &str, dst: &str) -> String {
    let base = crate::util::os_error(e, None);
    format!("{base}: {} -> {}", pyos::py_repr(&json!(src)), pyos::py_repr(&json!(dst)))
}

/// 移走并注销工作树：目录原子移入回收区，只删除这一个工作树的 Git 登记，文件在后台删除。
fn remove_worktree(repo: &str, path: &str, roots: &[String]) -> Result<Value, String> {
    let private = scan::gitdir_of(path);
    let ok = private.as_ref().is_some_and(|p| pyos::path_name(&pyos::dirname(p)) == "worktrees" && pyos::isdir(p));
    let trash = if !ok {
        scan::git(repo, &["worktree", "remove", "--", path], 3600.0)?;
        Value::Null
    } else {
        let private = private.unwrap();
        let target = trash_dir(path)?;
        std::fs::rename(path, &target).map_err(|e| rename_error(&e, path, &target))?;
        if let Err(e) = std::fs::remove_dir_all(&private) {
            let _ = std::fs::rename(&target, path);
            return Err(crate::util::os_error(&e, Some(Path::new(&private))));
        }
        purge(&target);
        json!(target)
    };
    if let Some(parent) = task_parent(repo, path, roots) {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(trash)
}

/// 消费确认票据并复核后移走并注销工作树，分支保留。
pub fn apply(token: &str, fetch: bool, memo: Option<&Shared>, settings: &Settings) -> Result<Value, String> {
    let original: Value = {
        // 查询不开事务，删除自动提交，并行执行时不会因升级锁失败。
        let c = work::connect().map_err(|e| e.to_string())?;
        let row: Option<String> =
            c.query_row("SELECT data FROM previews WHERE token=?", [token], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        let Some(row) = row else { return Err("预览票据不存在或已使用".into()) };
        c.execute("DELETE FROM previews WHERE token=?", [token]).map_err(|e| e.to_string())?;
        serde_json::from_str(&row).map_err(|e| e.to_string())?
    };
    if original.get("expires").and_then(Value::as_f64).unwrap_or(0.0) < pyos::now() {
        return Err("预览已过期，请重新检查".into());
    }
    let path = original.get("tree").and_then(|t| t.get("path")).map(py_str).unwrap_or_default();
    let fresh = Shared::default();
    let memo = memo.unwrap_or(&fresh);
    let current = assess(&path, fetch, memo, settings)?;
    let original_reasons: Vec<String> = original.get("reasons").and_then(Value::as_array).into_iter().flatten().map(py_str).collect();
    if !current.reasons.is_empty() || !original_reasons.is_empty() {
        let list = if current.reasons.is_empty() { &original_reasons } else { &current.reasons };
        return Err(format!("清理被阻止：{}", list.join("；")));
    }
    if Some(json!(current.fingerprint)) != original.get("fingerprint").cloned() {
        return Err("工作树状态已变化，请重新预览".into());
    }
    let repo = text(&current.tree, "repo");
    let tree_path = text(&current.tree, "path");
    // 远端核验和批量队列可能耗时，真正移动目录前不能只用批次开始时的文件快照。
    let now = scan::proc_scan();
    let files = scan::usage::OpenFiles::collect(&now)?;
    // 批次等待期间，父树也可能新启动任务。对目标与登记中的父树使用同一份新采样。
    let mut protected = vec![tree_path.clone()];
    if let Some(listed) = memo.listed.lock().unwrap().as_ref() {
        protected.extend(listed.iter().flat_map(|(_, es)| es.iter().map(resolved))
            .filter(|p| *p != tree_path && Path::new(&tree_path).starts_with(p)));
    }
    let active = scan::attribute(&now, &protected, &settings.build_processes);
    if !active.unknown.is_empty() || protected.iter().any(|p| files.holder(p).is_some() || active.trees.get(p).is_some_and(|v| !v.is_empty())) {
        return Err("目录或上级工作树存在进程占用，或无法确认占用情况，已停止清理".into());
    }
    // 批量共享的 Git 登记和状态可能早于远端核对，移走前再检查一次锁、分支和本地内容。
    let entries = scan::worktrees(&repo)?;
    let entry = entries.iter().skip(1).find(|e| resolved(e) == tree_path).ok_or("附属工作树登记已变化")?;
    let branch = entry.get("branch").and_then(Value::as_str).unwrap_or("detached");
    if entry.get("locked").is_some_and(truthy) || entry.get("HEAD") != current.tree.get("head")
        || branch.strip_prefix("refs/heads/").unwrap_or(branch) != text(&current.tree, "branch")
        || entries.iter().any(|e| resolved(e).starts_with(&format!("{tree_path}/")))
        || !scan::tree_status(&tree_path)?.is_empty() || retained(&tree_path, settings)?
    {
        return Err("工作树内容、登记或锁定状态已变化，已停止清理".into());
    }
    let trash = match remove_worktree(&repo, &tree_path, &settings.roots) {
        Ok(t) => t,
        Err(e) => {
            let _ = scan::store_event("清理失败", &json!({"path": tree_path, "error": e}));
            return Err(e);
        }
    };
    let c = work::connect().map_err(|e| e.to_string())?;
    c.execute("DELETE FROM trees WHERE id=?", [&tree_path]).map_err(|e| e.to_string())?;
    let head = current.tree.get("head").cloned().unwrap_or(Value::Null);
    scan::store_event("已清理", &json!({"path": tree_path, "head": head, "trash": trash}))?;
    Ok(json!({"removed": tree_path, "branch_deleted": false}))
}

pub struct ReclaimResult {
    pub removed: Vec<Value>,
    pub failed: Vec<Value>,
    pub bytes: Value,
    pub containers: Vec<Value>,
    pub memory: i64,
}

/// 逐个删除计划中的工作树，再删除选中的测试容器；每项执行前仍实时复核（cleanup.reclaim_apply）。
pub fn reclaim_apply(
    plan: &Plan,
    progress: &mut (dyn FnMut(&Value, Option<&str>) + Send),
    fetch: bool,
    prefixes: &[String],
    settings: &Settings,
) -> ReclaimResult {
    let removed_list = Mutex::new(Vec::new());
    let failed_list: Mutex<Vec<Value>> = Mutex::new(Vec::new());
    let memo = Shared::prepared();
    sweep_trash();
    let progress = Mutex::new(progress);
    parallel(&plan.ready, |t| {
        let token = t.get("token").map(py_str).unwrap_or_default();
        let tree = t.get("tree").cloned().unwrap_or(Value::Null);
        let error = match apply(&token, fetch, Some(&memo), settings) {
            Ok(_) => {
                removed_list.lock().unwrap().push(tree.clone());
                None
            }
            Err(e) => {
                failed_list.lock().unwrap().push(json!({"path": tree.get("path").cloned().unwrap_or(Value::Null), "error": e}));
                Some(e)
            }
        };
        (progress.lock().unwrap())(&tree, error.as_deref());
    });
    let progress = progress.into_inner().unwrap();
    let removed = removed_list.into_inner().unwrap();
    let mut failed = failed_list.into_inner().unwrap();
    let failed_paths: Vec<String> = failed.iter().map(|f| py_str(&f["path"])).collect();
    let mut stopped = Vec::new();
    let mut memory = 0;
    for c in plan.containers.iter().filter(|c| prefixes.contains(&py_str(&c["prefix"]))) {
        let paths: Vec<String> = c["paths"].as_array().into_iter().flatten().map(py_str).collect();
        if paths.iter().any(|p| failed_paths.contains(p)) {
            failed.push(json!({"path": c["prefix"], "error": "对应工作树未能删除，保留其测试容器"}));
            continue;
        }
        let names: Vec<String> = c["names"].as_array().into_iter().flatten().map(py_str).collect();
        let error = match scan::containers_remove(&names) {
            Ok(()) => {
                stopped.push(c.clone());
                memory += c["memory"].as_i64().unwrap_or(0);
                None
            }
            Err(e) => {
                failed.push(json!({"path": c["prefix"], "error": e}));
                Some(e)
            }
        };
        progress(&json!({"path": format!("容器 {}-*（{} 个）", py_str(&c["prefix"]), names.len())}), error.as_deref());
    }
    let bytes = work_report::sum_values(removed.iter().map(|t| t.get("disk_bytes").filter(|v| truthy(v)).cloned().unwrap_or(json!(0))));
    let _ = scan::store_event(
        "一键回收",
        &json!({"removed": removed.len(), "failed": failed.len(), "bytes": bytes,
                "containers": stopped.iter().map(|x| x["prefix"].clone()).collect::<Vec<_>>(), "memory": memory}),
    );
    ReclaimResult { removed, failed, bytes, containers: stopped, memory }
}
