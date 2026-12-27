//! agent 技能手册：`hb --skill` 输出 hb 手册，`hb skill install|status|uninstall`
//! 维护各 agent skill 目录下的 hb、hc、herdr 手册。只覆盖带生成标记的文件。
//!
//! 手册正文来自 crates/hf/assets/SKILL.md.in，命令速查由约定测试的命令树 crates/hf/assets/cli.json 生成，
//! 两者在编译时嵌入。

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::agents::{self, Agent};
use crate::args::{Arg, Exit, Parser};
use crate::{config, hc, paths, pyjson};

const TEMPLATE: &str = include_str!("../assets/SKILL.md.in");
const CLI_SPEC: &str = include_str!("../assets/cli.json");
const MARK: &str = "<!-- Generated from `";
const SKILLS: [&str; 3] = ["hb", "hc", "herdr"];

/// hb 手册的描述；`topics` 是扩展补充的领域，写进介绍与触发词。
fn hf_description(topics: &[String]) -> String {
    let more: String = topics.iter().map(|t| format!("、{t}")).collect();
    format!("使用 hb（herdr-bevy）管理舰队与 agent 会话：用 hb spawn 开用户在 Herdr 和 herdr-app 中看得到的 agent 或 shell 会话，查看节点、角色、线路{more}、Clash、SSH 授权和桌面服务。用户提到 hb、herdr-bevy、舰队、节点、角色{more}，或要求“开一个我能看到的会话/agent”时使用。")
}

fn fallback_description(name: &str) -> String {
    match name {
        "hc" => "Use when running programs or coding agents in persistent terminals, delegating tasks to child agents, or driving other machines with hc (herdr-core) — covers hc run/send/read/wait/exec/templates/machine. Triggers on \"hc\", \"herdr-core\", delegating to subagents via terminals.".into(),
        "herdr" => "Control Herdr panes, tabs, workspaces and agents. Requires HERDR_ENV=1.".into(),
        other => format!("{other} 的使用手册"),
    }
}

/// 命令速查（command_reference）：内部命令（帮助为空或以“（内部）”“（插件）”开头）不列出。
/// `extra` 是扩展的命令，排在内置命令之后；`agents` 是扩展接管的 agent 入口的说明。
fn command_reference(extra: &[String], agents: &[(String, String)]) -> String {
    let spec: Value = serde_json::from_str(CLI_SPEC).expect("嵌入的命令树是有效 JSON");
    let mut lines = vec!["## 命令速查（由参数定义生成）".to_string(), String::new()];
    for (name, node) in spec["tree"]["subcommands"].as_object().into_iter().flatten() {
        let help = agents.iter().find(|(a, _)| a == name).map(|(_, h)| h.as_str()).or(node["help"].as_str()).unwrap_or("");
        if help.is_empty() || help.starts_with("（内部）") || help.starts_with("（插件）") {
            continue;
        }
        lines.push(format!("- `hb {name}`：{help}"));
        for (child, sub) in node["subcommands"].as_object().into_iter().flatten() {
            let child_help = sub["help"].as_str().unwrap_or("");
            if !child_help.is_empty() && !child_help.starts_with("（内部）") {
                lines.push(format!("  - `{child}`：{child_help}"));
            }
        }
    }
    lines.extend_from_slice(extra);
    lines.push(String::new());
    lines.push("另有 `hb launch <agent> …`、`hb claude`、`hb codex` 等直接透传参数的入口，详见 `hb --help`。".into());
    lines.join("\n") + "\n"
}

/// `hb --skill` 的输出（render_hf）。
pub fn render_hf() -> String {
    render_with(&crate::ext::skill())
}

fn render_with(skill: &crate::ext::Skill) -> String {
    let mut text = TEMPLATE.trim_end().to_string();
    let crate::ext::Skill { rows, rules, commands, .. } = skill;
    if !rows.is_empty() || !rules.is_empty() {
        text = append_to(&append_to(&text, "## 各领域入口", rows), "## 必须先征得用户同意的操作", rules);
    }
    format!("{text}\n\n{}", command_reference(commands, &crate::ext::agent_help()))
}

/// 把几行接到某个章节的末尾；手册里没有这个章节时接在全文末尾，不丢掉扩展的说明。
fn append_to(text: &str, heading: &str, lines: &[String]) -> String {
    if lines.is_empty() {
        return text.to_string();
    }
    let start = text.find(&format!("{heading}\n")).map(|i| i + heading.len());
    let end = start.and_then(|s| text[s..].find("\n## ").map(|i| s + i)).unwrap_or(text.len());
    let (head, tail) = text.split_at(end);
    format!("{}\n{}\n{tail}", head.trim_end(), lines.join("\n")).trim_end().to_string()
}

fn marker(source: &str) -> String {
    format!("{MARK}{source} --skill` by hb {}; 由 hb skill install 维护，请勿手改。 -->", crate::VERSION)
}

fn with_header(name: &str, body: &str, description: &str) -> String {
    let body = body.trim_start_matches('\u{feff}');
    let (head, rest) = match body.strip_prefix("---\n").and_then(|b| b.find("\n---\n").map(|i| (i, b))) {
        Some((i, b)) => (format!("---\n{}\n---\n", &b[..i]), &b[i + 5..]),
        None => {
            (format!("---\nname: {name}\ndescription: {}\n---\n", pyjson::dumps(&json!(description))), body)
        }
    };
    format!("{head}\n{}\n\n{}", marker(name), rest.trim_start())
}

fn sources() -> Vec<(String, String)> {
    let skill = crate::ext::skill();
    let mut out = vec![("hb".to_string(), with_header("hb", &render_with(&skill), &hf_description(&skill.topics)))];
    for name in ["hc", "herdr"] {
        let local = paths::home().join(".local/bin").join(name);
        let Some(exe) = hc::which(name).or_else(|| local.exists().then_some(local)) else { continue };
        let Some(output) = hc::run(&[exe.to_string_lossy().into_owned(), "--skill".into()], std::time::Duration::from_secs(20), None) else { continue };
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() && !text.trim().is_empty() {
            out.push((name.to_string(), with_header(name, &text, &fallback_description(name))));
        }
    }
    out
}

fn installed_agents(only: &[String]) -> Vec<Agent> {
    let all = config::load_fleet().map(|f| f.agents).unwrap_or_else(|_| agents::defaults());
    all.into_iter()
        .filter(|a| only.is_empty() || only.contains(&a.name))
        .filter(|a| a.commands.iter().any(|c| hc::which(c).is_some()))
        .collect()
}

fn target_dirs(agents: &[Agent]) -> Vec<(PathBuf, Vec<String>)> {
    let mut out: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for agent in agents {
        for template in &agent.skill_dirs {
            let root = PathBuf::from(agents::expand_path(template));
            match out.iter_mut().find(|(r, _)| *r == root) {
                Some(entry) => entry.1.push(agent.name.clone()),
                None => out.push((root, vec![agent.name.clone()])),
            }
        }
    }
    out
}

fn head(path: &std::path::Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|t| t.chars().take(4096).collect())
}

fn managed(path: &std::path::Path) -> bool {
    head(path).is_some_and(|t| t.contains(MARK))
}

fn file_version(path: &std::path::Path) -> String {
    let Some(text) = head(path) else { return String::new() };
    let Some(i) = text.find("by hb ") else { return String::new() };
    let rest = &text[i + 6..];
    if !rest.starts_with(|c: char| c.is_ascii_digit()) {
        return String::new();
    }
    rest.chars().take_while(|c| *c != ';' && !c.is_whitespace()).collect()
}

struct Entry {
    root: PathBuf,
    agents: Vec<String>,
    name: String,
    state: &'static str,
    detail: String,
}

struct Report {
    entries: Vec<Entry>,
    fallback: Vec<String>,
    changed: Vec<PathBuf>,
}

impl Report {
    fn ok(&self) -> bool {
        self.entries.iter().all(|e| e.state == "ok" || e.state == "manual")
    }
}

fn scan(agents: &[Agent], wanted: &[(String, String)]) -> Report {
    let mut report = Report { entries: vec![], fallback: agents.iter().filter(|a| a.skill_dirs.is_empty()).map(|a| a.name.clone()).collect(), changed: vec![] };
    for (root, users) in target_dirs(agents) {
        for (name, content) in wanted {
            let path = root.join(name).join("SKILL.md");
            let state = if !path.exists() {
                "missing"
            } else if !managed(&path) {
                "manual"
            } else if fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
                "stale"
            } else {
                "ok"
            };
            report.entries.push(Entry { root: root.clone(), agents: users.clone(), name: name.clone(), state, detail: file_version(&path) });
        }
    }
    report
}

fn install(only: &[String]) -> Result<Report, String> {
    let wanted = sources();
    let mut report = scan(&installed_agents(only), &wanted);
    for entry in report.entries.iter_mut() {
        if entry.state != "missing" && entry.state != "stale" {
            continue;
        }
        let path = entry.root.join(&entry.name).join("SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| crate::util::os_error(&e, Some(path.parent().unwrap())))?;
        let tmp = path.with_extension("md.tmp");
        let content = &wanted.iter().find(|(n, _)| *n == entry.name).unwrap().1;
        fs::write(&tmp, content).and_then(|_| fs::rename(&tmp, &path)).map_err(|e| crate::util::os_error(&e, Some(&path)))?;
        report.changed.push(path);
        entry.state = "ok";
    }
    Ok(report)
}

fn uninstall(only: &[String]) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for (root, _) in target_dirs(&installed_agents(only)) {
        for name in SKILLS {
            let path = root.join(name).join("SKILL.md");
            if path.exists() && managed(&path) && fs::remove_file(&path).is_ok() {
                let _ = fs::remove_dir(path.parent().unwrap());
                removed.push(path);
            }
        }
    }
    removed
}

/// 插件启动或 daemon ensure 时调用：只更新已装过的副本，不新增，忽略一切错误。
pub fn refresh_quietly() {
    let wanted = sources();
    for entry in scan(&installed_agents(&[]), &wanted).entries {
        if entry.state == "stale" {
            let content = &wanted.iter().find(|(n, _)| *n == entry.name).unwrap().1;
            let _ = fs::write(entry.root.join(&entry.name).join("SKILL.md"), content);
        }
    }
}

pub fn state_label(state: &str) -> &'static str {
    match state {
        "ok" => "正常",
        "stale" => "过期",
        "missing" => "缺失",
        _ => "手写，未接管",
    }
}

/// 按字符数左对齐，不足时补空格。
fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn print_report(report: &Report) {
    for e in &report.entries {
        let version = if !e.detail.is_empty() && e.state != "ok" { format!("（hb {}）", e.detail) } else { String::new() };
        println!("{} {}  [{}]{version}", pad(state_label(e.state), 6), e.root.join(&e.name).display(), e.agents.join("、"));
    }
    if !report.fallback.is_empty() {
        println!("靠 AGENTS.md 兜底（无原生 skill 目录）：{}", report.fallback.join("、"));
    }
    if report.entries.is_empty() && report.fallback.is_empty() {
        println!("本机没有找到 agent CLI");
    }
}

pub fn main(args: &[OsString]) -> i32 {
    let action = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let top = Parser { prog: "hb skill", description: "", args: vec![Arg::subcommand("action", &["install", "status", "uninstall"])] };
    if !matches!(action.as_str(), "install" | "status" | "uninstall") {
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(code)) => code,
        };
    }
    // --agent 可重复：先收集，再交给解析器检查其余参数。
    let mut only = Vec::new();
    let mut rest = Vec::new();
    let mut iter = args[1..].iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        // 接受唯一前缀的缩写（--a … --agent）。
        let (flag, value) = text.split_once('=').map_or((text.as_ref(), None), |(f, v)| (f, Some(v)));
        let is_agent = flag.len() >= 3 && "--agent".starts_with(flag);
        if is_agent && value.is_none() {
            match iter.next() {
                Some(v) => only.push(v.to_string_lossy().into_owned()),
                None => rest.push(OsString::from("--agent")),
            }
        } else if let (true, Some(v)) = (is_agent, value) {
            only.push(v.to_string());
        } else {
            rest.push(arg.clone());
        }
    }
    let sub = Parser {
        prog: match action.as_str() {
            "install" => "hb skill install",
            "status" => "hb skill status",
            _ => "hb skill uninstall",
        },
        description: "",
        args: vec![Arg::option(&["--agent"], "agent", "只处理这些 agent，可重复"), Arg::flag(&["--json"], "json", "")],
    };
    let matches = match sub.parse(&rest) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let as_json = matches.flag("json");
    if action == "uninstall" {
        let removed = uninstall(&only);
        if as_json {
            println!("{}", pyjson::dumps(&json!(removed.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>())));
        } else if removed.is_empty() {
            println!("没有需要删除的 skill");
        } else {
            println!("{}", removed.iter().map(|p| format!("已删除 {}", p.display())).collect::<Vec<_>>().join("\n"));
        }
        return 0;
    }
    let report = if action == "install" {
        match install(&only) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("hb: {e}");
                return 1;
            }
        }
    } else {
        scan(&installed_agents(&only), &sources())
    };
    if as_json {
        let entries: Vec<Value> = report
            .entries
            .iter()
            .map(|e| json!({"path": e.root.join(&e.name).join("SKILL.md").to_string_lossy(), "agents": e.agents, "state": e.state, "version": e.detail}))
            .collect();
        let data = json!({"ok": report.ok(), "fallback": report.fallback, "changed": report.changed.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(), "entries": entries});
        println!("{}", pyjson::dumps_indent(&data, 2));
    } else {
        print_report(&report);
    }
    if report.ok() { 0 } else { 1 }
}

/// hb doctor 用：skill.status() 的各条（手册名, 状态）与靠 AGENTS.md 兜底的 agent。
pub fn status_summary() -> (Vec<(String, &'static str)>, Vec<String>) {
    let report = scan(&installed_agents(&[]), &sources());
    (report.entries.into_iter().map(|e| (e.name, e.state)).collect(), report.fallback)
}
