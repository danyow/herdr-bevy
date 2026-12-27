//! GitHub Deploy Key 的控制端对账。
//!
//! 节点侧脚本与公钥解析在 apply.rs（配置应用时也要用）。GitHub API 经 `gh api` 调用。

use std::time::Duration;

use serde_json::Value;
use toml_edit::Item;

use crate::apply::{key_ok, node_script, repo_slug, short_key};
use crate::config::{self, Fleet};
use crate::fleet_ops::Log;
use crate::role_catalog::py_str;
use crate::{config_cmd, fleetgit, hc, paths, provision, roles};

pub(crate) const CONTROL_ROLES: [&str; 2] = ["controller", "temp-controller"];
const MANAGED_PREFIXES: [&str; 3] = ["hf-config-", "hf-source-", "hf-deploy-"];
const LEGACY_TITLE_PREFIXES: [&str; 5] = ["hf-config-readonly-", "hf-config-write-", "hf-config-", "hf-source-", "hf-deploy-"];

#[derive(Clone, Default)]
struct Observed {
    name: String,
    config_key: String,
    source_key: String,
    controller: Option<bool>,
    ssh_state: String,
    created: bool,
    error: String,
}

impl Observed {
    fn failed(name: &str, error: String) -> Observed {
        Observed { name: name.into(), error, ..Default::default() }
    }
}

#[derive(Clone, PartialEq)]
struct Want {
    repo: String,
    title: String,
    key: String,
    read_only: bool,
    node: String,
}

#[derive(Clone)]
struct Remote {
    id: i64,
    title: String,
    key: String,
    read_only: bool,
}

#[derive(Default)]
struct Plan {
    add: Vec<Want>,
    recreate: Vec<(Remote, Want)>,
    revoke: Vec<(String, Remote)>,
    notes: Vec<String>,
}

impl Plan {
    fn empty(&self) -> bool {
        self.add.is_empty() && self.recreate.is_empty() && self.revoke.is_empty()
    }
}

fn source_url(fleet: &Fleet) -> String {
    match fleet.raw.get("fleet") {
        Some(Value::Object(t)) => t.get("source").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default(),
        _ => String::new(),
    }
}

pub(crate) fn declared_controller(fleet: &Fleet, name: &str) -> bool {
    let Some(node) = fleet.node(name) else { return false };
    match node.raw.get("roles") {
        Some(Value::Array(list)) => list.iter().any(|r| r.as_str().is_some_and(|r| CONTROL_ROLES.contains(&r))),
        _ => false,
    }
}

fn managed_title(title: &str) -> bool {
    MANAGED_PREFIXES.iter().any(|p| title.starts_with(p))
}

fn title_node(title: &str) -> String {
    LEGACY_TITLE_PREFIXES.iter().find_map(|p| title.strip_prefix(p)).unwrap_or("").to_string()
}

fn parse_report(name: &str, rc: i32, output: &str) -> Observed {
    let line = roles::splitlines(output).into_iter().rev().find(|l| l.starts_with("HF-GITHUB-KEYS ")).unwrap_or("").to_string();
    if rc != 0 || line.is_empty() {
        let stripped = output.trim();
        let tail = if stripped.is_empty() { format!("退出码 {rc}") } else { roles::splitlines(stripped).last().unwrap_or(&"").to_string() };
        return Observed::failed(name, tail.chars().take(200).collect());
    }
    let data = match serde_json::from_str::<Value>(line.split_once(' ').map(|x| x.1).unwrap_or("")) {
        Ok(Value::Object(d)) => d,
        _ => return Observed::failed(name, format!("无法解析：{}", line.chars().take(120).collect::<String>())),
    };
    let field = |k: &str| data.get(k).map(py_str).unwrap_or_default();
    let (config_key, source_key) = (short_key(&field("config")), short_key(&field("source")));
    if !key_ok(&config_key) || !key_ok(&source_key) {
        return Observed::failed(name, "节点返回的公钥格式无效".into());
    }
    if config_key == source_key {
        return Observed::failed(name, "配置 key 与源码 key 相同，GitHub 不允许同一把 key 跨仓库复用".into());
    }
    let flag = field("controller").trim().to_string();
    Observed {
        name: name.into(),
        config_key,
        source_key,
        controller: if flag.is_empty() { None } else { Some(flag == "true") },
        ssh_state: field("ssh"),
        created: field("created") == "1",
        error: String::new(),
    }
}

/// 经 hc 在各节点执行节点脚本；本机直接执行。
fn collect(fleet: &Fleet, names: &[String], log: Log, switch: bool) -> Result<Vec<Observed>, String> {
    let me = config::load_node().name;
    let mut out: Vec<Observed> = Vec::new();
    for name in names {
        let Some(node) = fleet.node(name) else { continue };
        let machine = if *name == me { "" } else { node.hc() };
        let script = if machine.is_empty() {
            node_script(switch, &crate::work::shell_quote(&paths::config_dir().to_string_lossy()))
        } else {
            node_script(switch, "\"$HOME/.config/hb\"")
        };
        let (rc, output) = provision::sh(machine, &script, 60)?;
        let observed = parse_report(name, rc, &output);
        if !observed.error.is_empty() {
            log(&format!("⚠ {name}：未读到公钥（{}）", observed.error));
        } else if observed.ssh_state == "changed" {
            log(&format!("✔ {name}：配置仓库已改用专用 key"));
        } else if observed.created {
            log(&format!("{name}：已生成专用 key"));
        }
        match out.iter_mut().find(|o| o.name == *name) {
            Some(slot) => *slot = observed,
            None => out.push(observed),
        }
    }
    Ok(out)
}

/// 把读到的公钥写入 nodes.<名>.github_keys；有变化时返回 true。
fn register(observed: &[Observed], log: Log) -> Result<bool, String> {
    let _lock = fleetgit::config_lock()?;
    let mut doc = config_cmd::load_doc()?;
    let mut changed = false;
    if let Some(nodes) = doc.get_mut("nodes").and_then(Item::as_table_like_mut) {
        for item in observed {
            if !item.error.is_empty() {
                continue;
            }
            let Some(node) = nodes.get_mut(&item.name).and_then(Item::as_table_like_mut) else { continue };
            let current = node.get("github_keys");
            let field = |k: &str| -> String {
                current
                    .and_then(|c| c.as_table_like())
                    .and_then(|t| t.get(k))
                    .and_then(|v| v.as_value())
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string().trim().to_string()))
                    .unwrap_or_default()
            };
            if short_key(&field("config")) == item.config_key && short_key(&field("source")) == item.source_key {
                continue;
            }
            let text = format!(
                "{{config = {}, source = {}}}",
                crate::pyjson::dumps(&Value::String(item.config_key.clone())),
                crate::pyjson::dumps(&Value::String(item.source_key.clone()))
            );
            let value: toml_edit::Value = text.parse().map_err(|e: toml_edit::TomlError| e.to_string())?;
            match node.get_mut("github_keys") {
                Some(existing) if existing.is_value() => {
                    let old = existing.as_value_mut().unwrap();
                    let decor = old.decor().clone();
                    *old = value;
                    *old.decor_mut() = decor;
                }
                _ => {
                    node.insert("github_keys", Item::Value(value));
                }
            }
            changed = true;
            log(&format!("登记 {} 的 GitHub 公钥", item.name));
        }
    }
    if changed {
        config_cmd::save_doc(&doc.to_string())?;
    }
    Ok(changed)
}

/// 按舰队配置推导期望状态。
///
/// 配置仓库的写权限只看舰队声明，或本次提权流程给出的 `intended`；节点自报“我是控制端”不能提高权限，
/// 自报“不是控制端”则按只读处理。
fn wanted(fleet: &Fleet, observed: &[Observed], intended: Option<bool>) -> (Vec<Want>, Vec<String>) {
    let config_repo = repo_slug(&fleetgit::config_source(fleet));
    let source_repo = repo_slug(&source_url(fleet));
    let mut wants = Vec::new();
    let mut notes = Vec::new();
    let mut nodes: Vec<&config::Node> = fleet.nodes.iter().collect();
    nodes.sort_by(|a, b| a.name.cmp(&b.name));
    for node in nodes {
        let name = &node.name;
        let live = observed.iter().find(|o| o.name == *name);
        let keys = node.raw.get("github_keys").filter(|v| config::truthy(v));
        let (mut config_key, mut source_key) = match keys {
            Some(Value::Object(k)) => (
                short_key(&k.get("config").map(py_str).unwrap_or_default()),
                short_key(&k.get("source").map(py_str).unwrap_or_default()),
            ),
            _ => (String::new(), String::new()),
        };
        let live_ok = live.filter(|l| l.error.is_empty());
        if let Some(l) = live_ok {
            config_key = l.config_key.clone();
            source_key = l.source_key.clone();
        }
        if config_key.is_empty() && source_key.is_empty() {
            notes.push(format!("{name}：尚未登记 GitHub 公钥（节点离线或未接入），暂不核对它的 key"));
            continue;
        }
        // 声明在角色步骤全部完成后才写入，所以提权流程要显式传入期望角色。
        let declared = if live.is_some() { intended.unwrap_or_else(|| declared_controller(fleet, name)) } else { declared_controller(fleet, name) };
        let writer = declared && live_ok.and_then(|l| l.controller).unwrap_or(true);
        if let Some(c) = live_ok.and_then(|l| l.controller) {
            if c != declared {
                notes.push(if c && intended == Some(false) {
                    format!("{name}：控制端已取消，但节点仍自报是控制端，配置仓库的 key 按只读处理")
                } else if c {
                    format!("{name}：节点自报是控制端，但舰队没有这样声明，配置仓库的 key 按只读处理；确实是控制端时先用 hb role add 声明")
                } else {
                    format!("{name}：舰队声明为控制端，但节点上还不是，配置仓库的 key 按只读处理")
                });
            }
        }
        if !config_repo.is_empty() && !config_key.is_empty() {
            wants.push(Want { repo: config_repo.clone(), title: format!("hf-config-{name}"), key: config_key, read_only: !writer, node: name.clone() });
        }
        if !source_repo.is_empty() && !source_key.is_empty() {
            wants.push(Want { repo: source_repo.clone(), title: format!("hf-source-{name}"), key: source_key, read_only: true, node: name.clone() });
        }
    }
    (wants, notes)
}

fn make_plan(wants: &[Want], remote: &[(String, Vec<Remote>)], unverified: &[String]) -> Plan {
    let mut plan = Plan::default();
    let keys_of = |repo: &str| remote.iter().find(|(r, _)| r == repo).map(|(_, k)| k.as_slice()).unwrap_or(&[]);
    for want in wants {
        match keys_of(&want.repo).iter().find(|r| r.key == want.key) {
            None => plan.add.push(want.clone()),
            Some(found) if found.read_only != want.read_only || found.title != want.title => plan.recreate.push((found.clone(), want.clone())),
            Some(_) => {}
        }
    }
    for (repo, keys) in remote {
        for item in keys {
            if !managed_title(&item.title) || wants.iter().any(|w| w.repo == *repo && w.key == item.key) {
                continue;
            }
            let owner = title_node(&item.title);
            if unverified.contains(&owner) && !wants.iter().any(|w| w.repo == *repo && w.node == owner) {
                plan.notes.push(format!("{repo} · {}：{owner} 的公钥未知，暂不判断", item.title));
                continue;
            }
            plan.revoke.push((repo.clone(), item.clone()));
        }
    }
    plan
}

fn mode(read_only: bool) -> &'static str {
    if read_only { "只读" } else { "可写" }
}

fn describe(plan: &Plan) -> Vec<String> {
    let mut lines: Vec<String> = plan.add.iter().map(|w| format!("新增 {} · {}（{}）", w.repo, w.title, mode(w.read_only))).collect();
    for (old, want) in &plan.recreate {
        let mut why = Vec::new();
        if old.read_only != want.read_only {
            why.push(format!("{} → {}", mode(old.read_only), mode(want.read_only)));
        }
        if old.title != want.title {
            why.push(format!("标题 {} → {}", old.title, want.title));
        }
        lines.push(format!("重建 {} · {}（{}；公钥不变）", want.repo, want.title, why.join("，")));
    }
    for (repo, item) in &plan.revoke {
        lines.push(format!("待吊销 {repo} · {}（不属于任何节点；确认后加 --revoke 执行）", item.title));
    }
    lines
}

// ---- gh api ----

fn gh_api(args: &[&str]) -> Result<String, String> {
    let mut argv: Vec<String> = vec!["gh".into(), "api".into()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let r = hc::run(&argv, Duration::from_secs(60), None).ok_or("gh 未安装或超时；请在控制端安装并登录 gh（gh auth login）")?;
    let stdout = String::from_utf8_lossy(&r.stdout).into_owned();
    if !r.status.success() {
        let err = String::from_utf8_lossy(&r.stderr).into_owned();
        let text = if err.is_empty() { stdout.trim().to_string() } else { err.trim().to_string() };
        let chars: Vec<char> = text.chars().collect();
        let tail: String = chars[chars.len().saturating_sub(300)..].iter().collect();
        return Err(if tail.is_empty() { "gh api 失败".into() } else { tail });
    }
    Ok(stdout)
}

fn gh_keys(repo: &str) -> Result<Vec<Remote>, String> {
    let out = gh_api(&["--paginate", &format!("repos/{repo}/keys")])?;
    let text = if out.is_empty() { "[]" } else { out.as_str() };
    let data: Value = serde_json::from_str(text).map_err(|e| crate::pyjson::loads_error(text, &e))?;
    let mut keys = Vec::new();
    for k in data.as_array().cloned().unwrap_or_default() {
        let id = match k.get("id") {
            Some(Value::Number(n)) if n.as_i64().is_some() => n.as_i64().unwrap(),
            Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{s}'"))?,
            other => return Err(format!("无法识别的 key 编号：{}", other.map(py_str).unwrap_or_default())),
        };
        keys.push(Remote {
            id,
            title: k.get("title").map(py_str).unwrap_or_default(),
            key: short_key(&k.get("key").map(py_str).unwrap_or_default()),
            read_only: k.get("read_only").is_some_and(config::truthy),
        });
    }
    Ok(keys)
}

fn gh_add(want: &Want) -> Result<(), String> {
    gh_api(&[
        "-X",
        "POST",
        &format!("repos/{}/keys", want.repo),
        "-f",
        &format!("title={}", want.title),
        "-f",
        &format!("key={}", want.key),
        "-F",
        &format!("read_only={}", if want.read_only { "true" } else { "false" }),
    ])
    .map(|_| ())
}

fn gh_delete(repo: &str, id: i64) -> Result<(), String> {
    gh_api(&["-X", "DELETE", &format!("repos/{repo}/keys/{id}")]).map(|_| ())
}

fn fetch_remote(repos: &[String]) -> Result<Vec<(String, Vec<Remote>)>, String> {
    let mut remote: Vec<(String, Vec<Remote>)> = Vec::new();
    for repo in repos {
        let keys = gh_keys(repo)?;
        match remote.iter_mut().find(|(r, _)| r == repo) {
            Some(slot) => slot.1 = keys,
            None => remote.push((repo.clone(), keys)),
        }
    }
    Ok(remote)
}

/// 读取节点公钥、登记到舰队配置，再与 GitHub 对账。apply=false 时只列出计划。
pub fn sync(log: Log, names: Option<&[String]>, apply: bool, revoke: bool, intended: Option<bool>) -> Result<bool, String> {
    let mut fleet = config::load_fleet()?;
    let repos: Vec<String> = [repo_slug(&fleetgit::config_source(&fleet)), repo_slug(&source_url(&fleet))].into_iter().filter(|r| !r.is_empty()).collect();
    if repos.is_empty() {
        log("配置仓库和源码仓库都不在 GitHub 上，无需管理 Deploy Key");
        return Ok(true);
    }
    let names = names.filter(|n| !n.is_empty());
    let all: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).collect();
    let targets: Vec<String> = names.map(|n| n.to_vec()).unwrap_or_else(|| all.clone()).into_iter().filter(|n| fleet.node(n).is_some()).collect();
    for name in names.unwrap_or(&[]) {
        if fleet.node(name).is_none() {
            log(&format!("⚠ 舰队中没有节点 {name}"));
        }
    }
    log(&format!("▶ 读取节点公钥（{} 个节点）", targets.len()));
    let observed = collect(&fleet, &targets, log, false)?;
    if apply && register(&observed, log)? {
        for note in config_cmd::publish("登记 GitHub Deploy Key 公钥") {
            log(&format!("  {note}"));
        }
        fleet = config::load_fleet()?;
    }
    let (mut wants, notes) = wanted(&fleet, &observed, intended);
    let unverified: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).filter(|n| !wants.iter().any(|w| w.node == *n)).collect();
    if let Some(names) = names {
        wants.retain(|w| names.contains(&w.node));
    }
    for note in notes {
        let head = note.split_once('：').map(|x| x.0).unwrap_or(&note).to_string();
        if names.is_none_or(|n| n.contains(&head)) {
            log(&note);
        }
    }
    let remote = match fetch_remote(&repos) {
        Ok(r) => r,
        Err(e) => {
            log(&format!("✘ 读取 GitHub Deploy Key 失败：{e}"));
            return Ok(false);
        }
    };
    let mut plan = make_plan(&wants, &remote, &unverified);
    if names.is_some() {
        // 只处理指定节点时不评估其他 key 是否该吊销，避免误报。
        plan.revoke.clear();
    }
    if plan.empty() {
        for line in &plan.notes {
            log(&format!("  {line}"));
        }
        log("✔ GitHub Deploy Key 与舰队配置一致");
        if apply {
            switch(&fleet, &observed, &wants, &remote, log)?;
        }
        return Ok(!observed.iter().any(|o| !o.error.is_empty()));
    }
    for line in describe(&plan).iter().chain(plan.notes.iter()) {
        log(&format!("  {line}"));
    }
    if !apply {
        log("以上为计划，GitHub 与舰队配置均未修改；确认后加 --apply 执行（会先登记公钥，吊销还需 --revoke）");
        return Ok(true);
    }
    let mut ok = true;
    for want in &plan.add {
        match gh_add(want) {
            Ok(()) => log(&format!("✔ 已新增 {}", want.title)),
            Err(e) => {
                ok = false;
                log(&format!("✘ 新增 {} 失败：{e}", want.title));
            }
        }
    }
    for (old, want) in &plan.recreate {
        if let Err(e) = gh_delete(&want.repo, old.id) {
            ok = false;
            log(&format!("✘ 删除旧的 {} 失败，未做修改：{e}", old.title));
            continue;
        }
        match gh_add(want) {
            Ok(()) => log(&format!("✔ 已重建 {}（{}）", want.title, mode(want.read_only))),
            Err(e) => {
                ok = false;
                log(&format!("✘ 已删除 {} 但重建失败，{} 暂时无法访问 {}：{e}", old.title, want.node, want.repo));
                log(&format!("  修复：hb fleet github-keys {} --apply", want.node));
            }
        }
    }
    if !plan.revoke.is_empty() && !revoke {
        log(&format!("另有 {} 把待吊销的 key，确认后执行 hb fleet github-keys --apply --revoke", plan.revoke.len()));
    }
    if revoke {
        for (repo, item) in &plan.revoke {
            match gh_delete(repo, item.id) {
                Ok(()) => log(&format!("✔ 已吊销 {repo} · {}", item.title)),
                Err(e) => {
                    ok = false;
                    log(&format!("✘ 吊销 {} 失败：{e}", item.title));
                }
            }
        }
    }
    let remote = match fetch_remote(&repos) {
        Ok(r) => r,
        Err(e) => {
            log(&format!("⚠ 回读 GitHub Deploy Key 失败，暂不切换节点的配置仓库 key：{e}"));
            return Ok(false);
        }
    };
    switch(&fleet, &observed, &wants, &remote, log)?;
    Ok(ok)
}

/// 配置 key 已在 GitHub 上且权限正确的在线节点，才把配置仓库切到专用 key。
fn switch(fleet: &Fleet, observed: &[Observed], wants: &[Want], remote: &[(String, Vec<Remote>)], log: Log) -> Result<(), String> {
    let mut ready = Vec::new();
    for want in wants {
        if !want.title.starts_with("hf-config-") || !observed.iter().any(|o| o.name == want.node && o.error.is_empty()) {
            continue;
        }
        let keys = remote.iter().find(|(r, _)| *r == want.repo).map(|(_, k)| k.as_slice()).unwrap_or(&[]);
        if keys.iter().any(|r| r.key == want.key && r.read_only == want.read_only) {
            ready.push(want.node.clone());
        }
    }
    if !ready.is_empty() {
        log("▶ 切换配置仓库使用专用 key");
        collect(fleet, &ready, &|line: &str| log(&format!("  {line}")), true)?;
    }
    Ok(())
}

/// 接入、提权、取消控制端后调用，失败只给出提示。`intended` 是本次操作要让节点成为（或不再是）控制端，没有改变时为 None。
pub fn sync_quietly(names: &[String], intended: Option<bool>, log: Log) -> bool {
    log("▶ 同步 GitHub Deploy Key");
    let ok = match sync(&|line: &str| log(&format!("  {line}")), Some(names), true, false, intended) {
        Ok(ok) => ok,
        Err(e) => {
            log(&format!("  ✘ {e}"));
            false
        }
    };
    if !ok {
        log(&format!("⚠ GitHub Deploy Key 未能同步，稍后在控制端执行：hb fleet github-keys {} --apply", names.join(" ")));
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_only(roles: &str, reported: Option<bool>, intended: Option<bool>) -> bool {
        let text = format!("[fleet]\nconfig_source = \"https://github.com/example/fleet.git\"\n[nodes.box]\nuser = \"alice\"\nroles = [{roles}]\n");
        let fleet = config::parse_fleet(config::parse_text(&text).unwrap(), false).unwrap();
        let seen = Observed { name: "box".into(), config_key: "ssh-ed25519 AAAA1".into(), source_key: "ssh-ed25519 AAAA2".into(), controller: reported, ..Default::default() };
        let (wants, _) = wanted(&fleet, &[seen], intended);
        wants.iter().find(|w| w.title == "hf-config-box").expect("应有配置仓库的 key").read_only
    }

    /// 普通节点自报是控制端时，不能得到配置仓库的写权限。
    #[test]
    fn self_report_cannot_grant_write() {
        assert!(read_only("\"workstation\"", Some(true), None));
        assert!(read_only("\"workstation\"", Some(true), Some(false)));
        assert!(!read_only("\"controller\"", Some(true), None));
        assert!(read_only("\"controller\"", Some(false), None));
        // 提权与取消控制端的流程中，声明稍后才更新。
        assert!(!read_only("\"workstation\"", Some(true), Some(true)));
        assert!(read_only("\"controller\"", Some(true), Some(false)));
    }
}
