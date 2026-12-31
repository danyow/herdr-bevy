//! 基础命令：`hb node`、`hb status`、`hb set`。

use std::ffi::OsString;
use std::time::Duration;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::{config, hc, paths, pyjson, util};

fn parse(parser: Parser, args: &[OsString]) -> Result<crate::args::Matches, i32> {
    parser.parse(args).map_err(|Exit::Code(code)| code)
}

/// 按字符数左对齐，不足时补空格。
fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

pub fn node_main(args: &[OsString]) -> i32 {
    let m = match parse(
        Parser { prog: "hb node", description: "", args: vec![Arg::option(&["--name"], "name", "设置本机节点名"), Arg::flag(&["--json"], "json", "")] },
        args,
    ) {
        Ok(m) => m,
        Err(code) => return code,
    };
    let mut node = config::load_node();
    if let Some(name) = m.value("name").filter(|n| !n.is_empty()) {
        node.name = name.to_string();
        let text = format!("name = \"{}\"\ncontroller = {}\n", node.name, if node.controller { "true" } else { "false" });
        if let Err(e) = util::atomic_write(&paths::config_dir().join("node.toml"), text.as_bytes(), 0o600) {
            eprintln!("hb: {}", util::os_error(&e, None));
            return 1;
        }
    }
    if m.flag("json") {
        println!("{}", pyjson::dumps(&json!({"name": node.name, "controller": node.controller})));
    } else {
        println!("{}（{}）", node.name, if node.controller { "控制端" } else { "被控端" });
    }
    0
}

pub fn status_main(args: &[OsString]) -> i32 {
    let m = match parse(Parser { prog: "hb status", description: "", args: vec![Arg::flag(&["--all"], "all", ""), Arg::flag(&["--stale"], "stale", "只列出可能没人用的终端：无窗格的闲置 shell、成批留下的终端"), Arg::flag(&["--json"], "json", "")] }, args) {
        Ok(m) => m,
        Err(code) => return code,
    };
    if m.flag("stale") {
        return crate::stale::main(m.flag("json"));
    }
    let call: &[&str] = if m.flag("all") { &["ls", "--all"] } else { &["ls"] };
    let data = match hc::call(call, Duration::from_secs(20)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    if m.flag("json") {
        println!("{}", pyjson::dumps_indent(&data, 2));
        return 0;
    }
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v if !config::truthy(v) => String::new(),
        v => v.to_string(),
    };
    if let Some(machines) = data.get("machines").and_then(Value::as_array).filter(|m| !m.is_empty()) {
        println!("机器：{}", machines.iter().map(|m| format!("{}({})", text(&m["name"]), text(&m["state"]))).collect::<Vec<_>>().join("  "));
    }
    for t in data.get("terminals").and_then(Value::as_array).into_iter().flatten() {
        let get = |k: &str| t.get(k).map(text).unwrap_or_default();
        println!("{} {} {} {} {}", pad(&get("address"), 22), pad(&get("agent"), 12), pad(&get("status"), 8), pad(&get("state"), 9), get("cwd"));
    }
    0
}

pub fn set_main(args: &[OsString]) -> i32 {
    let m = match parse(
        Parser {
            prog: "hb set",
            description: "",
            args: vec![Arg::positional("node", ""), Arg::positional("switch", ""), Arg::positional("value", ""), Arg::option(&["--agent"], "agent", "")],
        },
        args,
    ) {
        Ok(m) => m,
        Err(code) => return code,
    };
    let (node, raw_switch, value) = (m.value("node").unwrap_or(""), m.value("switch").unwrap_or(""), m.value("value").unwrap_or(""));
    let switch = raw_switch.replace('-', "_");
    let agent = m.value("agent").filter(|a| !a.is_empty());
    // 节点可以写别名；配置里只用登记名。
    let named = crate::config::load_fleet().ok().and_then(|f| f.host_by_name(node).map(|n| n.name.clone()));
    let node = if node == "all" { node } else { named.as_deref().unwrap_or(node) };
    let result = if switch == "maintenance" {
        let v = match value {
            "off" | "inherit" | "false" => None,
            "on" | "true" => Some("on"),
            _ => {
                eprintln!("维护模式只能是 on、off 或 inherit");
                return 2;
            }
        };
        crate::config_cmd::set_and_publish(&format!("nodes.{node}.maintenance"), v, &format!("{node} 维护模式 {value}"))
    } else if !["yolo", "restore", "hc_wrap", "extra_args"].contains(&switch.as_str()) {
        eprintln!("未知开关 {raw_switch}（可用：yolo restore hc_wrap extra_args maintenance）");
        return 2;
    } else {
        let path = match (node == "all", agent) {
            (true, Some(a)) => format!("agents.{a}.{switch}"),
            (true, None) => format!("defaults.{switch}"),
            (false, Some(a)) => format!("nodes.{node}.agents.{a}.{switch}"),
            (false, None) => format!("nodes.{node}.{switch}"),
        };
        let v = if value == "inherit" { None } else { Some(value) };
        crate::config_cmd::set_and_publish(&path, v, &format!("设置 {path} = {value}"))
    };
    match result {
        Ok(()) => {
            if node == "all" && agent.is_none() && ["on", "off", "true", "false"].contains(&value) && switch != "extra_args" {
                let kept = crate::config::load_fleet().map(|f| f.overrides(&switch, ["on", "true"].contains(&value))).unwrap_or_default();
                if !kept.is_empty() {
                    println!("⚠ 这些位置单独写了相反的值，仍然有效：{}\n  逐个用 hb set <节点> {raw_switch} inherit [--agent <agent>] 恢复继承", kept.join("、"));
                }
            }
            0
        }
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
