//! `hb hook <agent>`：agent 会话 hook。
//! 把会话 ID 写进所在 hc 终端的 label（含 Whip 的 whip.transcript.*），追加本机会话历史，
//! 并登记工作台关联。任何失败都不能影响 agent：一律退出 0，原因写到 stderr。

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::{hc, paths, pyjson, util, work};

const HISTORY_LIMIT: u64 = 2 * 1024 * 1024;
const SESSION_AGENTS: [&str; 2] = ["claude", "codex"];

fn session_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

/// Whip 转录标签：没有会话时各值为空（即删除）。
pub fn transcript_labels(agent: &str, session: Option<&str>) -> Vec<(&'static str, String)> {
    match session {
        Some(s) if SESSION_AGENTS.contains(&agent) && !s.is_empty() => {
            vec![("whip.transcript.agent", agent.into()), ("whip.transcript.kind", "id".into()), ("whip.transcript.value", s.into())]
        }
        _ => vec![("whip.transcript.agent", String::new()), ("whip.transcript.kind", String::new()), ("whip.transcript.value", String::new())],
    }
}

fn append_history(record: &Value) -> std::io::Result<()> {
    let path = paths::state_dir().join("sessions.jsonl");
    fs::create_dir_all(path.parent().unwrap())?;
    let _lock = util::lock_exclusive(&path.with_extension("lock"), false)?;
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all((pyjson::dumps(record) + "\n").as_bytes())?;
    if file.metadata()?.len() > HISTORY_LIMIT {
        // 超过上限时只保留后一半。
        let text = fs::read_to_string(&path)?;
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        util::atomic_write(&path, lines[lines.len() / 2..].concat().as_bytes(), 0o600)?;
    }
    Ok(())
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(v) if crate::config::truthy(v) => v.to_string(),
        _ => String::new(),
    }
}

fn handle(agent: &str, payload: &Map<String, Value>) -> Result<(), String> {
    let event = [payload.get("hook_event_name"), payload.get("hookEventName"), payload.get("event")]
        .into_iter()
        .map(text_of)
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "SessionStart".into());
    let session = [payload.get("session_id"), payload.get("conversationId")]
        .into_iter()
        .map(text_of)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if !session_ok(&session) {
        return Ok(());
    }
    let mut terminal = None;
    if event == "SessionStart" || event == "SessionEnd" {
        // 每次工具调用都会触发 PostToolUse，那里不查询 hc，避免拖慢 agent。
        terminal = hc::current_terminal();
    }
    if event == "SessionStart" {
        let cwd = Some(text_of(payload.get("cwd")))
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default());
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let transcript = payload.get("transcript_path").or_else(|| payload.get("transcriptPath")).cloned().unwrap_or(Value::Null);
        let record = json!({
            "ts": ts, "event": event, "agent": agent, "session": session, "cwd": cwd,
            "terminal": terminal, "transcript": transcript,
            "source": payload.get("source").cloned().unwrap_or(Value::Null),
        });
        append_history(&record).map_err(|e| crate::util::os_error(&e, None))?;
        if let Some(t) = &terminal {
            let mut labels = vec![(hc::L_SESSION, session.clone()), (hc::L_AGENT, agent.to_string()), (hc::L_CWD, cwd)];
            labels.extend(transcript_labels(agent, Some(&session)));
            hc::label(t, &labels)?;
        }
    } else if event == "SessionEnd" {
        if let Some(t) = &terminal {
            // 正常结束会话时清除，避免之后的重启误恢复。
            let info = hc::get(t).unwrap_or(Value::Null);
            if info.get("labels").and_then(|l| l.get(hc::L_SESSION)).and_then(Value::as_str) == Some(session.as_str()) {
                let mut labels = vec![(hc::L_SESSION, String::new())];
                labels.extend(transcript_labels(agent, None));
                hc::label(t, &labels)?;
            }
        }
    }
    if matches!(event.as_str(), "SessionStart" | "PostToolUse" | "Stop") {
        let settings = work::Settings::load();
        if let Err(e) = work::handle(agent, payload, terminal.as_deref(), &settings) {
            eprintln!("hb hook {agent}: 工作台登记失败：{e}");
        }
    }
    Ok(())
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb hook", description: "", args: vec![Arg::positional("agent", "")] };
    let matches = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let agent = matches.value("agent").unwrap_or("").to_string();
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);
    let result = if raw.trim().is_empty() {
        handle(&agent, &Map::new())
    } else {
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(payload)) => handle(&agent, &payload),
            Ok(_) => Ok(()),
            Err(e) => Err(pyjson::loads_error(&raw, &e)),
        }
    };
    if let Err(e) = result {
        eprintln!("hb hook {agent}: {e}");
    }
    if agent == "agy" {
        // agy 用 protojson 严格解析 hook 的 stdout，空输出会记解析失败；返回合法空对象。
        println!("{{}}");
    }
    0
}
