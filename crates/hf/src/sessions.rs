//! Herdr 会话与远程挂载。doctor、session、session-machines、session-route 共用。

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet};
use crate::secret::py_str;
use crate::sshconfig::Selection;
use crate::{apply, hc, paths, roles, ssh_access, util};

fn read_text(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

// ---- 本机 Herdr 会话 ----

pub struct HerdrSession {
    pub name: String,
    pub socket_path: String,
    pub running: bool,
    pub default: bool,
}

/// 列出 Herdr 会话；去掉 HERDR_* 环境变量，避免只看到当前窗格所在会话。
pub fn herdr_sessions() -> Result<Vec<HerdrSession>, String> {
    let Some(exe) = apply::herdr_bin() else { return Ok(vec![]) };
    let argv = [exe.to_string_lossy().into_owned(), "session".into(), "list".into(), "--json".into()];
    let Some(out) = hc::run_env(&argv, Duration::from_secs(10), None, "HERDR_", &[]).filter(|o| o.status.success()) else {
        return Ok(vec![]);
    };
    let Ok(data) = serde_json::from_slice::<Value>(&out.stdout) else { return Ok(vec![]) };
    let mut sessions = Vec::new();
    for s in data.get("sessions").and_then(Value::as_array).into_iter().flatten() {
        let field = |k: &str| s.get(k).map(py_str).ok_or_else(|| format!("'{k}'"));
        sessions.push(HerdrSession { name: field("name")?, socket_path: field("socket_path")?, running: s.get("running").is_some_and(config::truthy), default: s.get("default").is_some_and(config::truthy) });
    }
    apply::mark_aliases(&mut sessions, |s| &s.socket_path, |s| &mut s.running);
    Ok(sessions)
}

// ---- 窗口挂载 ----

pub fn is_named_session(name: &str) -> bool {
    !matches!(name, "." | ".." | "default")
        && (1..=64).contains(&name.chars().count())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

pub fn window_cfg<'a>(session: &str, fleet: &'a Fleet) -> Option<&'a Map<String, Value>> {
    fleet.raw.get("sessions").and_then(Value::as_object).and_then(|s| s.get(session)).and_then(Value::as_object)
}

/// [(节点/远程会话, 节点, 远程会话)]，按条目去重。
pub fn mount_targets(cfg: Option<&Map<String, Value>>) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for item in cfg.and_then(|c| c.get("machines")).and_then(Value::as_array).into_iter().flatten() {
        let Some(item) = item.as_str() else { continue };
        let (node, remote) = item.split_once('/').unwrap_or((item, ""));
        if !node.is_empty() && is_named_session(remote) && !out.iter().any(|(l, _, _)| l == item) {
            out.push((item.to_string(), node.to_string(), remote.to_string()));
        }
    }
    out
}

pub fn window_owner(session: &str, fleet: &Fleet) -> Option<String> {
    window_cfg(session, fleet).and_then(|c| c.get("node")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn saved_here(session: &str) -> bool {
    let path = paths::state_dir().join("session-mounts.json");
    let Some(data) = read_text(&path).and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return false };
    data.as_object().is_some_and(|d| d.get("sessions").and_then(Value::as_object).is_some_and(|s| s.contains_key(session)))
}

pub fn owns_window(session: &str, fleet: &Fleet, me: &str, infer: bool) -> bool {
    if let Some(owner) = window_owner(session, fleet) {
        return owner == me;
    }
    if mount_targets(window_cfg(session, fleet)).iter().any(|(_, node, _)| node == me) {
        return false;
    }
    infer || saved_here(session)
}

pub fn mount_routes(session: &str, fleet: &Fleet) -> Vec<(String, Selection)> {
    let cfg = window_cfg(session, fleet);
    let mounted: Vec<String> = mount_targets(cfg).into_iter().map(|(l, _, _)| l).collect();
    let mut routes = Vec::new();
    for (label, spec) in cfg.and_then(|c| c.get("routes")).and_then(Value::as_object).into_iter().flatten() {
        let Some(spec) = spec.as_str() else { continue };
        if !mounted.contains(label) {
            continue;
        }
        match Selection::parse(spec) {
            Ok(selection) if !selection.automatic() => routes.push((label.clone(), selection)),
            Ok(_) => {}
            Err(e) => util::log("WARNING", &format!("会话 {session} 的挂载 {label} 线路无效，按自动选路：{e}")),
        }
    }
    routes
}

pub struct Profile {
    pub id: String,
    pub label: String,
    pub target: String,
    pub session: String,
}

/// 本机窗口客户端状态中的远程会话入口；本机没用过该窗口或读不出来时返回 None。
pub fn client_profiles(session: &str) -> Option<Vec<Profile>> {
    if !is_named_session(session) {
        return None;
    }
    let exe = apply::herdr_bin()?;
    let base = paths::state_dir().join("herdr-clients").join(session);
    if !base.is_dir() {
        return None;
    }
    let state = fs::canonicalize(paths::state_dir()).unwrap_or_else(|_| crate::doctor::resolve(&paths::state_dir()));
    let extra = [("HB_STATE_DIR", state.to_string_lossy().into_owned()), ("XDG_STATE_HOME", base.to_string_lossy().into_owned())];
    let argv = [exe.to_string_lossy().into_owned(), "machine".into(), "list".into(), "--json".into()];
    let out = hc::run_env(&argv, Duration::from_secs(20), None, "HERDR_", &extra).filter(|o| o.status.success())?;
    let mut profiles: Value = serde_json::from_slice(&out.stdout).ok()?;
    if let Some(map) = profiles.as_object() {
        profiles = map.get("machines").cloned().unwrap_or(Value::Null);
    }
    let mut result = Vec::new();
    for p in profiles.as_array()? {
        let p = p.as_object()?;
        if !p.get("enabled").is_some_and(Value::is_boolean) {
            return None;
        }
        let field = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
        let profile = Profile { id: field("id")?, label: field("label")?, target: field("target")?, session: field("session")? };
        if profile.session != "default" {
            result.push(profile);
        }
    }
    Some(result)
}

/// SSH 策略中没有登记主机公钥的受管设备。
pub fn nodes_missing_host_keys() -> BTreeSet<String> {
    match ssh_access::runtime() {
        Ok(Some(policy)) => policy
            .devices()
            .iter()
            .filter(|(_, device)| !device.get("host_keys").is_some_and(config::truthy))
            .map(|(name, _)| name.clone())
            .collect(),
        _ => BTreeSet::new(),
    }
}

pub fn mount_label(fleet: &Fleet, node: &str, remote: &str) -> String {
    let host = fleet.host(node).map(|h| h.display_name().to_string()).unwrap_or_else(|| node.to_string());
    let alias = fleet.session_alias(node, remote, "");
    format!("{host}/{}", if alias.is_empty() { remote } else { &alias })
}

pub struct MountState {
    /// 节点/远程会话（登记名）；本机入口残留时为入口的侧栏标签。
    pub label: String,
    pub node: String,
    pub remote: String,
    pub state: &'static str,
    pub synced: Option<bool>,
}

impl MountState {
    pub fn broken(&self) -> bool {
        matches!(self.state, "missing" | "no_node" | "extra" | "no_host_key") || self.synced == Some(false)
    }
    pub fn status_text(&self) -> String {
        let mut text = match self.state {
            "running" => "运行中",
            "stopped" => "未运行",
            "missing" => "远端没有该会话",
            "unreachable" => "节点连不上",
            "no_host_key" => "缺少已核对的 SSH 主机公钥，严格校验必然失败",
            "unknown" => "未查询",
            "no_node" => "节点已不在舰队中",
            _ => "配置中已没有，本机入口残留",
        }
        .to_string();
        if self.synced == Some(false) && self.state != "extra" {
            text += "，本机入口未同步";
        }
        text
    }
}

/// 本机窗口 session 的挂载状态。discovered 是 scan_sessions 的结果（{节点: [会话]}），缺省时远端状态记为 unknown。
pub fn mount_states(session: &str, fleet: &Fleet, discovered: Option<&[(String, Vec<Scanned>)]>, unreachable: &BTreeSet<String>) -> Vec<MountState> {
    let me = config::load_node().name;
    let targets = if owns_window(session, fleet, &me, true) { mount_targets(window_cfg(session, fleet)) } else { vec![] };
    let profiles = client_profiles(session);
    let routes = mount_routes(session, fleet);
    let mut matched: Vec<String> = Vec::new();
    let mut out = Vec::new();
    let no_key = if targets.is_empty() { BTreeSet::new() } else { nodes_missing_host_keys() };
    for (label, node, remote) in &targets {
        if *node == me {
            continue;
        }
        let state = if fleet.node(node).is_none() {
            "no_node"
        } else if no_key.contains(node) {
            "no_host_key"
        } else if unreachable.contains(node) {
            "unreachable"
        } else if let Some((_, found)) = discovered.and_then(|d| d.iter().find(|(n, _)| n == node)) {
            match found.iter().find(|s| s.name == *remote) {
                None => "missing",
                Some(s) if s.running => "running",
                Some(_) => "stopped",
            }
        } else {
            "unknown"
        };
        let mut synced = None;
        if let Some(profiles) = profiles.as_ref().filter(|_| state != "no_node") {
            let selection = routes.iter().find(|(l, _)| l == label).map(|(_, s)| s.token()).unwrap_or_default();
            let host = if selection.is_empty() { format!("{node}.hf") } else { format!("{node}--{selection}.hf") };
            // 同一入口出现多次时取最后一个。
            let profile = profiles.iter().rev().find(|p| p.target == host && p.session == *remote);
            synced = Some(profile.is_some_and(|p| p.label == mount_label(fleet, node, remote)));
            if let Some(p) = profile {
                matched.push(p.id.clone());
            }
        }
        out.push(MountState { label: label.clone(), node: node.clone(), remote: remote.clone(), state, synced });
    }
    // 本机入口里配置已没有的挂载（例如节点改名前的旧入口）
    for profile in profiles.iter().flatten() {
        if !matched.contains(&profile.id) {
            let target = profile.target.strip_suffix(".hf").unwrap_or(&profile.target);
            let node = target.split_once("--").map(|(n, _)| n).unwrap_or(target).to_string();
            out.push(MountState { label: profile.label.clone(), node, remote: profile.session.clone(), state: "extra", synced: Some(false) });
        }
    }
    out
}

/// [(节点/远程会话, 节点, 远程会话)]。窗口配置不属于本机时为空。
pub fn wanted(session: &str, fleet: &Fleet, me: &str) -> Vec<(String, String, String)> {
    if !owns_window(session, fleet, me, true) {
        return vec![];
    }
    mount_targets(window_cfg(session, fleet)).into_iter().filter(|(_, node, _)| fleet.node(node).is_some() && node != me).collect()
}

/// 会话的挂载及当前线路。
pub fn describe(session: &str, fleet: &Fleet, me: &str) -> Vec<String> {
    let routes = mount_routes(session, fleet);
    let rows: Vec<String> = wanted(session, fleet, me)
        .into_iter()
        .map(|(label, _, _)| {
            let selection = routes.iter().find(|(l, _)| *l == label).map(|(_, s)| s.clone()).unwrap_or_default();
            format!("{label}  {}（{}）", selection.spec(), selection.label(fleet))
        })
        .collect();
    if rows.is_empty() { vec!["（没有挂载）".into()] } else { rows }
}

// ---- 各节点的 Herdr 会话 ----

/// 一个 Herdr 会话及其工作区的 agent 状态计数。
pub struct Scanned {
    pub name: String,
    pub running: bool,
    /// 每个工作区：[(状态, 个数)]。
    pub workspaces: Vec<Vec<(String, usize)>>,
    /// 原始快照（看板列出工作区、标签与窗格用）；未运行或取不到时为 Null。
    pub snapshot: Value,
}

impl Scanned {
    /// 紧凑摘要：工作区数与各状态的 agent 数。
    pub fn summary(&self) -> String {
        if !self.running {
            return "未运行".into();
        }
        let count = |key: &str| -> usize { self.workspaces.iter().flatten().filter(|(k, _)| k == key).map(|(_, n)| n).sum() };
        let mut parts = vec![format!("{} 工作区", self.workspaces.len())];
        for (key, word) in [("blocked", "待办"), ("working", "工作"), ("done", "完成"), ("idle", "空闲")] {
            let n = count(key);
            if n > 0 {
                parts.push(format!("{word} {n}"));
            }
        }
        parts.join("  ")
    }
}

fn items(value: Option<&Value>) -> Vec<&Value> {
    value.and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default()
}

/// 只保留摘要用到的 agent 状态计数。
fn workspaces(snap: &Value) -> Vec<Vec<(String, usize)>> {
    let panes = items(snap.get("panes"));
    let mut out = Vec::new();
    for w in items(snap.get("workspaces")) {
        let wid = w.get("workspace_id").unwrap_or(&Value::Null);
        let mut counts: Vec<(String, usize)> = Vec::new();
        for p in &panes {
            if p.get("workspace_id").unwrap_or(&Value::Null) != wid || !p.get("agent").is_some_and(config::truthy) {
                continue;
            }
            let Some(status) = p.get("agent_status").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            match counts.iter_mut().find(|(k, _)| k == status) {
                Some(entry) => entry.1 += 1,
                None => counts.push((status.to_string(), 1)),
            }
        }
        out.push(counts);
    }
    out
}

/// 本机会话：运行中的会话经 socket 取快照，失败时不计工作区。
fn local_sessions() -> Result<Vec<Scanned>, String> {
    let mut out = Vec::new();
    for s in herdr_sessions()? {
        let mut item = Scanned { name: s.name, running: s.running, workspaces: vec![], snapshot: Value::Null };
        if item.running {
            if let Ok(res) = crate::pane::herdr_call(&s.socket_path, "session.snapshot", json!({}), Duration::from_secs(3)) {
                let snap = res.get("snapshot").cloned().unwrap_or(res);
                item.workspaces = workspaces(&snap);
                item.snapshot = snap;
            }
        }
        out.push(item);
    }
    Ok(out)
}

const REMOTE_SCRIPT: &str = r#"
h=$(hf_find herdr) || exit 3
[ -n "$h" ] || exit 3
{REQUIRE}f=$(mktemp "${TMPDIR:-/tmp}/.hf-sessions.XXXXXX") || exit 4
# 查询失败或解析出错时也删除临时文件，避免在远端 /tmp 堆积。
trap 'rm -f "$f"' EXIT
"$h" session list --json > "$f" 2>/dev/null || exit 4
"$hf_bin" internal herdr-sessions "$h" "$f"
"#;

/// 查询会话的完整脚本（含 hf_find）；`local` 表示在本机执行。
pub fn remote_script(local: bool) -> String {
    format!("{}{}", roles::FIND, REMOTE_SCRIPT.replace("{REQUIRE}", &crate::internal::require(&["herdr-sessions"], local)))
}

/// 查询远端会话；连不上或输出无法解析时返回 None，与“确实没有会话”的空列表区分。
pub fn scan_remote(fleet: &Fleet, machine: &str) -> Option<Vec<Scanned>> {
    // 看板会定时调用：设备上没有可用的 hb 时按读不到处理，不安装。
    let script = remote_script(machine.is_empty());
    let (code, out) = roles::sh(fleet, machine, &script, 40);
    if code != 0 {
        return None;
    }
    let last = roles::splitlines(&out).last().copied()?;
    let data: Value = serde_json::from_str(last).ok()?;
    let mut result = Vec::new();
    for it in items(Some(&data)) {
        let mut item = Scanned { name: it.get("name").map(py_str).unwrap_or_default(), running: it.get("running").is_some_and(config::truthy), workspaces: vec![], snapshot: Value::Null };
        if let Some(snap) = it.get("snapshot").filter(|s| config::truthy(s)) {
            item.workspaces = workspaces(snap);
            item.snapshot = snap.clone();
        }
        result.push(item);
    }
    Some(result)
}

/// 装了 Herdr 的其他节点（按最近一次 hb fleet sync 的结果；没有记录时取全部节点）。
pub fn herdr_nodes(fleet: &Fleet, me: &str) -> Vec<String> {
    let known: Option<Vec<String>> = read_text(&paths::state_dir().join("herdr-nodes.json"))
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()));
    fleet.nodes.iter().map(|n| n.name.clone()).filter(|n| n != me && known.as_ref().is_none_or(|k| k.contains(n))).collect()
}

/// ([(节点名（本机为 ''）, [会话])], 查询失败的节点)；远程并发获取。
pub fn scan_sessions(fleet: &Fleet, me: &str) -> Result<(Vec<(String, Vec<Scanned>)>, BTreeSet<String>), String> {
    let targets = herdr_nodes(fleet, me);
    let mut result = vec![(String::new(), local_sessions()?)];
    let mut unreachable = BTreeSet::new();
    let found: Vec<Option<Vec<Scanned>>> = std::thread::scope(|scope| {
        let mut out = Vec::new();
        for chunk in targets.chunks(8) {
            let handles: Vec<_> = chunk.iter().map(|n| {
                let machine = fleet.node(n).map(|n| n.hc().to_string()).unwrap_or_default();
                scope.spawn(move || scan_remote(fleet, &machine))
            }).collect();
            out.extend(handles.into_iter().map(|h| h.join().unwrap_or(None)));
        }
        out
    });
    for (node, sessions) in targets.into_iter().zip(found) {
        if sessions.is_none() {
            unreachable.insert(node.clone());
        }
        result.push((node, sessions.unwrap_or_default()));
    }
    Ok((result, unreachable))
}
