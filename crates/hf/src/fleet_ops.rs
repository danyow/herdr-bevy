//! 改动远端节点或配置仓库的舰队操作。
//!
//! 本机已接收 SSH 授权策略时，trust 要签名并投递策略，由调用方在任何副作用之前判断。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::config::{self, Fleet};
use crate::role_catalog::py_str;
use crate::{apply, config_cmd, fleet_sync, fleetgit, hc, paths, provision, roles, util};

pub type Log<'a> = &'a dyn Fn(&str);

const KEY_RE: &str = r"^(ssh-(ed25519|rsa)|ecdsa-sha2-\S+) [A-Za-z0-9+/=]+";

/// 远程执行：确保有密钥并输出公钥。
const ENSURE_KEY: &str = concat!(
    "mkdir -p \"$HOME/.ssh\" && chmod 700 \"$HOME/.ssh\"; ",
    "k=\"$HOME/.ssh/id_ed25519\"; ",
    "[ -f \"$k\" ] || ssh-keygen -q -t ed25519 -N \"\" -C \"hb@$(hostname)\" -f \"$k\" </dev/null; ",
    "[ -f \"$k.pub\" ] || ssh-keygen -y -f \"$k\" > \"$k.pub\"; ",
    "cat \"$k.pub\""
);

pub(crate) const BEGIN: &str = "# >>> herdr-fleet 控制端公钥（由 hf 管理，请勿手改）>>>";
pub(crate) const END: &str = "# <<< herdr-fleet <<<";

fn key_ok(key: &str) -> bool {
    regex::Regex::new(KEY_RE).unwrap().is_match(key)
}

/// defer_signed 为真时的说明（命令行据此在任何副作用之前以 `hb: 说明` 退出 1）。
pub fn signed_problem() -> String {
    match crate::ssh_access::runtime() {
        Err(e) => format!("读取 SSH 授权策略失败：{e}"),
        _ => crate::ssh_ops::LEDGER_UNUSUAL.to_string(),
    }
}

/// 有 SSH 授权策略时要签名投递的操作能否完成：读不出已接收的策略，或回执日志结构异常（ssh_ops::may_defer）
/// 时返回真，调用方在任何副作用之前报错（signed_problem）。
pub fn defer_signed() -> bool {
    match crate::ssh_access::runtime() {
        Err(_) => true,
        Ok(None) => false,
        Ok(Some(_)) => crate::ssh_ops::may_defer(),
    }
}

/// 取最后一行；没有时为空。
fn last_line(text: &str) -> String {
    roles::splitlines(text).last().map(|s| s.to_string()).unwrap_or_default()
}

fn local_pubkey() -> String {
    match hc::run(&["sh".into(), "-c".into(), ENSURE_KEY.into()], Duration::from_secs(30), None) {
        Some(r) if r.status.success() => last_line(String::from_utf8_lossy(&r.stdout).trim()),
        _ => String::new(),
    }
}

/// 应写入互信区块的控制端公钥
fn wanted_keys(fleet: &Fleet, me: &str) -> Vec<String> {
    let mut keys: Vec<String> = fleet
        .nodes
        .iter()
        .filter_map(|node| {
            let key = node.raw.get("ssh_key").filter(|k| config::truthy(k)).map(py_str).unwrap_or_default();
            let key = key.trim();
            (node.name != me && key_ok(key)).then(|| {
                let parts: Vec<&str> = key.split_whitespace().collect();
                format!("{} {} hf:{}", parts[0], parts[1], node.name)
            })
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// 由公钥列表生成整个互信区块
fn render_block(keys: &[String]) -> String {
    if keys.is_empty() {
        return String::new();
    }
    format!("{BEGIN}\n{}\n{END}\n", keys.join("\n"))
}

/// 为配置了 host_authorized_keys 的容器节点，经宿主机写入控制端公钥。
fn sync_host_authorized(fleet: &Fleet, log: Log) -> Result<bool, String> {
    let local = config::load_node().name;
    let mut ok = true;
    for node in &fleet.nodes {
        let path = node.raw.get("host_authorized_keys").filter(|v| config::truthy(v));
        let parent = node.raw.get("parent").filter(|v| config::truthy(v));
        let (Some(path), Some(parent)) = (path, parent) else { continue };
        let parent = py_str(parent);
        let Some(host) = fleet.node(&parent) else { continue };
        let block = render_block(&wanted_keys(fleet, &node.name));
        let path = py_str(path);
        let machine = if parent == local { "" } else { host.hc() };
        // 宿主机上没有可用的 hb 时从发布仓库安装后重试一次。
        let command = crate::internal::command("merge-block", &[path.clone()], machine.is_empty());
        let (rc, out) = crate::internal::retry_with_hf(&parent, &command, 60, |s, t| {
            provision::sh_input(machine, s, if s == command { Some(&block) } else { None }, t).unwrap_or_else(|e| (255, e))
        });
        let shown = if out.trim().is_empty() { rc.to_string() } else { out.trim().to_string() };
        log(&format!("{}（经 {parent} 写入 {path}）：{shown}", node.name));
        ok = ok && rc == 0;
    }
    Ok(ok)
}

/// 本机没有 SSH 授权策略时：登记或撤回控制端公钥、发布，再让各控制端补全 hc 机器网格。
///
/// 能不能授权只看舰队配置的声明：节点说自己是控制端不算数，否则任何一台被攻破的机器都能把公钥发到整支舰队。
/// `intended` 是正在提权的 hc 机器：操作者刚刚指名了它，角色声明稍后才写入。
pub fn trust(intended: Option<&str>, log: Log) -> Result<bool, String> {
    let fleet = config::load_fleet()?;
    if crate::ssh_access::runtime()?.is_some() {
        return trust_policy(&fleet, log);
    }
    let me = config::load_node();
    // 节点名 → hc 机器名（本机为空）；同名时后者覆盖前者的取值但保留位置。
    let mut controllers: Vec<(String, String)> = Vec::new();
    let put = |name: String, machine: String, list: &mut Vec<(String, String)>| match list.iter_mut().find(|(n, _)| *n == name) {
        Some(entry) => entry.1 = machine,
        None => list.push((name, machine)),
    };
    if me.controller {
        put(me.name.clone(), String::new(), &mut controllers);
    }
    let hc_known = provision::machines();
    let mut unknown: Vec<String> = Vec::new();
    for machine in hc_known.iter().skip(1).cloned() {
        let name = fleet.node_by_hc(&machine).map(|n| n.name.clone()).unwrap_or_else(|| machine.clone());
        let declared = crate::github_keys::declared_controller(&fleet, &name) || intended == Some(machine.as_str());
        let inv = provision::inventory(&machine)?;
        if !inv.ok {
            unknown.push(name);
        } else if inv.controller() && declared {
            put(name, machine, &mut controllers);
        } else if inv.controller() {
            log(&format!("⚠ {name} 自报是控制端，但舰队没有这样声明，不授权；确实是控制端时先用 hb role add 声明"));
        }
    }
    let names: Vec<&str> = controllers.iter().map(|(n, _)| n.as_str()).collect();
    log(&format!("控制端：{}", if names.is_empty() { "无".to_string() } else { names.join(", ") }));
    let mut changed = false;
    for node in &fleet.nodes {
        if let Some((_, machine)) = controllers.iter().find(|(n, _)| *n == node.name) {
            let key = if machine.is_empty() {
                local_pubkey()
            } else {
                let (rc, out) = provision::sh(machine, ENSURE_KEY, 60)?;
                if rc == 0 { last_line(&out) } else { String::new() }
            };
            if !key_ok(&key) {
                log(&format!("✘ 读取 {} 的公钥失败：{}", node.name, key.chars().take(120).collect::<String>()));
                continue;
            }
            if node.raw.get("ssh_key") != Some(&Value::String(key.clone())) {
                config_cmd::set_value(&format!("nodes.{}.ssh_key", node.name), Some(&key))?;
                changed = true;
                log(&format!("登记 {} 的公钥", node.name));
            }
        } else if node.raw.get("ssh_key").is_some_and(config::truthy) {
            // 只是暂时连不上的控制端保留公钥。没有登记到 hc 的机器也问不到，同样保留。
            let asked = node.name == me.name || (hc_known.iter().any(|m| m == node.hc()) && !unknown.contains(&node.name));
            if !asked && crate::github_keys::declared_controller(&fleet, &node.name) {
                log(&format!("⚠ {} 连不上，保留它的公钥", node.name));
                continue;
            }
            config_cmd::set_value(&format!("nodes.{}.ssh_key", node.name), None)?;
            changed = true;
            log(&format!("撤回 {} 的公钥（已不是控制端）", node.name));
        }
    }
    if changed {
        for note in config_cmd::publish("更新控制端公钥") {
            log(&format!("  {note}"));
        }
    } else {
        log("公钥已是最新");
    }
    sync_host_authorized(&config::load_fleet()?, log)?;
    for (name, machine) in &controllers {
        log(&format!("{name}：补全 hc 机器网格"));
        let lines: Vec<String> = if !machine.is_empty() {
            let (_, out) = provision::sh(machine, &format!("{} fleet sync", provision::CLI), 300)?;
            let lines: Vec<String> = roles::splitlines(&out).iter().map(|s| s.to_string()).collect();
            if lines.is_empty() { vec!["（无需添加）".into()] } else { lines }
        } else {
            let lines = fleet_sync::sync_machines(true)?;
            if lines.is_empty() { vec!["（无需添加）".into()] } else { lines }
        };
        for line in lines {
            // 某台机器暂时连不上不算整体失败（之后可再执行 hb fleet trust 重试），只标出警告。
            let bad = line.contains("失败") || line.contains("无法");
            log(&format!("  {}{line}", if bad { "⚠ " } else { "" }));
        }
    }
    let mut ok = true;
    for (name, _) in &controllers {
        let fleet = config::load_fleet()?;
        let key = fleet.node(name).and_then(|n| n.raw.get("ssh_key")).filter(|k| config::truthy(k)).map(py_str).unwrap_or_default();
        if !key_ok(&key) {
            ok = false;
        }
    }
    Ok(ok)
}

/// 本机已接收 SSH 授权策略时：运维端签名并投递当前策略；其他节点按共享仓库应用策略，
/// 再补全 hc 机器网格。调用方须先用 ssh_ops::may_defer 确认回执日志正常。
fn trust_policy(fleet: &Fleet, log: Log) -> Result<bool, String> {
    use crate::ssh_ops;
    if ssh_ops::operator() {
        let strip = |e: String| e.strip_prefix(ssh_ops::TRACEBACK).map(str::to_string).unwrap_or(e);
        let result = ssh_ops::apply(false, "").map_err(strip)?.ok_or_else(|| "SSH 回执日志结构异常".to_string())?;
        for line in &result.lines {
            log(line);
        }
        return Ok(result.ok);
    }
    let (_, notes) = crate::ssh_manage::apply_from_repo(fleet);
    let synced = fleet_sync::sync_machines(true)?;
    for line in notes.iter().chain(&synced) {
        log(line);
    }
    Ok(!notes.iter().any(|l| l.starts_with('⚠')))
}

/// 控制端集合变化后更新互信。
pub(crate) fn step_trust(intended: Option<&str>, log: Log) -> Result<bool, String> {
    log("▶ 更新控制端之间的 ssh 互信");
    let ok = trust(intended, &|line: &str| log(&format!("  {line}")))?;
    log(&format!("{} 更新控制端之间的 ssh 互信", if ok { "✔" } else { "✘" }));
    Ok(ok)
}

/// 同步节点在 GitHub 上的 Deploy Key；失败只提示。`intended` 见 github_keys::sync_quietly。
pub(crate) fn step_github_keys(machine: &str, intended: Option<bool>, log: Log) -> Result<(), String> {
    let name = if machine.is_empty() {
        config::load_node().name
    } else {
        config::load_fleet()?.node_by_hc(machine).map(|n| n.name.clone()).unwrap_or_else(|| machine.to_string())
    };
    crate::github_keys::sync_quietly(&[name], intended, log);
    Ok(())
}

/// 把指定机器设为控制端或取消控制端。
pub fn promote_remote(machine: &str, promote: bool, log: Log) -> Result<bool, String> {
    if promote && crate::temp_control::local_is_temporary(&config::load_fleet()?) {
        return Err(crate::temp_control::TEMPORARY.into());
    }
    let ok = if promote {
        provision::step("提权为控制端", machine, &format!("{} promote", provision::CLI), 600, None)?
    } else {
        provision::step("取消控制端", machine, &format!("{} demote", provision::CLI), 120, None)?
    };
    let ok = ok && step_trust(promote.then_some(machine), log)?;
    if ok {
        step_github_keys(machine, Some(promote), log)?;
    }
    Ok(ok)
}

// ---- 分发 ----

/// fleet 中除本机外、hc 已连接且未维护的节点（返回 hc 名）。
fn online_nodes(fleet: &Fleet) -> Vec<String> {
    let me = config::load_node().name;
    let Ok(rows) = crate::ssh_manage::hc_machines() else { return vec![] };
    let connected: Vec<String> =
        rows.iter().filter(|m| m.get("state").and_then(Value::as_str) == Some("connected")).filter_map(|m| m.get("name").map(py_str)).collect();
    fleet
        .nodes
        .iter()
        .filter(|n| n.name != me && connected.iter().any(|c| c == n.hc()) && !n.raw.get("maintenance").is_some_and(config::truthy))
        .map(|n| n.hc().to_string())
        .collect()
}

fn snapshot_git(repo: &std::path::Path, args: &[&str]) -> Result<(), String> {
    let mut command = std::process::Command::new("git");
    command.args(args).current_dir(repo);
    let output = command.stdin(std::process::Stdio::null()).output().ok();
    match output {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => {
            let err = String::from_utf8_lossy(&o.stderr).into_owned();
            let text = if err.is_empty() { String::from_utf8_lossy(&o.stdout).into_owned() } else { err };
            Err(format!("打包配置快照失败：{}", text.trim()))
        }
        None => Err("打包配置快照失败：超时".into()),
    }
}

/// 固定提交的 git bundle，base64 编码。
pub fn make_bundle(version: &str, reference: &str) -> Result<String, String> {
    use base64::Engine;
    let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let path = tmp.0.join("fleet.bundle");
    let path_text = path.to_string_lossy().into_owned();
    if version.is_empty() {
        fleetgit::git(&["bundle", "create", &path_text, "--all"], true, 60)?;
    } else {
        let repo = tmp.0.join("snapshot");
        std::fs::create_dir(&repo).map_err(|e| util::os_error(&e, Some(&repo)))?;
        let format = format!("--object-format={}", if version.len() == 64 { "sha256" } else { "sha1" });
        snapshot_git(&repo, &["init", "-q", "--bare", &format])?;
        let objects = fleetgit::git(&["rev-parse", "--path-format=absolute", "--git-path", "objects"], true, 60)?.stdout.trim().to_string();
        let alternates = repo.join("objects/info/alternates");
        std::fs::write(&alternates, format!("{objects}\n")).map_err(|e| util::os_error(&e, Some(&alternates)))?;
        snapshot_git(&repo, &["update-ref", reference, version])?;
        snapshot_git(&repo, &["symbolic-ref", "HEAD", reference])?;
        snapshot_git(&repo, &["bundle", "create", &path_text, "HEAD", reference])?;
    }
    let data = std::fs::read(&path).map_err(|e| util::os_error(&e, Some(&path)))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(data))
}

/// Ok 为说明，Err 为失败原因。
pub fn send_version(machine: &str, bundle: &str, version: &str) -> Result<String, String> {
    const MISSING: &str = "未接入（没有 hb），跳过";
    const MARKER: &str = "HB_APPLIED ";
    let stamp = "\"${HB_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/hb}/applied.json\"";
    let remote = provision::CLI;
    let q = crate::work::shell_quote;
    let script = format!(
        "if [ ! -x {remote} ]; then echo {0}; exit 0; fi; HB_RECEIVE_HEAD={1} {remote} config receive; rc=$?; \
         if [ -r {stamp} ]; then printf \"\\n{MARKER}\"; cat {stamp}; printf \"\\n\"; fi; exit \"$rc\"",
        q(MISSING),
        q(version)
    );
    let r = hc_exec_input(machine, &script, 120, Some(bundle))?;
    let stdout = String::from_utf8_lossy(&r.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&r.stderr).into_owned();
    let mut lines: Vec<String> = roles::splitlines(stdout.trim()).iter().map(|s| s.to_string()).collect();
    let mut actual = String::new();
    if lines.last().is_some_and(|l| l.starts_with(MARKER)) {
        let line = lines.pop().unwrap();
        if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&line[MARKER.len()..]) {
            actual = data.get("head").map(py_str).unwrap_or_default();
        }
    }
    let mut parts = lines.clone();
    parts.push(stderr.trim().to_string());
    let reason = parts.join("\n").trim().to_string();
    if roles::exit_code(&r.status) == 0 {
        if actual == version && !reason.contains("与本机配置冲突") {
            return Ok(format!("已应用 {}", &version[..8.min(version.len())]));
        }
        if lines == [MISSING] {
            return Ok(MISSING.into());
        }
    }
    Err(format!("{}应用回读 {}，预期 {version}", if reason.is_empty() { String::new() } else { format!("{reason}\n") }, if actual.is_empty() { "缺失" } else { &actual }))
}

/// 经 hc 在机器上执行命令（可带标准输入）；Err 为 HcError 的说明。
pub fn hc_exec_input(machine: &str, command: &str, timeout: u64, input: Option<&str>) -> Result<std::process::Output, String> {
    let hc_bin = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let mut argv: Vec<String> =
        vec![hc_bin.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(), timeout.min(600).to_string()];
    if input.is_some() {
        argv.push("-i".into());
    }
    argv.extend(["sh".into(), "-c".into(), command.into()]);
    hc::run(&argv, Duration::from_secs(timeout + 15), input).ok_or_else(|| format!("hc exec --on {machine} 超时"))
}

/// 把当前配置提交直接分发到在线节点。
pub fn distribute() -> Result<Vec<String>, String> {
    if !fleetgit::is_repo() {
        return Ok(vec![]);
    }
    let (version, reference) = {
        let _lock = fleetgit::config_lock()?;
        (fleetgit::head(), fleetgit::branch_ref())
    };
    let text = fleetgit::git(&["show", &format!("{version}:fleet.toml")], true, 60)?.stdout;
    let snapshot = config::parse_fleet(config::parse_text(&text)?, false)?;
    let targets = online_nodes(&snapshot);
    if targets.is_empty() {
        return Ok(vec!["没有在线节点需要分发".into()]);
    }
    let bundle = make_bundle(&version, &reference)?;
    let results: Vec<Result<String, String>> = std::thread::scope(|scope| {
        let mut out = Vec::new();
        for chunk in targets.chunks(8) {
            let handles: Vec<_> = chunk.iter().map(|m| { let (bundle, version) = (&bundle, &version); scope.spawn(move || send_version(m, bundle, version).map(|n| format!("{m}：{n}")).map_err(|e| format!("{m}：失败 {e}"))) }).collect();
            for h in handles {
                out.push(h.join().unwrap_or_else(|_| Err("线程失败".into())));
            }
        }
        out
    });
    Ok(results.into_iter().map(|r| r.unwrap_or_else(|e| e)).collect())
}

// ---- 装有 Herdr 时取消控制端 ----

const KEYS: [(&str, &str, &str); 4] = [
    ("prefix+f", "herdr.bevy.open", "舰队看板（hb）"),
    ("prefix+shift+f", "herdr.bevy.machines", "本会话的远程机器（hb）"),
    ("prefix+t", "herdr.bevy.work", "工作台：工作树与会话（hb）"),
    ("prefix+shift+c", "herdr.bevy.reclaim", "一键回收工作树（hb）"),
];

/// 只删除 hb 自己的快捷键条目。
fn remove_keybindings() -> Vec<String> {
    let path = apply::herdr_config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() {
        if let Err(e) = config::parse_text(&text) {
            return vec![format!("Herdr 配置无法解析，未修改快捷键：{e}")];
        }
    }
    let mut notes = Vec::new();
    let mut new = text.clone();
    for (key, command, desc) in KEYS {
        let block = format!("[[keys.command]]\nkey = \"{key}\"\ntype = \"plugin_action\"\ncommand = \"{command}\"\ndescription = \"{desc}\"\n");
        if new.contains(&block) {
            new = new.replace(&format!("\n{block}"), "").replace(&block, "");
            notes.push(format!("已移除快捷键 {key}"));
        }
    }
    if new != text && apply::write(&path, &new, apply::mode_of(&path, 0o644)).is_ok() {
        apply::reload_config();
    }
    notes
}

/// 当前用户正在运行的 hb 守护进程（Linux 读 /proc，其他系统用 ps）。
pub fn daemon_pids() -> Vec<i32> {
    daemon_pids_of("hb")
}

/// 同上，按程序名找；接管与交还时用来找 hf 的守护进程。
/// 只算家目录与本进程相同的：同一用户的工作区容器、测试沙盒里也可能有一个，不能误停。
pub fn daemon_pids_of(program: &str) -> Vec<i32> {
    let me = std::process::id() as i32;
    let uid = unsafe { libc::getuid() };
    let mut found = Vec::new();
    if !std::path::Path::new("/proc/self").exists() {
        let Some(r) = hc::run(&["ps".into(), "-axww".into(), "-o".into(), "pid=,uid=,args=".into()], Duration::from_secs(10), None) else { return found };
        if !r.status.success() {
            return found;
        }
        for line in String::from_utf8_lossy(&r.stdout).lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 3 {
                continue;
            }
            let (Ok(pid), Ok(owner)) = (parts[0].parse::<i32>(), parts[1].parse::<u32>()) else { continue };
            // ps 看不到别的进程的 HOME，按程序所在的位置判断。
            // 经解释器启动时第一个词不是程序，家目录也可能含空格，所以在整行里找。
            let own = program == "hb" || line.contains(&format!(" {}/", paths::home().display()));
            if own && owner == uid && pid != me && line.trim_end().ends_with(&format!("/{program} daemon")) {
                found.push(pid);
            }
        }
        return found;
    }
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir("/proc") else { return found };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i32>() else { continue };
        if !name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.uid() != uid || pid == me {
            continue;
        }
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else { continue };
        let args: Vec<String> = String::from_utf8_lossy(&raw).split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect();
        if args.len() >= 2 && args[args.len() - 1] == "daemon" && std::path::Path::new(&args[args.len() - 2]).file_name().is_some_and(|n| n == program) && same_home(&entry.path()) {
            found.push(pid);
        }
    }
    found
}

/// /proc/<pid> 的环境变量里 HOME 是否与本进程相同；读不到时按不同处理。
fn same_home(proc: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let home = paths::home();
    std::fs::read(proc.join("environ")).is_ok_and(|raw| raw.split(|b| *b == 0).any(|v| v.strip_prefix(b"HOME=") == Some(home.as_os_str().as_bytes())))
}

/// 脱离当前会话和 hc 作用域启动守护进程；重复启动由 daemon.lock 拦截。
pub fn spawn_daemon() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let binary: PathBuf = hc::which("hb").unwrap_or_else(|| paths::home().join(".local/bin/hb"));
    let dir = paths::state_dir();
    std::fs::create_dir_all(&dir).map_err(|e| util::os_error(&e, Some(&dir)))?;
    let out = dir.join("daemon.out");
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&out).map_err(|e| util::os_error(&e, Some(&out)))?;
    let err = file.try_clone().map_err(|e| util::os_error(&e, None))?;
    let mut command = std::process::Command::new(&binary);
    command.arg("daemon").stdin(std::process::Stdio::null()).stdout(file).stderr(err).env_remove("HC_SCOPE").env_remove("HC_TERMINAL_ID");
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map(|_| ()).map_err(|e| util::os_error(&e, Some(&binary)))
}

/// 装了 Herdr 且窗格已经进入 hc。
fn bridge_wanted() -> bool {
    if apply::herdr_bin().is_none() {
        return false;
    }
    let script = apply::pane_shell_script().to_string_lossy().into_owned();
    std::fs::read_to_string(apply::herdr_config_path()).is_ok_and(|text| text.contains(&script))
}

/// 非控制端不安装系统服务，由 hb 自己拉起仅桥接的守护进程。
pub fn ensure_bridge() -> Result<String, String> {
    if !bridge_wanted() {
        return Ok("本机不是控制端，也没有进入 hc 的 Herdr 窗格".into());
    }
    if daemon_pids().is_empty() {
        spawn_daemon()?;
        return Ok("已启动桥接守护进程".into());
    }
    Ok("桥接守护进程已在运行".into())
}

/// 取消控制端时，装有 Herdr 的机器要做的部分（节点已改为被控端、服务已卸载之后）。
pub fn demote_herdr(notes: &mut Vec<String>) -> Result<(), String> {
    notes.extend(remove_keybindings());
    let r = crate::doctor::plugin_command(&["unlink", "herdr.bevy"], 30);
    if r.is_some_and(|r| r.status.success()) {
        notes.push("已移除 Herdr 插件".into());
    }
    // 窗格仍留在 hc 中，改由仅桥接的守护进程上报 agent 状态。
    notes.extend(apply::ensure_pane_shell(&crate::routes::hf_bin()));
    // ensure_service：本机已不是控制端，拉起仅桥接的守护进程。
    notes.push(ensure_bridge()?);
    Ok(())
}

// ---- join --repo（本机尚无配置仓库）----

/// 加入舰队时克隆配置仓库；克隆失败时从备份恢复。
pub fn clone_repo(repo: &str, notes: &mut Vec<String>) -> Result<(), String> {
    let dir = fleetgit::fleet_dir();
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| util::os_error(&e, Some(parent)))?;
    }
    let argv: Vec<String> = vec!["git".into(), "clone".into(), "-q".into(), repo.into(), dir.to_string_lossy().into_owned()];
    let r = hc::run(&argv, Duration::from_secs(120), None);
    if !r.is_some_and(|r| r.status.success()) {
        notes.push(format!("克隆 {repo} 失败，尝试从备份恢复"));
        notes.extend(crate::backup::restore(None, None)?);
    }
    Ok(())
}

// ---- 主机密钥核对 ----

/// 经节点当前所选的路连接一次，取得主机公钥（无需登录成功）。返回（公钥列表，指纹说明）。
fn fetch_host_keys(node_name: &str, log: Log) -> Result<(Vec<String>, Vec<String>), String> {
    let fleet = config::load_fleet()?;
    let node = fleet.node(node_name).ok_or_else(|| format!("舰队中没有节点 {node_name}"))?;
    // 选路按本机已接收的策略筛除被拒绝的入口（未纳管的节点报“尚未登记 SSH 授权”）。
    let policy = crate::ssh_access::runtime()?;
    let route = crate::routes::pick(&fleet, node, &crate::routes::State::load(), policy.as_ref())?;
    if !matches!(route.kind.as_str(), "ssh" | "tailscale") {
        // 容器等经宿主机的节点没有独立的 sshd 主机密钥需要核对
        return Err(format!("{node_name} 当前连接方式是 {}，没有可核对的主机密钥", route.kind));
    }
    let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let kh = tmp.0.join("known_hosts");
    // 不带 host_keys 约束；PreferredAuthentications=none 只做密钥交换，不尝试登录
    let mut argv = crate::routes::ssh_base(&route, None, None, None, "", None)?;
    let extra: Vec<String> = vec![
        "-o".into(), format!("UserKnownHostsFile={}", kh.display()), "-o".into(), format!("HostKeyAlias={node_name}"),
        "-o".into(), "PreferredAuthentications=none".into(), "-o".into(), "GlobalKnownHostsFile=/dev/null".into(),
    ];
    argv.splice(1..1, extra);
    argv.push("true".into());
    log(&format!("经 {}（{}）读取主机密钥…", route.name, route.describe()));
    let _ = hc::run(&argv, Duration::from_secs(40), None);
    let text = std::fs::read_to_string(&kh).unwrap_or_default();
    if text.trim().is_empty() {
        return Err("没有取到主机密钥（连不上？）".into());
    }
    let keys: Vec<String> = roles::splitlines(&text)
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split_whitespace().skip(1).take(2).collect::<Vec<_>>().join(" "))
        .collect();
    let r = hc::run(&["ssh-keygen".into(), "-lf".into(), kh.to_string_lossy().into_owned()], Duration::from_secs(10), None);
    let listing = r.map(|r| String::from_utf8_lossy(&r.stdout).into_owned()).unwrap_or_default();
    let fps: Vec<String> = roles::splitlines(&listing)
        .iter()
        .filter_map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            (parts.len() >= 4).then(|| format!("{} {}", parts[1], parts[3]))
        })
        .collect();
    Ok((keys, fps))
}

/// 没有 SSH 授权策略时：写入 nodes.<名>.host_keys 并发布。
fn trust_host_keys(node_name: &str, keys: &[String], log: Log) -> Result<(), String> {
    // 本机已接收 SSH 授权策略且这台机器已纳管：主机公钥要签名登记。
    if let Some(policy) = crate::ssh_access::runtime()? {
        if policy.device(node_name).is_some() {
            if policy.level(node_name) != 0 {
                return Err("请在看板 SSH 页使用可信恢复登记隔离机器的新主机公钥".into());
            }
            let strip = |e: String| e.strip_prefix(crate::ssh_ops::TRACEBACK).map(str::to_string).unwrap_or(e);
            let result = crate::ssh_ops::enroll(node_name, "", "", "", 0, Some(keys.to_vec()), "/run/keys/authorized_keys")
                .map_err(strip)?
                .ok_or_else(|| "SSH 回执日志结构异常".to_string())?;
            for line in &result.lines {
                log(&format!("  {line}"));
            }
        }
    }
    let mut sorted = keys.to_vec();
    sorted.sort();
    sorted.dedup();
    let list: Vec<Value> = sorted.into_iter().map(Value::String).collect();
    config_cmd::set_value(&format!("nodes.{node_name}.host_keys"), Some(&crate::pyjson::dumps(&Value::Array(list))))?;
    for note in config_cmd::publish(&format!("更新 {node_name} 的主机密钥")) {
        log(&format!("  {note}"));
    }
    Ok(())
}

/// hb fleet hostkey <节点>：显示指纹，用户输入 yes 后登记。返回退出码。
pub fn hostkey(node: &str, log: Log) -> Result<i32, String> {
    use std::io::{BufRead, Write};
    let (keys, fps) = fetch_host_keys(node, log)?;
    println!("{node} 的主机密钥指纹（请对照服务商控制台或 `ssh-keygen -lf /etc/ssh/ssh_host_*.pub` 核对）：");
    for fp in &fps {
        println!("  {fp}");
    }
    print!("指纹一致吗？输入 yes 确认：");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).map_err(|e| util::os_error(&e, None))? == 0 {
        return Err("EOF when reading a line".into());
    }
    if line.trim().to_lowercase() != "yes" {
        println!("已取消");
        return Ok(1);
    }
    trust_host_keys(node, &keys, log)?;
    Ok(0)
}
