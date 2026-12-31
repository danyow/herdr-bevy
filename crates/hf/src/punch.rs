//! `hb punch-guard install|uninstall|probe|status`：tailscaled 端口守护。
//!
//! 守护本体是设备上的 `hb internal punch-guard`（internal_punch.rs），
//! 经 `sudo -n <hb> internal punch-guard <动作> --json` 执行；配置与状态文件格式不变。

use std::ffi::OsString;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node, truthy};
use crate::derp;
use crate::devcall::{self, Fail, get, py_int};
use crate::pyos::{py_repr, py_str};

const ROLE: &str = "punch-guard";

fn resolve<'a>(fleet: &'a Fleet, name: &str) -> Result<&'a Node, Fail> {
    fleet.host_by_name(name).ok_or_else(|| Fail::Rt(format!("舰队中没有设备 {name}")))
}

fn params(fleet: &Fleet, name: &str) -> Result<Map<String, Value>, Fail> {
    let table = devcall::role_params(fleet);
    let raw = table.get(name).filter(|v| truthy(v)).and_then(Value::as_object).and_then(|t| t.get(ROLE));
    match raw {
        Some(Value::Object(map)) => Ok(map.clone()),
        _ => Err(Fail::Rt(format!("缺少 [role_params.{name}.{ROLE}]，至少要登记 peers"))),
    }
}

fn holders(fleet: &Fleet) -> Vec<String> {
    let mut out: Vec<String> = devcall::role_params(fleet)
        .iter()
        .filter(|(name, roles)| roles.as_object().is_some_and(|t| t.contains_key(ROLE)) && fleet.host(name).is_some())
        .map(|(name, _)| name.clone())
        .collect();
    out.sort();
    out
}

fn stun_servers(fleet: &Fleet) -> Result<Vec<Value>, Fail> {
    let mut servers = Vec::new();
    for node in derp::holders(fleet) {
        match derp::params_for(fleet, &node.name) {
            Ok(p) => servers.push(json!({"host": p.public_ip, "port": p.stun_port})),
            Err(Fail::Rt(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    if servers.is_empty() {
        return Err(Fail::Rt("没有登记自建 DERP，端口守护需要它的 STUN 探测出口映射".into()));
    }
    Ok(servers)
}

/// 遍历列表，空值视为空列表；其他类型报错。
fn items(value: Option<&Value>) -> Result<Vec<Value>, Fail> {
    match value {
        None => Ok(vec![]),
        Some(v) if !truthy(v) => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(other) => Err(Fail::Crash(format!("不支持的 {} 取值：{}", devcall::py_type(other), py_repr(other)))),
    }
}

/// 校验配置并补全默认值。
pub(crate) fn parse_config(raw: &Map<String, Value>) -> Result<Value, Fail> {
    let guard = |text: &str| Fail::Crash(text.to_string());
    let peers = match raw.get("peers") {
        Some(Value::Array(p)) if !p.is_empty() && p.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())) => p.clone(),
        _ => return Err(guard("peers 须为非空的设备名列表")),
    };
    let stun = match raw.get("stun") {
        Some(Value::Array(s)) if !s.is_empty() => s.clone(),
        _ => return Err(guard("缺少 STUN 服务器（stun）")),
    };
    let mut servers = Vec::new();
    for item in &stun {
        let host = get(item, "host")?;
        let host = if item.get("host").is_none() { String::new() } else { py_str(host) };
        let port = match item.get("port") {
            None => 0,
            Some(v) => py_int(v)?,
        };
        devcall::ipv4(&host).map_err(Fail::Crash)?;
        if !(1..65536).contains(&port) {
            return Err(guard(&format!("STUN 端口无效：{port}")));
        }
        servers.push(json!({"host": host, "port": port}));
    }
    let ports: Vec<i64> = items(raw.get("ports"))?.iter().map(py_int).collect::<Result<_, _>>()?;
    if ports.iter().any(|p| !(1024..65536).contains(p)) {
        return Err(guard("候选端口须在 1024–65535"));
    }
    let mut egress = Vec::new();
    for ip in items(raw.get("egress"))? {
        let text = py_str(&ip);
        devcall::ipv4(&text).map_err(Fail::Crash)?;
        egress.push(text);
    }
    let switch_port = match raw.get("switch_port") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(guard("switch_port 应为 true 或 false")),
    };
    let int = |key: &str, default: i64| raw.get(key).map(py_int).unwrap_or(Ok(default));
    Ok(json!({
        "peers": peers,
        "stun": servers,
        "ports": ports,
        "egress": egress,
        "fails": int("fails", 2)?.max(1),
        "cooldown": int("cooldown", 1800)?.max(0),
        "random": int("random", 8)?.max(0),
        "relay_ms": int("relay_ms", 100)?.max(0),
        "switch_port": switch_port,
    }))
}

fn device_config(fleet: &Fleet, name: &str) -> Result<Value, Fail> {
    let mut raw = params(fleet, name)?;
    // raw.setdefault('stun', stun_servers(fleet))：默认值总会先求出来。
    let servers = stun_servers(fleet)?;
    raw.entry("stun").or_insert(Value::Array(servers));
    parse_config(&raw)
}

fn call(fleet: &Fleet, name: &str, action: &str, task: Value, timeout: u64) -> Result<Value, Fail> {
    devcall::call(fleet, name, crate::internal_punch::NAME, action, &task, timeout)
}

fn show_status(info: &Value, display: &str) -> Result<Vec<String>, Fail> {
    let mut lines = vec![display.to_string()];
    if !truthy(get(info, "installed")?) {
        lines.push("  未安装".into());
        return Ok(lines);
    }
    let state = get(info, "state")?;
    let empty = Value::Object(Map::new());
    let state = if truthy(state) { state } else { &empty };
    lines.push(format!("  定时器 {}  当前端口 {}", py_str(get(info, "timer")?), py_str(get(info, "port")?)));
    match get(state, "peers")? {
        Value::Object(peers) => {
            for (peer, note) in peers {
                lines.push(format!("  {peer}  {}", py_str(note)));
            }
        }
        v if !truthy(v) => {}
        other => return Err(devcall::no_get(other)),
    }
    let diagnosis = get(state, "diagnosis")?;
    if truthy(diagnosis) {
        lines.push(format!("  诊断：{}", py_str(diagnosis)));
    }
    let fails = get(state, "fails")?;
    if truthy(fails) {
        lines.push(format!("  连续中转 {} 次", py_str(fails)));
    }
    for entry in items(Some(get(state, "history")?))? {
        let mark = if truthy(get(&entry, "ok")?) { "成功" } else { "已回滚" };
        lines.push(format!(
            "  {}  {} → {}  {mark}  {}",
            py_str(get(&entry, "time")?),
            py_str(get(&entry, "from")?),
            py_str(get(&entry, "to")?),
            py_str(get(&entry, "detail")?)
        ));
    }
    Ok(lines)
}

/// 整数与字符串按 5 个字符宽右对齐。
fn right(value: &Value, width: usize) -> Result<String, Fail> {
    let text = match value {
        Value::Bool(b) => (*b as i64).to_string(),
        Value::Number(_) | Value::String(_) => py_str(value),
        other => return Err(Fail::Crash(format!("unsupported format string passed to {}.__format__", devcall::py_type(other)))),
    };
    let n = text.chars().count();
    Ok(if n >= width { text } else { format!("{}{text}", " ".repeat(width - n)) })
}

const ACTIONS: [&str; 4] = ["install", "uninstall", "probe", "status"];
const HELPS: [&str; 4] = ["安装或更新守护（推送脚本、配置与定时器）", "移除守护，保留当前端口", "只读探测候选端口的公网映射，不改配置", "查看守护状态与切换历史"];

fn run(action: &str, wanted: Option<&str>) -> Result<i32, Fail> {
    let fleet = config::load_fleet()?;
    if action == "status" {
        let names = match wanted {
            Some(name) => vec![resolve(&fleet, name)?.name.clone()],
            None => holders(&fleet),
        };
        if names.is_empty() {
            println!("没有设备登记 [role_params.<设备>.{ROLE}]");
            return Ok(0);
        }
        for name in names {
            let display = fleet.host(&name).map(|n| n.display_name().to_string()).unwrap_or_default();
            match devcall::call_installed(&fleet, &name, crate::internal_punch::NAME, "status", &json!({}), 40) {
                Ok(info) => println!("{}", show_status(&info, &display)?.join("\n")),
                Err(Fail::Rt(e)) => println!("{display}\n  {e}"),
                Err(e) => return Err(e),
            }
        }
        return Ok(0);
    }
    let node = resolve(&fleet, wanted.unwrap_or(""))?;
    let display = node.display_name();
    match action {
        "install" => {
            let cfg = device_config(&fleet, &node.name)?;
            call(&fleet, &node.name, "install", json!({"config": cfg}), 60)?;
            let peers: Vec<String> = cfg["peers"].as_array().map(|p| p.iter().map(py_str).collect()).unwrap_or_default();
            println!("{display}：已安装端口守护，每 5 分钟检查一次 {}", peers.join("、"));
        }
        "uninstall" => {
            call(&fleet, &node.name, "uninstall", json!({}), 60)?;
            println!("{display}：已移除端口守护");
        }
        _ => {
            let result = call(&fleet, &node.name, "probe", json!({"config": device_config(&fleet, &node.name)?}), 180)?;
            println!("{display}  当前端口 {}（被 tailscaled 占用，不探测）", py_str(get(&result, "port")?));
            for item in items(Some(get(&result, "probes")?))? {
                let key = |k: &str| item.get(k).cloned().ok_or_else(|| Fail::Crash(format!("KeyError: {}", py_repr(&json!(k)))));
                let (ok, mapped, port) = (key("ok")?, key("mapped")?, key("port")?);
                let state = if truthy(&ok) {
                    "可用"
                } else if truthy(&mapped) {
                    "出口不符"
                } else {
                    "无回包"
                };
                let shown = if truthy(&mapped) {
                    match &mapped {
                        Value::String(s) => s.clone(),
                        other => return Err(Fail::Crash(format!("unsupported format string passed to {}.__format__", devcall::py_type(other)))),
                    }
                } else {
                    "-".to_string()
                };
                let pad = 22usize.saturating_sub(shown.chars().count());
                println!("  {}  {shown}{}  {state}", right(&port, 5)?, " ".repeat(pad));
            }
        }
    }
    Ok(0)
}

pub fn main(args: &[OsString]) -> i32 {
    let action = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    if !ACTIONS.contains(&action.as_str()) {
        let top = Parser { prog: "hb punch-guard", description: "", args: vec![Arg::subcommand("action", &ACTIONS).metavar("<操作>").subhelp(&HELPS)] };
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(code)) => code,
        };
    }
    let prog = match action.as_str() {
        "install" => "hb punch-guard install",
        "uninstall" => "hb punch-guard uninstall",
        "probe" => "hb punch-guard probe",
        _ => "hb punch-guard status",
    };
    let node = if action == "status" { Arg::positional("node", "").metavar("设备").optional() } else { Arg::positional("node", "").metavar("设备") };
    let m = match (Parser { prog, description: "", args: vec![node] }).parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match run(&action, m.value("node")) {
        Ok(code) => code,
        Err(e) => devcall::report(e),
    }
}
