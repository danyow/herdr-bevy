//! 顶层解析（`-h/--help`、`--version`、`-v/--verbose` 与 `<命令>`）。
//!
//! 只在第一个参数是选项（或没有参数）时，以及第一个词不是任何已知命令时使用；子命令自己的参数仍由各命令的 Parser 解析。
//! 顶层多出无法识别的参数（如 `hb -x status`）时，在执行子命令之前直接报 `unrecognized arguments`；
//! 子命令本身也写错时只报顶层这一处。

use crate::args::{Arg, Parser, ROOT_USAGE};
use serde_json::Value;
use std::ffi::OsString;

/// 全部命令；报 invalid choice 时按此顺序列出。
pub const COMMANDS: &[&str] = &[
    "gemini", "grok",
    "claude", "codex", "status", "set", "config", "join", "promote", "demote", "fleet", "ssh", "derp", "gh",
    "punch-guard", "traffic", "easytier", "latency", "latency-auth", "latency-worker", "latency-target", "role",
    "node", "backup", "secret", "doctor", "monitor", "service", "open", "jump-relay", "expose", "forward", "keep", "tailscale", "herdr",
    "session", "session-picker", "session-machines", "session-route", "route", "clash", "naming", "board",
    "board-popup", "hook", "restore", "pane-shell", "shell-path", "shell", "daemon", "spawn", "skill", "rules", "work", "standby",
];

/// 带 help 的子命令（`hb --help` 只列这些），与说明一一对应。
const LISTED: &[&str] = &[
    "gemini", "grok",
    "claude", "codex", "status", "set", "config", "join", "promote", "demote", "fleet", "ssh", "derp", "gh",
    "punch-guard", "traffic", "easytier", "latency", "latency-auth", "latency-worker", "latency-target", "role",
    "node", "backup", "secret", "doctor", "monitor", "service", "open", "jump-relay", "expose", "keep", "tailscale", "herdr", "session",
    "session-picker", "session-machines", "session-route", "route", "clash", "naming", "board", "board-popup", "shell",
    "spawn", "skill", "rules", "work", "standby",
];

const LISTED_HELP: &[&str] = &[
    "启动 Gemini（与 hb launch gemini 相同）",
    "启动 Grok（与 hb launch grok 相同）",
    "启动 Claude（与 hb launch claude 相同）",
    "启动 Codex（与 hb launch codex 相同）",
    "查看整个舰队的 hc 终端",
    "切换开关：hb set <节点|all> <yolo|restore|hc_wrap> <on|off|inherit>",
    "舰队配置",
    "把本机接入舰队（首次运行会创建配置仓库）",
    "把本机提权为控制端",
    "取消本机的控制端角色",
    "节点管理（也可在看板中操作）",
    "SSH 授权矩阵、密钥和节点隔离",
    "自建 DERP：状态、derpMap 片段与准入白名单同步",
    "GitHub CLI（gh）：各设备的登录账号、权限范围与令牌过期",
    "tailscaled 端口守护：端口打不通时自动换到可打洞的端口",
    "VPS 流量：本计费周期的出入站用量与额度告警（有告警时退出码为 1）",
    "EasyTier 备用组网：Tailscale 打洞失效时的 P2P 通道",
    "全设备连接延迟矩阵、准备与撤销",
    "（内部）受限授权辅助命令",
    "（内部）流式延迟工作器",
    "（内部）目标设备固定探测协议",
    "角色规则：对照、核对、变更和残留管理",
    "本机节点身份",
    "配置备份",
    "机密（age 加密，随配置同步）",
    "检查本机环境",
    "查看各设备的 CPU、内存和磁盘占用（有告警时退出码为 1）",
    "管理桌面容器：状态、启动、停止或重启",
    "打开桌面等网页服务：hb open <节点>/<服务>（不带参数列出全部）",
    "运行跳板上的 SSH 固定转发命令",
    "把服务暴露到 tailnet（或 --off 取消）",
    "把常驻命令放进 hc 持久终端：hb keep <名字> -- <命令…>",
    "在机器上安装并登录 tailscale：hb tailscale up <hc 机器名|本机为空> --node <节点名>",
    "打开 Herdr 会话并载入它的挂载：hb herdr <会话>",
    "管理本机与远端 Herdr 会话：新建、挂载、重命名、启停、重启、删除",
    "（插件）勾选本会话挂载的远程会话",
    "设置远程会话挂载：hb session-machines <本机会话> 节点/命名会话 …",
    "挂载线路：hb session-route <本机会话> [节点/命名会话] [线路] [--probe]",
    "连接方式：查看、测速、钉住",
    "Clash 网络配置：查看、刷新、验证、应用与回退",
    "TUI 命名由 hb 接管（关闭 workbench 的命名，侧栏改用 hb 令牌）",
    "打开看板",
    "在 Herdr 的临时覆盖窗格中打开看板",
    "管理 hb 写入 shell 启动文件的内容",
    "开一个用户在 Herdr 和 herdr-app 中看得见的 agent、命令或 shell 会话",
    "安装或查看各 agent 的 hb、hc、herdr 技能手册",
    "按工作区建出项目入口目录并下发定制 AGENTS.md（agent-rules 角色）",
    "工作台：本机工作树、合并证据、会话与需求/MR 关联",
    "从备用机输入手机动态码，选择一台机器登录",
];

/// `hb --help` 的全文（按终端宽度排版）。
pub fn help() -> String {
    // 扩展的命令排在内置命令之后；帮助只打印一次，用泄漏换取解析器要求的 'static。
    let (mut names, mut texts) = (LISTED.to_vec(), LISTED_HELP.to_vec());
    for (name, text) in crate::ext::listed_commands() {
        names.push(name.leak());
        texts.push(text.leak());
    }
    // 扩展接管的 agent 入口用扩展给的说明。
    for (name, text) in crate::ext::agent_help() {
        if let Some(i) = names.iter().position(|n| *n == name) {
            texts[i] = text.leak();
        }
    }
    let parser = Parser {
        prog: "hb",
        description: "herdr-bevy：hc 优先的 agent 启动、会话恢复与多机器管理",
        args: vec![
            Arg::flag(&["--version"], "version", "show program's version number and exit"),
            Arg::flag(&["-v", "--verbose"], "verbose", ""),
            Arg::subcommand("cmd", names.leak()).metavar("<命令>").subhelp(texts.leak()),
        ],
    };
    parser.help()
}

fn fail(message: &str) -> i32 {
    eprintln!("{ROOT_USAGE}\nhb: error: {message}");
    2
}

fn repr(text: &str) -> String {
    crate::pyos::py_repr(&Value::String(text.to_string()))
}

/// `<命令>` 不在可选范围时的报错。
pub fn invalid_choice(word: &str) -> i32 {
    let extra = crate::ext::listed_commands();
    let choices: Vec<String> = COMMANDS.iter().copied().chain(extra.iter().map(|(n, _)| n.as_str())).map(repr).collect();
    fail(&format!("argument <命令>: invalid choice: {} (choose from {})", repr(word), choices.join(", ")))
}

/// 顶层解析的结果。
pub enum Root {
    /// 从 `index` 起是命令及其参数；`index == args.len()` 表示没有命令（打开看板）。
    Run { verbose: bool, index: usize },
    Exit(i32),
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Help,
    Version,
    Verbose,
}

impl Act {
    fn name(self) -> &'static str {
        match self {
            Act::Help => "-h/--help",
            Act::Version => "--version",
            Act::Verbose => "-v/--verbose",
        }
    }
    fn short(c: char) -> Option<Act> {
        match c {
            'h' => Some(Act::Help),
            'v' => Some(Act::Verbose),
            _ => None,
        }
    }
}

fn is_negative_number(word: &str) -> bool {
    let body = &word[1..];
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(body) || body.split_once('.').is_some_and(|(a, b)| (a.is_empty() || digits(a)) && digits(b))
}

/// 一个以 `-` 开头的词：返回要执行的动作（收集完一个词的动作后才依次执行）与无法识别的部分。
/// `Err` 为已经打印报错后的退出码；`Ok(None)` 表示按位置参数处理。
fn optional(word: &str) -> Result<Option<(Vec<Act>, Option<String>)>, i32> {
    const LONG: [(&str, Act); 3] = [("--help", Act::Help), ("--version", Act::Version), ("--verbose", Act::Verbose)];
    if word.starts_with("--") {
        let (prefix, explicit) = match word.split_once('=') {
            Some((p, v)) => (p, Some(v)),
            None => (word, None),
        };
        let hits: Vec<Act> = match LONG.iter().find(|(f, _)| *f == prefix) {
            Some((_, act)) => vec![*act],
            None => LONG.iter().filter(|(f, _)| f.starts_with(prefix)).map(|(_, a)| *a).collect(),
        };
        // 含糊缩写已由 args::root_ambiguity 在更早时报错。
        let Some(act) = hits.first().copied() else {
            return Ok(if word.contains(' ') { None } else { Some((vec![], Some(word.to_string()))) });
        };
        if let Some(v) = explicit {
            return Err(fail(&format!("argument {}: ignored explicit argument {}", act.name(), repr(v))));
        }
        return Ok(Some((vec![act], None)));
    }
    if let Some((p, v)) = word.split_once('=') {
        if let Some(act) = p.strip_prefix('-').filter(|c| c.chars().count() == 1).and_then(|c| Act::short(c.chars().next().unwrap_or(' '))) {
            return Err(fail(&format!("argument {}: ignored explicit argument {}", act.name(), repr(v))));
        }
    }
    let mut rest = word[1..].chars();
    let Some(first) = rest.next().and_then(Act::short) else {
        return Ok(if word.contains(' ') { None } else { Some((vec![], Some(word.to_string()))) });
    };
    // 短选项拼接（如 `-vh`）：逐个字符认作短选项，认不出的部分整体记为无法识别。
    let mut acts = vec![first];
    let mut explicit: String = rest.collect();
    while let Some(c) = explicit.chars().next() {
        if c == '-' {
            return Err(fail(&format!("argument {}: ignored explicit argument {}", acts[acts.len() - 1].name(), repr(&explicit))));
        }
        match Act::short(c) {
            Some(act) => {
                acts.push(act);
                explicit = explicit[c.len_utf8()..].to_string();
            }
            None => return Ok(Some((acts, Some(format!("-{explicit}"))))),
        }
    }
    Ok(Some((acts, None)))
}

/// 解析顶层选项，直到第一个命令词。
pub fn parse(args: &[OsString]) -> Root {
    let mut verbose = false;
    let mut extras: Vec<String> = Vec::new();
    for (i, raw) in args.iter().enumerate() {
        let word = raw.to_string_lossy();
        let is_option = word.starts_with('-') && word.len() > 1 && word != "--" && !is_negative_number(&word);
        let parsed = if is_option {
            match optional(&word) {
                Ok(p) => p,
                Err(code) => return Root::Exit(code),
            }
        } else {
            None
        };
        let Some((acts, unknown)) = parsed else {
            // 末尾单独的 “--” 没有位置参数可吸收，记为无法识别的参数。
            if word == "--" && i + 1 == args.len() {
                extras.push(word.into_owned());
                break;
            }
            // 第一个位置参数就是命令；“--” 也当作命令名，报 invalid choice。
            if !COMMANDS.contains(&word.as_ref()) {
                match crate::ext::claims_command(&word) {
                    Ok(true) => {}
                    Ok(false) => return Root::Exit(invalid_choice(&word)),
                    Err(e) => {
                        eprintln!("hb: 无法确认 {word} 是不是扩展的命令：{e}");
                        return Root::Exit(1);
                    }
                }
            }
            if !extras.is_empty() {
                return Root::Exit(fail(&format!("unrecognized arguments: {}", extras.join(" "))));
            }
            return Root::Run { verbose, index: i };
        };
        extras.extend(unknown);
        for act in acts {
            match act {
                Act::Help => {
                    print!("{}", help());
                    return Root::Exit(0);
                }
                Act::Version => {
                    println!("{}", crate::VERSION);
                    return Root::Exit(0);
                }
                Act::Verbose => verbose = true,
            }
        }
    }
    if !extras.is_empty() {
        return Root::Exit(fail(&format!("unrecognized arguments: {}", extras.join(" "))));
    }
    Root::Run { verbose, index: args.len() }
}
