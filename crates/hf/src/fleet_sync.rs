//! 与 tailscale / hc machine / Herdr 远程机器对账，以及控制端常驻服务。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::config::{self, Fleet};
use crate::role_catalog::py_str;
use crate::{apply, doctor, hc, paths, provision, pyjson, routes, ssh_access, ssh_manage, util};

fn run(argv: &[String], timeout: u64) -> Option<std::process::Output> {
    hc::run(argv, Duration::from_secs(timeout), None)
}

fn out_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 取标准错误，空时取标准输出（去掉首尾空白）。
fn detail(o: &std::process::Output) -> String {
    let err = out_text(&o.stderr);
    if err.is_empty() { out_text(&o.stdout).trim().to_string() } else { err.trim().to_string() }
}

pub struct Peer {
    pub online: bool,
    pub dns: String,
    pub ips: Vec<Value>,
}

/// tailscale status 中的其他设备，以 MagicDNS 名（或小写主机名）为键。
pub fn tailscale_peers() -> Vec<(String, Peer)> {
    let Some(r) = run(&["tailscale".into(), "status".into(), "--json".into()], 10).filter(|r| r.status.success()) else { return vec![] };
    let data: Value = serde_json::from_slice(&r.stdout).unwrap_or(Value::Null);
    let mut out: Vec<(String, Peer)> = Vec::new();
    for p in data.get("Peer").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        let dns_name = p.get("DNSName").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
        let first = dns_name.split('.').next().unwrap_or("").to_string();
        let name = if first.is_empty() { p.get("HostName").map(py_str).unwrap_or_default().to_lowercase() } else { first };
        let ips = p.get("TailscaleIPs").filter(|v| config::truthy(v)).and_then(Value::as_array).cloned().unwrap_or_default();
        let peer = Peer { online: p.get("Online").is_some_and(config::truthy), dns: dns_name.trim_end_matches('.').to_string(), ips };
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = peer,
            None => out.push((name, peer)),
        }
    }
    out
}

fn peer<'a>(peers: &'a [(String, Peer)], name: &str) -> Option<&'a Peer> {
    peers.iter().find(|(n, _)| n == name).map(|(_, p)| p)
}

/// 先用 ssh 试连一次：首次连接自动记录主机指纹，并确认免密登录可用。
fn ssh_check(target: &str) -> Result<(), String> {
    let argv: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10", target, "true"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let Some(r) = run(&argv, 25) else { return Err("ssh 超时".into()) };
    if r.status.success() {
        return Ok(());
    }
    let err = out_text(&r.stderr);
    let last = err.trim().lines().last().unwrap_or("").to_string();
    if last.contains("Permission denied") {
        return Err(format!("ssh {target} 需要免密登录：把本机公钥加入对方 authorized_keys，或两边开启 Tailscale SSH（tailscale up --ssh）"));
    }
    Err(last)
}

/// 本机 hc core 的名字。
pub fn local_hc_name() -> String {
    match hc::call(&["server", "status"], Duration::from_secs(20)) {
        Ok(status) => status.get("core").and_then(|c| c.get("name")).filter(|v| config::truthy(v)).map(py_str).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// 命令能否真正执行：绝对路径须存在、可执行，脚本的 shebang 解释器也须存在。
fn runnable(path: &str) -> bool {
    if !path.starts_with('/') {
        return hc::which(path).is_some();
    }
    let target = Path::new(path);
    if !target.is_file() || !crate::util::is_executable(target) {
        return false;
    }
    let Ok(bytes) = fs::read(target) else { return false };
    let end = bytes.iter().position(|b| *b == b'\n').map(|i| i + 1).unwrap_or(bytes.len()).min(512);
    let head = &bytes[..end];
    if !head.starts_with(b"#!") {
        return true;
    }
    let words = String::from_utf8_lossy(&head[2..]).into_owned();
    match words.split_whitespace().next() {
        Some(interp) => Path::new(interp).is_file() && crate::util::is_executable(Path::new(interp)),
        None => false,
    }
}

/// 解析 `<hb 路径> via <节点>` 形式的连接命令。
fn hf_via(target: &str) -> Option<(String, String)> {
    let argv = routes::shlex_split(target).ok()?;
    (argv.len() == 3 && Path::new(&argv[0]).file_name().is_some_and(|n| n == "hb") && argv[1] == "via").then(|| (argv[0].clone(), argv[2].clone()))
}

fn maintenance(node: &config::Node) -> bool {
    node.raw.get("maintenance").is_some_and(config::truthy)
}

/// 经 hb via 连接、但已无法工作的 hc 机器：[(机器名, 原因, 是否需要重新添加)]。
fn stale_machines(fleet: &Fleet, machines: &Map<String, Value>) -> Vec<(String, String, bool)> {
    let mut stale = Vec::new();
    for (name, machine) in machines {
        if !machine.get("via").is_some_and(config::truthy) {
            continue;
        }
        let target_text = machine.get("target").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
        let Some((binary, target)) = hf_via(&target_text) else { continue };
        match fleet.node_by_hc(name) {
            None => {
                let owner = fleet.node(&target);
                if fleet.host_by_name(&target).is_none() {
                    stale.push((name.clone(), format!("{target} 已不在舰队中"), false));
                } else if let Some(owner) = owner.filter(|o| o.hc() != name && !maintenance(o)) {
                    let duplicate = machines.contains_key(owner.hc());
                    let why = format!("{target} 的 hc 名应为 {}{}", owner.hc(), if duplicate { "，已有正确登记" } else { "" });
                    stale.push((name.clone(), why, !duplicate));
                }
            }
            Some(node) if maintenance(node) => {}
            Some(node) if target != node.name => stale.push((name.clone(), format!("连接命令指向 {target}，应为 {}", node.name), true)),
            Some(_) => {
                if !runnable(&binary) && runnable(&ssh_manage::stable_hf()) {
                    stale.push((name.clone(), format!("{binary} 无法执行"), true));
                }
            }
        }
    }
    stale
}

/// 把舰队中的其他节点加入本机的 hc machine。Err 是失败说明。
pub fn sync_machines(herdr_machines: bool) -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let local = config::load_node();
    let me = local.name.clone();
    let policy = ssh_access::runtime()?;
    let mut notes = Vec::new();
    if let Some(policy) = &policy {
        notes.extend(ssh_manage::migrate_hc(&fleet, policy).into_iter().map(|issue| format!("⚠ {issue}")));
    }
    let mut machines: Map<String, Value> = match ssh_manage::hc_machines() {
        Ok(rows) => rows.into_iter().filter_map(|m| Some((py_str(m.get("name")?), m))).collect(),
        Err(e) => {
            let mut out = vec![format!("无法读取 hc machine：{e}")];
            if local.controller && herdr_machines {
                out.extend(sync_herdr_machines(None)?);
            }
            return Ok(out);
        }
    };
    let hc_bin = || hc::find_tool("hc").map(|p| p.to_string_lossy().into_owned()).ok_or_else(|| "找不到 hc，请先安装 herdr-core".to_string());
    for (name, why, readd) in stale_machines(&fleet, &machines) {
        match run(&[hc_bin()?, "machine".into(), "rm".into(), name.clone()], 30) {
            Some(r) if r.status.success() => {
                machines.shift_remove(&name);
                notes.push(format!("{name}: 登记已失效（{why}），已移除{}", if readd { "，按当前配置重新添加" } else { "" }));
            }
            r => notes.push(format!("{name}: 登记已失效（{why}），移除失败 {}", r.as_ref().map(detail).unwrap_or_else(|| "超时".into()))),
        }
    }
    let peers = tailscale_peers();
    let own = local_hc_name();
    for node in &fleet.nodes {
        if node.name == me || machines.contains_key(node.hc()) {
            continue;
        }
        if policy.is_some() {
            if let Err(e) = routes::pick(&fleet, node, &routes::State::load(), policy.as_ref()) {
                notes.push(format!("{}: {e}", node.name));
                continue;
            }
        }
        if maintenance(node) {
            notes.push(format!("{}: 维护中，跳过", node.name));
            continue;
        }
        if node.hc() == own {
            notes.push(format!("{}: 名字 {} 与本机 hc core 同名，请在 fleet.toml 中为它设置不同的 hc_name", node.name, node.hc()));
            continue;
        }
        let args: Vec<String> = if routes::has_routing(node) || policy.as_ref().is_some_and(|p| p.devices().contains_key(&node.name)) {
            // 多条连接方式或容器：由 hb via 在每次连接时选路
            let q = crate::work::shell_quote;
            let via = format!("{} via {}", q(&ssh_manage::stable_hf()), q(&node.name));
            vec!["machine".into(), "add".into(), "--via".into(), via, "--name".into(), node.hc().into(), "--install".into()]
        } else if !node.via.is_empty() {
            vec!["machine".into(), "add".into(), "--via".into(), node.via.clone(), "--name".into(), node.hc().into(), "--install".into()]
        } else {
            if peer(&peers, &node.name).is_some_and(|p| !p.online) {
                notes.push(format!("{}: tailscale 离线，稍后再试", node.name));
                continue;
            }
            if let Err(why) = ssh_check(&node.ssh_target()) {
                notes.push(format!("{}: 无法 ssh：{why}", node.name));
                continue;
            }
            vec!["machine".into(), "add".into(), node.ssh_target(), "--name".into(), node.hc().into(), "--install".into()]
        };
        let mut argv = vec![hc_bin()?];
        argv.extend(args);
        let text = match run(&argv, 120) {
            Some(r) if r.status.success() => "已加入 hc".to_string(),
            Some(r) => format!("加入失败 {}", detail(&r)),
            None => "加入失败 超时".to_string(),
        };
        notes.push(format!("{}: {text}", node.name));
    }
    if local.controller && herdr_machines {
        notes.extend(sync_herdr_machines(Some(&peers))?);
    }
    Ok(notes)
}

/// ssh 目标里的主机部分。
fn ssh_host(target: &str) -> String {
    let rest = target.strip_prefix("ssh://").unwrap_or(target);
    let mut host = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest).to_string();
    if let Some(inner) = host.strip_prefix('[') {
        host = inner.split(']').next().unwrap_or("").to_string();
    } else if host.matches(':').count() == 1 {
        host = host.split(':').next().unwrap_or("").to_string();
    }
    host.trim_end_matches('.').to_lowercase()
}

// ---- Herdr 远程机器入口 ----

fn is_named_session(name: &Value) -> bool {
    let Some(name) = name.as_str() else { return false };
    !matches!(name, "." | ".." | "default") && (1..=64).contains(&name.chars().count()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// `herdr machine …`；base 为窗口的客户端状态目录。
fn herdr_machine(args: &[&str], base: Option<&Path>) -> Result<String, String> {
    let exe = apply::herdr_bin().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "herdr".into());
    let mut argv = vec![exe, "machine".into()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let mut extra = vec![("HB_STATE_DIR", doctor::resolve(&paths::state_dir()).to_string_lossy().into_owned())];
    if let Some(base) = base {
        extra.push(("XDG_STATE_HOME", base.to_string_lossy().into_owned()));
    }
    let timeout = if args.first() == Some(&"add") { 180 } else { 20 };
    let r = hc::run_env(&argv, Duration::from_secs(timeout), None, "HERDR_", &extra).ok_or("Herdr 命令超时或未安装")?;
    if !r.status.success() {
        let text = detail(&r);
        let chars: Vec<char> = text.chars().collect();
        let tail: String = chars[chars.len().saturating_sub(200)..].iter().collect();
        return Err(if tail.is_empty() { format!("Herdr 退出码 {}", crate::roles::exit_code(&r.status)) } else { tail });
    }
    Ok(out_text(&r.stdout))
}

fn base_label(base: Option<&Path>) -> String {
    base.map(|b| b.to_string_lossy().into_owned()).unwrap_or_else(|| "普通客户端".into())
}

struct Profile {
    id: String,
    label: String,
    target: String,
    session: String,
    enabled: bool,
}

/// 读取 Herdr 的远程机器入口。
fn machine_profiles(base: Option<&Path>) -> Result<Vec<Profile>, String> {
    let read = || -> Result<Vec<Profile>, String> {
        let text = herdr_machine(&["list", "--json"], base)?;
        let data: Value = serde_json::from_str(&text).map_err(|e| pyjson::loads_error(&text, &e))?;
        let data = match data {
            Value::Object(m) => m.get("machines").cloned().unwrap_or(Value::Null),
            other => other,
        };
        let invalid = || "入口列表格式无效".to_string();
        let items = data.as_array().ok_or_else(invalid)?;
        items
            .iter()
            .map(|p| {
                let p = p.as_object().ok_or_else(invalid)?;
                let enabled = p.get("enabled").and_then(Value::as_bool).ok_or_else(invalid)?;
                let field = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string).ok_or_else(invalid);
                Ok(Profile { id: field("id")?, label: field("label")?, target: field("target")?, session: field("session")?, enabled })
            })
            .collect()
    };
    read().map_err(|e| format!("读取 {} 的 Herdr 入口失败：{e}", base_label(base)))
}

/// 停用远端 default 会话的入口。
fn disable_default_profiles(profiles: &[&Profile], base: Option<&Path>) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    let mut success = true;
    for profile in profiles {
        if profile.session != "default" || !profile.enabled {
            continue;
        }
        let entry = format!("{} 的 {}（{}）", base_label(base), profile.label, profile.id);
        match herdr_machine(&["disable", &profile.id], base) {
            Ok(_) => notes.push(format!("已停用 {entry}")),
            Err(e) => {
                success = false;
                notes.push(format!("停用失败 {entry}：{e}"));
            }
        }
    }
    (success, notes)
}

fn disable_client_defaults() -> Vec<String> {
    let mut notes = Vec::new();
    let root = paths::state_dir().join("herdr-clients");
    let mut bases: Vec<PathBuf> = fs::read_dir(&root).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).collect();
    bases.sort();
    for base in bases.into_iter().filter(|b| b.is_dir()) {
        let result = util::lock_exclusive(&base.join("sync.lock"), false).map_err(|e| util::os_error(&e, None)).and_then(|_lock| {
            let profiles = machine_profiles(Some(&base))?;
            Ok(disable_default_profiles(&profiles.iter().collect::<Vec<_>>(), Some(&base)).1)
        });
        match result {
            Ok(changes) => notes.extend(changes),
            Err(e) => notes.push(e),
        }
    }
    notes
}

fn confirmed_herdr_nodes() -> Option<BTreeSet<String>> {
    let text = fs::read_to_string(paths::state_dir().join("herdr-nodes.json")).ok()?;
    let known: Value = serde_json::from_str(&text).ok()?;
    Some(known.as_array()?.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
}

/// 只登记 nodes.<名>.herdr_sessions 中的命名会话，并停用已有的远端 default 入口。
pub fn sync_herdr_machines(peers: Option<&[(String, Peer)]>) -> Result<Vec<String>, String> {
    if apply::herdr_bin().is_none() {
        return Ok(vec!["本机没有 Herdr，跳过 remote machine".into()]);
    }
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let owned;
    let peers = match peers {
        Some(p) => p,
        None => {
            owned = tailscale_peers();
            &owned
        }
    };
    let mut hosts: BTreeSet<String> = BTreeSet::new();
    for node in &fleet.nodes {
        let mut aliases: Vec<String> = vec![node.name.clone(), format!("{}.hf", node.name), node.host.clone()];
        if let Some(p) = peer(peers, &node.name) {
            aliases.push(p.dns.clone());
            aliases.extend(p.ips.iter().filter(|v| config::truthy(v)).map(py_str));
        }
        aliases.extend(routes::routes_for(&fleet, node).into_iter().filter(|r| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump")).map(|r| r.host));
        hosts.extend(aliases.iter().filter(|a| !a.is_empty()).map(|a| ssh_host(a)));
    }
    let mut notes = Vec::new();
    let _lock = util::lock_exclusive(&paths::state_dir().join("herdr-machines.lock"), false).map_err(|e| util::os_error(&e, None))?;
    let mut labels: Option<BTreeSet<String>> = None;
    match machine_profiles(None) {
        Ok(items) => {
            let ours: Vec<&Profile> = items.iter().filter(|p| hosts.contains(&ssh_host(&p.target))).collect();
            let (ok, changes) = disable_default_profiles(&ours, None);
            notes.extend(changes);
            if ok {
                labels = Some(items.iter().filter(|p| p.session != "default").map(|p| p.label.clone()).collect());
            }
        }
        Err(e) => notes.push(e),
    }
    notes.extend(disable_client_defaults());
    let mut known: BTreeSet<String> = confirmed_herdr_nodes().unwrap_or_default();
    known.retain(|n| fleet.node(n).is_some() && *n != me);
    for node in &fleet.nodes {
        if node.name == me || maintenance(node) {
            continue;
        }
        let inv = provision::inventory(node.hc())?;
        if !inv.ok {
            continue;
        }
        if !inv.has("herdr") {
            known.remove(&node.name);
            continue;
        }
        known.insert(node.name.clone());
        let configured = node.raw.get("herdr_sessions").cloned().unwrap_or(Value::Array(vec![]));
        let (Some(labels), Some(configured)) = (labels.as_mut(), configured.as_array()) else { continue };
        for session in configured {
            let label = format!("{}/{}", node.name, py_str(session));
            if !is_named_session(session) || labels.contains(&label) {
                continue;
            }
            let session = py_str(session);
            match herdr_machine(&["add", &format!("{}.hf", node.name), "--label", &label, "--remote-session", &session], None) {
                Ok(_) => {
                    labels.insert(label.clone());
                    notes.push(format!("Herdr 远程机器 {label} 已添加"));
                }
                Err(e) => notes.push(format!("Herdr 远程机器 {label} 添加失败：{e}")),
            }
        }
    }
    let names = Value::Array(known.into_iter().map(Value::String).collect());
    util::atomic_write(&paths::state_dir().join("herdr-nodes.json"), pyjson::dumps_ascii_sorted(&names).as_bytes(), 0o600)
        .map_err(|e| util::os_error(&e, None))?;
    Ok(notes)
}

// ---- 常驻服务：Linux 用 systemd 用户服务，macOS 用 launchd ----

const SERVICE: &str = "herdr-bevy";

fn launchd_plist() -> PathBuf {
    paths::home().join("Library/LaunchAgents/dev.herdr.bevy.plist")
}

fn ok(r: &Option<std::process::Output>) -> bool {
    r.as_ref().is_some_and(|r| r.status.success())
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

pub fn install_service(hf: &str) -> Result<String, String> {
    let home = paths::home();
    if cfg!(target_os = "macos") {
        let plist = launchd_plist();
        let log_file = paths::state_dir().join("daemon.log");
        let text = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>dev.herdr.bevy</string>
<key>ProgramArguments</key><array><string>{hf}</string><string>daemon</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
<key>EnvironmentVariables</key><dict><key>PATH</key><string>{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string></dict>
<key>StandardErrorPath</key><string>{}</string>
</dict></plist>
"#,
            home.display(),
            log_file.display()
        );
        util::atomic_write(&plist, text.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
        let p = plist.to_string_lossy().into_owned();
        run(&args(&["launchctl", "unload", &p]), 10);
        let r = run(&args(&["launchctl", "load", "-w", &p]), 10);
        return Ok(if ok(&r) { "已安装 launchd 服务" } else { "安装 launchd 服务失败" }.into());
    }
    let unit = home.join(format!(".config/systemd/user/{SERVICE}.service"));
    let text = format!(
        "[Unit]\nDescription=herdr-bevy 控制端守护进程\nAfter=default.target\n\n[Service]\nExecStart={hf} daemon\nRestart=always\nRestartSec=5\n\
         Environment=PATH={}/.local/bin:/usr/local/bin:/usr/bin:/bin\n\n[Install]\nWantedBy=default.target\n",
        home.display()
    );
    util::atomic_write(&unit, text.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
    run(&args(&["systemctl", "--user", "daemon-reload"]), 20);
    let r = run(&args(&["systemctl", "--user", "enable", "--now", &format!("{SERVICE}.service")]), 30);
    run(&args(&["systemctl", "--user", "restart", &format!("{SERVICE}.service")]), 30);
    Ok(match &r {
        Some(o) if o.status.success() => "已安装并启动 systemd 用户服务".into(),
        Some(o) => format!("启动服务失败：{}", out_text(&o.stderr).trim()),
        None => "启动服务失败：超时".into(),
    })
}

pub fn uninstall_service() -> String {
    if cfg!(target_os = "macos") {
        let plist = launchd_plist();
        run(&args(&["launchctl", "unload", "-w", &plist.to_string_lossy()]), 10);
        let _ = fs::remove_file(&plist);
        return "已移除 launchd 服务".into();
    }
    run(&args(&["systemctl", "--user", "disable", "--now", &format!("{SERVICE}.service")]), 30);
    let _ = fs::remove_file(paths::home().join(format!(".config/systemd/user/{SERVICE}.service")));
    run(&args(&["systemctl", "--user", "daemon-reload"]), 20);
    "已移除 systemd 用户服务".into()
}

/// 确保 Herdr 从稳定目录加载当前清单。
pub fn ensure_plugin_registration(force: bool) -> Result<Vec<String>, String> {
    if apply::herdr_bin().is_none() {
        return Ok(vec![]);
    }
    let target = doctor::plugin_root().join(doctor::PLUGIN_MANIFEST);
    let changed = fs::read_to_string(&target).ok().as_deref() != Some(doctor::BUNDLED_MANIFEST);
    if changed {
        util::atomic_write(&target, doctor::BUNDLED_MANIFEST.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
    }
    let root = doctor::resolve(&doctor::plugin_root());
    let info = doctor::plugin_info(doctor::PLUGIN_ID);
    let registered = info.as_ref().and_then(|i| i.get("plugin_root")).cloned();
    let same = match (&info, registered.as_ref().filter(|v| config::truthy(v))) {
        (Some(i), Some(r)) => i.get("enabled").is_some_and(config::truthy) && doctor::resolve(&doctor::expand_user(&py_str(r))) == root,
        _ => false,
    };
    if same && !changed && !force {
        return Ok(vec![]);
    }
    let root_text = root.to_string_lossy().into_owned();
    let result = doctor::plugin_command(&["link", &root_text, "--enabled"], 30);
    if result.as_ref().is_some_and(|r| r.status.success()) {
        if same {
            return Ok(vec![format!("已刷新 Herdr 插件清单 {}", root.join(doctor::PLUGIN_MANIFEST).display())]);
        }
        if info.is_some() {
            let from = registered.as_ref().map(py_str).unwrap_or_else(|| "None".into());
            return Ok(vec![format!("已将 Herdr 插件从 {from} 迁移到稳定目录 {root_text}")]);
        }
        return Ok(vec![format!("已注册 Herdr 插件 {root_text}")]);
    }
    let text = result.as_ref().map(detail).unwrap_or_else(|| "超时".into());
    Ok(vec![format!("注册 Herdr 插件失败：{}", if text.is_empty() { "未知错误" } else { &text })])
}
