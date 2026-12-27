//! `hb restore [--auto]`：机器重启后的会话恢复。
//!
//! shell.sh 在新 shell 第一次显示提示符时调用并 eval 输出：若该终端记录了会话、且根进程已变化
//! （说明被 respawn），输出一行恢复命令；否则输出空行。任何情况下退出 0。
//! 带站点标识（hf.relay）的会话恢复前请接管这个 agent 的扩展核对 Key；没有扩展或不可用时放弃恢复。

use std::ffi::OsString;

use serde_json::Value;

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, truthy};
use crate::{hc, work};

enum Plan {
    None,
    Argv(Vec<String>),
}

fn label<'a>(labels: &'a Value, key: &str) -> Option<&'a str> {
    labels.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn plan(info: &Value, fleet: &Fleet, node: &str) -> Plan {
    let empty = Value::Object(Default::default());
    let labels = info.get("labels").filter(|l| l.is_object()).unwrap_or(&empty);
    let root = match info.get("pid") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let session = label(labels, hc::L_SESSION);
    let agent_name = label(labels, hc::L_AGENT);
    let changed = |root: &str| label(labels, hc::L_ROOT) != Some(root) && label(labels, hc::L_RESTORED) != Some(root);
    if let Some(keep) = label(labels, hc::L_CMD) {
        if !root.is_empty() && changed(&root) {
            // hb keep 登记的常驻命令：终端被重建后重新运行。
            return match serde_json::from_str::<Value>(keep) {
                Ok(Value::Array(argv)) if !argv.is_empty() => {
                    let mut out = vec!["exec".to_string()];
                    out.extend(argv.iter().map(|a| a.as_str().map(str::to_string).unwrap_or_else(|| a.to_string())));
                    Plan::Argv(out)
                }
                _ => Plan::None,
            };
        }
    }
    let (Some(session), Some(agent_name)) = (session, agent_name) else { return Plan::None };
    if root.is_empty() || !changed(&root) {
        return Plan::None;
    }
    let Some(agent) = fleet.agent(agent_name) else { return Plan::None };
    if agent.resume.is_empty() || !truthy(&fleet.setting("restore", Some(node), Some(&agent.name))) {
        return Plan::None;
    }
    let saved: Vec<String> = label(labels, hc::L_ARGS)
        .and_then(|a| serde_json::from_str::<Value>(a).ok())
        .and_then(|v| v.as_array().cloned())
        .map(|a| a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect())
        .unwrap_or_default();
    let mut argv = vec![agent.name.clone()];
    argv.extend(saved);
    argv.extend(agent.resume.iter().map(|p| p.replace("{id}", session)));
    if let Some(site) = label(labels, hc::L_RELAY) {
        // 恢复前重新验证当前加密 Key；不回退到原生账号。
        if fleet.node(node).is_none() || crate::ext::launch_env(&agent.name, node, site, &argv[1..], true).is_err() {
            return Plan::None;
        }
        let hf = hc::which("hb").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "hb".into());
        let mut out = vec![hf, "launch".into(), "--relay-site".into(), site.to_string()];
        out.extend(argv);
        return Plan::Argv(out);
    }
    Plan::Argv(argv)
}

/// 返回供 shell eval 的一行。
fn auto() -> Result<String, String> {
    let Some(terminal) = hc::current_terminal() else { return Ok(String::new()) };
    let Some(info) = hc::get(&terminal) else { return Ok(String::new()) };
    let fleet = config::load_fleet()?;
    let argv = match plan(&info, &fleet, &config::load_node().name) {
        Plan::None => return Ok(String::new()),
        Plan::Argv(argv) => argv,
    };
    let pid = match &info["pid"] {
        Value::Number(n) => n.to_string(),
        other => other.as_str().unwrap_or("").to_string(),
    };
    // 先标记再恢复：即使恢复命令失败，也不会在下一个提示符反复尝试。
    hc::label(&terminal, &[(hc::L_RESTORED, pid)])?;
    let labels = &info["labels"];
    let line = argv.iter().map(|a| work::shell_quote(a)).collect::<Vec<_>>().join(" ");
    let session = labels.get(hc::L_SESSION).and_then(Value::as_str).unwrap_or("None");
    let note = work::shell_quote(&format!("hb: 恢复 {} 会话 {session}", argv[0]));
    let prefix = match label(labels, hc::L_CWD) {
        Some(cwd) => format!("cd {} 2>/dev/null; ", work::shell_quote(cwd)),
        None => String::new(),
    };
    Ok(format!("printf \"%s\\n\" {note} >&2; {prefix}{line}"))
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb restore", description: "", args: vec![Arg::flag(&["--auto"], "auto", "")] };
    if let Err(Exit::Code(code)) = parser.parse(args) {
        return code;
    }
    // shell 启动路径：失败不能影响 shell。
    match auto() {
        Ok(line) => println!("{line}"),
        Err(e) => eprintln!("hb restore: {e}"),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fleet(extra: &str) -> Fleet {
        config::parse_fleet(config::parse_text(&format!("[nodes.n]\n{extra}")).unwrap(), true).unwrap()
    }

    fn argv(p: Plan) -> Vec<String> {
        match p {
            Plan::Argv(a) => a,
            _ => vec![],
        }
    }

    #[test]
    fn plans() {
        let f = fleet("");
        let info = json!({"pid": 42, "labels": {"hf.session": "abc", "hf.agent": "claude", "hf.root": "7", "hf.args": "[\"--model\", \"x\"]"}});
        assert_eq!(argv(plan(&info, &f, "n")), vec!["claude", "--model", "x", "--resume", "abc"]);
        let same = json!({"pid": 7, "labels": {"hf.session": "abc", "hf.agent": "claude", "hf.root": "7"}});
        assert!(matches!(plan(&same, &f, "n"), Plan::None));
        let off = fleet("restore = false");
        assert!(matches!(plan(&info, &off, "n"), Plan::None));
        let keep = json!({"pid": 9, "labels": {"hf.cmd": "[\"tailscaled\", \"--tun=userspace\"]", "hf.root": "1"}});
        assert_eq!(argv(plan(&keep, &f, "n")), vec!["exec", "tailscaled", "--tun=userspace"]);
        let relay = json!({"pid": 42, "labels": {"hf.session": "abc", "hf.agent": "codex", "hf.relay": "site"}});
        // 站点不存在：放弃恢复，不回退到原生账号。
        assert!(matches!(plan(&relay, &f, "n"), Plan::None));
    }
}
