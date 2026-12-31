//! `hb spawn`：为 agent 开一个用户看得见的会话。
//!
//! 终端由 hc 持有，并挂在调用者下面（调用者退出后终端仍保留），之后照常用 hc send/wait/read 交互。
//! 在 Herdr 中时，在当前（或指定）工作区新开标签 attach 到它；pane-shell 会补上 herdr-app 的 space/tab 标签，
//! 所以 TUI 和 herdr-app 都能看到。参数与输出是 hb skill 对外说明的约定，不能随意改动。

use std::ffi::OsString;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::agents::{self, Agent};
use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::{apply, hc, pane, pyjson, pyos, ssh_manage};

const L_SPAWN_BY: &str = "hf.spawn.by";

struct Plan {
    argv: Vec<String>,
    agent: String,
    /// 需要启动后再 hc send 的首条任务。
    pending_task: String,
    /// 首条任务已随启动参数交给 agent。
    task_in_argv: bool,
    /// 终端意外中断后由 hc 原地恢复。只给 agent 和交互 shell：普通命令被杀后会留下一个没人用的 shell。
    keep: bool,
}

/// (hc 机器名或 None, 登记名, 显示名)。别名和登记名都接受，连接一律用登记身份。
fn resolve_target(fleet: Option<&Fleet>, name: Option<&str>, local: &str) -> (Option<String>, String, String) {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        let host = fleet.and_then(|f| f.host(local));
        return (None, local.to_string(), host.map_or(local.to_string(), |h| h.display_name().to_string()));
    };
    let Some(host) = fleet.and_then(|f| f.host_by_name(name)) else {
        // 只登记在 hc 中的机器（如本机的工作区容器）。
        return (Some(name.to_string()), name.to_string(), name.to_string());
    };
    if host.name == local {
        return (None, host.name.clone(), host.display_name().to_string());
    }
    (Some(host.hc().to_string()), host.name.clone(), host.display_name().to_string())
}

/// 把首条任务转成启动参数；None 表示该 agent 需要启动后再发送（agents.prompt_args）。
fn prompt_args(agent: &Agent, task: &str) -> Option<Vec<String>> {
    if task.is_empty() {
        return Some(vec![]);
    }
    if agent.prompt == "positional" {
        return Some(vec![task.to_string()]);
    }
    if agent.prompt.starts_with('-') {
        return Some(vec![agent.prompt.clone(), task.to_string()]);
    }
    None
}

/// 组装终端里要运行的命令：command 形如 [agent, 参数…, 任务]、['--', 命令…] 或 []（shell）。
fn build_plan(command: &[String], agents: &[Agent], machine: Option<&str>, hf_exe: &str, site: &str) -> Plan {
    let plain = |argv: &[String]| Plan { argv: argv.to_vec(), agent: String::new(), pending_task: String::new(), task_in_argv: false, keep: argv.is_empty() };
    if command.is_empty() {
        return plain(&[]);
    }
    if command[0] == "--" {
        return plain(&command[1..]);
    }
    let Some(agent) = agents::find(agents, &command[0]) else {
        return plain(command); // 不是 agent：当作普通命令
    };
    let mut rest: Vec<String> = command[1..].to_vec();
    let mut task = String::new();
    if rest.last().is_some_and(|t| !t.starts_with('-')) {
        task = rest.pop().unwrap();
    }
    let (extra, pending) = match prompt_args(agent, &task) {
        Some(extra) => (extra, String::new()),
        None => (vec![], task.clone()),
    };
    // 远端用登录 PATH 里的 hb；本机用正式安装的 hb，避免记下开发 venv 的路径。
    let exe = if machine.is_some() { "hb".to_string() } else { hf_exe.to_string() };
    let mut argv = vec![exe, "launch".into(), "--in-hc".into()];
    if !site.is_empty() {
        argv.extend(["--relay-site".to_string(), site.to_string()]);
    }
    argv.push(command[0].clone());
    argv.extend(rest);
    argv.extend(extra);
    Plan { argv, agent: agent.name.clone(), task_in_argv: !task.is_empty() && pending.is_empty(), pending_task: pending, keep: true }
}

/// 在 hc 中后台启动程序，返回终端地址（程序退出后保留终端）。Err 为 HcError 的说明。
#[allow(clippy::too_many_arguments)]
fn run_bg(argv: &[String], labels: &[(&str, String)], cwd: Option<&str>, on: Option<&str>, name: Option<&str>, parent: Option<&str>, outlive: bool, keep: bool) -> Result<String, String> {
    let exe = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let mut args: Vec<String> = vec![exe.to_string_lossy().into_owned(), "run".into(), "--bg".into(), "--json".into()];
    match parent {
        Some(p) => args.extend(["--parent".into(), p.to_string()]),
        None => args.push("--no-parent".into()),
    }
    if parent.is_some() && outlive {
        args.push("--outlive-parent".into());
    }
    if keep {
        args.push("--keep".into());
    }
    for (flag, value) in [("--cwd", cwd), ("--on", on), ("--name", name)] {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            args.extend([flag.to_string(), v.to_string()]);
        }
    }
    for (k, v) in labels {
        args.extend(["--label".to_string(), format!("{k}={v}")]);
    }
    if !argv.is_empty() {
        args.push("--".into());
        args.extend(argv.iter().cloned());
    }
    match hc::run(&args, Duration::from_secs(30), None) {
        Some(o) if o.status.success() => {
            let data: Value = serde_json::from_slice(&o.stdout).map_err(|e| format!("hc run 输出无效：{e}"))?;
            match data.get("address") {
                Some(Value::String(s)) => Ok(s.clone()),
                Some(v) => Ok(pyos::py_str(v)),
                None => Err("hc run 输出缺少 address".into()),
            }
        }
        Some(o) => Err(format!("hc run 失败：{}", String::from_utf8_lossy(&o.stderr).trim())),
        None => Err("hc run 失败：超时".into()),
    }
}

/// (socket, 会话名)。未指定时用当前窗格所在会话。
fn session_socket(session: Option<&str>) -> Result<(String, String), String> {
    if let Some(session) = session.filter(|s| !s.is_empty()) {
        for (name, socket, running) in apply::herdr_sessions() {
            if name == session {
                if !running {
                    return Err(format!("Herdr 会话 {session} 未运行"));
                }
                return Ok((socket, name));
            }
        }
        return Err(format!("本机没有 Herdr 会话 {session}"));
    }
    let sock = std::env::var("HERDR_SOCKET_PATH").unwrap_or_default();
    if sock.is_empty() {
        return Ok((String::new(), String::new()));
    }
    let name = pane::session_name_from_socket(&sock);
    Ok((sock, name))
}

const HERDR_TIMEOUT: Duration = Duration::from_secs(5);

fn workspace_id(socket: &str, workspace: Option<&str>) -> Result<String, String> {
    let Some(workspace) = workspace.filter(|w| !w.is_empty()) else {
        return Ok(std::env::var("HERDR_WORKSPACE_ID").unwrap_or_default());
    };
    let reply = pane::herdr_call(socket, "session.snapshot", json!({}), HERDR_TIMEOUT)?;
    let snap = reply.get("snapshot").cloned().unwrap_or(reply);
    for ws in snap.get("workspaces").and_then(Value::as_array).into_iter().flatten() {
        let id = pyos::py_str(ws.get("workspace_id").unwrap_or(&Value::Null));
        let label = match ws.get("label") {
            Some(v) if config::truthy(v) => pyos::py_str(v),
            _ => String::new(),
        };
        if workspace == id || workspace == label {
            return Ok(id);
        }
    }
    Err(format!("Herdr 会话中没有工作区 {workspace}"))
}

/// 在 Herdr 中新开标签 attach 到终端，返回 (会话, 工作区, 标签)；不在 Herdr 中返回空。
pub fn open_tab(address: &str, label: &str, session: Option<&str>, workspace: Option<&str>, focus: bool) -> Result<(String, String, String), String> {
    let (sock, name) = session_socket(session)?;
    if sock.is_empty() {
        return Ok(Default::default());
    }
    let mut params = json!({"label": label, "focus": focus, "env": {"HB_ATTACH": address}});
    let has_workspace = workspace.is_some_and(|w| !w.is_empty());
    let has_session = session.is_some_and(|s| !s.is_empty());
    let ws = if has_workspace || !has_session { workspace_id(&sock, workspace)? } else { String::new() };
    if !ws.is_empty() {
        params["workspace_id"] = json!(ws);
    }
    let reply = pane::herdr_call(&sock, "tab.create", params, HERDR_TIMEOUT)?;
    let reply = if config::truthy(&reply) { reply } else { json!({}) };
    let tab = match reply.get("tab") {
        Some(t @ Value::Object(_)) => t.clone(),
        _ => reply,
    };
    let text = |key: &str| tab.get(key).filter(|v| config::truthy(v)).map(pyos::py_str);
    Ok((name, text("workspace_id").unwrap_or(ws), text("tab_id").unwrap_or_default()))
}

fn send(address: &str, task: &str) -> Map<String, Value> {
    match hc::call(&["send", address, task], Duration::from_secs(90)) {
        Ok(_) => [("sent".to_string(), json!(true)), ("via".to_string(), json!("send"))].into_iter().collect(),
        Err(e) => [("sent".to_string(), json!(false)), ("reason".to_string(), json!(e))].into_iter().collect(),
    }
}

struct Options<'a> {
    on: Option<&'a str>,
    cwd: Option<&'a str>,
    name: Option<&'a str>,
    label: Option<&'a str>,
    session: Option<&'a str>,
    workspace: Option<&'a str>,
    focus: bool,
    keep: bool,
    site: &'a str,
}

/// Herdr 标签名：优先 --label，其次 --name，再取 agent 名和终端地址。
fn tab_label(label: Option<&str>, name: Option<&str>, agent: &str, address: &str) -> String {
    [label.unwrap_or(""), name.unwrap_or(""), agent, address].into_iter().find(|s| !s.is_empty()).unwrap_or("").to_string()
}

fn spawn(command: &[String], o: &Options) -> Result<Map<String, Value>, String> {
    let fleet = config::load_fleet().ok(); // 未接入舰队时仍可在本机使用
    let agents = fleet.as_ref().map_or_else(agents::defaults, |f| f.agents.clone());
    let local = config::load_node().name;
    let (machine, node, alias) = resolve_target(fleet.as_ref(), o.on, &local);
    let plan = build_plan(command, &agents, machine.as_deref(), &ssh_manage::stable_hf(), o.site);
    let caller = std::env::var("HC_TERMINAL_ID").ok().filter(|c| !c.is_empty());
    let labels: Vec<(&str, String)> = caller.iter().map(|c| (L_SPAWN_BY, c.clone())).collect();
    let here = || std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).map_err(|e| crate::util::os_error(&e, None));
    let workdir = match o.cwd.filter(|c| !c.is_empty()) {
        Some(c) => Some(c.to_string()),
        None if machine.is_none() => Some(here()?),
        None => None,
    };
    let keep = plan.keep || o.keep;
    let address = match run_bg(&plan.argv, &labels, workdir.as_deref(), machine.as_deref(), o.name, caller.as_deref(), true, keep) {
        Ok(a) => a,
        // 跨机器时 hc 可能不接受本机终端作为父终端，退回无父终端。
        Err(_) if caller.is_some() => run_bg(&plan.argv, &labels, workdir.as_deref(), machine.as_deref(), o.name, None, false, keep)?,
        Err(e) => return Err(e),
    };
    let label = tab_label(o.label, o.name, &plan.agent, &address);
    let (mut session, mut workspace, mut tab, mut note) = (String::new(), String::new(), String::new(), String::new());
    match open_tab(&address, &label, o.session, o.workspace, o.focus) {
        Ok((s, w, t)) => (session, workspace, tab) = (s, w, t),
        Err(e) => note = format!("未能在 Herdr 中开标签：{e}"),
    }
    let visible = if !tab.is_empty() || !session.is_empty() {
        "tui+app"
    } else {
        if note.is_empty() {
            note = "不在 Herdr 中：终端只在看板会话页和 hc ls 中可见".into();
        }
        "board-only"
    };
    let first_message = if !plan.pending_task.is_empty() {
        send(&address, &plan.pending_task)
    } else if plan.task_in_argv {
        [("sent".to_string(), json!(true)), ("via".to_string(), json!("launch"))].into_iter().collect()
    } else {
        Map::new()
    };
    let mut result = Map::new();
    result.insert("address".into(), json!(address));
    result.insert("machine".into(), json!(machine.unwrap_or(node)));
    result.insert("alias".into(), json!(alias));
    result.insert("agent".into(), json!(plan.agent));
    result.insert("session".into(), json!(session));
    result.insert("workspace".into(), json!(workspace));
    result.insert("tab".into(), json!(tab));
    result.insert("visible".into(), json!(visible));
    result.insert("first_message".into(), Value::Object(first_message));
    result.insert("note".into(), json!(note));
    Ok(result)
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb spawn",
        description: "",
        args: vec![
            Arg::option(&["--on"], "on", "目标节点（别名或登记名），默认本机"),
            Arg::option(&["--cwd"], "cwd", "工作目录，默认当前目录（远端默认 home）"),
            Arg::option(&["--name"], "name", "hc 终端名（1-32 位 a-z 0-9 - _ .），未给 --label 时同时作为标签名"),
            Arg::option(&["--label"], "label", "Herdr 标签名，可含中文和空格；默认取 --name"),
            Arg::option(&["--session"], "session", "本机 Herdr 会话名，默认当前窗格所在会话"),
            Arg::option(&["--workspace"], "workspace", "工作区名或 ID，默认当前工作区"),
            Arg::flag(&["--focus"], "focus", "切换到新标签（默认不抢焦点）"),
            Arg::flag(&["--keep"], "keep", "普通命令意外中断或机器重启后，原地换上 shell 保留终端（agent 和 shell 总是保留）"),
            Arg::option(&["--relay-site"], "site", "用扩展提供的指定站点启动 agent"),
            Arg::flag(&["--json"], "json", ""),
            Arg::positional("command", "<agent> [参数…] [任务]，或 -- <命令…>；不填则开 shell").remainder(),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let options = Options {
        on: m.value("on"),
        cwd: m.value("cwd"),
        name: m.value("name"),
        label: m.value("label"),
        session: m.value("session"),
        workspace: m.value("workspace"),
        focus: m.flag("focus"),
        keep: m.flag("keep"),
        site: m.value("site").unwrap_or(""),
    };
    let result = match spawn(&m.values("command"), &options) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("hb spawn：{e}");
            return 1;
        }
    };
    if m.flag("json") {
        println!("{}", pyjson::dumps_indent(&Value::Object(result), 2));
        return 0;
    }
    let get = |k: &str| result.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let where_ = match get("visible").as_str() {
        "tui+app" => format!("已在 Herdr 会话 {} 新开标签", get("session")),
        "board-only" => "未开标签".into(),
        _ => String::new(),
    };
    println!("{}（{}）{where_}", get("address"), get("alias"));
    if !get("note").is_empty() {
        println!("{}", get("note"));
    }
    if let Some(Value::Object(first)) = result.get("first_message") {
        if !first.is_empty() && !first.get("sent").is_some_and(config::truthy) {
            println!("首条任务未送达：{}，请先 hc read 再决定是否重发", first.get("reason").and_then(Value::as_str).unwrap_or(""));
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tab_label_prefers_label_over_name() {
        assert_eq!(tab_label(Some("询问 16 个会话"), Some("ask"), "codex", "t7"), "询问 16 个会话");
        assert_eq!(tab_label(None, Some("ask"), "codex", "t7"), "ask");
        assert_eq!(tab_label(Some(""), None, "codex", "t7"), "codex");
        assert_eq!(tab_label(None, None, "", "t7"), "t7");
    }

    #[test]
    fn plans_like_python() {
        let agents = agents::defaults();
        let p = build_plan(&words(&["claude", "--model", "x", "修 bug"]), &agents, None, "/h/hf", "");
        assert_eq!(p.argv, words(&["/h/hf", "launch", "--in-hc", "claude", "--model", "x", "修 bug"]));
        assert!(p.task_in_argv && p.pending_task.is_empty() && p.keep);
        let p = build_plan(&words(&["--", "ls", "-l"]), &agents, Some("m"), "/h/hf", "s");
        assert_eq!(p.argv, words(&["ls", "-l"]));
        assert!(!p.keep, "普通命令中断后不留 shell");
        assert!(build_plan(&[], &agents, None, "/h/hf", "").keep);
        let p = build_plan(&words(&["claude", "--resume"]), &agents, Some("m"), "/h/hf", "s");
        assert_eq!(p.argv, words(&["hb", "launch", "--in-hc", "--relay-site", "s", "claude", "--resume"]));
        assert!(!p.task_in_argv);
    }
}
