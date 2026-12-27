//! agent 数据表：每个 agent 的差异只在这里描述。

#![allow(dead_code)]

use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct Agent {
    pub name: String,
    pub commands: Vec<String>,
    pub entrypoints: Vec<String>,
    pub yolo_args: Vec<String>,
    pub default_args: Vec<String>,
    pub mode_flags: Vec<String>,
    pub resume: Vec<String>,
    pub persist_flags: Vec<(String, i64)>,
    pub hook: String,
    pub repo_profile: bool,
    pub skill_dirs: Vec<String>,
    pub rules_files: Vec<String>,
    pub prompt: String,
}

impl Agent {
    pub fn all_entrypoints(&self) -> Vec<String> {
        let mut out = vec![self.name.clone()];
        for ep in &self.entrypoints {
            if !out.contains(ep) {
                out.push(ep.clone());
            }
        }
        out
    }
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

fn a(name: &str, commands: &str, entrypoints: &str, yolo: &str, modes: &str) -> Agent {
    Agent {
        name: name.into(),
        commands: words(commands),
        entrypoints: words(entrypoints),
        yolo_args: words(yolo),
        mode_flags: words(modes),
        rules_files: vec!["AGENTS.md".into()],
        ..Default::default()
    }
}

fn flags(items: &[(&str, i64)]) -> Vec<(String, i64)> {
    items.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

/// 默认表，入口名冲突时先出现者优先。
pub fn defaults() -> Vec<Agent> {
    vec![
        a("pi", "pi", "", "", ""),
        Agent {
            resume: words("--resume {id}"),
            hook: "claude".into(),
            skill_dirs: vec!["${CLAUDE_CONFIG_DIR:-~/.claude}/skills".into()],
            prompt: "positional".into(),
            persist_flags: flags(&[("--model", 1), ("--add-dir", 1), ("--permission-mode", 1), ("--settings", 1)]),
            ..a("claude", "claude", "claude-code", "--dangerously-skip-permissions",
                "--dangerously-skip-permissions --allow-dangerously-skip-permissions --permission-mode")
        },
        Agent {
            default_args: words("--no-daemon"),
            resume: words("resume {id}"),
            hook: "codex".into(),
            repo_profile: true,
            skill_dirs: vec!["${CODEX_HOME:-~/.codex}/skills".into()],
            prompt: "positional".into(),
            persist_flags: flags(&[
                ("-p", 1), ("--profile", 1), ("-m", 1), ("--model", 1), ("-c", 1), ("--config", 1), ("-C", 1),
                ("--cd", 1), ("--add-dir", 1), ("--search", 0), ("--no-daemon", 0), ("-s", 1), ("--sandbox", 1),
                ("-a", 1), ("--ask-for-approval", 1),
            ]),
            ..a("codex", "codex", "", "--yolo",
                "--yolo --dangerously-bypass-approvals-and-sandbox --full-auto --approve-for-me -s --sandbox -a --ask-for-approval")
        },
        a("gemini", "gemini", "", "--yolo", "--yolo -y --approval-mode"),
        a("cursor", "cursor-agent cursor", "cursor-agent", "--force", "--force -f"),
        a("devin", "devin devin-cli", "devin-cli", "", ""),
        Agent {
            resume: words("--resume {id}"),
            hook: "agy".into(),
            skill_dirs: vec!["~/.gemini/config/skills".into()],
            prompt: "-i".into(),
            persist_flags: flags(&[
                ("--model", 1), ("--agent", 1), ("--effort", 1), ("--add-dir", 1),
                ("--mode", 1), ("--project", 1), ("--sandbox", 0), ("--settings", 1),
            ]),
            ..a("agy", "agy antigravity antigravity-cli", "antigravity antigravity-cli", "--dangerously-skip-permissions",
                "--dangerously-skip-permissions --mode --sandbox")
        },
        a("cline", "cline", "", "--yolo", "--yolo -y"),
        a("omp", "omp", "", "", ""),
        a("mastracode", "mastracode mastra-code", "mastra-code", "", ""),
        a("opencode", "opencode open-code", "open-code", "--auto", "--auto"),
        a("copilot", "copilot github-copilot ghcs", "github-copilot ghcs", "--allow-all-tools", "--allow-all-tools --yolo"),
        a("kimi", "kimi kimi-code", "kimi-code", "--yolo", "--yolo -y --yes --auto-approve"),
        a("kiro", "kiro-cli kiro", "kiro-cli", "--trust-all-tools", ""),
        a("droid", "droid", "", "--auto high", ""),
        a("amp", "amp amp-local", "amp-local", "--dangerously-skip-permissions", ""),
        a("grok", "grok grok-build", "grok-build", "--yolo", ""),
        a("hermes", "hermes hermes-agent", "hermes-agent", "--yolo", ""),
        a("kilo", "kilo kilo-code", "kilo-code", "--auto", "--auto"),
        a("qodercli", "qodercli qoder qodercn", "qoder", "--dangerously-skip-permissions", ""),
        a("qoderclicn", "qoderclicn qodercn", "qodercn", "--dangerously-skip-permissions", ""),
        a("maki", "maki", "", "", ""),
        a("aider", "aider", "", "--yes-always", "--yes-always --yes --no-yes-always"),
        a("qwen", "qwen qwen-code", "qwen-code", "--yolo", "--yolo -y --approval-mode"),
        a("crush", "crush", "", "--yolo", "--yolo -y"),
        // dsh 按 profile 启动（dsh --profile <名> …），没有统一的 YOLO 和恢复参数；首条任务用 hc send 发送。
        a("dsh", "dsh", "", "", ""),
    ]
}

fn coerce(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => words(s),
        Value::Array(items) => items.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
        other => vec![other.to_string()],
    }
}

/// 按舰队配置的 [agents.X] 覆盖默认表；未知字段报错，让配置加载失败。
pub fn build(overrides: Option<&Value>) -> Result<Vec<Agent>, String> {
    let mut agents = defaults();
    let Some(Value::Object(overrides)) = overrides else { return Ok(agents) };
    for (name, raw) in overrides {
        let Some(raw) = raw.as_object() else { continue };
        let index = agents.iter().position(|a| a.name == *name);
        let mut agent = match index {
            Some(i) => agents[i].clone(),
            None => Agent { name: name.clone(), rules_files: vec!["AGENTS.md".into()], ..Default::default() },
        };
        let mut has_commands = false;
        for (key, value) in raw {
            match key.as_str() {
                "yolo" | "restore" | "extra_args" => continue,
                "commands" => {
                    agent.commands = coerce(value);
                    has_commands = true;
                }
                "entrypoints" => agent.entrypoints = coerce(value),
                "yolo_args" => agent.yolo_args = coerce(value),
                "default_args" => agent.default_args = coerce(value),
                "mode_flags" => agent.mode_flags = coerce(value),
                "resume" => agent.resume = coerce(value),
                "skill_dirs" => agent.skill_dirs = coerce(value),
                "rules_files" => agent.rules_files = coerce(value),
                "persist_flags" => {
                    agent.persist_flags = value
                        .as_object()
                        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(0))).collect())
                        .unwrap_or_default()
                }
                "hook" => agent.hook = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()),
                "prompt" => agent.prompt = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()),
                "repo_profile" => agent.repo_profile = crate::config::truthy(value),
                _ => return Err(format!("agents.{name}: 未知字段 {key}")),
            }
        }
        match index {
            Some(i) => agents[i] = agent,
            None => {
                if !has_commands {
                    agent.commands = vec![name.clone()];
                }
                agents.push(agent);
            }
        }
    }
    Ok(agents)
}

/// 入口名 → agent；同名入口以先出现者为准。
pub fn find<'a>(agents: &'a [Agent], name: &str) -> Option<&'a Agent> {
    agents.iter().find(|a| a.all_entrypoints().iter().any(|e| e == name))
}

/// 展开 ${VAR:-默认}、$VAR 与开头的 ~。
pub fn expand_path(template: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' {
            if chars.get(i + 1) == Some(&'{') {
                if let Some(end) = chars[i + 2..].iter().position(|c| *c == '}') {
                    let inner: String = chars[i + 2..i + 2 + end].iter().collect();
                    let (name, default) = match inner.split_once(":-") {
                        Some((n, d)) => (n.to_string(), Some(d.to_string())),
                        None => (inner.clone(), None),
                    };
                    if valid_var(&name) {
                        let value = std::env::var(&name).unwrap_or_default();
                        out.push_str(if value.is_empty() { default.as_deref().unwrap_or("") } else { &value });
                        i += end + 3;
                        continue;
                    }
                }
            } else {
                let len = chars[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').count();
                let name: String = chars[i + 1..i + 1 + len].iter().collect();
                if valid_var(&name) {
                    out.push_str(&std::env::var(&name).unwrap_or_default());
                    i += len + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    if out == "~" || out.starts_with("~/") {
        out = crate::paths::home().to_string_lossy().into_owned() + &out[1..];
    }
    out
}

fn valid_var(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsh_is_known() {
        let agents = defaults();
        let dsh = find(&agents, "dsh").unwrap();
        assert_eq!(dsh.commands, vec!["dsh"]);
        assert!(dsh.yolo_args.is_empty());
    }

    #[test]
    fn lookup_and_override() {
        let agents = defaults();
        assert_eq!(find(&agents, "claude-code").unwrap().name, "claude");
        assert_eq!(find(&agents, "qodercn").unwrap().name, "qoderclicn");
        let over = serde_json::json!({"codex": {"extra_args": ["x"], "resume": "resume --last"}, "new": {"hook": "codex"}});
        let built = build(Some(&over)).unwrap();
        assert_eq!(find(&built, "codex").unwrap().resume, vec!["resume", "--last"]);
        assert_eq!(find(&built, "new").unwrap().commands, vec!["new"]);
        assert!(build(Some(&serde_json::json!({"codex": {"bogus": 1}}))).is_err());
    }
}
