//! 网页服务与桌面容器。
//!
//! 服务表与查找、`hb service`（status/start/stop/restart，经节点当前选路在远端执行 docker 或 systemctl）、
//! `hb expose`（经 hc 在节点上执行 tailscale serve）、停止本地转发（`hb open --stop` 与 `hb service stop` 共用）。
//! 建立转发（`hb open` 打开远端服务）与常驻转发进程 `hb forward` 在 forward_cmd.rs。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::routes::{self, State};
use crate::{connect, hc, paths, pyjson, pyos, roles, ssh_access, util, work};

pub const LOOPBACK: &str = "127.0.0.1";

#[derive(Clone, Debug)]
pub struct Service {
    pub node: String,
    pub name: String,
    pub label: String,
    pub port: i64,
    pub tailnet: bool,
    pub local_port: i64,
    pub path: String,
    pub node_alias: String,
    /// 桌面页使用的容器节点名，转发仍经登记此服务的节点。
    pub container: String,
    pub docker_container: String,
    pub systemd_unit: String,
    /// always 或 on_demand；空值表示 HB 不管理容器。
    pub lifecycle: String,
    /// web、terminal 用浏览器打开；rdp 用 Remmina 连接（macOS 用 FreeRDP）。
    pub kind: String,
    /// RDP 连接前先解锁目标机的物理桌面会话。
    pub unlock: bool,
    /// 服务端固定尺寸的桌面：写入“宽 高”的文件（~/ 指登录用户的家目录）。
    pub resolution_file: String,
    /// 写入尺寸后重启的用户级 systemd 单元。
    pub resolution_unit: String,
    /// SSH 转发在目标机上连接的地址，不来自配置：默认回环，macOS 的远程桌面每次连接前查得。
    pub target: String,
}

impl Service {
    pub fn key(&self) -> String {
        format!("{}/{}", self.node, self.name)
    }
    pub fn display_key(&self) -> String {
        format!("{}/{}", if self.node_alias.is_empty() { &self.node } else { &self.node_alias }, self.name)
    }
    /// 生命周期实际管理的对象：Docker 容器名或 systemd 单元名。
    pub fn managed_target(&self) -> &str {
        if self.systemd_unit.is_empty() { &self.docker_container } else { &self.systemd_unit }
    }
}

/// zlib.crc32
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// 取文本；缺失或为空值时用 default。
fn text_or(raw: &Value, key: &str, default: &str) -> String {
    raw.get(key).filter(|v| config::truthy(v)).map(pyos::py_str).unwrap_or_else(|| default.to_string())
}

/// 桌面扩展由提供桌面的容器（或直接提供服务的节点）声明。
pub fn desktop_tools(fleet: &Fleet, svc: &Service) -> bool {
    let provider = if svc.container.is_empty() { &svc.node } else { &svc.container };
    svc.kind == "web" && fleet.host_by_name(provider).and_then(|node| node.raw.get("roles"))
        .and_then(Value::as_array).is_some_and(|roles| roles.iter().any(|role| role.as_str() == Some("desktop-tools")))
}

/// 表示浏览器端的分辨率偏好。尺寸限制在桌面所支持的范围内，并统一用偶数像素。
pub fn resolution(value: &str) -> Result<String, String> {
    let lower = value.trim().to_ascii_lowercase();
    if lower == "auto" {
        return Ok(lower);
    }
    let parsed = lower.split_once(['x', '×']).and_then(|(w, h)| {
        if w.len() > 4 || h.len() > 4 || !w.bytes().all(|c| c.is_ascii_digit()) || !h.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
    });
    match parsed {
        Some((w, h)) if (640..=3840).contains(&w) && (360..=2160).contains(&h) && w % 2 == 0 && h % 2 == 0 => Ok(format!("{w}x{h}")),
        _ => Err("分辨率须为 auto 或宽x高（例如 1920x1080，宽 640～3840、高 360～2160，均为偶数）".into()),
    }
}

/// 尺寸由服务端决定的桌面：hb 改写尺寸文件并重启画面单元，不经浏览器设置。
pub fn server_resolution(svc: &Service) -> bool {
    !svc.resolution_file.is_empty() && !svc.resolution_unit.is_empty()
}

/// 写入新尺寸并重启单元；单元没有稳定运行时附上日志并恢复原尺寸。
fn server_resolution_line(svc: &Service, size: &str) -> String {
    let (width, height) = size.split_once('x').unwrap_or((size, ""));
    [
        format!("f={}", work::shell_quote(&svc.resolution_file)),
        r#"case "$f" in '~/'*) f="$HOME/${f#??}";; esac"#.into(),
        format!("unit={}", work::shell_quote(&svc.resolution_unit)),
        r#"old=$(cat "$f") || exit 1"#.into(),
        "apply() {".into(),
        r#"  printf '%s\n' "$1" >"$f" || return 1"#.into(),
        "  since=$(date +%s)".into(),
        r#"  systemctl --user restart "$unit" || return 1"#.into(),
        "  i=0; up=0".into(),
        r#"  while [ "$i" -lt 30 ]; do"#.into(),
        "    sleep 1".into(),
        r#"    state=$(systemctl --user show -p ActiveState --value "$unit")"#.into(),
        r#"    case "$state" in failed|inactive) return 1;; esac"#.into(),
        r#"    if [ "$state" = active ]; then up=$((up + 1)); [ "$up" -ge 3 ] && return 0; else up=0; fi"#.into(),
        "    i=$((i + 1))".into(),
        "  done".into(),
        "  return 1".into(),
        "}".into(),
        format!("apply '{width} {height}' && exit 0"),
        r#"journalctl --user -u "$unit" --since "@$since" -o cat --no-pager 2>/dev/null | grep -v ' container exec' | tail -n 5 >&2"#.into(),
        r#"apply "$old" >/dev/null 2>&1 || echo '恢复原尺寸失败' >&2"#.into(),
        "exit 1".into(),
    ]
    .join("\n")
}

/// 在桌面所在节点改尺寸并等待画面单元恢复；返回给用户的说明行。
pub fn apply_server_resolution(fleet: &Fleet, svc: &Service, size: &str, local: bool) -> Result<String, String> {
    if size == "auto" {
        return Err("此桌面由服务端固定尺寸，请填写宽x高".into());
    }
    if crate::desktop_access::restricted(fleet, svc) {
        return Err("本机只有桌面端口授权，不能调整服务端分辨率".into());
    }
    let command = server_resolution_line(svc, size);
    let result = if local {
        hc::run(&["sh".into(), "-c".into(), command], Duration::from_secs(120), None)
            .map(|o| (roles::exit_code(&o.status), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()))
    } else {
        remote_line(fleet, svc, &command, 120)?
    };
    let Some((code, stdout, stderr)) = result else { return Err(format!("{} 调整分辨率超时", svc.display_key())) };
    if code != 0 {
        let detail = (if stderr.is_empty() { &stdout } else { &stderr }).trim().to_string();
        let suffix = if detail.is_empty() { String::new() } else { format!("：{detail}") };
        return Err(format!("{} 调整分辨率失败，已恢复原尺寸{suffix}", svc.display_key()));
    }
    Ok(format!("远端画面已调为 {}", size.replace('x', " × ")))
}

/// 在保留原查询参数和片段的同时传递有效的分辨率。
pub fn resolution_path(path: &str, value: &str) -> String {
    let (path, fragment) = path.split_once('#').map_or((path, String::new()), |(path, fragment)| (path, format!("#{fragment}")));
    let separator = if path.contains('?') { '&' } else { '?' };
    format!("{path}{separator}hf_resolution={value}{fragment}")
}

/// 终端与桌面共用子目录，查询参数和片段只适用于原来的桌面页面。
fn terminal_path(path: &str) -> String {
    let directory = path.split(['?', '#']).next().unwrap_or("/");
    format!("{}/terminal/", directory.trim_end_matches('/'))
}

/// 读取宿主机登记的终端端口，供入口生成及清理授权共用。
pub(crate) fn configured_terminal_port<'a>(fleet: &'a Fleet, svc: &Service) -> Option<&'a Value> {
    fleet.host(&svc.node)?.raw.get("services")?.get(&svc.name)?.get("terminal_port")
}

/// 生成独立的终端服务，沿用所在桌面的节点身份和子目录。
fn terminal_service(fleet: &Fleet, desktop: &Service) -> Option<Service> {
    if !desktop_tools(fleet, desktop) {
        return None;
    }
    let port = configured_terminal_port(fleet, desktop)?.as_i64().filter(|p| (1..=65535).contains(p) && *p != desktop.port)?;
    let mut svc = desktop.clone();
    svc.name = format!("{}-terminal", desktop.name);
    svc.label = format!("{} · 网页终端", desktop.label);
    svc.port = port;
    svc.local_port = 20000 + (crc32(svc.key().as_bytes()) % 9000) as i64;
    svc.path = terminal_path(&desktop.path);
    svc.tailnet = false;
    svc.lifecycle.clear();
    svc.kind = "terminal".into();
    Some(svc)
}

pub fn services(fleet: &Fleet) -> Vec<Service> {
    let mut out = Vec::new();
    for node in fleet.hosts() {
        for (name, raw) in node.raw.get("services").and_then(Value::as_object).into_iter().flatten() {
            let key = format!("{}/{name}", node.name);
            let default_port = 20000 + (crc32(key.as_bytes()) % 9000) as i64;
            if raw.get("kind").and_then(Value::as_str) == Some("terminal") {
                continue; // 网页终端必须由提供方的桌面服务派生。
            }
            out.push(Service {
                node: node.name.clone(),
                name: name.clone(),
                label: text_or(raw, "label", name),
                port: raw.get("port").and_then(Value::as_i64).unwrap_or(0),
                tailnet: raw.get("tailnet").is_some_and(config::truthy),
                local_port: raw.get("local_port").filter(|v| config::truthy(v)).and_then(Value::as_i64).unwrap_or(default_port),
                path: text_or(raw, "path", "/"),
                node_alias: node.alias.clone(),
                container: text_or(raw, "container", ""),
                docker_container: text_or(raw, "docker_container", ""),
                systemd_unit: text_or(raw, "systemd_unit", ""),
                lifecycle: text_or(raw, "lifecycle", ""),
                kind: text_or(raw, "kind", "web"),
                unlock: raw.get("unlock").is_some_and(config::truthy),
                resolution_file: text_or(raw, "resolution_file", ""),
                resolution_unit: text_or(raw, "resolution_unit", ""),
                target: LOOPBACK.into(),
            });
        }
    }
    let terminals: Vec<_> = out.iter().filter_map(|svc| terminal_service(fleet, svc)).collect();
    for terminal in &terminals {
        // SSH 按端口授权，终端端口不得与同一宿主上的其他服务共用。
        let conflict = out.iter().any(|s| s.node == terminal.node && (s.port == terminal.port || s.name == terminal.name));
        let exclusive = terminals.iter().filter(|s| s.node == terminal.node && s.port == terminal.port).count() == 1;
        if !conflict && exclusive {
            out.push(terminal.clone());
        }
    }
    out
}

/// 把 --terminal 指向单独的授权端口。旧镜像和旧配置继续使用已有路径。
pub fn for_terminal(fleet: &Fleet, mut svc: Service) -> Result<Service, String> {
    if svc.kind == "terminal" {
        return Ok(svc);
    }
    if svc.kind != "web" {
        return Err("网页终端只适用于提供终端入口的网页服务".into());
    }
    if desktop_tools(fleet, &svc) {
        let key = format!("{}-terminal", svc.key());
        return find(fleet, &key).ok().filter(|s| s.kind == "terminal")
            .ok_or_else(|| format!("{} 未登记可用的独立网页终端端口", svc.display_key()));
    }
    svc.path = terminal_path(&svc.path);
    Ok(svc)
}

/// 终端行不提供容器启停操作；管理端打开它时仍可按所属桌面的策略启动容器。
pub(crate) fn managed_desktop(fleet: &Fleet, svc: &Service) -> Service {
    if svc.kind == "terminal" {
        // 只去掉最后加上的后缀，保留主桌面服务名。
        let name = svc.name.strip_suffix("-terminal").unwrap_or(&svc.name);
        if let Ok(desktop) = find(fleet, &format!("{}/{name}", svc.node)) {
            return desktop;
        }
    }
    svc.clone()
}

/// 按 节点/服务（节点可用别名）或唯一的服务名查找；找不到时返回说明。
pub fn find(fleet: &Fleet, key: &str) -> Result<Service, String> {
    let mut key = key.to_string();
    if let Some((host, service)) = key.split_once('/') {
        if let Some(node) = fleet.host_by_name(host) {
            key = format!("{}/{service}", node.name);
        }
    }
    let all = services(fleet);
    let named = all.iter().filter(|s| s.name == key).count();
    all.into_iter().find(|s| s.key() == key || (s.name == key && named == 1)).ok_or_else(|| format!("舰队中没有服务 {key}（格式：节点/服务）"))
}

// ---- 本地转发记录（forwards.json）----

/// URL 百分号编码（`/` 也编码）。
pub fn quote(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 普通与跳板转发的记录键；显式本机线路使用独立键。
pub fn forward_key(key: &str, via: Option<&str>, local_route: Option<&str>, entry: Option<&str>, egress: Option<&str>) -> Result<String, String> {
    if via.is_none() && (entry.is_some() || egress.is_some()) {
        return Err("首跳和出站方式需要同时指定 --via 跳板".into());
    }
    if let Some(route) = local_route {
        if via.is_some() {
            return Err("一次打开只能选择一条线路".into());
        }
        return Ok(format!("{}#{}", quote(key), quote(route)));
    }
    Ok(match via {
        Some(v) => format!("{}@{}", quote(key), quote(v)),
        None => key.to_string(),
    })
}

fn jump_selector(key: &str, entry: Option<&str>, egress: Option<&str>) -> String {
    format!("{key}!{}!{}!", quote(entry.unwrap_or("")), quote(egress.unwrap_or("")))
}

pub fn forwards_file() -> PathBuf {
    paths::state_dir().join("forwards.json")
}

fn read_forwards() -> Map<String, Value> {
    std::fs::read_to_string(forwards_file()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// 关闭会话进程及其 SSH 子进程；进程已不存在时返回 false。
fn stop_process_group(pid: i64) -> Result<bool, String> {
    if unsafe { libc::killpg(pid as libc::pid_t, libc::SIGTERM) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(util::os_error(&err, None)) }
}

fn record_pid(record: &Value) -> i64 {
    match record.get("pid") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// 停止对应线路的本地转发；简写与完整服务名均可，保留清理已删除服务的入口。
pub fn stop_forward(fleet: &Fleet, key: &str, via: Option<&str>, local_route: Option<&str>, entry: Option<&str>, egress: Option<&str>) -> Result<bool, String> {
    let key = find(fleet, key).map(|s| s.key()).unwrap_or_else(|_| key.to_string());
    let via = via.map(|v| fleet.host_by_name(v).map_or(v.to_string(), |h| h.name.clone()));
    let key = forward_key(&key, via.as_deref(), local_route, entry, egress)?;
    let path = forwards_file();
    let _lock = util::lock_exclusive(&path.with_extension("lock"), false).map_err(|e| util::os_error(&e, None))?;
    let mut data = read_forwards();
    let mut keys: Vec<String> = if entry.is_none() && egress.is_none() && data.contains_key(&key) { vec![key.clone()] } else { vec![] };
    if via.is_some() {
        let prefix = jump_selector(&key, entry, egress);
        keys.extend(data.keys().filter(|k| k.starts_with(&prefix)).cloned());
    }
    if keys.is_empty() {
        return Ok(false);
    }
    let records: Vec<Value> = keys.iter().filter_map(|k| data.shift_remove(k)).collect();
    util::atomic_write(&path, pyjson::dumps(&Value::Object(data)).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
    let mut stopped = false;
    for record in records {
        let pid = record_pid(&record);
        if let Some(stamp) = record.get("stamp").filter(|s| config::truthy(s)) {
            if connect::process_stamp(pid as u32) != pyos::py_str(stamp) {
                continue;
            }
        }
        stopped = stop_process_group(pid)? || stopped;
    }
    Ok(stopped)
}

// ---- 生命周期 ----

#[derive(Clone, Debug, Default)]
pub struct ServiceState {
    pub status: String,
    pub health: String,
    pub detail: String,
}

impl ServiceState {
    pub fn new(status: &str, detail: &str) -> Self {
        ServiceState { status: status.into(), health: String::new(), detail: detail.into() }
    }
    /// 有健康检查时还必须完成检查，避免把 starting 当成桌面已就绪。
    pub fn running(&self) -> bool {
        self.status == "running" && (self.health.is_empty() || self.health == "healthy")
    }
}

/// 拼成一行 shell 命令，必要时给参数加引号。
fn line(tokens: &[&str]) -> String {
    tokens.iter().map(|t| work::shell_quote(t)).collect::<Vec<_>>().join(" ")
}

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Output {
    fn detail(&self) -> String {
        (if self.stderr.is_empty() { &self.stdout } else { &self.stderr }).trim().to_string()
    }
}

/// 经服务所属节点的当前最优舰队路线执行远程命令；超时或命令不存在时为 None。
fn remote(fleet: &Fleet, service: &Service, command: &str, timeout: u64) -> Result<Option<Output>, String> {
    let policy = ssh_access::runtime()?;
    let argv = routes::remote_argv(fleet, &service.node, command, &State::load(), policy.as_ref(), &mut BTreeSet::new(), &BTreeSet::new())?;
    Ok(hc::run(&argv, Duration::from_secs(timeout), None).map(|o| Output {
        code: roles::exit_code(&o.status),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }))
}

fn require(service: &Service) -> Result<(), String> {
    if service.lifecycle.is_empty() || service.managed_target().is_empty() {
        return Err(format!("{} 未配置 lifecycle 和 docker_container（或 systemd_unit）", service.key()));
    }
    Ok(())
}

/// systemd 的 ActiveState 映射到与 Docker 共用的状态词。
fn unit_state(active: &str) -> String {
    match active {
        "active" | "reloading" => "running",
        "activating" => "starting",
        "deactivating" => "stopping",
        "inactive" => "exited",
        "failed" => "failed",
        "" => "unknown",
        other => other,
    }
    .to_string()
}

fn unit_status(fleet: &Fleet, service: &Service, timeout: u64) -> Result<ServiceState, String> {
    let command = line(&["systemctl", "show", "-p", "LoadState", "-p", "ActiveState", &service.systemd_unit]);
    let Some(result) = remote(fleet, service, &command, timeout)? else { return Ok(ServiceState::new("unknown", "查询超时")) };
    let mut fields: Vec<(String, String)> = Vec::new();
    for l in roles::splitlines(&result.stdout) {
        if let Some((k, v)) = l.split_once('=') {
            match fields.iter_mut().find(|(key, _)| key == k) {
                Some(entry) => entry.1 = v.to_string(),
                None => fields.push((k.to_string(), v.to_string())),
            }
        }
    }
    let get = |k: &str| fields.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).unwrap_or_default();
    let load = get("LoadState");
    if load == "not-found" {
        return Ok(ServiceState::new("missing", "单元不存在"));
    }
    if result.code != 0 {
        let detail = result.detail();
        return Ok(ServiceState::new("unknown", &if detail.is_empty() { format!("退出码 {}", result.code) } else { detail }));
    }
    if load != "loaded" {
        return Ok(ServiceState::new("unknown", &format!("单元加载状态：{}", if load.is_empty() { "未知" } else { &load })));
    }
    Ok(ServiceState::new(&unit_state(&get("ActiveState")), ""))
}

/// （退出码, 标准输出, 标准错误）；超时或命令不存在时为 None。
pub(crate) fn remote_line(fleet: &Fleet, service: &Service, command: &str, timeout: u64) -> Result<Option<(i32, String, String)>, String> {
    Ok(remote(fleet, service, command, timeout)?.map(|o| (o.code, o.stdout, o.stderr)))
}

/// 只读查询容器状态；容器缺失和连接失败使用不同状态便于看板区分。
pub fn status(fleet: &Fleet, service: &Service, timeout: u64) -> Result<ServiceState, String> {
    require(service)?;
    if !service.systemd_unit.is_empty() {
        return unit_status(fleet, service, timeout);
    }
    let fmt = "{{.State.Status}}\t{{if .State.Health}}{{.State.Health.Status}}{{else}}-{{end}}";
    let command = line(&["docker", "inspect", "--format", fmt, &service.docker_container]);
    let Some(result) = remote(fleet, service, &command, timeout)? else { return Ok(ServiceState::new("unknown", "查询超时")) };
    if result.code != 0 {
        let detail = result.detail();
        // Docker 不同版本和远端包装器会改变 “No such” 的大小写。
        let lowered = detail.to_lowercase();
        if lowered.contains("no such object") || lowered.contains("no such container") {
            return Ok(ServiceState::new("missing", "容器不存在"));
        }
        return Ok(ServiceState::new("unknown", &if detail.is_empty() { format!("退出码 {}", result.code) } else { detail }));
    }
    let out = result.stdout.trim();
    let (state, health) = out.split_once('\t').map_or((out, None), |(a, b)| (a, Some(b)));
    Ok(ServiceState {
        status: if state.is_empty() { "unknown".into() } else { state.to_string() },
        health: health.filter(|h| *h != "-").unwrap_or("").to_string(),
        detail: String::new(),
    })
}

/// 并发查询（最多四个连接）；单台失败不遮住其他节点，未知状态再串行重试一次。
pub fn status_many(fleet: &Fleet, items: &[Service], timeout: u64) -> Vec<ServiceState> {
    let results: Arc<Mutex<Vec<Option<ServiceState>>>> = Arc::new(Mutex::new(vec![None; items.len()]));
    let next = Arc::new(Mutex::new(0usize));
    std::thread::scope(|scope| {
        for _ in 0..items.len().min(4) {
            let (results, next) = (Arc::clone(&results), Arc::clone(&next));
            scope.spawn(move || loop {
                let i = {
                    let mut n = next.lock().unwrap();
                    let i = *n;
                    *n += 1;
                    i
                };
                if i >= items.len() {
                    break;
                }
                let state = status(fleet, &items[i], timeout).unwrap_or_else(|e| ServiceState::new("unknown", &e));
                results.lock().unwrap()[i] = Some(state);
            });
        }
    });
    let mut out: Vec<ServiceState> = results.lock().unwrap().iter().map(|s| s.clone().unwrap_or_default()).collect();
    for (i, item) in items.iter().enumerate() {
        if out[i].status == "unknown" {
            out[i] = status(fleet, item, timeout).unwrap_or_else(|e| ServiceState::new("unknown", &e));
        }
    }
    out
}

/// 有次数上限的运行状态与 HTTP 健康等待脚本。
fn wait_line(service: &Service) -> String {
    let q = work::shell_quote;
    let url = q(&format!("http://127.0.0.1:{}{}", service.port, service.path));
    if !service.systemd_unit.is_empty() {
        return format!(
            "unit={}; i=0; while [ \"$i\" -lt 90 ]; do state=$(systemctl show -p ActiveState --value \"$unit\") || exit 1; \
             case \"$state\" in failed|inactive) break;; esac; if [ \"$state\" = active ] && curl -fsS --connect-timeout 2 --max-time 4 -o /dev/null {url}; then exit 0; fi; \
             i=$((i + 1)); sleep 1; done; journalctl -u \"$unit\" -n 40 --no-pager >&2 2>/dev/null || true; exit 1",
            q(&service.systemd_unit)
        );
    }
    format!(
        "name={}; i=0; while [ \"$i\" -lt 60 ]; do state=$(docker inspect --format {} \"$name\" 2>/dev/null) || exit 1; \
         health=$(docker inspect --format {} \"$name\" 2>/dev/null) || exit 1; \
         if [ \"$state\" = running ] && {{ [ \"$health\" = \"-\" ] || [ \"$health\" = healthy ]; }} && curl -fsS --connect-timeout 2 --max-time 4 -o /dev/null {url}; then exit 0; fi; \
         i=$((i + 1)); sleep 1; done; docker logs --tail 40 \"$name\" >&2 2>/dev/null || true; exit 1",
        q(&service.docker_container),
        q("{{.State.Status}}"),
        q("{{if .State.Health}}{{.State.Health.Status}}{{else}}-{{end}}")
    )
}

fn control_line(service: &Service, action: &str) -> String {
    if !service.systemd_unit.is_empty() {
        return line(&["systemctl", action, &service.systemd_unit]);
    }
    let mut tokens = vec!["docker", action];
    if action != "start" {
        tokens.extend(["--time", "20"]);
    }
    tokens.push(&service.docker_container);
    line(&tokens) + " >/dev/null"
}

fn check_result(service: &Service, result: &Option<Output>, action: &str) -> Result<(), String> {
    match result {
        Some(r) if r.code == 0 => Ok(()),
        None => Err(format!("{} {action}超时", service.display_key())),
        Some(r) => {
            let detail = r.detail();
            Err(format!("{} {action}失败{}", service.display_key(), if detail.is_empty() { String::new() } else { format!("：{detail}") }))
        }
    }
}

fn wait_timeout(service: &Service) -> u64 {
    if service.systemd_unit.is_empty() { 75 } else { 105 }
}

/// 启动并等待网页服务实际可访问。
pub fn start(fleet: &Fleet, service: &Service) -> Result<ServiceState, String> {
    require(service)?;
    let current = status(fleet, service, 20)?;
    if current.status == "missing" {
        let what = if service.systemd_unit.is_empty() { "容器" } else { "单元" };
        return Err(format!("{} 的{what} {} 不存在", service.display_key(), service.managed_target()));
    }
    if current.running() {
        return Ok(current);
    }
    let result = remote(fleet, service, &control_line(service, "start"), 45)?;
    // 运行中但健康检查尚未完成时，docker start 仍会成功，可继续等待。
    if current.status != "running" {
        check_result(service, &result, "启动")?;
    }
    let result = remote(fleet, service, &wait_line(service), wait_timeout(service))?;
    check_result(service, &result, "健康等待")?;
    status(fleet, service, 20)
}

/// 先停止本地转发，再停止远端容器。
pub fn stop(fleet: &Fleet, service: &Service) -> Result<ServiceState, String> {
    require(service)?;
    // 生命周期停止只清理普通转发；重新读取配置，以最新内容为准。
    stop_forward(&config::load_fleet()?, &service.key(), None, None, None, None)?;
    let result = remote(fleet, service, &control_line(service, "stop"), if service.systemd_unit.is_empty() { 40 } else { 100 })?;
    if let Some(r) = &result {
        if r.code != 0 {
            let lowered = r.detail().to_lowercase();
            if !lowered.contains("no such object") && !lowered.contains("no such container") {
                check_result(service, &result, "停止")?;
            }
        }
    }
    status(fleet, service, 20)
}

pub fn restart(fleet: &Fleet, service: &Service) -> Result<ServiceState, String> {
    require(service)?;
    let result = remote(fleet, service, &control_line(service, "restart"), if service.systemd_unit.is_empty() { 50 } else { 110 })?;
    check_result(service, &result, "重启")?;
    let result = remote(fleet, service, &wait_line(service), wait_timeout(service))?;
    check_result(service, &result, "健康等待")?;
    status(fleet, service, 20)
}

/// 看板和 CLI 共用的简短中文状态。
pub fn describe(state: &ServiceState) -> String {
    let label = match state.status.as_str() {
        "running" => "运行中",
        "exited" => "已停止",
        "created" => "已创建",
        "restarting" => "重启中",
        "starting" => "启动中",
        "stopping" => "停止中",
        "failed" => "启动失败",
        "paused" => "已暂停",
        "dead" => "已失效",
        "missing" => "不存在",
        "unknown" => "未知",
        other => other,
    };
    let mut text = label.to_string();
    if !state.health.is_empty() && (state.status == "running" || state.status == "restarting") {
        text += &format!("（健康：{}）", state.health);
    }
    text
}

pub fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn fail(e: String) -> i32 {
    eprintln!("hb: {e}");
    1
}

/// `hb service {status,start,stop,restart} [服务] [--json]`。
pub fn service_main(args: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb service",
        description: "",
        args: vec![
            Arg::positional("action", "").choices(&["status", "start", "stop", "restart"]),
            Arg::positional("service", "").optional(),
            Arg::flag(&["--json"], "json", ""),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let action = m.value("action").unwrap_or("");
    let chosen = |key: &str| -> Result<Service, String> {
        let service = find(&fleet, key)?;
        if service.lifecycle.is_empty() {
            return Err(format!("{} 未启用容器生命周期管理", service.display_key()));
        }
        Ok(service)
    };
    if action == "status" {
        let selected = match m.value("service").filter(|s| !s.is_empty()) {
            Some(key) => match chosen(key) {
                Ok(s) => vec![s],
                Err(e) => return fail(e),
            },
            None => services(&fleet).into_iter().filter(|s| !s.lifecycle.is_empty()).collect(),
        };
        let states = status_many(&fleet, &selected, 20);
        if m.flag("json") {
            let rows: Vec<Value> = selected
                .iter()
                .zip(&states)
                .map(|(item, state)| {
                    json!({"service": item.display_key(), "lifecycle": item.lifecycle, "container": item.docker_container, "unit": item.systemd_unit,
                           "status": state.status, "health": state.health, "detail": state.detail})
                })
                .collect();
            println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
            return 0;
        }
        for (item, state) in selected.iter().zip(&states) {
            let policy = if item.lifecycle == "always" { "常驻" } else { "按需" };
            let detail = if state.detail.is_empty() { String::new() } else { format!("  {}", state.detail) };
            println!("{} {} {} {}{detail}", pad(&item.display_key(), 28), pad(&describe(state), 18), pad(policy, 4), item.managed_target());
        }
        return 0;
    }
    let Some(key) = m.value("service").filter(|s| !s.is_empty()) else {
        return fail("请指定要管理的服务，例如 hb service start vps-east/chromium".into());
    };
    let service = match chosen(key) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let result = match action {
        "start" => start(&fleet, &service),
        "stop" => stop(&fleet, &service),
        _ => restart(&fleet, &service),
    };
    match result {
        Ok(state) => {
            println!("{}：{}", service.display_key(), describe(&state));
            0
        }
        Err(e) => fail(e),
    }
}

// ---- hb expose ----

/// 逐行回调输出（stderr 合并到 stdout），长时间没有输出时回调进度提示。返回退出码。
fn stream(argv: &[String], on_line: &mut dyn FnMut(String), timeout: u64, heartbeat: u64) -> i32 {
    let (reader, writer) = match pipe() {
        Ok(p) => p,
        Err(e) => {
            on_line(format!("命令不存在：{}（{e}）", argv[0]));
            return 127;
        }
    };
    let writer2 = match writer.try_clone() {
        Ok(w) => w,
        Err(_) => return 127,
    };
    let child = Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(writer).stderr(writer2).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            on_line(format!("命令不存在：{}", argv[0]));
            return 127;
        }
        Err(e) => {
            on_line(util::os_error(&e, None));
            return 127;
        }
    };
    let start = Instant::now();
    let last = Arc::new(Mutex::new(Instant::now()));
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    {
        let (tx, last) = (tx.clone(), Arc::clone(&last));
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        *last.lock().unwrap() = Instant::now();
                        // 文本模式的通用换行：\r\n 与单独的 \r 都算行尾。
                        let text = String::from_utf8_lossy(&buf).replace("\r\n", "\n").replace('\r', "\n");
                        let mut parts: Vec<&str> = text.split('\n').collect();
                        if parts.last() == Some(&"") {
                            parts.pop();
                        }
                        for part in parts {
                            let _ = tx.send(Some(part.to_string()));
                        }
                    }
                }
            }
            let _ = tx.send(None);
        });
    }
    let pid = child.id();
    let mut timed_out = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Some(l)) => on_line(l),
            Ok(None) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if start.elapsed().as_secs() > timeout {
                    timed_out = true;
                    unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                    continue;
                }
                let mut l = last.lock().unwrap();
                if l.elapsed().as_secs() >= heartbeat {
                    *l = Instant::now();
                    drop(l);
                    on_line(format!("… 进行中，已用 {} 秒", start.elapsed().as_secs()));
                }
            }
            Err(_) => break,
        }
    }
    let rc = child.wait().map(|s| roles::exit_code(&s)).unwrap_or(1);
    if (timed_out || start.elapsed().as_secs() > timeout) && rc != 0 { 124 } else { rc }
}

fn pipe() -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::io::FromRawFd;
    let mut fds = [0; 2];
    // macOS 没有 pipe2：先建管道再逐个设 FD_CLOEXEC。
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) })
}

/// 执行一步并记录日志（远程经 hc exec）。
fn step(log: &mut Vec<String>, title: &str, machine: &str, script: &str, timeout: u64) -> Result<bool, String> {
    log.push(format!("▶ {title}"));
    // 重新读取配置，以最新内容为准（读取时的“忽略”警告因此会再打印一次）。
    let why = if machine.is_empty() { None } else { roles::offline_reason(&config::load_fleet()?, machine) };
    if let Some(why) = why {
        log.push(format!("✘ {title}：{why}"));
        return Ok(false);
    }
    let full = format!("{}{script}", roles::FIND);
    let argv: Vec<String> = if machine.is_empty() {
        vec!["sh".into(), "-c".into(), full]
    } else {
        let hc = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
        vec![hc.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(), timeout.min(600).to_string(), "sh".into(), "-c".into(), full]
    };
    let rc = stream(&argv, &mut |l: String| if !l.trim().is_empty() { log.push(format!("  {l}")) }, timeout + 15, 10);
    log.push(format!("{} {title}{}", if rc == 0 { "✔" } else { "✘" }, if rc == 0 { String::new() } else { format!("（退出码 {rc}）") }));
    Ok(rc == 0)
}

fn expose(key: &str, on: bool) -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let svc = find(&fleet, key)?;
    if fleet.ssh_hosts.iter().any(|h| h.name == svc.node) {
        return Err(format!("{} 已登记为 SSH 转发服务，请用 hb open 打开", svc.key()));
    }
    let machine = fleet.node(&svc.node).map(|n| n.hc().to_string()).unwrap_or_default();
    let port = svc.port;
    let cmd = if on {
        format!("sudo -n tailscale serve --bg --http={port} http://127.0.0.1:{port} 2>&1 || tailscale serve --bg --http={port} http://127.0.0.1:{port}")
    } else {
        format!("sudo -n tailscale serve --http={port} off 2>&1 || tailscale serve --http={port} off")
    };
    let mut lines = Vec::new();
    let ok = step(&mut lines, &format!("{} {} 到 tailnet", if on { "暴露" } else { "取消暴露" }, svc.label), &machine, &cmd, 300)?;
    if !ok {
        lines.push("（需要该节点已登录 tailscale，且以 root 运行或配置了 tailscale operator）".into());
    }
    Ok(lines)
}

/// `hb expose <服务> [--off]`
pub fn expose_main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb expose", description: "", args: vec![Arg::positional("service", ""), Arg::flag(&["--off"], "off", "")] };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match expose(m.value("service").unwrap_or(""), !m.flag("off")) {
        Ok(lines) => {
            for l in lines.into_iter().filter(|l| !l.is_empty()) {
                println!("{l}");
            }
            0
        }
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_like_urllib() {
        assert_eq!(quote("vb/chromium"), "vb%2Fchromium");
        assert_eq!(quote("a b~_.-中"), "a%20b~_.-%E4%B8%AD");
        assert_eq!(forward_key("vb/x", Some("j"), None, None, None).unwrap(), "vb%2Fx@j");
        assert_eq!(forward_key("vb/x", None, Some("clash"), None, None).unwrap(), "vb%2Fx#clash");
        assert_eq!(jump_selector("k", Some("direct"), None), "k!direct!!");
    }

    #[test]
    fn control_lines() {
        let svc = Service {
            node: "n".into(), name: "c".into(), label: "C".into(), port: 3000, tailnet: false, local_port: 1, path: "/".into(),
            node_alias: String::new(), container: String::new(), docker_container: "chromium".into(), systemd_unit: String::new(), lifecycle: "on_demand".into(), kind: "web".into(),
            unlock: false, resolution_file: String::new(), resolution_unit: String::new(), target: LOOPBACK.into(),
        };
        assert_eq!(control_line(&svc, "stop"), "docker stop --time 20 chromium >/dev/null");
        assert_eq!(control_line(&svc, "start"), "docker start chromium >/dev/null");
    }
}
