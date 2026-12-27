//! `hb connect <节点>[.hf] [线路]`（ssh ProxyCommand）与 `hb via <节点> <命令行>`（hc 的连接命令）。
//!
//! 显式指定线路（参数或 HB_CONNECT_* 环境变量）依次解析：
//! 本机线路、经跳板（含受管转发账号与容器的宿主机第二跳）。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::json;

use crate::config::{Fleet, Node};
use crate::routes::{self, Route, State};
use crate::sshconfig::Selection;
use crate::ssh_access::{self, Policy};
use crate::{config, connections, jumps, net, paths, util};

const ENV_KEYS: [&str; 4] = ["HB_CONNECT_VIA", "HB_CONNECT_ROUTE", "HB_CONNECT_ENTRY", "HB_CONNECT_EGRESS"];

/// 进程启动标识，防止 PID 复用后误停其他进程。
pub fn process_stamp(pid: u32) -> String {
    if pid <= 1 {
        return String::new();
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => {
            let fields: Vec<&str> = text.rsplit_once(')').map(|(_, r)| r.split_whitespace().collect()).unwrap_or_default();
            if fields.len() > 19 && fields[0] != "Z" { fields[19].to_string() } else { String::new() }
        }
        Err(_) if std::path::Path::new("/proc/self/stat").exists() => String::new(),
        Err(_) => {
            let out = Command::new("ps").args(["-p", &pid.to_string(), "-o", "stat=", "-o", "lstart="]).output();
            match out {
                Ok(o) if o.status.success() => {
                    let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    let (status, start) = text.split_once(' ').unwrap_or((&text, ""));
                    if status.starts_with('Z') { String::new() } else { start.trim().to_string() }
                }
                _ => String::new(),
            }
        }
    }
}

/// 登记已发起的 HB 连接，供隔离时按节点切断。
fn remember(nodes: &BTreeSet<String>, policy: Option<&Policy>) -> Result<Option<PathBuf>, String> {
    if policy.is_none() {
        return Ok(None);
    }
    record_session(nodes, std::process::id(), false, None)
}

/// 没有生效的策略时不登记。
pub fn remember_pid(nodes: &BTreeSet<String>, pid: u32, group: bool) -> Result<Option<PathBuf>, String> {
    if ssh_access::runtime()?.is_none() {
        return Ok(None);
    }
    record_session(nodes, pid, group, None)
}

pub fn remember_master(nodes: &BTreeSet<String>, pid: u32, revision: i64) -> Result<bool, String> {
    record_session(nodes, pid, false, Some(revision)).map(|path| path.is_some())
}

fn record_session(nodes: &BTreeSet<String>, pid: u32, group: bool, revision: Option<i64>) -> Result<Option<PathBuf>, String> {
    let _lock = util::lock_exclusive(&paths::state_dir().join("ssh-sessions.lock"), false).map_err(|e| util::os_error(&e, None))?;
    let policy = ssh_access::runtime()?;
    let Some(policy) = policy else { return Ok(None) };
    if nodes.iter().any(|n| policy.level(n) != 0) {
        return Err("线路经过已隔离的节点".into());
    }
    if revision.is_some_and(|r| r != policy.revision()) {
        return Err("SSH 策略已更新，请重新连接".into());
    }
    let stamp = process_stamp(pid);
    if stamp.is_empty() {
        return Ok(None);
    }
    let path = paths::state_dir().join("ssh-sessions").join(format!("{pid}.json"));
    let mut data = json!({"pid": pid, "stamp": stamp, "group": group, "nodes": nodes.iter().collect::<Vec<_>>()});
    if let Some(revision) = revision { data["revision"] = json!(revision); }
    util::atomic_write(&path, ssh_access::to_json(&data).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    Ok(Some(path))
}

fn exec(argv: &[String], clear_selection: bool) -> String {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    if clear_selection {
        for key in ENV_KEYS {
            command.env_remove(key);
        }
    }
    let err = command.exec();
    format!("{}：{err}", argv[0])
}

/// 参数与环境变量不是 UTF-8 时，无效的字节换成 `\udcXX` 这样的文字，
/// 它不可能与舰队里的名字相同，报错时也看得出是哪些字节。
pub(crate) fn py_arg(value: &std::ffi::OsStr) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = value.as_bytes();
    let mut out = String::new();
    loop {
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                out.push_str(text);
                return out;
            }
            Err(e) => {
                let good = e.valid_up_to();
                out.push_str(std::str::from_utf8(&bytes[..good]).unwrap_or_default());
                let bad = e.error_len().unwrap_or(bytes.len() - good);
                for b in &bytes[good..good + bad] {
                    out.push_str(&format!("\\udc{b:02x}"));
                }
                bytes = &bytes[good + bad..];
            }
        }
    }
}

fn selection(spec: Option<&str>) -> Result<Selection, String> {
    let found = match spec {
        Some(spec) => Selection::parse(spec),
        None => {
            let env = |k: &str| std::env::var_os(k).map(|v| py_arg(&v)).filter(|v| !v.is_empty());
            let selection =
                Selection { via: env(ENV_KEYS[0]), local_route: env(ENV_KEYS[1]), entry: env(ENV_KEYS[2]), egress: env(ENV_KEYS[3]) };
            selection.validate().map(|_| selection)
        }
    };
    found.map_err(|e| format!("连接线路无效：{e}"))
}

/// 经所选跳板连接目标；容器目标再由宿主机 docker exec 接到容器 sshd。
pub fn jump_path(fleet: &Fleet, target: &Node, selection: &Selection, policy: Option<&Policy>) -> Result<Route, String> {
    let via = selection.via.as_deref().unwrap_or("");
    let me = config::load_node().name;
    let local = fleet.host_by_name(&me).map(|n| n.name.clone()).unwrap_or(me);
    let jump = fleet.host_by_name(via).filter(|j| connections::jump_routes(fleet, target, &local).contains(&j.name));
    let Some(jump) = jump else {
        return Err(format!("{} 无法经 {via} 连接，请核对跳板策略与两端的 SSH 路由", target.display_name()));
    };
    let text = |v: Option<&serde_json::Value>| v.filter(|v| config::truthy(v)).map(crate::pyos::py_str).unwrap_or_default();
    let parent_name = text(target.raw.get("parent"));
    let parent = if parent_name.is_empty() { None } else { fleet.host_by_name(&parent_name) };
    let (entry, egress) = (selection.entry.as_deref(), selection.egress.as_deref());
    let Some(parent) = parent else { return Ok(jumps::resolve(fleet, target, jump, entry, egress, policy)?.2) };
    let (_, _, plan) = jumps::resolve(fleet, parent, jump, entry, egress, policy)?;
    let mut argv = routes::ssh_base(&plan, Some(parent), Some(fleet), policy, "", None)?;
    let container = text(target.raw.get("container"));
    let user = match text(target.raw.get("container_user")) {
        u if u.is_empty() => target.user.clone(),
        u => u,
    };
    let port = match target.raw.get("ssh_port").filter(|p| config::truthy(p)) {
        Some(p) => crate::backup::py_int(p)?,
        None => 22,
    };
    if container.is_empty() {
        return Err(format!("{}：经宿主机连接需要 container 字段", target.name));
    }
    let mut relay = vec!["docker".to_string(), "exec".into(), "-i".into()];
    if !user.is_empty() {
        relay.extend(["-u".to_string(), user]);
    }
    relay.extend([container, "nc".into(), "-N".into(), "127.0.0.1".into(), port.to_string()]);
    argv.push(relay.iter().map(|a| crate::work::shell_quote(a)).collect::<Vec<_>>().join(" "));
    Ok(Route {
        kind: "parent".into(),
        name: jump.name.clone(),
        host: parent.name.clone(),
        jump: String::new(),
        command: String::new(),
        proxy_argv: argv,
        transit: jump.name.clone(),
        ..plan
    })
}

/// 解析显式选择的线路。
pub fn selected_route(fleet: &Fleet, target: &Node, selection: &Selection, policy: Option<&Policy>) -> Result<Route, String> {
    if selection.via.is_some() {
        return jump_path(fleet, target, selection, policy);
    }
    let wanted = selection.local_route.as_deref().unwrap_or("");
    connections::selectable_routes(fleet, target, true, &State::load())
        .into_iter()
        .find(|(name, _)| name == wanted)
        .map(|(_, route)| route)
        .ok_or_else(|| format!("{} 无法使用「{}」", target.display_name(), selection.label(fleet)))
}

fn connect(name: &str, spec: Option<&str>) -> Result<i32, String> {
    let fleet = config::load_fleet()?;
    let name = name.strip_suffix(".hf").unwrap_or(name);
    let Some(node) = fleet.host_by_name(name) else {
        eprintln!("hb connect：舰队中没有节点 {name}");
        return Ok(2);
    };
    let mut record: Option<PathBuf> = None;
    let result = (|| -> Result<i32, String> {
        let selection = selection(spec)?;
        let state = State::load();
        let route = if selection.automatic() {
            let policy = ssh_access::runtime()?;
            routes::tcp_route(&fleet, node, &state, policy.as_ref())?.ok_or_else(|| format!("{name} 没有可建立 TCP 连接的路由"))?
        } else {
            selected_route(&fleet, node, &selection, ssh_access::runtime()?.as_ref())?
        };
        let policy = ssh_access::runtime()?;
        let mut nodes = ssh_access::check_connection(&fleet, &node.name, Some(&route), policy.as_ref(), None)?;
        if let Some(p) = policy.as_ref().filter(|p| p.device(&node.name).is_some()) {
            ssh_access::identity(p, &config::load_node().name, "")?;
        }
        record = remember(&nodes, policy.as_ref())?;
        if !route.proxy_argv.is_empty() {
            // 显式逐段线路已经生成完整的第一跳命令。
            return Err(exec(&route.proxy_argv, true));
        }
        if !route.jump.is_empty() {
            let argv = match &policy {
                None => {
                    let host = if route.host.contains(':') { format!("[{}]", route.host) } else { route.host.clone() };
                    vec!["ssh".into(), "-o".into(), "ForwardAgent=no".into(), "-W".into(), format!("{host}:{}", route.port), route.jump.clone()]
                }
                Some(p) => routes::jump_argv(&fleet, &route, p, "", &node.name)?,
            };
            return Err(exec(&argv, true));
        }
        if route.kind == "parent" {
            // 容器 sshd 只在宿主机回环或容器内部可达：经 docker exec 启动 nc 接到父 SSH 通道。
            let port = node.raw.get("ssh_port").filter(|p| config::truthy(p)).and_then(|p| p.as_i64()).unwrap_or(22);
            let command = format!("exec nc -N 127.0.0.1 {port}");
            let argv = routes::route_argv(&fleet, node, &route, &command, &State::load(), policy.as_ref(), &mut nodes, &BTreeSet::new())?;
            return Err(exec(&argv, true));
        }
        let target = format!("{}:{}", route.host, route.port);
        let port = u16::try_from(route.port).map_err(|_| format!("端口无效：{}", route.port))?;
        if route.kind == "direct" {
            let stream = net::uplink_connect(&route.host, port, Duration::from_secs(15)).map_err(|e| util::os_error(&e, None))?;
            return Ok(net::relay(stream, &target, "本机网卡"));
        }
        Ok(net::proxy_main(&route.proxy, &route.host, &route.port.to_string(), false))
    })();
    if let Some(path) = record {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// `hb connect`：参数个数已由入口检查（1 或 2 个）。
pub fn connect_main(args: &[OsString], _all: &[OsString]) -> i32 {
    // 参数或环境变量不是 UTF-8 时按 py_arg 处理。
    let spec = args.get(1).map(|a| py_arg(a));
    match connect(&py_arg(&args[0]), spec.as_deref()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb connect：{e}");
            2
        }
    }
}

/// `hb via <节点> <命令行…>`：参数以空格拼成一行 shell，在节点上执行。
pub fn via_main(args: &[OsString]) -> i32 {
    if args.len() < 2 {
        eprintln!("用法：hb via <节点> <命令行>");
        return 2;
    }
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb via：{e}");
            return 2;
        }
    };
    let name = args[0].to_string_lossy();
    let Some(node) = fleet.host_by_name(&name) else {
        eprintln!("hb via：舰队中没有主机 {name}");
        return 2;
    };
    let line = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
    let mut record = None;
    let result = (|| -> Result<(), String> {
        let policy = ssh_access::runtime()?;
        let mut nodes = BTreeSet::new();
        let argv = crate::ssh_reuse::for_hc(|| routes::remote_argv(&fleet, &node.name, &line, &State::load(), policy.as_ref(), &mut nodes, &BTreeSet::new()))?;
        record = remember(&nodes, policy.as_ref())?;
        Err(exec(&argv, false))
    })();
    if let Some(path) = record {
        let _ = std::fs::remove_file(path);
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("hb via：{e}");
            2
        }
    }
}
