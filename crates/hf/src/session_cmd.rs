//! `hb session`、`hb session-machines`、`hb session-route`、`hb herdr`。
//!
//! 新建、挂载、启停、删除会话与打开 Herdr 会话在 session_write.rs，挂载待办在 mountjobs.rs。
//! fleet.toml 的改写经 tomlkit.rs；写法超出它的范围时在任何操作之前报错。

use std::ffi::OsString;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config;
use crate::{config_cmd, fleetgit, mountjobs, pyjson, pyos, session_write, sessions};

const ACTIONS: [&str; 8] = ["ls", "new", "mount", "rename", "start", "stop", "restart", "delete"];
const HELPS: [&str; 8] = [
    "列出本机与远端 Herdr 会话",
    "在本机或指定节点新建并启动命名会话，可选直接挂载到本机窗口",
    "把远程会话挂载到指定（或新建）本机窗口",
    "设置或清除会话的显示别名（仅改 hb 配置）",
    "启动会话",
    "停止会话",
    "重启会话",
    "一步停止并删除会话（默认清理挂载与别名引用）",
];

const MOUNT_HELP: &str = "usage: hb session mount [-h] --window WINDOW [--replace]\n                        [--open {terminal,app}]\n                        targets [targets ...]\n\npositional arguments:\n  targets               远程会话列表，格式为 节点/命名会话\n\noptions:\n  -h, --help            show this help message and exit\n  --window WINDOW, -w WINDOW\n                        目标本机窗口名（不存在则新建）\n  --replace             替换而非追加该本机窗口的挂载列表\n  --open {terminal,app}\n                        挂载后打开该本机窗口\n";

fn parse(parser: Parser, args: &[OsString]) -> Result<crate::args::Matches, i32> {
    parser.parse(args).map_err(|Exit::Code(code)| code)
}

/// 按字符数左对齐补齐。
fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn fail(text: &str) -> i32 {
    eprintln!("hb: {text}");
    1
}

pub fn session_main(args: &[OsString], _all: &[OsString]) -> i32 {
    // 操作名之前的选项在本级处理：-h 打印本级帮助，无法识别的暂存到子命令解析结束后一并报错。
    let top = Parser { prog: "hb session", description: "", args: vec![Arg::subcommand("action", &ACTIONS).subhelp(&HELPS)] };
    let args = match top.split_subcommand(args) {
        Ok(i) => &args[i..],
        Err(Exit::Code(code)) => return code,
    };
    let action = args[0].to_string_lossy().into_owned();
    match action.as_str() {
        "ls" => {
            let parser = Parser {
                prog: "hb session ls",
                description: "",
                args: vec![Arg::flag(&["--json"], "json", ""), Arg::flag(&["-a", "--all"], "all", "同时显示未运行的 default 会话")],
            };
            match parse(parser, &args[1..]) {
                Ok(m) => list(m.flag("json"), m.flag("all")).unwrap_or_else(|e| fail(&e)),
                Err(code) => code,
            }
        }
        "rename" => {
            let parser = Parser {
                prog: "hb session rename",
                description: "",
                args: vec![
                    Arg::positional("target", "会话标识：本机填 <会话名>，远端填 <节点>/<会话名>"),
                    Arg::positional("alias", "新显示别名").optional(),
                    Arg::flag(&["--clear"], "clear", "清除显示别名，恢复原名"),
                ],
            };
            match parse(parser, &args[1..]) {
                Ok(m) => rename(m.value("target").unwrap_or(""), m.value("alias").unwrap_or(""), m.flag("clear")),
                Err(code) => code,
            }
        }
        "new" => {
            let parser = Parser {
                prog: "hb session new",
                description: "",
                args: vec![
                    Arg::positional("name", "新会话名"),
                    Arg::option(&["--on"], "node", "目标节点名（省略表示本机）"),
                    Arg::option(&["--mount"], "mount", "挂载到的本机窗口名（不存在则新建）"),
                    Arg::option(&["--open"], "open", "完成后打开本机窗口").choices(&["terminal", "app"]),
                ],
            };
            match parse(parser, &args[1..]) {
                Ok(m) => new_session(m.value("name").unwrap_or(""), m.value("node").unwrap_or(""), m.value("mount").unwrap_or(""), m.value("open").unwrap_or(""))
                    .unwrap_or_else(|e| fail(&e)),
                Err(code) => code,
            }
        }
        "mount" => {
            // 这里的帮助给带值选项的每个写法都带上取值名（--window WINDOW, -w WINDOW），Parser 只写一次，所以单独输出。
            if args[1..].iter().take_while(|a| *a != "--").any(|a| a == "-h" || (a.len() >= 3 && "--help".starts_with(a.to_string_lossy().as_ref()))) {
                print!("{MOUNT_HELP}");
                return 0;
            }
            let parser = Parser {
                prog: "hb session mount",
                description: "",
                args: vec![
                    Arg::positional("targets", "远程会话列表，格式为 节点/命名会话").one_or_more(),
                    Arg::option(&["--window", "-w"], "window", "目标本机窗口名（不存在则新建）").required(),
                    Arg::flag(&["--replace"], "replace", "替换而非追加该本机窗口的挂载列表"),
                    Arg::option(&["--open"], "open", "挂载后打开该本机窗口").choices(&["terminal", "app"]),
                ],
            };
            match parse(parser, &args[1..]) {
                Ok(m) => mount(&m.values("targets"), m.value("window").unwrap_or(""), m.flag("replace"), m.value("open").unwrap_or(""))
                    .unwrap_or_else(|e| fail(&e)),
                Err(code) => code,
            }
        }
        _ => {
            let (prog, help) = match action.as_str() {
                "start" => ("hb session start", "会话标识：<会话名> 或 <节点>/<会话名>"),
                "stop" => ("hb session stop", "会话标识：<会话名> 或 <节点>/<会话名>"),
                "restart" => ("hb session restart", "会话标识：<会话名> 或 <节点>/<会话名>"),
                _ => ("hb session delete", "会话标识：<会话名> 或 <节点>/<会话名>"),
            };
            let mut options = vec![Arg::positional("target", help)];
            if action == "delete" {
                options.push(Arg::flag(&["--keep-refs"], "keep_refs", "保留 fleet.toml 中的挂载与别名引用"));
            }
            match parse(Parser { prog, description: "", args: options }, &args[1..]) {
                Ok(m) => control(&action, m.value("target").unwrap_or(""), m.flag("keep_refs")).unwrap_or_else(|e| fail(&e)),
                Err(code) => code,
            }
        }
    }
}

/// 打印操作结果：成功到 stdout 退出 0，失败到 stderr 退出 1。
fn report((ok, msg): (bool, String)) -> i32 {
    if ok {
        println!("{msg}");
        0
    } else {
        eprintln!("{msg}");
        1
    }
}

/// session start/stop/restart/delete
fn control(action: &str, target: &str, keep_refs: bool) -> Result<i32, String> {
    let (node, name) = parse_target(target)?;
    if action == "start" {
        return Ok(report(session_write::create_or_start(&node, &name)?));
    }
    // 删除后要按 tomlkit 的排版清理 fleet.toml；写法超出 tomlkit.rs 的改写范围时，在任何操作之前报错。
    if action == "delete" && !keep_refs && name != "default" {
        session_write::cleanup_check(&node, &name)?;
    }
    // 探测当前运行状态以支持 delete/restart 的一步执行
    let running = if node.is_empty() {
        sessions::herdr_sessions()?.iter().any(|s| s.name == name && s.running)
    } else {
        let fleet = config::load_fleet()?;
        let machine = fleet.node(&node).map(|n| n.hc().to_string()).ok_or_else(|| pyos::py_repr(&json!(node)))?;
        sessions::scan_remote(&fleet, &machine).unwrap_or_default().iter().any(|s| s.name == name && s.running)
    };
    Ok(report(match action {
        "stop" => session_write::stop(&node, &name)?,
        "restart" => session_write::restart(&node, &name, running)?,
        _ => session_write::delete_session(&node, &name, running, !keep_refs)?,
    }))
}

fn new_session(name: &str, on: &str, window: &str, open: &str) -> Result<i32, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let mut node = String::new();
    if !on.is_empty() {
        match fleet.host_by_name(on).filter(|h| fleet.node(&h.name).is_some()) {
            None => {
                eprintln!("舰队中没有节点 {}", pyos::py_repr(&json!(on)));
                return Ok(2);
            }
            Some(host) if host.name != me => node = host.name.clone(),
            Some(_) => {}
        }
    }
    let label = format!("{node}/{name}");
    if !window.is_empty() && !node.is_empty() {
        mountjobs::save_check(window, std::slice::from_ref(&label))?;
    }
    let (ok, msg) = session_write::create_or_start(&node, name)?;
    if report((ok, msg)) != 0 {
        return Ok(1);
    }
    if !window.is_empty() {
        if node.is_empty() {
            eprintln!("本机会话无需挂载到本机窗口");
            return Ok(2);
        }
        let msg = session_write::mount_to_window(window, &[label], true, true)?;
        println!("{msg}");
        if !open.is_empty() {
            session_write::open_window(window, open);
        }
    } else if !open.is_empty() && node.is_empty() {
        session_write::open_window(name, open);
    }
    Ok(0)
}

fn mount(targets: &[String], window: &str, replace: bool, open: &str) -> Result<i32, String> {
    let fleet = config::load_fleet()?;
    let mut normalized = Vec::new();
    for item in targets {
        let Some((node_raw, name)) = item.split_once('/') else {
            eprintln!("挂载目标 {} 必须为 节点/命名会话", pyos::py_repr(&json!(item)));
            return Ok(2);
        };
        let node = fleet.host_by_name(node_raw).map(|h| h.name.clone()).unwrap_or_else(|| node_raw.to_string());
        normalized.push(format!("{node}/{name}"));
    }
    let msg = session_write::mount_to_window(window, &normalized, !replace, true)?;
    println!("{msg}");
    if !open.is_empty() {
        session_write::open_window(window, open);
    }
    Ok(0)
}

fn list(as_json: bool, show_all: bool) -> Result<i32, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let (scanned, unreachable) = sessions::scan_sessions(&fleet, &me)?;
    let discovered: Vec<(&String, Vec<&sessions::Scanned>)> =
        scanned.iter().map(|(node, items)| (node, items.iter().filter(|s| show_all || s.running || s.name != "default").collect())).collect();
    let local: &[&sessions::Scanned] = discovered.iter().find(|(n, _)| n.is_empty()).map(|(_, items)| items.as_slice()).unwrap_or(&[]);
    let mounts: Vec<(String, Vec<sessions::MountState>)> =
        local.iter().map(|s| (s.name.clone(), sessions::mount_states(&s.name, &fleet, Some(&scanned), &unreachable))).collect();
    let mounts_of = |name: &str| mounts.iter().rev().find(|(n, _)| n == name).map(|(_, m)| m.as_slice()).unwrap_or(&[]);
    if as_json {
        let mut payload = Map::new();
        for (node, items) in &discovered {
            let owner = if node.is_empty() { me.clone() } else { node.to_string() };
            let rows: Vec<Value> = items
                .iter()
                .map(|s| {
                    let mut row = Map::new();
                    row.insert("node".into(), json!(owner));
                    row.insert("name".into(), json!(s.name));
                    row.insert("alias".into(), json!(fleet.session_alias(node, &s.name, &me)));
                    row.insert("running".into(), json!(s.running));
                    row.insert("summary".into(), json!(s.summary()));
                    if node.is_empty() {
                        let list: Vec<Value> = mounts_of(&s.name)
                            .iter()
                            .map(|m| {
                                json!({"target": m.label, "display": sessions::mount_label(&fleet, &m.node, &m.remote), "state": m.state,
                                       "synced": m.synced})
                            })
                            .collect();
                        row.insert("mounts".into(), Value::Array(list));
                    }
                    Value::Object(row)
                })
                .collect();
            payload.insert(owner, Value::Array(rows));
        }
        println!("{}", pyjson::dumps_indent(&Value::Object(payload), 2));
        return Ok(0);
    }
    for (node, items) in &discovered {
        let title = match fleet.host(node).filter(|_| !node.is_empty()) {
            Some(host) => host.display_name().to_string(),
            None => format!("{me}（本机）"),
        };
        println!("{title}:");
        if items.is_empty() {
            println!("{}", if unreachable.contains(node.as_str()) { "  （查询失败，无法确认会话）" } else { "  （无会话）" });
            continue;
        }
        for s in items {
            let alias = fleet.session_alias(node, &s.name, &me);
            let shown = if alias.is_empty() { s.name.clone() } else { format!("{alias} ({})", s.name) };
            println!("  {}  {}", pad(&shown, 24), s.summary());
            if node.is_empty() {
                for m in mounts_of(&s.name) {
                    println!("    ⇢ {}  {}", pad(&sessions::mount_label(&fleet, &m.node, &m.remote), 22), m.status_text());
                }
            }
        }
    }
    Ok(0)
}

/// <会话名> → ('', 会话名)；<节点>/<会话名> → (规范节点名，本机为 '', 会话名)。
fn parse_target(target: &str) -> Result<(String, String), String> {
    let Some((raw_node, name)) = target.split_once('/') else { return Ok((String::new(), target.to_string())) };
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let node = fleet.host_by_name(raw_node).map(|h| h.name.clone()).unwrap_or_else(|| raw_node.to_string());
    Ok((if node == me { String::new() } else { node }, name.to_string()))
}

fn rename(target: &str, alias: &str, clear: bool) -> i32 {
    let alias = if clear { "" } else { alias };
    // 去掉首尾空白：Unicode 空白，另含 \x1c–\x1f。
    let cleaned = alias.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    let (node, name) = match parse_target(target) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if !clear && cleaned.is_empty() {
        eprintln!("请提供新显示别名，或使用 --clear 清除别名");
        return 2;
    }
    if name != "default" && !sessions::is_named_session(&name) {
        return fail(&format!("无效的 Herdr 会话名：{}", pyos::py_repr(&json!(name))));
    }
    // 别名过长或含控制字符：不写入，退出 1。
    if !cleaned.is_empty() && (cleaned.chars().count() > 64 || cleaned.chars().any(|c| (c as u32) < 32)) {
        return fail("显示别名不能超过 64 个字符，且不能包含控制字符");
    }
    match set_session_alias(&node, &name, cleaned) {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => fail(&e),
    }
}

/// 在 fleet.toml 的 [session_aliases] 中设置或清除别名并提交（经 tomlkit.rs 改写）；
/// 文档的写法超出 tomlkit.rs 的改写范围时在写入之前报错。
pub fn set_session_alias(node: &str, name: &str, cleaned: &str) -> Result<String, String> {
    use crate::tomlkit::{self as tk, Document, PyVal};
    let owner = if node.is_empty() { config::load_node().name } else { node.to_string() };
    let key = format!("{owner}/{name}");
    let _lock = fleetgit::config_lock()?;
    let mut doc = match config_cmd::read_fleet_text() {
        Ok(text) => Document::parse(&text).map_err(|e| config_cmd::toml_unsupported(&e.0))?,
        Err(_) => Document::empty(),
    };
    let edited = (|| -> tk::Res<Result<(String, String), String>> {
        let mut root = doc.root_view();
        let has_node = match doc.get(&root, "nodes")? {
            None => false,
            Some(nodes) if doc.is_dict(&nodes) => doc.contains(&nodes, &owner),
            Some(_) => return Err(tk::Unsupported("nodes".into())),
        };
        if !has_node {
            return Ok(Err(format!("舰队中没有节点 {}", pyos::py_repr(&json!(owner)))));
        }
        let existing = doc.get(&root, "session_aliases")?.filter(|v| doc.is_dict(v));
        if !cleaned.is_empty() {
            let mut aliases = match existing {
                Some(v) => v,
                None => {
                    doc.set(&mut root, "session_aliases", tk::new_table(None))?;
                    doc.get(&root, "session_aliases")?.unwrap()
                }
            };
            doc.set(&mut aliases, &key, PyVal::Str(cleaned.to_string()))?;
            Ok(Ok((format!("已将 {key} 的显示名设为 {cleaned}"), format!("会话 {key} 别名设为 {cleaned}"))))
        } else {
            if let Some(mut aliases) = existing {
                if doc.contains(&aliases, &key) {
                    doc.del(&mut aliases, &key)?;
                    if doc.is_empty(&aliases) {
                        doc.del(&mut root, "session_aliases")?;
                    }
                }
            }
            Ok(Ok((format!("已清除 {key} 的显示别名"), format!("清除会话 {key} 别名"))))
        }
    })();
    let (msg, commit_msg) = edited.map_err(|e| config_cmd::toml_unsupported(&e.0))??;
    config_cmd::save_doc(&doc.dumps())?;
    if fleetgit::is_repo() && fleetgit::git(&["diff", "--quiet", "HEAD", "--", "fleet.toml"], false, 60)?.code != 0 {
        let me = config::load_node().name;
        fleetgit::git(&["-c", &format!("user.name=hb@{me}"), "-c", "user.email=hb@localhost", "commit", "-q", "-m", &commit_msg, "--", "fleet.toml"], true, 60)?;
    }
    Ok(msg)
}

pub fn machines_main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb session-machines",
        description: "",
        args: vec![Arg::positional("session", ""), Arg::positional("machines", "").zero_or_more(), Arg::flag(&["--show"], "show", "")],
    };
    let m = match parse(parser, args) {
        Ok(m) => m,
        Err(code) => return code,
    };
    if !m.flag("show") && !m.values("machines").is_empty() {
        let session = m.value("session").unwrap_or("");
        return match mountjobs::save(session, &m.values("machines"), false, None) {
            Ok(id) => print_lines(mountjobs::wait(session, &id)),
            Err(e) => fail(&e),
        };
    }
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => return fail(&e),
    };
    let me = config::load_node().name;
    let labels: Vec<String> = sessions::wanted(m.value("session").unwrap_or(""), &fleet, &me).into_iter().map(|(l, _, _)| l).collect();
    println!("{}", if labels.is_empty() { "（无）".to_string() } else { labels.join(" ") });
    0
}

pub fn route_main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb session-route",
        description: "",
        args: vec![
            Arg::positional("session", ""),
            Arg::positional("mount", "").optional(),
            Arg::positional("route", "auto、direct、clash、tailscale、parent 或 via:<跳板>[/<首跳>/<出站>]").optional(),
            Arg::flag(&["--probe"], "probe", "测量该挂载的全部候选线路"),
        ],
    };
    let m = match parse(parser, args) {
        Ok(m) => m,
        Err(code) => return code,
    };
    let session = m.value("session").unwrap_or("");
    let mount = m.value("mount").unwrap_or("");
    let route = m.value("route").unwrap_or("");
    if !mount.is_empty() && m.flag("probe") {
        // 逐条测量该挂载的候选线路，逐行输出。
        let fleet = match config::load_fleet() {
            Ok(f) => f,
            Err(e) => return fail(&e),
        };
        let ok = crate::mountroutes::probe_all(&fleet, session, mount, &mut |line| println!("{line}"));
        return if ok { 0 } else { 1 };
    }
    config::hold_warnings();
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            config::release_warnings(true);
            return fail(&e);
        }
    };
    let me = config::load_node().name;
    if !mount.is_empty() && !route.is_empty() {
        let labels: Vec<String> = sessions::wanted(session, &fleet, &me).into_iter().map(|(l, _, _)| l).collect();
        if labels.iter().any(|l| l == mount) {
            config::release_warnings(true);
            let routes = [(mount.to_string(), route.to_string())];
            return match mountjobs::save(session, &labels, false, Some(&routes)) {
                Ok(id) => print_lines(mountjobs::wait(session, &id)),
                Err(e) => fail(&e),
            };
        }
        config::release_warnings(true);
        eprintln!("会话 {session} 没有挂载 {mount}；先用 hb session-machines 挂载");
        return 2;
    }
    config::release_warnings(true);
    let rows = sessions::describe(session, &fleet, &me);
    if mount.is_empty() {
        for row in rows {
            println!("{row}");
        }
        return 0;
    }
    let prefix = format!("{mount}  ");
    let matched: Vec<&String> = rows.iter().filter(|r| r.starts_with(&prefix)).collect();
    if matched.is_empty() {
        println!("会话 {session} 没有挂载 {mount}");
    }
    for row in matched {
        println!("{row}");
    }
    0
}

/// `hb herdr [会话]`：同步挂载后以会话专属的客户端状态连接。
pub fn herdr_main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb herdr", description: "", args: vec![Arg::positional("session", "").optional()] };
    let m = match parse(parser, args) {
        Ok(m) => m,
        Err(code) => return code,
    };
    session_write::open_session(m.value("session").unwrap_or("default")).unwrap_or_else(|e| fail(&e))
}

/// 逐行输出非空说明。
fn print_lines(notes: Result<Vec<String>, String>) -> i32 {
    match notes {
        Ok(notes) => {
            for note in notes.iter().filter(|n| !n.is_empty()) {
                println!("{note}");
            }
            0
        }
        Err(e) => fail(&e),
    }
}
