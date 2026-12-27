//! 延迟探测的准备与撤销。
//!
//! 远端缺 hb 或延迟协议不符时，在远端从发布仓库下载 hb、校验 SHA256 后执行 hb upgrade（node_install.rs）。
//! 将要核对的设备在任何副作用之前逐台执行同一个只读检查（[`precheck`]），
//! 流程中各设备第一次 ensure_tools 直接使用预检结果。
//! fleet.toml 经 tomlkit.rs 改写，同样先试做一遍（[`keys_check`]），
//! 写法超出它的范围时在任何副作用之前报错。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet, Node};
use crate::latency::{self, PROTOCOL_VERSION, SCHEMA};
use crate::routes::{self, State};
use crate::{connections, fleetgit, jumps, latency_auth, paths, pyjson, ssh_access, util};

const MAX_PREPARE: usize = 4;

// ---- 远程执行 ----

/// 命令行写成带引号的列表，用在说明里。
fn list_repr(argv: &[String]) -> String {
    crate::pyos::py_repr(&json!(argv))
}

/// 经现有管理线路执行一次命令；返回 stdout。
pub(crate) fn remote_run(fleet: &Fleet, name: &str, line: &str, input: Option<&str>, timeout: u64) -> Result<String, String> {
    let policy = ssh_access::runtime()?;
    let argv = routes::remote_argv(fleet, name, line, &State::load(), policy.as_ref(), &mut BTreeSet::new(), &BTreeSet::new())?;
    let mut command = std::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("{name} 管理连接失败：{}", util::os_error(&e, Some(std::path::Path::new(&argv[0])))))?;
    if let Some(text) = input {
        let mut stdin = child.stdin.take().unwrap();
        let data = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&data);
        });
    }
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = match rx.recv_timeout(Duration::from_secs(timeout)) {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("{name} 管理连接失败：{}", util::os_error(&e, None))),
        Err(_) => {
            unsafe {
                libc::kill(id as i32, libc::SIGKILL);
            }
            return Err(format!("{name} 管理连接失败：Command '{}' timed out after {timeout} seconds", list_repr(&argv)));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim().lines().last().map(str::to_string).filter(|_| !stderr.trim().is_empty());
        let detail = detail.unwrap_or_else(|| if stdout.trim().is_empty() { "远程命令失败".into() } else { stdout.trim().to_string() });
        return Err(format!("{name}：{detail}"));
    }
    Ok(stdout)
}

/// 远端的 uv、hb 路径与延迟协议是否一致。
fn remote_tools(fleet: &Fleet, source: &str) -> Result<(String, String, bool), String> {
    let script = format!(
        concat!(
            r#"u="$HOME/.local/bin/uv"; [ -x "$u" ] || u=$(command -v uv 2>/dev/null || true); "#,
            r#"h="$HOME/.local/bin/hb"; [ -x "$h" ] || h=$(command -v hb 2>/dev/null || true); "#,
            r#"c=; if [ -n "$h" ]; then c=$("$h" latency-worker --source {} --check 2>/dev/null | tail -n 1); fi; "#,
            r#"printf "uv=%s\nhf=%s\ncheck=%s\n" "$u" "$h" "$c""#
        ),
        crate::work::shell_quote(source)
    );
    let stdout = remote_run(fleet, source, &script, None, 25)?;
    let mut values: HashMap<String, String> = HashMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            values.insert(k.to_string(), v.to_string());
        }
    }
    let get = |k: &str| values.get(k).cloned().unwrap_or_default();
    let protocol = serde_json::from_str::<Value>(&get("check"))
        .ok()
        .and_then(|v| v.as_object().cloned())
        .is_some_and(|r| latency::py_eq_int(r.get("schema"), SCHEMA) && latency::py_eq_int(r.get("protocol"), PROTOCOL_VERSION));
    Ok((get("uv"), get("hf"), protocol))
}

/// 一次准备流程的工具检查记录：预检结果只用一次，检查通过的设备不再重复检查。
pub(crate) struct Context {
    prechecked: Mutex<HashMap<String, Result<(String, String, bool), String>>>,
    checked: Mutex<HashSet<String>>,
}

impl Context {
    /// 远端缺 hb 或延迟协议不符时，在节点上从发布仓库安装 hb（node_install::install_script），再检查一次。
    fn ensure_tools(&self, fleet: &Fleet, source: &str, emit: Emit) -> Result<(), String> {
        if source == latency::local_device_name(fleet) || self.checked.lock().unwrap().contains(source) {
            return Ok(());
        }
        let found = self.prechecked.lock().unwrap().remove(source);
        let (_, mut hf, mut protocol) = match found {
            Some(result) => result?,
            None => remote_tools(fleet, source)?,
        };
        if hf.is_empty() || !protocol {
            install_remote_hf(fleet, source, emit)?;
            (_, hf, protocol) = remote_tools(fleet, source)?;
        }
        if hf.is_empty() || !protocol {
            return Err(format!("{source} 的 hb 或延迟协议检查未通过"));
        }
        self.checked.lock().unwrap().insert(source.to_string());
        Ok(())
    }
}

/// 在远端安装或升级 hb。
fn install_remote_hf(fleet: &Fleet, source: &str, emit: Emit) -> Result<(), String> {
    emit(format!("{source}：安装 hb（从发布仓库下载，验签并校验 SHA256 后执行 hb upgrade）"));
    let script = format!("{}{}", crate::provision::FIND, crate::node_install::install_script());
    let stdout = remote_run(fleet, source, &script, None, 600)?;
    // 安装脚本最后执行 hb --version（输出“hb 0.1.x”或只有版本号），取最后出现的版本号。
    let is_version = |v: &str| v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    let version = stdout
        .lines()
        .rev()
        .find_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            match words.as_slice() {
                [v] if is_version(v) => Some(v.to_string()),
                _ => None,
            }
        })
        .unwrap_or_default();
    emit(format!("{source}：已安装 hb {version}").trim_end().to_string());
    Ok(())
}

impl Context {
    pub(crate) fn new() -> Context {
        Context { prechecked: Mutex::new(HashMap::new()), checked: Mutex::new(HashSet::new()) }
    }

    /// 在任何副作用之前逐台检查（至多 4 路并行），结果留给流程中第一次 ensure_tools 使用；
    /// 缺 hb 或协议不符的设备由 ensure_tools 在流程中安装 hb。
    pub(crate) fn precheck(&self, fleet: &Fleet, devices: &[String]) {
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..devices.len().min(MAX_PREPARE) {
                scope.spawn(|| loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(name) = devices.get(index) else { return };
                    let result = remote_tools(fleet, name);
                    self.prechecked.lock().unwrap().insert(name.clone(), result);
                });
            }
        });
    }

    /// 预检过且连接成功的设备。
    pub(crate) fn reachable(&self, name: &str) -> bool {
        matches!(self.prechecked.lock().unwrap().get(name), Some(Ok(_)))
    }
}

fn uniq(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// prepare/revoke 实际处理的源设备：规范名去重，只保留已登记设备与本机。
pub(crate) fn selected(fleet: &Fleet, sources: &[String]) -> Vec<String> {
    let local = latency::local_device_name(fleet);
    uniq(sources.iter().map(|s| latency::node_name(fleet, s))).into_iter().filter(|s| fleet.host_by_name(s).is_some() || *s == local).collect()
}

/// 源密钥阶段会做 ensure_tools 的远端设备：非维护中、非本机的源设备。
pub(crate) fn source_tool_devices(fleet: &Fleet, sources: &[String]) -> Vec<String> {
    let local = latency::local_device_name(fleet);
    uniq(sources.iter().filter(|s| **s != local && !fleet.host_by_name(s).is_some_and(latency::maintenance)).cloned())
}

/// 授权阶段会做 ensure_tools 的远端设备：非维护中、非本机的接收端。
pub(crate) fn target_tool_devices(fleet: &Fleet) -> Vec<String> {
    let local = latency::local_device_name(fleet);
    latency::registered_devices(fleet).into_iter().filter(|n| n.name != local && !latency::maintenance(n)).map(|n| n.name.clone()).collect()
}

/// 源密钥阶段可能有设备成功：本机（非维护中）或预检连接成功的远端源设备。没有时不进入授权阶段。
pub(crate) fn sources_viable(fleet: &Fleet, sources: &[String], context: &Context) -> bool {
    let local = latency::local_device_name(fleet);
    sources.iter().any(|s| !fleet.host_by_name(s).is_some_and(latency::maintenance) && (*s == local || context.reachable(s)))
}

// ---- fleet.toml 中的探测公钥 ----

/// 在 tomlkit 文档上保存公开密钥（crate::tomlkit）：
/// 依次在 nodes、ssh_hosts 中找到设备，没有 latency_probe 表时新建，再写入 target_key 与 jump_key。
/// 返回改写后的全文与未登记在两段中的设备；写法超出 tomlkit.rs 的改写范围时报错。
fn tk_save_keys(text: &str, keys: &[(String, (String, String))]) -> Result<(String, Vec<String>), String> {
    use crate::tomlkit::{self as tk, Document, PyVal};
    let unsupported = |e: tk::Unsupported| crate::config_cmd::toml_unsupported(&e.0);
    let mut doc = if text.is_empty() { Document::empty() } else { Document::parse(text).map_err(unsupported)? };
    let mut unsaved = Vec::new();
    for (source, (target, jump)) in keys {
        let saved = (|| -> tk::Res<bool> {
            let root = doc.root_view();
            for section in ["nodes", "ssh_hosts"] {
                let Some(hosts) = doc.get(&root, section)?.filter(|h| doc.is_dict(h)) else { continue };
                if !doc.contains(&hosts, source) {
                    continue;
                }
                let mut host = doc.get(&hosts, source)?.ok_or_else(|| tk::Unsupported("internal".into()))?;
                if !doc.is_dict(&host) {
                    return Err(tk::Unsupported(format!("{section}.{source} 不是表")));
                }
                let mut table = match doc.get(&host, "latency_probe")?.filter(|t| doc.is_dict(t)) {
                    Some(t) => t,
                    None => {
                        doc.set(&mut host, "latency_probe", tk::new_table(None))?;
                        doc.get(&host, "latency_probe")?.ok_or_else(|| tk::Unsupported("internal".into()))?
                    }
                };
                doc.set(&mut table, "target_key", PyVal::Str(target.clone()))?;
                doc.set(&mut table, "jump_key", PyVal::Str(jump.clone()))?;
                return Ok(true);
            }
            Ok(false)
        })()
        .map_err(unsupported)?;
        if !saved {
            unsaved.push(source.clone());
        }
    }
    Ok((doc.dumps(), unsaved))
}

fn fleet_text() -> Result<String, String> {
    match crate::config_cmd::read_fleet_text() {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(util::os_error(&e, Some(&paths::fleet_file()))),
    }
}

/// 所选源设备在 fleet.toml 中的写法都能经 tomlkit.rs 改写（试做一遍，不写文件）；不能时返回报错。
pub(crate) fn keys_check(sources: &[String]) -> Result<(), String> {
    const SAMPLE: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";
    let text = fleet_text()?;
    for value in [SAMPLE, ""] {
        let keys: Vec<(String, (String, String))> = sources.iter().map(|s| (s.clone(), (value.to_string(), value.to_string()))).collect();
        tk_save_keys(&text, &keys)?;
    }
    Ok(())
}

/// keys_check 的布尔形式（角色变更的预检用）。
pub(crate) fn keys_editable(sources: &[String]) -> bool {
    keys_check(sources).is_ok()
}

/// 在配置锁内保存公开字段；未登记的本机写入 latency-local.json。
fn save_public_keys(keys: &[(String, (String, String))]) -> Result<(), String> {
    let _lock = fleetgit::config_lock()?;
    let (text, unsaved) = tk_save_keys(&fleet_text()?, keys)?;
    if !unsaved.is_empty() {
        let fleet = config::load_fleet()?;
        let local = latency::local_device_name(&fleet);
        for (source, (target, jump)) in keys {
            if unsaved.contains(source) && *source == local {
                let data = json!({"target_key": target, "jump_key": jump});
                let path = paths::state_dir().join("latency-local.json");
                util::atomic_write(&path, pyjson::dumps_compact(&data).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
            }
        }
    }
    crate::config_cmd::save_doc(&text)
}

/// 只提交 fleet.toml 并推送、排队通知。
fn publish_public_keys(emit: &(dyn Fn(String) + Sync), message: &str) -> Result<(), String> {
    if !fleetgit::is_repo() {
        emit("本机未接入配置仓库：探测公钥已保存，尚未提交".into());
        return Ok(());
    }
    let (changed, version, reference) = {
        let _lock = fleetgit::config_lock()?;
        fleetgit::git(&["add", "--", "fleet.toml"], true, 60)?;
        let changed = fleetgit::git(&["diff", "--cached", "--quiet", "--", "fleet.toml"], false, 60)?.code == 1;
        if changed {
            let user = format!("user.name=hb@{}", config::load_node().name);
            fleetgit::git(&["-c", &user, "-c", "user.email=hb@localhost", "commit", "-q", "-m", message, "--", "fleet.toml"], true, 60)?;
        }
        (changed, fleetgit::head(), fleetgit::branch_ref())
    };
    if !changed {
        return Ok(());
    }
    if !fleetgit::has_remote() {
        emit("配置仓库没有 remote：探测公钥已在本地提交".into());
        return Ok(());
    }
    let pushed = crate::config_cmd::push_origin_main(&version).and_then(|note| {
        emit(note);
        crate::config_cmd::queue(&version, &reference, message)
    });
    match pushed {
        Ok(notes) => notes.into_iter().for_each(|n| emit(n)),
        Err(e) => emit(format!("探测公钥推送或通知失败，可在稍后重试：{e}")),
    }
    Ok(())
}

// ---- 授权 ----

fn forward_address(host: &str, port: i64) -> String {
    if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// 按合法跳板汇总真实登记的第二跳地址。
fn permits_by_jump(fleet: &Fleet) -> Vec<(String, Vec<String>)> {
    let local = latency::local_device_name(fleet);
    let mut permits: Vec<(String, BTreeSet<String>)> = Vec::new();
    for target in latency::registered_devices(fleet) {
        for source in latency::source_devices(fleet, &local) {
            for jump_name in connections::jump_routes(fleet, target, &source) {
                let Some(jump) = fleet.host_by_name(&jump_name) else { continue };
                if jump.name == source || jump.name == target.name {
                    continue;
                }
                if jump.jump.as_ref().is_some_and(|j| !j.relay_user.is_empty()) {
                    // 高级跳板继续使用 relay_user 的固定 ForceCommand，不发放专用跳板密钥。
                    continue;
                }
                let slot = match permits.iter().position(|(n, _)| *n == jump.name) {
                    Some(i) => i,
                    None => {
                        permits.push((jump.name.clone(), BTreeSet::new()));
                        permits.len() - 1
                    }
                };
                for (_, route) in jumps::egress_routes(fleet, target, jump) {
                    if !route.host.is_empty() {
                        permits[slot].1.insert(forward_address(&route.host, route.port));
                    }
                }
            }
        }
    }
    permits.into_iter().map(|(n, v)| (n, v.into_iter().collect())).collect()
}

/// 单台接收端的最小授权（authorization_request）。
fn authorization_request(fleet: &Fleet, device: &str, permits: &[(String, Vec<String>)]) -> Value {
    let local = latency::local_device_name(fleet);
    let (mut target_keys, mut jump_keys) = (Vec::new(), Vec::new());
    let allowed = permits.iter().find(|(n, _)| n == device).map(|(_, v)| v);
    for source in latency::source_devices(fleet, &local) {
        let Some(probe) = latency::probe_for(fleet, &source, &local) else { continue };
        if !probe.target_key.is_empty() {
            target_keys.push(json!({"source": source, "key": probe.target_key}));
        }
        if let Some(allowed) = allowed.filter(|_| !probe.jump_key.is_empty()) {
            if !allowed.is_empty() && device != source {
                jump_keys.push(json!({"source": source, "key": probe.jump_key, "permits": allowed}));
            }
        }
    }
    json!({"schema": latency_auth::AUTH_SCHEMA, "target_keys": target_keys, "jump_keys": jump_keys})
}

/// 换算成整数（只用于回读的行数）。
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

type Emit<'a> = &'a (dyn Fn(String) + Sync);

/// 并发向接收端写入受管授权区块；返回（成功, 失败及原因），均按配置顺序。
fn apply_authorization(fleet: &Fleet, emit: Emit, context: &Context) -> (Vec<String>, Vec<(String, String)>) {
    let devices = latency::registered_devices(fleet);
    let local = latency::local_device_name(fleet);
    let permits = permits_by_jump(fleet);
    let results: Mutex<HashMap<String, (bool, String)>> = Mutex::new(HashMap::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let one = |node: &Node| -> (bool, String) {
        if latency::maintenance(node) {
            emit(format!("{}：维护中，跳过授权下发", node.display_name()));
            return (false, "维护中".into());
        }
        let request = authorization_request(fleet, &node.name, &permits);
        let has_keys = ["target_keys", "jump_keys"].iter().any(|k| request[k].as_array().is_some_and(|a| !a.is_empty()));
        let expected = if has_keys { latency_auth::block_for(&request).map(|b| b.lines().count()).unwrap_or(0) } else { 0 };
        let outcome = (|| -> Result<String, String> {
            if node.name == local {
                let (_, lines) = latency_auth::reconcile(&request).map_err(|e| e.message())?;
                return Ok(lines.to_string());
            }
            context.ensure_tools(fleet, &node.name, emit)?;
            let line = latency::remote_hf(&["latency-auth", "apply"]);
            let stdout = remote_run(fleet, &node.name, &line, Some(&(pyjson::dumps(&request) + "\n")), 90)?;
            let last = stdout.trim().lines().last().unwrap_or("").to_string();
            let parsed: Value = serde_json::from_str(&last).map_err(|e| pyjson::loads_error(&last, &e))?;
            let lines = parsed.get("lines").cloned();
            let count = match &lines {
                Some(v) => py_int(v).ok_or_else(|| format!("invalid literal for int() with base 10: {}", crate::pyos::py_repr(v)))?,
                None => -1,
            };
            if count != expected as i64 {
                return Err("目标回读的授权行数不一致".into());
            }
            Ok(lines.map(|v| crate::pyos::py_str(&v)).unwrap_or_else(|| "0".into()))
        })();
        match outcome {
            Ok(lines) => {
                emit(format!("{}：延迟探测授权已回读（{lines} 行）", node.display_name()));
                (true, String::new())
            }
            Err(e) => {
                let reason = if e.is_empty() { "授权失败".to_string() } else { e };
                emit(format!("{}：授权失败 · {reason}", node.display_name()));
                (false, reason)
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..devices.len().clamp(1, MAX_PREPARE) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(node) = devices.get(index) else { return };
                let result = one(node);
                results.lock().unwrap().insert(node.name.clone(), result);
            });
        }
    });
    let results = results.into_inner().unwrap();
    let (mut ok, mut failed) = (Vec::new(), Vec::new());
    for node in devices {
        match results.get(&node.name) {
            Some((true, _)) => ok.push(node.name.clone()),
            Some((false, reason)) => failed.push((node.name.clone(), reason.clone())),
            None => {}
        }
    }
    (ok, failed)
}

/// 记录源公钥摘要与接收端协议。
fn record_prepared(fleet: &Fleet, sources: &[String], remove: bool, receivers: &[String]) -> Result<(), String> {
    let mut data = latency::prepared_keys();
    let mut applied = latency::receiver_protocols();
    for name in receivers {
        applied.insert(name.clone(), json!(PROTOCOL_VERSION));
    }
    for source in sources {
        if remove {
            data.shift_remove(source);
            continue;
        }
        if let Some(probe) = fleet.host_by_name(source).and_then(|n| n.latency_probe.as_ref()) {
            if !probe.target_key.is_empty() && !probe.jump_key.is_empty() {
                data.insert(source.clone(), json!({"target_key": probe.target_key, "jump_key": probe.jump_key}));
            }
        }
    }
    let path = paths::state_dir().join("latency-prepared.json");
    let _lock = util::lock_exclusive(&path.with_extension("lock"), false).map_err(|e| util::os_error(&e, None))?;
    let value = json!({"schema": SCHEMA, "sources": Value::Object(data), "receivers": Value::Object(applied)});
    util::atomic_write(&path, pyjson::dumps_compact(&value).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

// ---- 准备与撤销 ----

#[derive(Default)]
pub(crate) struct Outcome {
    pub ok: bool,
    pub lines: Vec<String>,
    pub succeeded_sources: Vec<String>,
    pub failed_sources: Vec<(String, String)>,
    pub succeeded_targets: Vec<String>,
    pub failed_targets: Vec<(String, String)>,
}

impl Outcome {
    /// 至少有源与接收端成功，但存在跳过或失败的设备。
    pub fn partial(&self) -> bool {
        !self.succeeded_sources.is_empty() && !self.succeeded_targets.is_empty() && (!self.failed_sources.is_empty() || !self.failed_targets.is_empty())
    }

    pub fn summary(&self, fleet: &Fleet) -> String {
        let local = latency::local_device_name(fleet);
        let mut parts = vec![
            format!("源设备 {}/{} 就绪", self.succeeded_sources.len(), self.succeeded_sources.len() + self.failed_sources.len()),
            format!("接收端 {}/{} 已授权", self.succeeded_targets.len(), self.succeeded_targets.len() + self.failed_targets.len()),
        ];
        let mut seen: Vec<&str> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for (name, reason) in self.failed_sources.iter().chain(self.failed_targets.iter()) {
            if seen.contains(&name.as_str()) {
                continue;
            }
            seen.push(name);
            skipped.push(format!("{}（{reason}）", latency::display_name(fleet, name, &local)));
        }
        if !skipped.is_empty() {
            parts.push(format!("跳过/失败：{}", skipped.join("、")));
        }
        parts.join(" · ")
    }

    fn pairs(items: &[(String, String)]) -> Value {
        Value::Object(items.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<Map<String, Value>>())
    }

    pub fn to_json(&self, fleet: &Fleet) -> Value {
        json!({
            "ok": self.ok, "partial": self.partial(), "summary": self.summary(fleet),
            "succeeded_sources": self.succeeded_sources, "failed_sources": Self::pairs(&self.failed_sources),
            "succeeded_targets": self.succeeded_targets, "failed_targets": Self::pairs(&self.failed_targets),
            "lines": self.lines,
        })
    }
}

/// 逐条记录并输出进度（emit）。
struct Log<'a> {
    lines: Mutex<Vec<String>>,
    sink: &'a (dyn Fn(&str) + Sync),
}

impl Log<'_> {
    fn emit(&self, line: String) {
        let mut lines = self.lines.lock().unwrap();
        (self.sink)(&line);
        lines.push(line);
    }

    fn take(self) -> Vec<String> {
        self.lines.into_inner().unwrap()
    }
}

/// 并发准备各源设备的专用密钥；返回（成功的公钥, 失败及原因），均按所选顺序。
fn source_public_keys(fleet: &Fleet, ordered: &[String], emit: Emit, context: &Context) -> (Vec<(String, (String, String))>, Vec<(String, String)>) {
    let local = latency::local_device_name(fleet);
    let one = |source: &str| -> Result<(String, String), String> {
        let label = latency::display_name(fleet, source, &local);
        if fleet.host_by_name(source).is_some_and(latency::maintenance) {
            emit(format!("{label}：维护中，跳过源密钥准备"));
            return Err("维护中".into());
        }
        let generated = (|| -> Result<(String, String), String> {
            let (target, jump) = if source == local {
                emit(format!("{label}：生成或复用本机探测密钥"));
                let target = latency_auth::ensure_keypair("target").map_err(|e| e.message())?;
                let jump = latency_auth::ensure_keypair("jump").map_err(|e| e.message())?;
                (target, jump)
            } else {
                context.ensure_tools(fleet, source, emit)?;
                let stdout = remote_run(fleet, source, &latency::remote_hf(&["latency-auth", "source-keys"]), None, 60)?;
                let invalid = || format!("{label} 返回的探测公钥无效");
                let last = stdout.trim().lines().last().ok_or_else(invalid)?.to_string();
                let parsed: Value = serde_json::from_str(&last).map_err(|_| invalid())?;
                let fields = parsed.as_object().filter(|m| m.len() == 2 && m.contains_key("target_key") && m.contains_key("jump_key"));
                let Some(fields) = fields else { return Err(format!("{label} 返回的探测公钥字段不完整")) };
                (latency::py_str(&fields["target_key"]), latency::py_str(&fields["jump_key"]))
            };
            // 本地再次规范化，确保公钥而不是私钥进入共享配置。
            Ok((latency_auth::public_key(&target, true)?, latency_auth::public_key(&jump, true)?))
        })();
        match generated {
            Ok(keys) => {
                emit(format!("{label}：公钥已就绪"));
                Ok(keys)
            }
            Err(e) => {
                let reason = if e.is_empty() { "源密钥准备失败".to_string() } else { e };
                emit(format!("{label}：准备跳过 · {reason}"));
                Err(reason)
            }
        }
    };
    let results: Mutex<HashMap<String, Result<(String, String), String>>> = Mutex::new(HashMap::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..ordered.len().clamp(1, MAX_PREPARE) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(source) = ordered.get(index) else { return };
                let result = one(source);
                results.lock().unwrap().insert(source.clone(), result);
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    let (mut keys, mut failed) = (Vec::new(), Vec::new());
    for source in ordered {
        match results.remove(source) {
            Some(Ok(k)) => keys.push((source.clone(), k)),
            Some(Err(reason)) => failed.push((source.clone(), reason)),
            None => {}
        }
    }
    (keys, failed)
}

/// 执行已确认的准备流程（prepare）。`context` 来自 [`precheck`]。
pub(crate) fn prepare(fleet: &Fleet, sources: &[String], context: &Context, sink: &(dyn Fn(&str) + Sync)) -> Outcome {
    let chosen = selected(fleet, sources);
    if chosen.is_empty() {
        return Outcome { lines: vec!["没有可准备的已登记源设备".into()], ..Default::default() };
    }
    let log = Log { lines: Mutex::new(Vec::new()), sink };
    let emit = |line: String| log.emit(line);
    let (keys, failed_sources) = source_public_keys(fleet, &chosen, &emit, context);
    if keys.is_empty() {
        emit("没有源设备完成密钥准备".into());
        return Outcome { lines: log.take(), failed_sources, ..Default::default() };
    }
    let saved = (|| -> Result<Fleet, String> {
        save_public_keys(&keys)?;
        publish_public_keys(&emit, "配置延迟探测公钥")?;
        emit(format!("已写入 {} 台源设备的探测公钥", keys.len()));
        config::load_fleet()
    })();
    let refreshed = match saved {
        Ok(f) => f,
        Err(e) => {
            let mut lines = log.take();
            lines.push(format!("保存或发布探测公钥失败：{e}"));
            return Outcome { lines, failed_sources, ..Default::default() };
        }
    };
    let (succeeded_targets, failed_targets) = apply_authorization(&refreshed, &emit, context);
    let succeeded_sources: Vec<String> = if succeeded_targets.is_empty() { Vec::new() } else { keys.iter().map(|(s, _)| s.clone()).collect() };
    if !succeeded_sources.is_empty() || !succeeded_targets.is_empty() {
        if let Err(e) = record_prepared(&refreshed, &succeeded_sources, false, &succeeded_targets) {
            eprintln!("hb: {e}");
        }
    }
    let ok = failed_sources.is_empty() && failed_targets.is_empty() && !succeeded_sources.is_empty();
    Outcome { ok, lines: log.take(), succeeded_sources, failed_sources, succeeded_targets, failed_targets }
}

/// 撤销所选源的探测公钥，并从可访问设备重写独立授权区块（revoke）。
pub(crate) fn revoke(fleet: &Fleet, sources: &[String], context: &Context, sink: &(dyn Fn(&str) + Sync)) -> Result<Outcome, String> {
    let chosen = selected(fleet, sources);
    if chosen.is_empty() {
        return Ok(Outcome { lines: vec!["没有可撤销的已登记源设备".into()], ..Default::default() });
    }
    let log = Log { lines: Mutex::new(Vec::new()), sink };
    let emit = |line: String| log.emit(line);
    let cleared: Vec<(String, (String, String))> = chosen.iter().map(|s| (s.clone(), (String::new(), String::new()))).collect();
    let saved = (|| -> Result<Fleet, String> {
        save_public_keys(&cleared)?;
        publish_public_keys(&emit, "撤销延迟探测公钥")?;
        config::load_fleet()
    })();
    let refreshed = match saved {
        Ok(f) => f,
        Err(e) => {
            let mut lines = log.take();
            lines.push(format!("撤销配置失败：{e}"));
            return Ok(Outcome { lines, ..Default::default() });
        }
    };
    let local = latency::local_device_name(fleet);
    for source in &chosen {
        if *source == local {
            // 删除失败时整条命令以 `hb: 说明` 结束。
            if latency_auth::remove_source_keys().map_err(|e| e.message())? {
                emit("本机：已删除专用探测私钥".into());
            }
            continue;
        }
        match remote_run(fleet, source, &latency::remote_hf(&["latency-auth", "source-remove"]), None, 30) {
            Ok(_) => emit(format!("{source}：已删除专用探测私钥")),
            Err(e) => emit(format!("{source}：删除私钥失败 · {e}")),
        }
    }
    let (succeeded_targets, failed_targets) = apply_authorization(&refreshed, &emit, context);
    if let Err(e) = record_prepared(&refreshed, &chosen, true, &[]) {
        eprintln!("hb: {e}");
    }
    Ok(Outcome { ok: failed_targets.is_empty(), lines: log.take(), succeeded_targets, failed_targets, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit_keys(text: &str, _section: &str, name: &str, target: &str, jump: &str) -> String {
        tk_save_keys(text, &[(name.to_string(), (target.to_string(), jump.to_string()))]).unwrap().0
    }

    #[test]
    fn edits_like_tomlkit() {
        let a = "[nodes.a]\nuser = \"x\"\n\n[nodes.b]\nuser = \"y\"\n\n[[nodes.b.routes]]\nname = \"r\"\nhost = \"h\"\n\n[nodes.c]\nuser = \"z\"\n";
        assert_eq!(
            edit_keys(a, "nodes", "b", "T", "J"),
            "[nodes.a]\nuser = \"x\"\n\n[nodes.b]\nuser = \"y\"\n\n[[nodes.b.routes]]\nname = \"r\"\nhost = \"h\"\n\n[nodes.b.latency_probe]\ntarget_key = \"T\"\njump_key = \"J\"\n[nodes.c]\nuser = \"z\"\n"
        );
        assert!(edit_keys(a, "nodes", "c", "T", "J").ends_with("user = \"z\"\n\n[nodes.c.latency_probe]\ntarget_key = \"T\"\njump_key = \"J\"\n"));
        let b = "[nodes.b]\nuser = \"y\"\n\n[nodes.b.latency_probe]\ntarget_key=\"old\"   # c\njump_key = 'old2'\n\n[nodes.c]\n";
        assert_eq!(edit_keys(b, "nodes", "b", "T", "J"), "[nodes.b]\nuser = \"y\"\n\n[nodes.b.latency_probe]\ntarget_key=\"T\"   # c\njump_key = 'J'\n\n[nodes.c]\n");
        let d = "[nodes.b]\nuser = \"y\"\n[nodes.b.latency_probe]\njump_key = \"x\"\n\n# tail\n\n[nodes.c]\nuser = \"z\"\n";
        assert_eq!(edit_keys(d, "nodes", "b", "T", "J"), "[nodes.b]\nuser = \"y\"\n[nodes.b.latency_probe]\njump_key = \"J\"\n\n# tail\ntarget_key = \"T\"\n\n[nodes.c]\nuser = \"z\"\n");
        let e = "[nodes.b]\n[nodes.c]\n";
        assert_eq!(edit_keys(e, "nodes", "b", "T", "J"), "[nodes.b]\n[nodes.b.latency_probe]\ntarget_key = \"T\"\njump_key = \"J\"\n[nodes.c]\n");
        let f = "[nodes.b]\nuser = \"y\"\n\n# 关于 c\n[nodes.c]\nuser = \"z\"\n";
        assert_eq!(edit_keys(f, "nodes", "b", "T", "J"), "[nodes.b]\nuser = \"y\"\n\n# 关于 c\n\n[nodes.b.latency_probe]\ntarget_key = \"T\"\njump_key = \"J\"\n[nodes.c]\nuser = \"z\"\n");
    }
}
