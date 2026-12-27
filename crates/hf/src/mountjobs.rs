//! 会话挂载的待办。
//!
//! 状态文件 `<状态目录>/session-mounts.json` 是对外约定（守护进程、插件和看板都读写它），
//! 结构、写法与键的顺序不变。

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet};
use crate::session_write::{self, SyncError};
use crate::sshconfig::Selection;
use crate::{config_cmd, fleetgit, hc, paths, pyjson, pyos, roles, sessions, util, work};

const RETRY_SECONDS: f64 = 10.0;

pub fn state_path() -> PathBuf {
    paths::state_dir().join("session-mounts.json")
}

fn load() -> Result<Value, String> {
    match fs::read_to_string(state_path()) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| pyjson::loads_error(&text, &e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({"sessions": {}, "rounds": {}})),
        Err(e) => Err(util::os_error(&e, Some(&state_path()))),
    }
}

fn write(state: &Value) -> Result<(), String> {
    util::atomic_write(&state_path(), pyjson::dumps(state).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&state_path())))
}

fn pending(result: &Value) -> bool {
    result.is_null() || result.get("retry_at").is_some()
}

fn ready(result: &Value) -> bool {
    result.is_null() || result.get("retry_at").and_then(Value::as_f64).is_some_and(|at| at <= pyos::now())
}

fn nodes_of(round: &Value) -> Option<&Map<String, Value>> {
    round.get("discover").filter(|d| !d.is_null()).and_then(|d| d.get("nodes")).and_then(Value::as_object)
}

fn round_pending(round: &Value) -> bool {
    ["push", "apply", "discover"].iter().any(|s| pending(&round[*s])) || nodes_of(round).is_some_and(|n| n.values().any(pending))
}

fn ok_of(result: &Value) -> bool {
    result.get("ok").is_some_and(config::truthy)
}

/// 已结束但失败的阶段改回待处理，返回是否有改动。
fn retry_failed(stages: &mut Map<String, Value>, names: &[String]) -> bool {
    let failed: Vec<String> = names.iter().filter(|n| stages.get(*n).is_some_and(|r| !pending(r) && !ok_of(r))).cloned().collect();
    for name in &failed {
        stages.insert(name.clone(), Value::Null);
    }
    !failed.is_empty()
}

/// [(节点/远程会话, 节点, 远程会话)]，按条目去重。
fn strict_targets(items: &[String]) -> Result<Vec<(String, String, String)>, String> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for item in items {
        let (node, remote) = item.split_once('/').unwrap_or((item, ""));
        if node.is_empty() || !sessions::is_named_session(remote) {
            return Err(format!("挂载目标 {} 必须使用 节点/命名会话，远端 default 可在看板按回车手动打开", pyos::py_repr(&json!(item))));
        }
        if !out.iter().any(|(l, _, _)| l == item) {
            out.push((item.clone(), node.to_string(), remote.to_string()));
        }
    }
    Ok(out)
}

fn is_ancestor(old: &str, new: &str) -> Result<bool, String> {
    Ok(fleetgit::git(&["merge-base", "--is-ancestor", old, new], false, 60)?.code == 0)
}

fn str_of(v: Option<&Value>) -> String {
    v.map(pyos::py_str).unwrap_or_default()
}

/// save 在 tomlkit 文档上的改写：返回 (是否改动, 改写后的全文)；写法超出 tomlkit.rs 的改写范围时报错。
/// routes 为 Some 表示线路有变化（空表示全部恢复自动，删除 routes）。
#[allow(clippy::too_many_arguments)]
fn tk_edit(
    text: &str,
    path: &std::path::Path,
    session: &str,
    labels: &[String],
    me: &str,
    mut updated: bool,
    node_differs: bool,
    routes: Option<&[(String, String)]>,
) -> Result<(bool, String), String> {
    use crate::tomlkit::{self as tk, Document, PyVal};
    let unsupported = |e: tk::Unsupported| config_cmd::toml_unsupported(&e.0);
    let mut tdoc = if text.is_empty() && !path.exists() { Document::empty() } else { Document::parse(text).map_err(unsupported)? };
    let edited = (|| -> tk::Res<bool> {
        let mut root = tdoc.root_view();
        let mut sessions_v = tdoc.setdefault(&mut root, "sessions", tk::new_table(None))?;
        let mut cfg_v = tdoc.setdefault(&mut sessions_v, session, tk::new_table(None))?;
        if updated {
            tdoc.set(&mut cfg_v, "machines", PyVal::List(labels.iter().map(|l| PyVal::Str(l.clone())).collect()))?;
        }
        if node_differs {
            tdoc.set(&mut cfg_v, "node", PyVal::Str(me.to_string()))?;
            updated = true;
        }
        if let Some(routes) = routes {
            if routes.is_empty() {
                tdoc.pop(&mut cfg_v, "routes")?;
            } else {
                let PyVal::Item(mut table) = tk::new_inline_table() else { unreachable!() };
                for (k, v) in routes {
                    tk::setitem(&mut table, k, PyVal::Str(v.clone()))?;
                }
                tdoc.set(&mut cfg_v, "routes", PyVal::Item(table))?;
            }
            updated = true;
        }
        Ok(updated)
    })();
    let changed = edited.map_err(unsupported)?;
    Ok((changed, tdoc.dumps()))
}

/// 新建会话并挂载时，在启动会话之前试做一遍追加挂载的改写：fleet.toml 的写法超出 tomlkit.rs 的改写范围时报错。
pub fn save_check(session: &str, labels: &[String]) -> Result<(), String> {
    let path = paths::fleet_file();
    let text = config_cmd::read_fleet_text().unwrap_or_default();
    let raw = config::parse_text(&text)?;
    let cfg = raw.get("sessions").and_then(|s| s.get(session)).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut merged: Vec<String> = sessions::mount_targets(Some(&cfg)).into_iter().map(|(l, _, _)| l).collect();
    for l in labels {
        if !merged.contains(l) {
            merged.push(l.clone());
        }
    }
    let me = config::load_node().name;
    let node_differs = cfg.get("node").and_then(Value::as_str) != Some(me.as_str());
    tk_edit(&text, &path, session, &merged, &me, true, node_differs, None).map(|_| ())
}

/// 提交 fleet.toml 并登记待办，返回本次保存的标识。fleet.toml 经 tomlkit.rs 改写；
/// 写法超出它的范围时在写入之前报错。routes 为 [(节点/远程会话, 线路)]，值为 auto 表示恢复自动选路。
pub fn save(session: &str, machines: &[String], append: bool, routes: Option<&[(String, String)]>) -> Result<String, String> {
    let started = Instant::now();
    session_write::check_session_name(session)?;
    let mut targets = strict_targets(machines)?;
    let _lock = fleetgit::config_lock()?;
    let path = paths::fleet_file();
    let text = config_cmd::read_fleet_text().unwrap_or_default();
    let doc = config_cmd::load_doc()?;
    for (_, node, _) in &targets {
        if !doc.get("nodes").and_then(|n| n.as_table_like()).is_some_and(|t| t.contains_key(node)) {
            return Err(format!("舰队中没有节点 {}", pyos::py_repr(&json!(node))));
        }
    }
    let reference = if fleetgit::is_repo() { fleetgit::branch_ref() } else { String::new() };
    if reference.is_empty() {
        return Err("保存挂载需要舰队配置仓库和已检出的分支".into());
    }
    let mut state = load()?;
    let raw = config::parse_text(&text)?;
    let cfg: Map<String, Value> = match raw.get("sessions").map(|s| (s, s.get(session))) {
        None | Some((Value::Object(_), None)) => Map::new(),
        Some((_, Some(Value::Object(c)))) => c.clone(),
        _ => return Err(format!("fleet.toml 中 [sessions.{session}] 不是配置表，未做任何修改")),
    };
    // 无法识别的写法明确拒绝。
    if cfg.get("machines").is_some_and(|m| !m.is_array()) || cfg.get("routes").is_some_and(|r| !r.is_object() && config::truthy(r)) {
        return Err(format!("fleet.toml 中 [sessions.{session}] 的 machines 或 routes 写法无法识别，未做任何修改"));
    }
    let saved_machines = cfg.get("machines").cloned().unwrap_or(json!([]));
    let existing = sessions::mount_targets(Some(&cfg));
    // 配置按窗口名记录；别的节点上的同名窗口不能共用或覆盖它
    let me = config::load_node().name;
    let owner = cfg.get("node").filter(|v| config::truthy(v)).map(pyos::py_str).unwrap_or_default();
    if (!owner.is_empty() && owner != me) || (owner.is_empty() && existing.iter().any(|(_, node, _)| *node == me)) {
        let who = if owner.is_empty() {
            "挂载本机的那个节点".to_string()
        } else {
            let fleet = config::load_fleet()?;
            format!("节点 {}", fleet.host(&owner).map(|h| h.display_name().to_string()).unwrap_or_else(|| owner.clone()))
        };
        return Err(format!("窗口 {session} 的挂载配置属于{who}上的同名窗口，本机不能共用；请给本机窗口换个名字"));
    }
    if append {
        let mut merged = existing.clone();
        for t in targets {
            if !merged.iter().any(|(l, _, _)| *l == t.0) {
                merged.push(t);
            }
        }
        targets = merged;
    }
    let in_targets = |label: &str| targets.iter().any(|(l, _, _)| l == label);
    let old_routes: Vec<(String, String)> =
        cfg.get("routes").and_then(Value::as_object).into_iter().flatten().map(|(k, v)| (k.clone(), pyos::py_str(v))).collect();
    let mut new_routes: Vec<(String, String)> = old_routes.iter().filter(|(k, _)| in_targets(k)).cloned().collect();
    for (label, spec) in routes.unwrap_or(&[]) {
        if !in_targets(label) {
            return Err(format!("{label} 不在本次挂载列表中，无法设置线路"));
        }
        let selection = Selection::parse(spec)?; // 先校验格式，写入规范形式
        if selection.automatic() {
            new_routes.retain(|(k, _)| k != label);
        } else if let Some(entry) = new_routes.iter_mut().find(|(k, _)| k == label) {
            entry.1 = selection.spec();
        } else {
            new_routes.push((label.clone(), selection.spec()));
        }
    }
    let same_set = |a: &[(String, String)], b: &[(String, String)]| a.len() == b.len() && a.iter().all(|x| b.contains(x));
    let routes_changed = !same_set(&new_routes, &old_routes);
    let labels: Vec<String> = targets.iter().map(|(l, _, _)| l.clone()).collect();
    let set_of = |v: &[String]| v.iter().cloned().collect::<std::collections::BTreeSet<String>>();
    let previous = state["sessions"].get(session).filter(|p| config::truthy(p)).cloned();
    if let Some(prev) = previous.as_ref().filter(|_| !routes_changed) {
        let prev_machines: Vec<String> = prev.get("machines").and_then(Value::as_array).into_iter().flatten().map(pyos::py_str).collect();
        let existing_labels: Vec<String> = existing.iter().map(|(l, _, _)| l.clone()).collect();
        if str_of(prev.get("ref")) == reference
            && json!(existing_labels) == saved_machines
            && cfg.get("node").and_then(Value::as_str) == Some(me.as_str())
            && set_of(&labels) == set_of(&existing_labels)
            && set_of(&existing_labels) == set_of(&prev_machines)
            && fleetgit::git(&["diff", "--quiet", "HEAD", "--", "fleet.toml"], false, 60)?.code == 0
            && is_ancestor(&str_of(prev.get("head")), "HEAD")?
        {
            let mut changed = false;
            let round_key = prev.get("round").map(pyos::py_str);
            if let Some(job) = state["sessions"][session].as_object_mut() {
                changed |= retry_failed(job, &["mount".into()]);
            }
            if let Some(round) = round_key.and_then(|k| state["rounds"].get_mut(&k)).and_then(Value::as_object_mut) {
                changed |= retry_failed(round, &["push".into(), "apply".into(), "discover".into()]);
                if let Some(nodes) = round.get_mut("discover").and_then(|d| d.get_mut("nodes")).and_then(Value::as_object_mut) {
                    let names: Vec<String> = nodes.keys().cloned().collect();
                    changed |= retry_failed(nodes, &names);
                }
            }
            if changed {
                write(&state)?;
            }
            return Ok(str_of(prev.get("id")));
        }
    }
    let mode = fs::metadata(&path).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777).unwrap_or(0o644);
    let machines_differ = cfg.get("machines") != Some(&json!(labels));
    let node_differs = cfg.get("node").and_then(Value::as_str) != Some(me.as_str());
    let (updated, new_text) = tk_edit(&text, &path, session, &labels, &me, machines_differ, node_differs, routes_changed.then_some(&new_routes[..]))?;
    if updated {
        config_cmd::save_doc(&new_text)?;
    }
    let mut message = format!("会话 {session} 挂载 {}", if labels.is_empty() { "（无）".to_string() } else { labels.join(", ") });
    if routes_changed {
        let shown: Vec<String> = new_routes.iter().map(|(k, v)| format!("{k} → {v}")).collect();
        message += &format!("；线路 {}", if shown.is_empty() { "全部自动".to_string() } else { shown.join("，") });
    }
    if let Err(e) = session_write::commit(&message) {
        if updated {
            let _ = util::atomic_write(&path, text.as_bytes(), mode);
        }
        return Err(e);
    }
    let job_id = pyos::uuid4_hex();
    state["sessions"][session] = json!({
        "id": job_id, "head": fleetgit::head(), "ref": reference, "machines": labels,
        "saved_at": pyos::now(), "save_seconds": started.elapsed().as_secs_f64(), "mount": null, "round": null,
    });
    let used: Vec<Value> = state["sessions"].as_object().into_iter().flatten().map(|(_, j)| j.get("round").cloned().unwrap_or(Value::Null)).collect();
    if let Some(rounds) = state["rounds"].as_object_mut() {
        rounds.retain(|k, _| used.contains(&json!(k)));
    }
    write(&state)?;
    Ok(job_id)
}

// ---- 处理待办 ----

fn result(ok: bool, notes: Vec<String>, start: Instant, fields: Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert("ok".into(), json!(ok));
    out.insert("notes".into(), json!(notes));
    out.insert("seconds".into(), json!(start.elapsed().as_secs_f64()));
    out.insert("finished_at".into(), json!(pyos::now()));
    out.extend(fields);
    Value::Object(out)
}

fn failure(error: &str, start: Instant, previous: &Value, retry: bool) -> Value {
    let low = error.to_lowercase();
    let permanent = [
        "认证", "授权", "冲突", "permission denied", "authentication", "publickey", "host key", "non-fast-forward", "fetch first", "would be overwritten",
    ];
    let transient = [
        "超时", "断开", "timeout", "timed out", "disconnected", "not connected", "reconnect", "connection closed", "connection reset",
        "connection refused", "broken pipe", "unexpected eof", "temporarily unavailable", "network is unreachable",
    ];
    let mut out = result(false, vec![error.to_string()], start, Map::new());
    if retry && previous.is_null() && !permanent.iter().any(|s| low.contains(s)) && transient.iter().any(|s| low.contains(s)) {
        out["retry_at"] = json!(pyos::now() + RETRY_SECONDS);
    }
    out
}

fn record(key: &str, stage: &str, value: Value, node: Option<&str>) -> Result<(), String> {
    let _lock = fleetgit::config_lock()?;
    let mut state = load()?;
    if let Some(round) = state["rounds"].get_mut(key).filter(|r| config::truthy(r)) {
        match node {
            None => round[stage] = value,
            Some(n) => round["discover"]["nodes"][n] = value,
        }
        write(&state)?;
    }
    Ok(())
}

fn round_alive(key: &str) -> bool {
    load().is_ok_and(|s| s["rounds"].get(key).is_some())
}

/// 执行一个阶段并记录结果；暂时性失败时等待后重试。
fn attempt(key: &str, stage: &str, run: &dyn Fn() -> Result<(Vec<String>, Map<String, Value>), String>, mut previous: Value, node: Option<&str>) -> Result<Value, String> {
    while round_alive(key) {
        let started = Instant::now();
        let outcome = match run() {
            Ok((notes, fields)) => result(true, notes, started, fields),
            Err(e) => failure(&e, started, &previous, true),
        };
        record(key, stage, outcome.clone(), node)?;
        let Some(at) = outcome.get("retry_at").and_then(Value::as_f64) else { return Ok(outcome) };
        std::thread::sleep(Duration::from_secs_f64((at - pyos::now()).max(0.0)));
        previous = outcome;
    }
    Ok(previous)
}

/// 某个提交中的舰队配置。
fn fleet_at(version: &str) -> Result<Fleet, String> {
    let text = fleetgit::git(&["show", &format!("{version}:fleet.toml")], true, 60)?.stdout;
    config::parse_fleet(config::parse_text(&text)?, false)
}

/// 同步本机窗口的挂载入口。
pub fn mount_once() -> Result<(), String> {
    let snapshot = load()?;
    for (session, job) in snapshot["sessions"].as_object().into_iter().flatten() {
        if !job["mount"].is_null() {
            continue;
        }
        let current = load()?;
        if current["sessions"].get(session).filter(|c| config::truthy(c)).is_none_or(|c| c["id"] != job["id"]) {
            continue;
        }
        let started = Instant::now();
        let outcome = (|| -> Result<(bool, Vec<String>), String> {
            let target = fleet_at(&str_of(job.get("head")))?;
            let desired = sessions::wanted(session, &target, &config::load_node().name);
            session_write::sync(session, Some(desired), &target).map_err(|e| match e {
                SyncError::Os(t) | SyncError::Runtime(t) => t,
            })
        })();
        let value = match outcome {
            Ok((ok, notes)) => result(ok, notes, started, Map::new()),
            Err(e) => failure(&e, started, &Value::Null, false),
        };
        let _lock = fleetgit::config_lock()?;
        let mut state = load()?;
        if let Some(cur) = state["sessions"].get_mut(session).filter(|c| config::truthy(c) && c["id"] == job["id"]) {
            cur["mount"] = value;
            write(&state)?;
        }
    }
    Ok(())
}

fn next_round() -> Result<Option<(String, Value)>, String> {
    let _lock = fleetgit::config_lock()?;
    let mut state = load()?;
    for (key, round) in state["rounds"].as_object().into_iter().flatten() {
        if round_pending(round) {
            return Ok(Some((key.clone(), round.clone())));
        }
    }
    let waiting: Vec<Value> = state["sessions"].as_object().into_iter().flatten().map(|(_, j)| j.clone()).filter(|j| j["round"].is_null()).collect();
    if waiting.is_empty() {
        return Ok(None);
    }
    // max() 取第一个最大值
    let mut latest = &waiting[0];
    for job in &waiting[1..] {
        if job["saved_at"].as_f64().unwrap_or(0.0) > latest["saved_at"].as_f64().unwrap_or(0.0) {
            latest = job;
        }
    }
    let (head, reference) = (str_of(latest.get("head")), str_of(latest.get("ref")));
    let key = pyos::uuid4_hex();
    let ids: Vec<Value> = waiting.iter().map(|j| j["id"].clone()).collect();
    for job in state["sessions"].as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
        if !job["round"].is_null() || !ids.contains(&job["id"]) {
            continue;
        }
        if str_of(job.get("ref")) == reference && (str_of(job.get("head")) == head || is_ancestor(&str_of(job.get("head")), &head)?) {
            job["round"] = json!(key);
        }
    }
    let round = json!({"head": head, "ref": reference, "push": null, "apply": null, "discover": null});
    state["rounds"][&key] = round.clone();
    write(&state)?;
    Ok(Some((key, round)))
}

// ---- 推送与分发 ----

fn git_config(key: &str) -> String {
    fleetgit::git(&["config", "--get", key], false, 60).map(|g| g.stdout.trim().to_string()).unwrap_or_default()
}

fn push_refs(stdout: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for line in roles::splitlines(stdout) {
        let fields: Vec<&str> = line.splitn(3, '\t').collect();
        if fields.len() == 3 {
            if let Some((source, dest)) = fields[1].split_once(':') {
                out.push((fields[0].to_string(), source.to_string(), dest.to_string()));
            }
        }
    }
    out
}

/// 推送快照中的提交，并判断它是否已经抵达本机的跟踪分支。
fn push_version(version: &str, reference: &str) -> Result<(String, bool), String> {
    let remotes: Vec<String> = roles::splitlines(&fleetgit::git(&["remote"], true, 60)?.stdout).iter().map(|s| s.to_string()).collect();
    if remotes.is_empty() {
        return Ok(("无 remote，跳过推送".into(), false));
    }
    let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    let (tracking_remote, upstream) = (git_config(&format!("branch.{branch}.remote")), git_config(&format!("branch.{branch}.merge")));
    let default_remote = if remotes.len() == 1 { remotes[0].clone() } else { "origin".into() };
    let mut remote = git_config(&format!("branch.{branch}.pushRemote"));
    for fallback in [git_config("remote.pushDefault"), tracking_remote.clone(), default_remote.clone()] {
        if remote.is_empty() {
            remote = fallback;
        }
    }
    let mode = Some(git_config("push.default")).filter(|m| !m.is_empty()).unwrap_or_else(|| "simple".into());
    let custom = !git_config(&format!("remote.{remote}.push")).is_empty() || git_config(&format!("remote.{remote}.mirror")) == "true";
    let destinations: Vec<String> = if !custom && matches!(mode.as_str(), "current" | "simple" | "upstream" | "tracking") {
        let tracking_mode = matches!(mode.as_str(), "upstream" | "tracking");
        if tracking_mode && (remote != tracking_remote || upstream.is_empty()) {
            return Err("当前分支没有可推送的上游".into());
        }
        let base = if tracking_remote.is_empty() { &default_remote } else { &tracking_remote };
        if mode == "simple" && remote == *base && upstream != reference && (!upstream.is_empty() || git_config("push.autoSetupRemote") != "true") {
            return Err("当前分支未跟踪同名上游，无法按 simple 策略推送".into());
        }
        vec![if tracking_mode { upstream.clone() } else { reference.to_string() }]
    } else {
        // 让 Git 解析自定义映射，只采用其中本配置分支的目的引用。
        if fleetgit::branch_ref() != reference {
            return Err("本机分支已改变，无法确定配置快照的推送目标".into());
        }
        let preview = fleetgit::git(&["push", "--dry-run", "--porcelain", "--", &remote], true, 30)?;
        let found: Vec<String> =
            push_refs(&preview.stdout).into_iter().filter(|(flag, source, _)| flag != "-" && (source == reference || source == "HEAD")).map(|(_, _, d)| d).collect();
        if found.is_empty() {
            return Err("推送策略没有为当前配置分支指定目的引用".into());
        }
        found
    };
    let specs: Vec<String> = destinations.iter().map(|d| format!("{version}:{d}")).collect();
    let mut args = vec!["push", "--porcelain", "--", remote.as_str()];
    args.extend(specs.iter().map(String::as_str));
    let pushed = fleetgit::git(&args, true, 30)?;
    let fetch_url = fleetgit::git(&["remote", "get-url", "--", &remote], false, 60)?.stdout.trim().to_string();
    let push_urls: Vec<String> =
        roles::splitlines(&fleetgit::git(&["remote", "get-url", "--push", "--all", "--", &remote], false, 60)?.stdout).iter().map(|s| s.to_string()).collect();
    let confirmed = !custom
        && !fetch_url.is_empty()
        && push_urls == vec![fetch_url.clone()]
        && remote == tracking_remote
        && destinations == vec![upstream.clone()]
        && push_refs(&pushed.stdout).iter().any(|(flag, _, dest)| matches!(flag.as_str(), " " | "*" | "=") && *dest == upstream);
    Ok(("已推送".into(), confirmed))
}

/// 除本机外、hc 已连接且不在维护中的节点（返回 hc 名）。
fn online_nodes(fleet: &Fleet) -> Result<Vec<String>, String> {
    let me = config::load_node().name;
    let connected: Vec<String> = crate::ssh_manage::hc_machines()?
        .iter()
        .filter(|m| m.get("state").and_then(Value::as_str) == Some("connected"))
        .map(|m| str_of(m.get("name")))
        .collect();
    Ok(fleet
        .nodes
        .iter()
        .filter(|n| n.name != me && connected.iter().any(|c| c == n.hc()) && !n.raw.get("maintenance").is_some_and(config::truthy))
        .map(|n| n.hc().to_string())
        .collect())
}

/// 用独立引用打包固定提交，保留旧接收端需要的分支名和 HEAD。
fn make_bundle(version: &str, reference: &str) -> Result<String, String> {
    use base64::Engine;
    let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let path = tmp.0.join("fleet.bundle");
    let path_text = path.to_string_lossy().into_owned();
    if version.is_empty() {
        fleetgit::git(&["bundle", "create", &path_text, "--all"], true, 60)?;
    } else {
        let repo = tmp.0.join("snapshot");
        let snapshot_git = |args: &[&str]| -> Result<(), String> {
            let mut argv = vec!["git".to_string()];
            argv.extend(args.iter().map(|s| s.to_string()));
            let mut command = std::process::Command::new("git");
            command.args(args).current_dir(&repo).stdin(std::process::Stdio::null());
            match command.output() {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => {
                    let text = if o.stderr.is_empty() { String::from_utf8_lossy(&o.stdout).into_owned() } else { String::from_utf8_lossy(&o.stderr).into_owned() };
                    Err(format!("打包配置快照失败：{}", text.trim()))
                }
                Err(_) => Err("打包配置快照失败：超时".into()),
            }
        };
        fs::create_dir(&repo).map_err(|e| util::os_error(&e, Some(&repo)))?;
        snapshot_git(&["init", "-q", "--bare", &format!("--object-format={}", if version.len() == 64 { "sha256" } else { "sha1" })])?;
        let objects = fleetgit::git(&["rev-parse", "--path-format=absolute", "--git-path", "objects"], true, 60)?.stdout.trim().to_string();
        let alternates = repo.join("objects/info/alternates");
        fs::write(&alternates, format!("{objects}\n")).map_err(|e| util::os_error(&e, Some(&alternates)))?;
        snapshot_git(&["update-ref", reference, version])?;
        snapshot_git(&["symbolic-ref", "HEAD", reference])?;
        snapshot_git(&["bundle", "create", &path_text, "HEAD", reference])?;
    }
    let data = fs::read(&path).map_err(|e| util::os_error(&e, Some(&path)))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(data))
}

const REMOTE_HF: &str = crate::provision::CLI;

/// 经 hc 把 bundle 交给节点的 `hb config receive`，并回读它应用的版本。
fn send_version(machine: &str, bundle: &str, version: &str) -> Result<String, String> {
    let missing = "未接入（没有 hb），跳过";
    let marker = "HB_APPLIED ";
    let stamp = "\"${HB_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/hb}/applied.json\"";
    let command = format!(
        "if [ ! -x {REMOTE_HF} ]; then echo {0}; exit 0; fi; HB_RECEIVE_HEAD={1} {REMOTE_HF} config receive; rc=$?; \
         if [ -r {stamp} ]; then printf \"\\n{marker}\"; cat {stamp}; printf \"\\n\"; fi; exit \"$rc\"",
        work::shell_quote(missing),
        work::shell_quote(version)
    );
    let hc_bin = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let argv: Vec<String> =
        vec![hc_bin.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(), "120".into(), "-i".into(), "sh".into(), "-c".into(), command];
    let out = hc::run(&argv, Duration::from_secs(135), Some(bundle)).ok_or_else(|| format!("hc exec --on {machine} 超时"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines: Vec<String> = roles::splitlines(stdout.trim()).iter().map(|s| s.to_string()).collect();
    let mut actual = String::new();
    if lines.last().is_some_and(|l| l.starts_with(marker)) {
        let last = lines.pop().unwrap();
        if let Ok(v) = serde_json::from_str::<Value>(&last[marker.len()..]) {
            if let Some(map) = v.as_object() {
                actual = map.get("head").map(pyos::py_str).unwrap_or_default();
            }
        }
    }
    let mut parts = lines.clone();
    parts.push(String::from_utf8_lossy(&out.stderr).trim().to_string());
    let reason = parts.join("\n").trim().to_string();
    if out.status.success() {
        if actual == version && !reason.contains("与本机配置冲突") {
            return Ok(format!("已应用 {}", &version[..8.min(version.len())]));
        }
        if lines == [missing] {
            return Ok(missing.into());
        }
    }
    Err(format!("{}应用回读 {}，预期 {version}", if reason.is_empty() { String::new() } else { format!("{reason}\n") }, if actual.is_empty() { "缺失" } else { &actual }))
}

fn push_and_apply(key: &str, round: &Value) -> Result<(), String> {
    let version = str_of(round.get("head"));
    let reference = str_of(round.get("ref"));
    let mut pushed = round["push"].clone();
    if ready(&pushed) {
        let push = || push_version(&version, &reference).map(|(note, confirmed)| (vec![note], Map::from_iter([("confirmed".to_string(), json!(confirmed))])));
        pushed = attempt(key, "push", &push, pushed, None)?;
    }
    if pending(&pushed) || !round["apply"].is_null() || !round_alive(key) {
        return Ok(());
    }
    let started = Instant::now();
    let confirmed = pushed.get("confirmed").is_some_and(config::truthy);
    let value = match crate::apply::apply_pushed(if confirmed { &version } else { "" }) {
        Ok(notes) => {
            let ok = !notes.iter().any(|n| n.starts_with("拉取失败") || n.starts_with("⚠ 生成 ssh 配置失败"));
            result(ok, notes, started, Map::new())
        }
        Err(e) => failure(&e, started, &Value::Null, false),
    };
    record(key, "apply", value, None)
}

/// 推送、应用本机配置并把快照分发给在线节点。
pub fn distribute_once() -> Result<(), String> {
    let Some((key, round)) = next_round()? else { return Ok(()) };
    let version = str_of(round.get("head"));
    let reference = str_of(round.get("ref"));
    let mut nodes: Option<Map<String, Value>> = nodes_of(&round).cloned();
    std::thread::scope(|scope| -> Result<(), String> {
        let mut tasks = Vec::new();
        if ready(&round["push"]) || (!pending(&round["push"]) && round["apply"].is_null()) {
            let (k, r) = (key.clone(), round.clone());
            tasks.push(scope.spawn(move || push_and_apply(&k, &r)));
        }
        if ready(&round["discover"]) {
            let discover = || -> Result<(Vec<String>, Map<String, Value>), String> {
                let targets = online_nodes(&fleet_at(&version)?)?;
                let map: Map<String, Value> = targets.into_iter().map(|t| (t, Value::Null)).collect();
                Ok((vec![], Map::from_iter([("nodes".to_string(), Value::Object(map))])))
            };
            let discovery = attempt(&key, "discover", &discover, round["discover"].clone(), None)?;
            if ok_of(&discovery) {
                nodes = discovery.get("nodes").and_then(Value::as_object).cloned();
            }
        }
        let due: Vec<(String, Value)> = nodes.iter().flatten().filter(|(_, r)| ready(r)).map(|(m, r)| (m.clone(), r.clone())).collect();
        if !due.is_empty() {
            let started = Instant::now();
            match make_bundle(&version, &reference) {
                Err(e) => {
                    for (machine, previous) in &due {
                        record(&key, "nodes", failure(&e, started, previous, false), Some(machine))?;
                    }
                }
                Ok(bundle) => {
                    let bundle = std::sync::Arc::new(bundle);
                    for (machine, previous) in due {
                        let (k, v, b) = (key.clone(), version.clone(), bundle.clone());
                        tasks.push(scope.spawn(move || {
                            let send = || send_version(&machine, &b, &v).map(|note| (vec![note], Map::new()));
                            attempt(&k, "nodes", &send, previous, Some(&machine)).map(|_| ())
                        }));
                    }
                }
            }
        }
        for task in tasks {
            task.join().map_err(|_| "分发线程异常退出".to_string())??;
        }
        Ok(())
    })
}

// ---- 状态文字 ----

fn show(label: &str, result: &Value) -> String {
    if result.is_null() {
        return format!("{label}　等待处理");
    }
    let mut status = if ok_of(result) { "已完成" } else { "失败" }.to_string();
    if result.get("retry_at").is_some() {
        status += "，等待自动重试";
    }
    let notes: Vec<String> = result.get("notes").and_then(Value::as_array).into_iter().flatten().map(pyos::py_str).collect();
    let notes = notes.join("\n");
    let seconds = result.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
    format!("{label}　{status}（{seconds:.2} 秒）{}", if notes.is_empty() { String::new() } else { format!("　{notes}") })
}

fn short(v: &Value) -> String {
    pyos::py_str(v).chars().take(8).collect()
}

fn lines(job: &Value, round: Option<&Value>) -> Vec<String> {
    let mut out = vec![
        format!("已保存 {}（{:.2} 秒）", short(&job["head"]), job["save_seconds"].as_f64().unwrap_or(0.0)),
        show("本机挂载", &job["mount"]),
    ];
    let Some(round) = round else {
        out.push("GitHub 推送与节点应用　等待分发".into());
        return out;
    };
    if job["head"] != round["head"] {
        out.push(format!("合并分发版本 {}", short(&round["head"])));
    }
    out.push(show("GitHub 推送", &round["push"]));
    match nodes_of(round) {
        None => out.push(show("在线节点", &round["discover"])),
        Some(nodes) if nodes.is_empty() => out.push("没有在线节点需要分发".into()),
        Some(nodes) => out.extend(nodes.iter().map(|(m, r)| show(m, r))),
    }
    out.push(show("本机配置", &round["apply"]));
    out
}

/// 非阻塞地拿守护进程锁；被占用时返回 None。
fn try_daemon_lock() -> Result<Option<std::fs::File>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let path = paths::state_dir().join("daemon.lock");
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| util::os_error(&e, Some(dir)))?;
    }
    let file = fs::OpenOptions::new().append(true).create(true).mode(0o644).open(&path).map_err(|e| util::os_error(&e, Some(&path)))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    Ok(Some(file))
}

/// 供同步 CLI 使用；没有守护进程时由 CLI 接手待办。
pub fn wait(session: &str, job_id: &str) -> Result<Vec<String>, String> {
    loop {
        let state = load()?;
        let job = state["sessions"].get(session).cloned().ok_or_else(|| pyos::py_repr(&json!(session)))?;
        let round = job.get("round").and_then(Value::as_str).and_then(|k| state["rounds"].get(k)).filter(|r| config::truthy(r));
        if !job["mount"].is_null() && round.is_some_and(|r| !round_pending(r)) {
            let notes = lines(&job, round);
            if str_of(job.get("id")) == job_id {
                return Ok(notes);
            }
            let mut out = vec!["本次保存已被同一会话的更新覆盖".to_string()];
            out.extend(notes);
            return Ok(out);
        }
        if let Some(_owner) = try_daemon_lock()? {
            std::thread::scope(|scope| -> Result<(), String> {
                let local = scope.spawn(mount_once);
                distribute_once()?;
                local.join().map_err(|_| "挂载线程异常退出".to_string())?
            })?;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
