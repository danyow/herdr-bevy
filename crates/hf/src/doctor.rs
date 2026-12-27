//! `hb doctor [--json]`：逐项检查本机环境，给出可执行的修复建议。只读：不改配置、不连远端会话（控制端只做 git push --dry-run）。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::secret::py_str;
use crate::sessions::{HerdrSession, MountState, herdr_sessions, is_named_session, mount_label, mount_states, owns_window, window_owner};
use crate::{apply, fleetgit, hc, paths, pyjson, shell, skill, util};

const OK: &str = "正常";
const WARN: &str = "警告";
const ERR: &str = "错误";
const AUTHKEY_DAYS: i64 = 90;
pub const PLUGIN_ID: &str = "herdr.bevy";
pub const PLUGIN_MANIFEST: &str = "herdr-plugin.toml";
/// 当前版本内置的 Herdr 插件清单。
pub const BUNDLED_MANIFEST: &str = include_str!("../../../herdr-plugin.toml");

type Rows = Vec<(&'static str, String)>;

fn parser() -> Parser {
    Parser { prog: "hb doctor", description: "", args: vec![Arg::flag(&["--json"], "json", "")] }
}

fn read_text(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn xdg_config() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".config"))
}

/// 通过守护锁判断进程是否存活（非阻塞 flock：拿不到锁说明有进程持有）。
fn daemon_running() -> bool {
    use std::os::unix::io::AsRawFd;
    let path = paths::state_dir().join("daemon.lock");
    if let Some(dir) = path.parent() {
        if fs::create_dir_all(dir).is_err() {
            return false;
        }
    }
    let Ok(file) = fs::OpenOptions::new().append(true).create(true).open(&path) else { return false };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

// ---- Herdr ----

/// 执行 `herdr plugin …`：需要连到一个运行中的 Herdr 会话，默认会话没运行时改用任一运行中的会话。
pub fn plugin_command(args: &[&str], timeout: u64) -> Option<std::process::Output> {
    let exe = apply::herdr_bin()?;
    let running: Vec<HerdrSession> = herdr_sessions().unwrap_or_default().into_iter().filter(|s| s.running).collect();
    let mut extra = Vec::new();
    if !running.is_empty() && !running.iter().any(|s| s.name == "default") {
        extra.push(("HERDR_SOCKET_PATH", running[0].socket_path.clone()));
    }
    let mut argv = vec![exe.to_string_lossy().into_owned(), "plugin".into()];
    argv.extend(args.iter().map(|a| a.to_string()));
    hc::run_env(&argv, Duration::from_secs(timeout), None, "HERDR_", &extra)
}

/// 读取 Herdr 当前登记的插件记录；Herdr 未运行或输出无效时返回 None。
pub fn plugin_info(plugin_id: &str) -> Option<Map<String, Value>> {
    let out = plugin_command(&["list", "--plugin", plugin_id, "--json"], 10).filter(|o| o.status.success())?;
    let payload: Value = serde_json::from_slice(&out.stdout).ok()?;
    let payload = payload.as_object()?;
    let inner = payload.get("result").unwrap_or(&Value::Null);
    let inner = if payload.contains_key("result") { inner.as_object()? } else { payload };
    let plugins = inner.get("plugins").filter(|v| config::truthy(v));
    let plugins = match plugins {
        None => return None,
        Some(Value::Array(items)) => items,
        Some(_) => return None,
    };
    plugins.iter().filter_map(Value::as_object).find(|p| p.get("plugin_id") == Some(&json!(plugin_id))).cloned()
}

fn agent_resume_disabled(path: &Path) -> bool {
    let Some(text) = read_text(path) else { return false };
    let Ok(data) = config::parse_text(&text) else { return false };
    data.get("session").and_then(Value::as_object).and_then(|s| s.get("resume_agents_on_restore")) == Some(&Value::Bool(false))
}

/// 解析已存在部分的符号链接，其余部分原样拼接。
pub fn resolve(path: &Path) -> PathBuf {
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut existing = path.clone();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path,
        }
    }
}

pub fn expand_user(text: &str) -> PathBuf {
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", paths::home().display())),
        _ => PathBuf::from(text),
    }
}

pub fn plugin_root() -> PathBuf {
    paths::config_dir().join("herdr-plugin")
}

fn plugin_checks(out: &mut Rows) {
    let target = plugin_root().join(PLUGIN_MANIFEST);
    let info = plugin_info(PLUGIN_ID);
    let registered = info.as_ref().and_then(|i| i.get("plugin_root")).filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
    if !target.exists() {
        out.push((ERR, format!("Herdr 插件稳定清单不存在：{}（运行 hb promote）", target.display())));
        return;
    }
    let current = match fs::read_to_string(&target) {
        Ok(t) => t,
        Err(e) => {
            out.push((ERR, format!("Herdr 插件检查失败：{}", util::os_error(&e, Some(&target)))));
            return;
        }
    };
    if current != BUNDLED_MANIFEST {
        out.push((WARN, "Herdr 插件稳定清单不是当前版本：hb promote".into()));
        return;
    }
    let Some(info) = info.filter(|i| i.get("enabled").is_some_and(config::truthy)) else {
        out.push((ERR, "Herdr 插件未启用或状态不可读：hb promote".into()));
        return;
    };
    if resolve(&expand_user(&registered)) != resolve(&plugin_root()) {
        out.push((ERR, format!("Herdr 插件仍从旧目录 {registered} 加载：hb promote")));
    } else if info
        .get("warnings")
        .and_then(Value::as_array)
        .is_some_and(|ws| ws.iter().any(|w| py_str(w).to_lowercase().contains("manifest unavailable")))
    {
        out.push((ERR, "Herdr 无法读取插件清单：hb promote".into()));
    } else {
        out.push((OK, format!("Herdr 插件从稳定目录加载：{}", plugin_root().display())));
    }
}

// ---- GitHub 专用 key ----

fn github_checks(controller: bool) -> Result<Vec<(bool, String)>, String> {
    let fleet = config::load_fleet()?;
    if !fleetgit::is_repo() || apply::repo_slug(&fleetgit::config_source(&fleet)).is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    let current = fleetgit::git(&["config", "--get", "core.sshCommand"], false, 60)?.stdout.trim().to_string();
    let expected = apply::ssh_command_shell(apply::CONFIG_KEY_FILE).replace("$HOME", &paths::home().to_string_lossy());
    let same = current == expected;
    out.push((same, if same { "配置仓库使用专用 key".into() } else { "配置仓库未使用专用 key：hb config apply".into() }));
    let legacy = paths::home().join(".ssh").join("config");
    if legacy.exists() && read_text(&legacy).is_some_and(|t| t.contains(apply::LEGACY_BEGIN)) {
        out.push((false, "~/.ssh/config 仍有全局 GitHub 部署段：hb config apply".into()));
    }
    let detail = |g: &fleetgit::Git| if g.stderr.is_empty() { g.stdout.trim().to_string() } else { g.stderr.trim().to_string() };
    if controller {
        let branch = fleetgit::git(&["rev-parse", "--abbrev-ref", "HEAD"], false, 60)?.stdout.trim().to_string();
        let branch = if branch.is_empty() { "main".to_string() } else { branch };
        let r = fleetgit::git(&["push", "--dry-run", "origin", &format!("HEAD:refs/heads/{branch}")], false, 60)?;
        let text = detail(&r);
        if r.code == 0 {
            out.push((true, "控制端可以推送配置仓库".into()));
        } else if text.contains("read only") || text.contains("read-only") {
            out.push((false, "控制端的配置仓库 key 是只读的：在任一控制端执行 hb fleet github-keys --apply".into()));
        } else {
            let last = text.lines().last().unwrap_or("未知错误").to_string();
            out.push((false, format!("无法推送配置仓库：{}", if text.is_empty() { "未知错误".into() } else { last })));
        }
    } else {
        let r = fleetgit::git(&["ls-remote", "--heads", "origin"], false, 60)?;
        let text = detail(&r);
        let last = text.lines().last().map(str::to_string).unwrap_or_else(|| "未知错误".into());
        out.push((r.code == 0, if r.code == 0 { "可以拉取配置仓库".into() } else { format!("无法拉取配置仓库：{last}") }));
    }
    Ok(out)
}

// ---- Tailscale ----

fn authkey_age() -> Result<(Option<i64>, i64), String> {
    let fleet = config::load_fleet()?;
    let days = match fleet.raw.get("tailscale").filter(|v| config::truthy(v)).and_then(|t| t.get("authkey_days")) {
        Some(v) => crate::backup::py_int(v)?,
        None => AUTHKEY_DAYS,
    };
    let secrets = crate::secret::load_secrets()?;
    let used = match secrets.get("tailscale-authkey.set_at").filter(|v| config::truthy(v)) {
        Some(at) => {
            let at = match at {
                Value::String(s) => s.trim().parse::<f64>().map_err(|_| format!("could not convert string to float: '{s}'"))?,
                other => other.as_f64().ok_or("float() 参数无效")?,
            };
            Some(((util::now() - at) / 86400.0).floor() as i64)
        }
        None => None,
    };
    Ok((used, days))
}

/// days_from_civil：公历日期到 1970-01-01 起的天数。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// datetime.fromisoformat 的常见形式：YYYY-MM-DDTHH:MM:SS[.ffffff][Z|±HH:MM]，返回 Unix 秒。
fn parse_iso(text: &str) -> Option<f64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    let (clock, offset) = if let Some(rest) = time.strip_suffix('Z') {
        (rest, 0i64)
    } else if let Some(i) = time.rfind(['+', '-']) {
        let (c, o) = time.split_at(i);
        let sign = if o.starts_with('-') { -1 } else { 1 };
        let mut parts = o[1..].split(':');
        let h: i64 = parts.next()?.parse().ok()?;
        let mi: i64 = parts.next().unwrap_or("0").parse().ok()?;
        (c, sign * (h * 3600 + mi * 60))
    } else {
        (time, 0)
    };
    let mut c = clock.split(':');
    let h: i64 = c.next()?.parse().ok()?;
    let mi: i64 = c.next()?.parse().ok()?;
    let sec: f64 = c.next().unwrap_or("0").parse().ok()?;
    Some((days_from_civil(y, mo, da) * 86400 + h * 3600 + mi * 60 - offset) as f64 + sec)
}

fn device_expiry(fleet: &Fleet, warn_days: i64) -> Vec<String> {
    let argv = ["tailscale".to_string(), "status".into(), "--json".into()];
    let Some(out) = hc::run(&argv, Duration::from_secs(10), None).filter(|o| o.status.success()) else { return vec![] };
    let Ok(data) = serde_json::from_slice::<Value>(&out.stdout) else { return vec![] };
    let now = util::now();
    let mut devices: Vec<&Value> = vec![data.get("Self").filter(|v| config::truthy(v)).unwrap_or(&Value::Null)];
    if let Some(peers) = data.get("Peer").and_then(Value::as_object) {
        devices.extend(peers.values());
    }
    let mut found: Vec<(String, Option<i64>)> = Vec::new();
    for dev in devices {
        let dns = dev.get("DNSName").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
        let name = dns.split('.').next().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let left = dev
            .get("KeyExpiry")
            .filter(|v| config::truthy(v))
            .and_then(|v| v.as_str())
            .and_then(parse_iso)
            .map(|exp| ((exp - now) / 86400.0).floor() as i64);
        found.push((name, left));
    }
    found.sort_by_key(|(_, left)| (left.is_none(), left.unwrap_or(0)));
    let mut rows = Vec::new();
    for (name, left) in found {
        let status = match left {
            None => "密钥不过期".to_string(),
            Some(l) if l < 0 => format!("设备密钥已过期 {} 天（需要重新登录）", -l),
            Some(l) => format!("设备密钥 {l} 天后到期{}", if l <= warn_days { "（即将到期）" } else { "" }),
        };
        if let Some(node) = fleet.node(&name) {
            rows.push(format!("{}：{status}", node.display_name()));
        }
    }
    rows
}

fn tailscale_checks(out: &mut Rows) -> Result<(), String> {
    let (used, days) = authkey_age()?;
    if let Some(used) = used {
        let left = days - used;
        let hint = if left <= 14 { "：请在 Tailscale 后台重新生成并 hb secret set tailscale-authkey" } else { "" };
        out.push((if left > 14 { OK } else { WARN }, format!("tailscale auth key 已设置 {used} 天，剩余约 {left} 天{hint}")));
    }
    for line in device_expiry(&config::load_fleet()?, 30) {
        let soon = line.contains("即将到期");
        let hint = if soon { "：在 Tailscale 后台对该设备选择 Disable key expiry" } else { "" };
        out.push((if soon { WARN } else { OK }, format!("{line}{hint}")));
    }
    Ok(())
}

// ---- skill ----

fn skill_checks() -> Rows {
    let (entries, fallback) = skill::status_summary();
    if entries.is_empty() && fallback.is_empty() {
        return vec![];
    }
    let bad: BTreeSet<String> = entries
        .iter()
        .filter(|(_, state)| *state == "missing" || *state == "stale")
        .map(|(name, state)| format!("{name}（{}）", skill::state_label(state)))
        .collect();
    if !bad.is_empty() {
        return vec![(WARN, format!("agent skill 不全：{}：hb skill install", bad.into_iter().collect::<Vec<_>>().join("、")))];
    }
    let mut line = format!("agent skill 正常：{} 份", entries.len());
    if !fallback.is_empty() {
        line += &format!("；{} 靠 AGENTS.md 兜底", fallback.join("、"));
    }
    vec![(OK, line)]
}

/// 本机窗口的挂载：配置引用了已不在舰队中的节点，或本机入口与配置不一致。只查本机，不连远端。
fn mount_checks() -> Rows {
    if apply::herdr_bin().is_none() {
        return vec![];
    }
    match mount_rows() {
        Ok(rows) => rows,
        Err(e) => vec![(WARN, format!("挂载检查失败：{e}"))],
    }
}

fn mount_rows() -> Result<Rows, String> {
    let fleet = config::load_fleet()?;
    let root = paths::state_dir().join("herdr-clients");
    let mut windows: BTreeSet<String> = BTreeSet::new();
    if root.is_dir() {
        for entry in fs::read_dir(&root).map_err(|e| util::os_error(&e, Some(&root)))?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() && is_named_session(&name) {
                windows.insert(name);
            }
        }
    }
    let configured: Vec<String> = fleet.raw.get("sessions").and_then(Value::as_object).map(|s| s.keys().cloned().collect()).unwrap_or_default();
    for session in herdr_sessions()? {
        if configured.contains(&session.name) {
            windows.insert(session.name);
        }
    }
    let me = config::load_node().name;
    let mut out = Vec::new();
    for win in windows {
        if configured.contains(&win)
            && window_owner(&win, &fleet).is_none()
            && owns_window(&win, &fleet, &me, true)
            && !owns_window(&win, &fleet, &me, false)
        {
            out.push((
                WARN,
                format!("窗口 {win} 的挂载配置没有记录归属节点，守护进程不会自动对齐；如果它是本机的窗口，用 hb session-machines {win} … 重新保存一次即可写入"),
            ));
        }
        let states = mount_states(&win, &fleet, None, &BTreeSet::new());
        let bad: Vec<&MountState> = states.iter().filter(|m| m.broken()).collect();
        let no_key: BTreeSet<&str> = bad.iter().filter(|m| m.state == "no_host_key").map(|m| m.node.as_str()).collect();
        for node in no_key {
            out.push((
                WARN,
                format!("{node} 在 SSH 策略中没有已核对的主机公钥，挂载连接会被严格校验拒绝：从可信入口取得公钥后，在控制端执行 hb ssh enroll {node} --host-keys <文件> 并应用策略"),
            ));
        }
        let bad: Vec<&&MountState> = bad.iter().filter(|m| m.state != "no_host_key").collect();
        if !bad.is_empty() {
            let items: Vec<String> = bad.iter().map(|m| format!("{}（{}）", mount_label(&fleet, &m.node, &m.remote), m.status_text())).collect();
            out.push((
                WARN,
                format!("窗口 {win} 的挂载失效：{}：用 hb session-machines {win} 修正配置，或运行 hb herdr {win} 重新同步", items.join("；")),
            ));
        } else if !states.is_empty() && !states.iter().any(|m| m.state == "no_host_key") {
            out.push((OK, format!("窗口 {win} 的 {} 个挂载与配置一致", states.len())));
        }
    }
    Ok(out)
}

// ---- 汇总 ----

/// hb 写进家目录的东西：shell 接入、会话 hook、Herdr 与守护进程。
fn installed_checks(node: &config::LocalNode, out: &mut Rows) {
    let sf = shell::shell_file();
    out.push(if sf.exists() { (OK, format!("{} 已生成", sf.display())) } else { (ERR, format!("{} 不存在：hb config apply", sf.display())) });
    for rc in shell::rc_files() {
        let has = read_text(&rc).is_some_and(|t| t.contains(shell::MARK_BEGIN));
        out.push(if has { (OK, format!("{} 已 source shell.sh", rc.display())) } else { (WARN, format!("{} 未 source shell.sh：hb config apply", rc.display())) });
    }

    let core_config = xdg_config().join("herdr-core").join("config.toml");
    let has_shell = read_text(&core_config).is_some_and(|t| t.lines().any(|l| l.trim().starts_with("shell") && l.contains('=')));
    if apply::core_missing_shell() && !has_shell {
        out.push((ERR, "hc core 缺少 SHELL，中断的 agent 不会自动恢复：hb config apply".into()));
    }

    for kind in ["codex", "claude", "agy"] {
        let path = apply::hook_target(kind);
        if !path.parent().is_some_and(Path::is_dir) {
            continue;
        }
        let data = read_text(&path).and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(json!({}));
        let found = if kind == "agy" {
            data.as_object().is_some_and(apply::has_agy_hook)
        } else {
            data.get("hooks")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|h| h.values())
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(|g| g.get("hooks").and_then(Value::as_array))
                .flatten()
                .any(|h| apply::is_ours(&h.get("command").map(py_str).unwrap_or_default(), kind))
        };
        out.push(if found { (OK, format!("{kind} 会话 hook 已安装")) } else { (WARN, format!("{kind} 会话 hook 未安装：hb config apply")) });
    }

    let herdr_config = apply::herdr_config_path();
    if !node.controller && apply::herdr_bin().is_some() {
        let shell_ok = read_text(&herdr_config).is_some_and(|t| t.contains("hf-pane-shell"));
        out.push(if shell_ok {
            (OK, "Herdr default_shell 指向 hb".into())
        } else {
            (WARN, "Herdr default_shell 未指向 hb，侧栏看不到 agent：hb config apply".into())
        });
        if shell_ok {
            out.push(if agent_resume_disabled(&herdr_config) {
                (OK, "Herdr 原生会话恢复已关闭".into())
            } else {
                (WARN, "Herdr 原生会话恢复未关闭，重启时可能重复启动 agent：hb config apply".into())
            });
            out.push(if daemon_running() { (OK, "桥接守护进程运行中".into()) } else { (WARN, "桥接守护进程未运行：hb daemon ensure".into()) });
        }
    }
    if node.controller {
        let text = read_text(&herdr_config).unwrap_or_default();
        out.push(if text.contains("hf-pane-shell") {
            (OK, "Herdr default_shell 指向 hb".into())
        } else {
            (WARN, "Herdr default_shell 未指向 hb：hb promote".into())
        });
        out.push(if agent_resume_disabled(&herdr_config) {
            (OK, "Herdr 原生会话恢复已关闭".into())
        } else {
            (WARN, "Herdr 原生会话恢复未关闭，重启时可能重复启动 agent：hb promote".into())
        });
        plugin_checks(out);
        out.push(if daemon_running() { (OK, "守护进程运行中".into()) } else { (ERR, "守护进程未运行：hb daemon 或对应服务".into()) });
    }
}

fn checks() -> Rows {
    let mut out: Rows = Vec::new();
    let node = config::load_node();
    out.push((OK, format!("节点 {}，{}", node.name, if node.controller { "控制端" } else { "被控端" })));

    match hc::call(&["server", "status"], Duration::from_secs(20)) {
        Ok(status) => {
            let status = if config::truthy(&status) { status } else { json!({}) };
            let get = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
            let core = status.get("core").cloned().unwrap_or(json!({}));
            out.push((
                OK,
                format!("hc {}，core {}，{} 个 live 终端", py_str(&get(&status, "version")), py_str(&get(&core, "name")), py_str(&get(&status, "live"))),
            ));
        }
        Err(e) => out.push((ERR, format!("hc 不可用：{e}"))),
    }

    let argv = ["tailscale".to_string(), "status".into(), "--self".into(), "--json".into()];
    match hc::run(&argv, Duration::from_secs(5), None) {
        None => out.push((WARN, "未安装 tailscale".into())),
        Some(o) if !o.status.success() => out.push((WARN, "tailscale 未登录：tailscale up".into())),
        Some(o) => {
            let data: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
            let dns = data.get("Self").and_then(|s| s.get("DNSName")).map(py_str).unwrap_or_default();
            out.push((OK, format!("tailscale {}", dns.trim_end_matches('.'))));
        }
    }

    if !paths::fleet_file().exists() {
        out.push((ERR, "没有舰队配置：hb join [--repo <git 地址>]".into()));
    } else {
        match config::load_fleet() {
            Ok(fleet) => {
                out.push((OK, format!("舰队配置：{} 个节点，{} 个 agent", fleet.nodes.len(), fleet.agents.len())));
                if fleet.node(&node.name).is_none() {
                    out.push((WARN, format!("本机 {} 未登记在 fleet.toml：hb join", node.name)));
                }
            }
            Err(e) => out.push((ERR, format!("fleet.toml 无效：{e}"))),
        }
        if !fleetgit::has_remote() {
            out.push((WARN, "配置仓库没有 remote（GitHub 备份）：hb config remote <url>".into()));
        } else {
            match github_checks(node.controller) {
                Ok(rows) => {
                    for (good, text) in rows {
                        let level = if good { OK } else if node.controller && text.contains("推送") { ERR } else { WARN };
                        out.push((level, text));
                    }
                }
                Err(e) => out.push((WARN, format!("GitHub 专用 key 检查失败：{e}"))),
            }
        }
    }

    installed_checks(&node, &mut out);

    // 没有机密私钥或未装 tailscale 时跳过（出错时整段都不输出）。
    let mut ts_rows = Vec::new();
    if tailscale_checks(&mut ts_rows).is_ok() {
        out.extend(ts_rows);
    }

    for (tool, why) in [("rclone", "异地备份"), ("age", "机密加密"), ("git", "配置同步")] {
        if hc::which(tool).is_none() {
            out.push((if tool != "git" { WARN } else { ERR }, format!("未安装 {tool}（{why}）")));
        }
    }

    out.extend(skill_checks());
    out.extend(mount_checks());
    out.extend(crate::ext::doctor().into_iter().map(|(good, text)| (if good { OK } else { WARN }, text)));
    out
}

pub fn main(args: &[OsString]) -> i32 {
    let m = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let rows = checks();
    let ok = rows.iter().all(|(level, _)| *level != ERR);
    if m.flag("json") {
        let checks: Vec<Value> = rows.iter().map(|(level, text)| json!({"level": level, "text": text})).collect();
        println!("{}", pyjson::dumps_indent(&json!({"ok": ok, "checks": checks}), 2));
    } else {
        for (level, text) in &rows {
            println!("[{level}] {text}");
        }
    }
    if ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(parse_iso("1970-01-02T00:00:00Z"), Some(86400.0));
        assert_eq!(parse_iso("2000-03-01T01:00:00+01:00"), Some(951868800.0));
        assert_eq!(parse_iso("2000-03-01T00:00:00.5Z"), Some(951868800.5));
    }
}
