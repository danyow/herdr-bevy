//! Herdr 会话的启停、删除、挂载同步与打开。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{self, Fleet};
use crate::sshconfig::Selection;
use crate::tomlkit as tk;
use crate::{apply, config_cmd, devcall, fleetgit, hc, mountjobs, paths, pyjson, pyos, roles, routes, sessions, util, work};

pub fn check_session_name(name: &str) -> Result<(), String> {
    if name != "default" && !sessions::is_named_session(name) {
        return Err(format!("无效的 Herdr 会话名：{}", pyos::py_repr(&json!(name))));
    }
    Ok(())
}

pub fn client_dir(session: &str) -> Result<PathBuf, String> {
    check_session_name(session)?;
    Ok(paths::state_dir().join("herdr-clients").join(session))
}

fn herdr_exe() -> String {
    apply::herdr_bin().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "herdr".into())
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// HB_STATE_DIR 取解析后的绝对路径（Path.resolve）。
fn resolved_state() -> String {
    fs::canonicalize(paths::state_dir()).unwrap_or_else(|_| crate::doctor::resolve(&paths::state_dir())).to_string_lossy().into_owned()
}

/// 以某个窗口的客户端状态（base）执行 `herdr machine …`。
pub fn machine(args: &[&str], base: Option<&Path>) -> Result<String, String> {
    let mut argv = vec![herdr_exe(), "machine".into()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let mut extra = vec![("HB_STATE_DIR", resolved_state())];
    if let Some(b) = base {
        extra.push(("XDG_STATE_HOME", b.to_string_lossy().into_owned()));
    }
    let timeout = if args.first() == Some(&"add") { 180 } else { 20 };
    let out = hc::run_env(&argv, Duration::from_secs(timeout), None, "HERDR_", &extra).ok_or("Herdr 命令超时或未安装")?;
    if !out.status.success() {
        let text = if out.stderr.is_empty() { lossy(&out.stdout) } else { lossy(&out.stderr) };
        let tail = devcall::tail(text.trim(), 200);
        return Err(if tail.is_empty() { format!("Herdr 退出码 {}", roles::exit_code(&out.status)) } else { tail });
    }
    Ok(lossy(&out.stdout))
}

pub struct Profile {
    pub id: String,
    pub label: String,
    pub target: String,
    pub session: String,
    pub enabled: bool,
}

fn where_of(base: Option<&Path>) -> String {
    base.map(|b| b.to_string_lossy().into_owned()).unwrap_or_else(|| "普通客户端".into())
}

pub fn machine_profiles(base: Option<&Path>) -> Result<Vec<Profile>, String> {
    let fail = |e: String| format!("读取 {} 的 Herdr 入口失败：{e}", where_of(base));
    let text = machine(&["list", "--json"], base).map_err(fail)?;
    let mut data: Value = serde_json::from_str(&text).map_err(|e| fail(pyjson::loads_error(&text, &e)))?;
    if let Some(map) = data.as_object() {
        data = map.get("machines").cloned().unwrap_or(Value::Null);
    }
    let invalid = || fail("入口列表格式无效".into());
    let items = data.as_array().ok_or_else(invalid)?;
    let mut out = Vec::new();
    for p in items {
        let p = p.as_object().ok_or_else(invalid)?;
        let enabled = p.get("enabled").and_then(Value::as_bool).ok_or_else(invalid)?;
        let field = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
        let (Some(id), Some(label), Some(target), Some(session)) = (field("id"), field("label"), field("target"), field("session")) else {
            return Err(invalid());
        };
        out.push(Profile { id, label, target, session, enabled });
    }
    Ok(out)
}

fn disable_default_profiles(profiles: &[Profile], base: Option<&Path>) -> (bool, Vec<String>) {
    let mut notes = Vec::new();
    let mut success = true;
    for p in profiles.iter().filter(|p| p.session == "default" && p.enabled) {
        let entry = format!("{} 的 {}（{}）", where_of(base), p.label, p.id);
        match machine(&["disable", &p.id], base) {
            Ok(_) => notes.push(format!("已停用 {entry}")),
            Err(e) => {
                success = false;
                notes.push(format!("停用失败 {entry}：{e}"));
            }
        }
    }
    (success, notes)
}

/// sync 的错误：Os 是系统错误（打开会话时另有说法），其余为 Runtime。
pub enum SyncError {
    Os(String),
    Runtime(String),
}

impl SyncError {
    pub fn text(&self) -> &str {
        match self {
            SyncError::Os(t) | SyncError::Runtime(t) => t,
        }
    }
}

/// 挂载线路对应的 ssh 入口名。
pub fn route_host(node: &str, selection: Option<&Selection>) -> String {
    let token = selection.map(Selection::token).unwrap_or_default();
    if token.is_empty() { format!("{node}.hf") } else { format!("{node}--{token}.hf") }
}

/// 让该窗口客户端状态中的远程会话入口与配置一致。desired 缺省时按 wanted 计算。
pub fn sync(session: &str, desired: Option<Vec<(String, String, String)>>, fleet: &Fleet) -> Result<(bool, Vec<String>), SyncError> {
    let routes = sessions::mount_routes(session, fleet);
    let base = client_dir(session).map_err(SyncError::Runtime)?;
    let lock_path = base.join("sync.lock");
    let _lock = util::lock_exclusive(&lock_path, false).map_err(|e| SyncError::Os(util::os_error(&e, Some(&lock_path))))?;
    let profiles = machine_profiles(Some(&base)).map_err(SyncError::Runtime)?;
    let (safe, mut notes) = disable_default_profiles(&profiles, Some(&base));
    if !safe {
        return Err(SyncError::Runtime(notes.join("\n")));
    }
    let desired = desired.unwrap_or_else(|| sessions::wanted(session, fleet, &config::load_node().name));
    // 入口按 (ssh 目标, 远端会话) 识别；侧栏标签用别名显示，别名变化时原地改名。
    let mut want: Vec<((String, String), String)> = Vec::new();
    for (label, node, remote) in &desired {
        if node.is_empty() || *label != format!("{node}/{remote}") || !sessions::is_named_session(remote) {
            continue;
        }
        let selection = routes.iter().find(|(l, _)| l == label).map(|(_, s)| s);
        let key = (route_host(node, selection), remote.clone());
        let shown = sessions::mount_label(fleet, node, remote);
        match want.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = shown,
            None => want.push((key, shown)),
        }
    }
    if !routes.is_empty() {
        // 别名入口写在 ~/.ssh/hf_config 中，必须先于 Herdr 连接生成。
        let policy = crate::ssh_access::runtime().ok().flatten();
        if let Err(e) = crate::sshconfig::install(fleet, policy.as_ref(), &routes::hf_bin()) {
            notes.push(format!("生成挂载线路的 ssh 入口失败：{e}"));
        }
    }
    let mut success = true;
    let mut change = |notes: &mut Vec<String>, action: &str, label: &str, args: &[&str]| match machine(args, Some(&base)) {
        Ok(_) => notes.push(format!("{action} {label}")),
        Err(e) => {
            success = false;
            notes.push(format!("{action}失败 {label}：{e}"));
        }
    };
    let mut kept: Vec<(String, String)> = Vec::new();
    for p in profiles.iter().filter(|p| p.session != "default") {
        let key = (p.target.clone(), p.session.clone());
        match want.iter().find(|(k, _)| *k == key).filter(|_| !kept.contains(&key)) {
            Some((_, shown)) => {
                kept.push(key);
                if p.label != *shown {
                    change(&mut notes, "改名", &format!("{} → {shown}", p.label), &["rename", &p.id, "--label", shown]);
                }
            }
            None => change(&mut notes, "移除", &p.label, &["remove", &p.id]),
        }
    }
    for ((target, remote), shown) in &want {
        if !kept.iter().any(|(t, r)| t == target && r == remote) {
            change(&mut notes, "添加", shown, &["add", target, "--label", shown, "--remote-session", remote]);
        }
    }
    Ok((success, notes))
}

fn running(session: &str) -> Result<bool, String> {
    Ok(sessions::herdr_sessions()?.iter().any(|s| s.name == session && s.running))
}

/// 用正常环境启动该会话的 Herdr 服务（已运行则跳过）。
pub fn ensure_server(session: &str) -> Result<(), String> {
    if running(session)? {
        return Ok(());
    }
    let mut command = Command::new(herdr_exe());
    command.arg("server").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("HERDR_") || k == "HC_SCOPE" || k == "HC_TERMINAL_ID" {
            command.env_remove(&key);
        }
    }
    command.env("HERDR_SESSION", session);
    detach(&mut command);
    command.spawn().map_err(|e| util::os_error(&e, Some(Path::new(&herdr_exe()))))?;
    for _ in 0..50 {
        if running(session)? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    util::log("WARNING", &format!("Herdr 会话 {session} 的服务没有按时启动"));
    Ok(())
}

/// 让子进程脱离当前会话（setsid），终端关闭后继续运行。
pub fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

const REMOTE_START_SCRIPT: &str = r#"
h=$(hf_find herdr) || exit 3
[ -n "$h" ] || exit 3
{REQUIRE}sess=$1
"$hf_bin" internal herdr-start "$h" "$sess"
"#;

fn key_of(node: &str, name: &str) -> String {
    if node.is_empty() { name.to_string() } else { format!("{node}/{name}") }
}

/// 在本机或远端节点创建并启动会话（已运行时幂等）。
pub fn create_or_start(node: &str, name: &str) -> Result<(bool, String), String> {
    check_session_name(name)?;
    let key = key_of(node, name);
    if node.is_empty() {
        if apply::herdr_bin().is_none() {
            return Ok((false, "本机没有安装 Herdr".into()));
        }
        ensure_server(name)?;
        return Ok(if running(name)? { (true, format!("已启动 {key}")) } else { (false, format!("启动 {key} 超时")) });
    }
    let fleet = config::load_fleet()?;
    let Some(machine) = fleet.node(node).map(|n| n.hc().to_string()) else {
        return Ok((false, format!("舰队中没有节点 {node}")));
    };
    let script = format!("{}set -- {}\n{}", roles::FIND, work::shell_quote(name), REMOTE_START_SCRIPT.replace("{REQUIRE}", &crate::internal::require(&["herdr-start"], false)));
    // 设备上没有可用的 hb 时从发布仓库安装后重试一次。
    let (rc, out) = crate::internal::retry_with_hf(&machine, &script, 45, |s, t| roles::sh(&fleet, &machine, s, t));
    Ok(match rc {
        0 => (true, format!("已启动 {key}")),
        3 => (false, format!("节点 {node} 未安装 Herdr")),
        _ => (false, format!("启动 {key} 失败：{}", devcall::tail(out.trim(), 200))),
    })
}

/// stop 或 delete。
fn run_session_action(node: &str, name: &str, action: &str) -> Result<(bool, String), String> {
    let key = key_of(node, name);
    let (ok, out) = if !node.is_empty() {
        let fleet = config::load_fleet()?;
        let Some(machine) = fleet.node(node).map(|n| n.hc().to_string()) else {
            return Ok((false, format!("舰队中没有节点 {node}")));
        };
        let script = format!("{}h=$(hf_find herdr); \"$h\" session {action} {}", roles::FIND, work::shell_quote(name));
        let (rc, out) = roles::sh(&fleet, &machine, &script, 40);
        (rc == 0, out)
    } else {
        let argv = vec![herdr_exe(), "session".into(), action.into(), name.into()];
        match hc::run_env(&argv, Duration::from_secs(40), None, "HERDR_", &[]) {
            Some(o) => (o.status.success(), if o.stdout.is_empty() { lossy(&o.stderr) } else { lossy(&o.stdout) }),
            None => (false, "超时".into()),
        }
    };
    let verb = if action == "stop" { "停止" } else { "删除" };
    Ok(if ok { (true, format!("已{verb} {key}")) } else { (false, format!("{verb} {key} 失败：{}", devcall::tail(out.trim(), 200))) })
}

pub fn stop(node: &str, name: &str) -> Result<(bool, String), String> {
    run_session_action(node, name, "stop")
}

pub fn restart(node: &str, name: &str, was_running: bool) -> Result<(bool, String), String> {
    if was_running {
        let (ok, msg) = stop(node, name)?;
        if !ok {
            return Ok((false, msg));
        }
    }
    let (ok, msg) = create_or_start(node, name)?;
    Ok(if ok { (true, format!("已重启 {}", key_of(node, name))) } else { (false, msg) })
}

pub fn delete_session(node: &str, name: &str, was_running: bool, cleanup_refs: bool) -> Result<(bool, String), String> {
    let key = key_of(node, name);
    if name == "default" {
        return Ok((false, format!("不能删除默认会话 {key}")));
    }
    if was_running {
        let (ok, msg) = stop(node, name)?;
        if !ok {
            return Ok((false, msg));
        }
    }
    let (ok, mut msg) = run_session_action(node, name, "delete")?;
    if !ok {
        return Ok((false, msg));
    }
    if cleanup_refs {
        let notes = cleanup_session_refs(node, name).unwrap_or_else(|e| vec![format!("清理配置引用失败：{e}")]);
        if !notes.is_empty() {
            msg = format!("{msg}（{}）", notes.join("；"));
        }
    }
    Ok((true, msg))
}

/// 在 tomlkit 文档上清理引用；返回 (是否改动, 受影响的窗口)。
fn tk_cleanup(doc: &mut tk::Document, node: &str, name: &str, full_key: &str, me: &str) -> Result<tk::Res<(bool, Vec<String>)>, String> {
    // 本机是否拥有同名窗口：只在删除本机会话、配置里有同名窗口时才需要读取。
    let root = doc.root_view();
    let mut owns: Option<bool> = None;
    if node.is_empty() {
        let has = match doc.get(&root, "sessions") {
            Ok(Some(t)) => doc.is_dict(&t) && doc.contains(&t, name),
            Ok(None) => false,
            Err(e) => return Ok(Err(e)),
        };
        if has {
            owns = Some(sessions::owns_window(name, &config::load_fleet()?, me, true));
        }
    }
    Ok((|| -> tk::Res<(bool, Vec<String>)> {
        let mut root = root.clone();
        let mut changed = false;
        let mut affected = Vec::new();
        if let Some(mut aliases) = doc.get(&root, "session_aliases")?.filter(|v| doc.is_dict(v)) {
            if doc.contains(&aliases, full_key) {
                doc.del(&mut aliases, full_key)?;
                if doc.is_empty(&aliases) {
                    doc.del(&mut root, "session_aliases")?;
                }
                changed = true;
            }
        }
        // 数组按原有元素（保留各自的写法）重建：[m for m in machines if m != full_key]。
        let without = |doc: &tk::Document, list: &tk::View, drop: &str| -> Option<tk::PyVal> {
            let items: Vec<&tk::Item> = doc.elements(list).iter().filter_map(|e| doc.item(e)).collect();
            if !doc.is_list(list) || !items.iter().any(|v| v.as_str() == Some(drop)) {
                return None;
            }
            Some(tk::PyVal::List(items.into_iter().filter(|v| v.as_str() != Some(drop)).map(|v| tk::PyVal::Item(v.clone())).collect()))
        };
        if !node.is_empty() {
            if let Some(sessions_tbl) = doc.get(&root, "sessions")?.filter(|v| doc.is_dict(v)) {
                for win in doc.keys(&sessions_tbl) {
                    let Some(mut cfg) = doc.get(&sessions_tbl, &win)?.filter(|v| doc.is_dict(v)) else { continue };
                    let new = match doc.get(&cfg, "machines")? {
                        Some(m) => without(doc, &m, full_key),
                        None => None,
                    };
                    if let Some(new) = new {
                        doc.set(&mut cfg, "machines", new)?;
                        affected.push(win.clone());
                        changed = true;
                    }
                }
            }
            let node_tbl = match doc.get(&root, "nodes")? {
                Some(nodes) if doc.is_dict(&nodes) => doc.get(&nodes, node)?,
                _ => None,
            };
            if let Some(mut node_tbl) = node_tbl.filter(|v| doc.is_dict(v)) {
                let new = match doc.get(&node_tbl, "herdr_sessions")? {
                    Some(m) => without(doc, &m, name),
                    None => None,
                };
                if let Some(new) = new {
                    doc.set(&mut node_tbl, "herdr_sessions", new)?;
                    changed = true;
                }
            }
        } else if owns == Some(true) {
            let mut sessions_tbl = doc.get(&root, "sessions")?.unwrap();
            doc.del(&mut sessions_tbl, name)?;
            changed = true;
        }
        Ok((changed, affected))
    })())
}

/// 读出 fleet.toml 的 tomlkit 文档；写法超出 tomlkit.rs 的改写范围时报错。
fn tk_load() -> Result<tk::Document, String> {
    match config_cmd::read_fleet_text() {
        Ok(text) => tk::Document::parse(&text).map_err(|e| config_cmd::toml_unsupported(&e.0)),
        Err(_) => Ok(tk::Document::empty()),
    }
}

/// 清理引用前的试做：tomlkit.rs 不支持这份文档的改写时返回报错，
/// 调用方在删除会话之前报错退出。其他错误留给正式清理时报告。
pub fn cleanup_check(node: &str, name: &str) -> Result<(), String> {
    let me = config::load_node().name;
    let owner = if node.is_empty() { me.clone() } else { node.to_string() };
    let mut doc = tk_load()?;
    match tk_cleanup(&mut doc, node, name, &format!("{owner}/{name}"), &me) {
        Ok(Err(e)) => Err(config_cmd::toml_unsupported(&e.0)),
        _ => Ok(()),
    }
}

/// 清理已删除会话在 fleet.toml 中的挂载、别名引用及本机客户端状态。
pub fn cleanup_session_refs(node: &str, name: &str) -> Result<Vec<String>, String> {
    let me = config::load_node().name;
    let owner = if node.is_empty() { me.clone() } else { node.to_string() };
    let full_key = format!("{owner}/{name}");
    let mut notes = Vec::new();
    let affected: Vec<String>;
    {
        let _lock = fleetgit::config_lock()?;
        let mut doc = tk_load()?;
        let (changed, windows) = tk_cleanup(&mut doc, node, name, &full_key, &me)?.map_err(|e| config_cmd::toml_unsupported(&e.0))?;
        affected = windows;
        if changed {
            config_cmd::save_doc(&doc.dumps())?;
            if fleetgit::is_repo() {
                commit(&format!("清理已删除会话 {full_key} 的引用"))?;
            }
            notes.push(format!("已清理 fleet.toml 中 {full_key} 的引用"));
        }
    }
    if !node.is_empty() && !affected.is_empty() && apply::herdr_bin().is_some() {
        for win in affected {
            let result = config::load_fleet().map_err(SyncError::Runtime).and_then(|f| sync(&win, None, &f));
            match result {
                Ok(_) => notes.push(format!("已同步移除本机窗口 {win} 的失效挂载")),
                Err(e) => notes.push(format!("同步本机窗口 {win} 失败：{}", e.text())),
            }
        }
    } else if node.is_empty() {
        let base = paths::state_dir().join("herdr-clients").join(name);
        if base.exists() {
            match fs::remove_dir_all(&base) {
                Ok(()) => notes.push(format!("已清理本机窗口 {name} 的客户端状态")),
                Err(e) => notes.push(format!("清理客户端状态失败：{}", util::os_error(&e, Some(&base)))),
            }
        }
        let file = mountjobs::state_path();
        if file.exists() {
            if let Some(mut data) = fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
                let present = data.as_object().and_then(|d| d.get("sessions")).and_then(Value::as_object).is_some_and(|s| s.contains_key(name));
                if present {
                    data["sessions"].as_object_mut().unwrap().shift_remove(name);
                    let _ = util::atomic_write(&file, pyjson::dumps(&data).as_bytes(), 0o600);
                }
            }
        }
    }
    Ok(notes)
}

/// fleet.toml 没有变化时不提交。
pub fn commit(message: &str) -> Result<bool, String> {
    if fleetgit::git(&["diff", "--quiet", "HEAD", "--", "fleet.toml"], false, 60)?.code == 0 {
        return Ok(false);
    }
    let me = config::load_node().name;
    fleetgit::git(&["-c", &format!("user.name=hb@{me}"), "-c", "user.email=hb@localhost", "commit", "-q", "-m", message, "--", "fleet.toml"], true, 60)?;
    Ok(true)
}

/// 保存挂载（后台同步）并确保本机窗口的服务在运行。
pub fn mount_to_window(window: &str, targets: &[String], append: bool, ensure_local: bool) -> Result<String, String> {
    check_session_name(window)?;
    mountjobs::save(window, targets, append, None)?;
    if ensure_local && apply::herdr_bin().is_some() {
        ensure_server(window)?;
    }
    Ok(format!("已挂载 {} 到本机窗口 {window}", targets.join("、")))
}

// ---- 打开本机窗口 ----

fn hf_word() -> String {
    // PATH 上有 hb 时写 hb，否则写入口的完整路径。
    if hc::which("hb").is_some() { "hb".into() } else { routes::hf_bin() }
}

fn window_argv(window: &str) -> Vec<String> {
    vec![hf_word(), "herdr".into(), window.into()]
}

const SPACE_NAME: &str = "Herdr 会话";

fn local_space(app: &str) -> Option<String> {
    let out = hc::run(&[app.into(), "ls".into()], Duration::from_secs(10), None);
    let spaces = match out.filter(|o| o.status.success()) {
        Some(o) => match serde_json::from_slice::<Value>(&o.stdout) {
            Ok(v) => v.get("spaces").cloned().unwrap_or(json!([])),
            Err(_) => return None,
        },
        None => json!([]),
    };
    spaces
        .as_array()?
        .iter()
        .find(|sp| !sp.get("machine").is_some_and(config::truthy) && sp.get("name").and_then(Value::as_str) == Some(SPACE_NAME))
        .map(|sp| sp.get("id").map(pyos::py_str).unwrap_or_default())
}

/// 在 herdr-app 新标签中打开；没有 herdr-app 时返回要执行的命令。
fn enter(window: &str) -> String {
    let argv = window_argv(window);
    if let Some(app) = hc::find_tool("herdr-app").map(|p| p.to_string_lossy().into_owned()) {
        let name = format!("⎈ {window}");
        let encoded = pyjson::dumps_ascii_sorted(&json!(argv));
        let cmd: Vec<String> = match local_space(&app) {
            Some(space) => vec![app.clone(), "do".into(), "tab.new".into(), "--space".into(), space, "--name".into(), name, "--argv".into(), encoded],
            None => vec![
                app.clone(), "do".into(), "space.new".into(), "--name".into(), SPACE_NAME.into(), "--machine".into(), String::new(), "--tab".into(), name,
                "--argv".into(), encoded,
            ],
        };
        if let Some(o) = hc::run(&cmd, Duration::from_secs(15), None) {
            if o.status.success() && !lossy(&o.stdout).contains("\"error\"") {
                return format!("已在 herdr-app（本机 space “{SPACE_NAME}”）新标签中打开 {window}");
            }
        }
    }
    format!("在终端中执行：{}", devcall::shlex_join(&argv))
}

const TERMINALS: [(&str, &[&str]); 8] = [
    ("ghostty", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("konsole", &["-e"]),
    ("xterm", &["-e"]),
    ("x-terminal-emulator", &["-e"]),
];

fn open_in_terminal(window: &str) -> String {
    let argv = window_argv(window);
    if cfg!(target_os = "macos") {
        let script = format!("tell application \"Terminal\" to do script {}", pyjson::dumps_ascii_sorted(&json!(devcall::shlex_join(&argv))));
        let r = hc::run(&["osascript".into(), "-e".into(), script, "-e".into(), "tell application \"Terminal\" to activate".into()], Duration::from_secs(15), None);
        return if r.is_some_and(|o| o.status.success()) { format!("已在“终端”新窗口中打开 {window}") } else { "打开“终端”失败".into() };
    }
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL") {
        if !term.is_empty() && which_like(&term) {
            candidates.push((term, vec!["-e".into()]));
        }
    }
    for (t, pre) in TERMINALS {
        if hc::which(t).is_some() {
            candidates.push((t.to_string(), pre.iter().map(|s| s.to_string()).collect()));
        }
    }
    let Some((term, pre)) = candidates.into_iter().next() else {
        return format!("没有找到终端程序；请复制命令：{}", devcall::shlex_join(&argv));
    };
    let mut command = Command::new(&term);
    command.args(&pre).args(&argv).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("HERDR_") || k.starts_with("HC_") {
            command.env_remove(&key);
        }
    }
    detach(&mut command);
    let _ = command.spawn();
    format!("已用 {term} 新开窗口打开 {window}")
}

/// 命令是否存在：带斜杠时直接检查该路径。
fn which_like(name: &str) -> bool {
    if name.contains('/') { crate::util::is_executable(Path::new(name)) } else { hc::which(name).is_some() }
}

pub fn open_window(window: &str, mode: &str) {
    match mode {
        "terminal" => println!("{}", open_in_terminal(window)),
        "app" => println!("{}", enter(window)),
        _ => {}
    }
}

/// `hb herdr <会话>`：同步挂载后以会话专属的客户端状态连接；成功时不返回。
pub fn open_session(session: &str) -> Result<i32, String> {
    let Some(exe) = apply::herdr_bin() else {
        println!("本机没有安装 Herdr");
        return Ok(1);
    };
    let fleet = config::load_fleet()?;
    let notes = match sync(session, None, &fleet) {
        Ok((_, notes)) => notes,
        Err(SyncError::Os(e)) => return Err(format!("无法同步 {session} 的挂载：{e}")),
        Err(SyncError::Runtime(e)) => return Err(e),
    };
    for note in notes {
        println!("{note}");
    }
    ensure_server(session)?;
    let base = client_dir(session)?;
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(&exe);
    command.arg0(exe.as_os_str()).args(["session", "attach", session]);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("HERDR_") {
            command.env_remove(&key);
        }
    }
    command.env("HB_STATE_DIR", resolved_state()).env("XDG_STATE_HOME", &base);
    let err = command.exec();
    Err(util::os_error(&err, Some(&exe)))
}
