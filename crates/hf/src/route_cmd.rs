//! `hb route [ls|probe|pin|unpin] [节点] [线路] [--json]`。
//! probe 先逐节点做 SSH 握手探测（route_probe::probe_node）并保存 routes.json，再并行测速各线路。

use std::ffi::OsString;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node};
use crate::routes::{self, Route, State};
use crate::speedtest::SpeedResult;
use crate::{pyjson, route_probe};

fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

/// {pid: (ppid, 参数)}。
fn process_table() -> Vec<(i32, i32, Vec<String>)> {
    let mut table = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.filter_map(Result::ok) {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            let Some(ppid) = stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)).and_then(|p| p.parse().ok()) else { continue };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else { continue };
            let args = cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
            table.push((pid, ppid, args));
        }
        return table;
    }
    if let Ok(out) = std::process::Command::new("ps").args(["-axo", "pid=,ppid=,command="]).output() {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let (Ok(pid), Ok(ppid)) = (parts[0].parse(), parts[1].parse()) {
                    table.push((pid, ppid, parts[2..].iter().map(|s| s.to_string()).collect()));
                }
            }
        }
    }
    table
}

/// 进程本身是一次 hb 调用时返回 hb 之后的参数。
pub fn hf_call(args: &[String]) -> Vec<String> {
    let is_hf = |w: &str| matches!(w.rsplit('/').next(), Some("hb"));
    let Some(first) = args.first() else { return vec![] };
    if is_hf(first) {
        return args[1..].to_vec();
    }
    let name = first.rsplit('/').next().unwrap_or("");
    if name.starts_with("python") && args.len() > 1 && is_hf(&args[1]) {
        return args[2..].to_vec();
    }
    if matches!(name, "sh" | "bash" | "dash" | "zsh") && args.len() > 2 && args[1] == "-c" {
        let Ok(mut words) = routes::shlex_split(&args[2]) else { return vec![] };
        if words.first().is_some_and(|w| w == "exec") {
            words.remove(0);
        }
        if words.first().is_some_and(|w| is_hf(w)) {
            return words[1..].to_vec();
        }
    }
    vec![]
}

fn transport_target(args: &[String]) -> String {
    let call = hf_call(args);
    if call.len() >= 2 && call[0] == "via" {
        return call[1].clone();
    }
    if call.len() == 2 && call[0] == "connect" {
        return call[1].strip_suffix(".hf").unwrap_or(&call[1]).to_string();
    }
    String::new()
}

/// 结束按自动选路经过该节点的连接，hc 与 Herdr 会用新选中的路重连。
pub fn reconnect_via(node: &str) -> usize {
    let mut names = vec![node.to_string()];
    if let Ok(fleet) = config::load_fleet() {
        names.extend(fleet.nodes.iter().filter(|n| n.raw.get("parent").and_then(Value::as_str) == Some(node)).map(|n| n.name.clone()));
    }
    let table = process_table();
    let me = std::process::id() as i32;
    let matched: Vec<i32> = table.iter().filter(|(pid, _, args)| *pid != me && names.contains(&transport_target(args))).map(|(pid, _, _)| *pid).collect();
    let parent = |pid: i32| table.iter().find(|(p, _, _)| *p == pid).map(|(_, pp, _)| *pp).unwrap_or(0);
    let roots: Vec<i32> = matched.iter().copied().filter(|pid| !matched.contains(&parent(*pid))).collect();
    for root in &roots {
        let mut order = Vec::new();
        fn walk(table: &[(i32, i32, Vec<String>)], pid: i32, order: &mut Vec<i32>) {
            for (child, _, _) in table.iter().filter(|(_, pp, _)| *pp == pid) {
                walk(table, *child, order);
                order.push(*child);
            }
        }
        walk(&table, *root, &mut order);
        order.push(*root);
        for pid in order {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
    roots.len()
}

/// 并行（至多 4 路）测量各节点的 ssh、tailscale、jump 线路；失败且没有错误说明的不列出。
fn measure_all(fleet: &Fleet, hosts: &[&Node]) -> Vec<((String, String), Result<SpeedResult, String>)> {
    let jobs: Vec<(&Node, Route)> = hosts
        .iter()
        .flat_map(|node| routes::routes_here(fleet, node).into_iter().map(move |r| (*node, r)))
        .filter(|(_, r)| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump") && !r.host.is_empty())
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<((String, String), Result<SpeedResult, String>)>>> = std::sync::Mutex::new((0..jobs.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..jobs.len().min(4) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some((node, route)) = jobs.get(index) else { return };
                let mut errors: Vec<String> = Vec::new();
                let result = route_probe::probe_route(fleet, node, route, route_probe::MEASURE_TIMEOUT, crate::speedtest::SAMPLE_COUNT, true, &mut |e| errors.push(e));
                let key = (node.name.clone(), route.name.clone());
                let value = match result {
                    Some(r) => Some((key, Ok(r))),
                    None => errors.into_iter().next().filter(|e| !e.is_empty()).map(|e| (key, Err(e))),
                };
                results.lock().unwrap()[index] = value;
            });
        }
    });
    results.into_inner().unwrap().into_iter().flatten().collect()
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb route",
        description: "",
        args: vec![
            Arg::positional("action", "").choices(&["ls", "probe", "pin", "unpin"]).optional(),
            Arg::positional("node", "").optional(),
            Arg::positional("route", "").optional(),
            Arg::flag(&["--json"], "json", "ls 时输出 JSON"),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let action = m.value("action").unwrap_or("ls");
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let mut state = State::load();
    let target = match m.value("node") {
        Some(name) => match fleet.host_by_name(name) {
            Some(n) => Some(n),
            None => {
                eprintln!("舰队中没有主机 {name}");
                return 2;
            }
        },
        None => None,
    };
    if action == "pin" || action == "unpin" {
        let Some(target) = target else {
            eprintln!("需要指定节点");
            return 2;
        };
        let route = if action == "pin" { m.value("route") } else { None };
        state.node(&target.name)["pinned"] = route.map(|r| json!(r)).unwrap_or(Value::Null);
        if let Err(e) = state.save() {
            eprintln!("hb: {}", crate::util::os_error(&e, None));
            return 1;
        }
        reconnect_via(&target.name);
        let what = match route.filter(|r| !r.is_empty()) {
            Some(r) => format!("钉住 {r}"),
            None => "恢复自动选择".into(),
        };
        println!("{}：{what}", target.display_name());
        return 0;
    }
    let hosts: Vec<&Node> = match target {
        Some(t) => vec![t],
        None => routes::probe_order(&fleet).into_iter().chain(fleet.ssh_hosts.iter()).collect(),
    };
    if m.flag("json") {
        let rows: Vec<Value> = hosts
            .iter()
            .map(|node| {
                let entry = state.entry(&node.name);
                let list = routes::routes_here(&fleet, node);
                json!({
                    "node": node.name, "alias": node.alias, "current": routes::choose(&list, &entry), "pinned": entry.get("pinned").cloned().unwrap_or(Value::Null),
                    "routes": list.iter().map(|r| {
                        let mut row = json!({"name": r.name, "type": r.kind, "latency_ms": routes::latency(&routes::history_of(&entry, &r.name))});
                        // 只有声明了才多这两个键，没用到新字段的舰队输出不变。
                        if r.priority != 0 {
                            row["priority"] = json!(r.priority);
                        }
                        if !r.requires_role.is_empty() {
                            row["requires_role"] = json!(r.requires_role);
                        }
                        row
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
        return 0;
    }
    // 显式探测同时展示稳定交互质量；后台选路仍只用轻量 TCP 探测。
    let mut measured: Vec<((String, String), Result<SpeedResult, String>)> = Vec::new();
    if action == "probe" {
        for node in &hosts {
            route_probe::probe_node(&fleet, node, &mut state);
        }
        if let Err(e) = state.save() {
            eprintln!("hb: {}", crate::util::os_error(&e, None));
            return 1;
        }
        measured = measure_all(&fleet, &hosts);
        // 测速结果写成质量数据，之后的自动选路据此比较冷启动和下行吞吐；写完按新数据重算当前选择。
        let now = crate::util::now();
        for ((node, route), result) in &measured {
            if let Ok(result) = result {
                if let Some(q) = route_probe::quality_of_result(result) {
                    if let Err(e) = State::save_quality(node, route, routes::quality_record(Some(q), now)) {
                        eprintln!("hb: {}", crate::util::os_error(&e, Some(&State::quality_path())));
                    }
                }
            }
        }
        state = State::load();
        for node in &hosts {
            let list = routes::routes_here(&fleet, node);
            let chosen = routes::choose(&list, &state.entry(&node.name));
            state.node(&node.name)["current"] = json!(chosen);
        }
        if let Err(e) = state.save() {
            eprintln!("hb: {}", crate::util::os_error(&e, None));
            return 1;
        }
    }
    let now = crate::util::now();
    for node in hosts {
        let entry = state.entry(&node.name);
        let all = routes::routes_for(&fleet, node);
        let local_roles = routes::local_roles(&fleet);
        let list = routes::routes_here(&fleet, node);
        let current = routes::choose(&list, &entry);
        let mark = if entry.get("pinned").is_some_and(config::truthy) { "（钉住）" } else { "（自动）" };
        println!("{}  当前：{current}{mark}", node.display_name());
        for r in &all {
            if let Some(reason) = routes::missing_role(r, &local_roles).filter(|_| list.iter().all(|l| l.name != r.name)) {
                println!("    {} {} 不适用：{reason}  {}", pad(&r.name, 14), pad(&r.kind, 10), r.describe());
                continue;
            }
            let hist = routes::history_of(&entry, &r.name);
            // 同名线路：成功的结果优先，同类以后提交的为准（与按键存入两个字典一致）。
            let same = |key: &(String, String)| key.0 == node.name && key.1 == r.name;
            let quality = measured.iter().rev().find(|(key, v)| same(key) && v.is_ok()).or_else(|| measured.iter().rev().find(|(key, _)| same(key))).map(|(_, v)| v);
            let stat = if let Some(Ok(result)) = quality {
                result.summary()
            } else if let Some(Err(error)) = quality {
                format!("测速失败：{error}")
            } else if hist.is_empty() {
                "—".to_string()
            } else {
                match routes::latency(&hist) {
                    Some(ms) if routes::healthy(&hist) => format!("{ms:.0}ms"),
                    _ => "不可达".into(),
                }
            };
            // 本次没有新测速时，补上上次存下的质量数据，方便看出为什么选了这条。
            let stat = match routes::quality_text(&entry, &r.name, now).filter(|_| quality.is_none()) {
                Some(text) => format!("{stat} · {text}"),
                None => stat,
            };
            let tag = if r.priority != 0 { format!("（优先级 {}）", r.priority) } else { String::new() };
            println!("  {} {} {} {stat}  {}{tag}", if r.name == current { "›" } else { " " }, pad(&r.name, 14), pad(&r.kind, 10), r.describe());
        }
    }
    0
}
