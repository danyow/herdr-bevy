//! hb ssh：命令行解析、只读与接收端部分，运维端写操作在 ssh_ops.rs。
//!
//! 操作：receive（远端调用入口）、pin、key、status、external list/add/remove、plan、sync、isolate、init、adopt、
//! enroll、rotate、revoke、apply、retry、recover、acknowledge、bind、tunnel、test、inventory、credentials-init、credential-set。
//! external pair 与 whip-host 是 Whip 扫码配对的交互式会话，见 whip.rs（forced command 的新旧写法都能识别）。
//! 回执日志结构异常时报错。

use std::ffi::OsString;
use std::io::Read;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::pyos::py_str;
use crate::ssh_access::{self, Policy, Verified};
use crate::ssh_derive::{self, Journal, MANUAL, VERIFIED, WAITING};
use crate::{pyjson, util};

const NO_INIT: &str = "请先用 hb ssh init 初始化运维签名和管理密钥";
const LEVEL_CHOICES: [&str; 3] = ["keys", "sessions", "network"];

enum Outcome {
    Lines(Vec<String>, bool),
}

type Run = Result<Outcome, String>;

fn parser(action: &str) -> Option<Parser> {
    let (prog, args): (&'static str, Vec<Arg>) = match action {
        "pin" => (
            "hb ssh pin",
            vec![Arg::positional("public_key", "").metavar("公钥文件"), Arg::option(&["--minimum"], "minimum", "最低接受的策略版本").int()],
        ),
        "key" => ("hb ssh key", vec![Arg::flag(&["--new"], "new", "生成一代新的专用密钥")]),
        "status" => ("hb ssh status", vec![Arg::flag(&["--json"], "json", "")]),
        "sessions" => ("hb ssh sessions", vec![Arg::positional("node", "").optional(), Arg::flag(&["--json"], "json", "")]),
        "logins" => ("hb ssh logins", vec![
            Arg::positional("node", "").optional(),
            Arg::option(&["--days"], "days", "显示最近几天的趋势，默认 14，最多 70").int(),
            Arg::flag(&["--refresh"], "refresh", "立即读取，不等定时读取"),
            Arg::flag(&["--install"], "install", "在设备上安装统计（只读取日志与内存，不限制登录）"),
            Arg::flag(&["--uninstall"], "uninstall", "停止设备上的统计，保留累计数据"),
            Arg::flag(&["--json"], "json", ""),
        ]),
        "disconnect" => ("hb ssh disconnect", vec![
            Arg::positional("node", ""), Arg::positional("session", ""),
            Arg::flag(&["--apply"], "apply", "断开预览中的会话"),
            Arg::option(&["--expect"], "expect", "预览标识"),
        ]),
        "standby" => ("hb ssh standby", vec![
            Arg::positional("node", ""),
            Arg::flag(&["--setup"], "setup", "绑定手机验证器并启用；已绑定时只更新入口").exclusive(1),
            Arg::flag(&["--off"], "off", "停用").exclusive(1),
            Arg::flag(&["--rebind"], "rebind", "与 --setup 一起用：换手机，重新显示二维码"),
        ]),
        "external list" => ("hb ssh external list", vec![]),
        "sync" => ("hb ssh sync", vec![Arg::positional("node", "").optional(), Arg::flag(&["--apply"], "apply", "签名并下发")]),
        "plan" => (
            "hb ssh plan",
            vec![
                Arg::flag(&["--activate"], "activate", ""),
                Arg::option(&["--isolate"], "isolate", "").metavar("机器"),
                Arg::option(&["--level"], "level", "").choices(&LEVEL_CHOICES),
            ],
        ),
        "isolate" => (
            "hb ssh isolate",
            vec![
                Arg::positional("node", ""),
                Arg::option(&["--level"], "level", "").choices(&LEVEL_CHOICES),
                Arg::option(&["--reason"], "reason", "").required(),
                Arg::flag(&["--apply"], "apply", ""),
            ],
        ),
        "receive" => (
            "hb ssh receive",
            vec![Arg::positional("mode", "").choices(&["check", "read", "apply"]), Arg::option(&["--node"], "node", "核对预期的接收端身份")],
        ),
        "init" => ("hb ssh init", vec![]),
        "credentials-init" => ("hb ssh credentials-init", vec![]),
        "credential-set" => ("hb ssh credential-set", vec![Arg::positional("name", "")]),
        "adopt" => ("hb ssh adopt", vec![Arg::positional("node", ""), Arg::flag(&["--apply"], "apply", "执行预览中的待处理项")]),
        "enroll" => (
            "hb ssh enroll",
            vec![
                Arg::positional("node", ""),
                Arg::option(&["--account"], "account", ""),
                Arg::option(&["--public-key"], "public_key", "发起方专用公钥文件，- 读取标准输入"),
                Arg::flag(&["--local-key"], "local_key", "登记当前机器本机公钥"),
                Arg::option(&["--host"], "host", "独立管理连接的主机"),
                Arg::option(&["--port"], "port", "").int(),
                Arg::option(&["--host-keys"], "host_keys", "从可信入口核对的主机公钥文件，每行一把"),
                Arg::option(&["--inside"], "inside", "容器内受管授权文件的路径"),
            ],
        ),
        "external add" => (
            "hb ssh external add",
            vec![
                Arg::positional("name", "登记名（字母、数字、点、下划线、连字符）"),
                Arg::option(&["--alias"], "alias", "显示名，默认同登记名"),
                Arg::option(&["--role"], "role", "舰队角色，可重复").append().required(),
                Arg::option(&["--public-key"], "public_key", "设备的 Ed25519 公钥文件，- 读取标准输入").required(),
            ],
        ),
        "external remove" => ("hb ssh external remove", vec![Arg::positional("name", "")]),
        "external pair" => (
            "hb ssh external pair",
            vec![
                Arg::positional("name", "登记名；已登记的手机用原名，可再添加一台工作站"),
                Arg::option(&["--target"], "target", "手机要添加的工作站，默认本机"),
                Arg::option(&["--alias"], "alias", "显示名，默认用 Whip 报上的设备名"),
                Arg::option(&["--role"], "role", "新登记时的舰队角色，默认 mobile").append(),
                Arg::option(&["--host"], "host", "写进二维码的连接地址，默认目标机的 Tailnet IPv4"),
                Arg::option(&["--ttl"], "ttl", "配对码有效秒数").int(),
                Arg::option(&["--herdr-session"], "herdr_session", "Whip 默认进入的 Herdr 会话，默认目标机上正在使用的会话"),
            ],
        ),
        "whip-host" => ("hb ssh whip-host", vec![Arg::option(&["--ttl"], "ttl", "").int()]),
        "rotate" => ("hb ssh rotate", vec![Arg::positional("node", ""), Arg::positional("public_key", "")]),
        "revoke" => ("hb ssh revoke", vec![Arg::positional("node", ""), Arg::positional("fingerprint", "")]),
        "apply" => ("hb ssh apply", vec![Arg::flag(&["--activate"], "activate", "回读暂存区块后切换授权")]),
        "retry" => ("hb ssh retry", vec![Arg::positional("node", "").optional()]),
        "recover" => (
            "hb ssh recover",
            vec![
                Arg::positional("node", ""),
                Arg::option(&["--public-key"], "public_key", ""),
                Arg::option(&["--host-keys"], "host_keys", ""),
                Arg::option(&["--tailscale-device"], "tailscale_device", "从可信入口核对的新 Tailnet 设备 ID"),
                Arg::flag(&["--verified"], "verified", "已从带外入口核对恢复设备身份"),
            ],
        ),
        "acknowledge" => (
            "hb ssh acknowledge",
            vec![
                Arg::positional("node", ""),
                Arg::positional("line", ""),
                Arg::option(&["--evidence"], "evidence", "").required(),
                Arg::flag(&["--restored"], "restored", ""),
            ],
        ),
        "bind" => (
            "hb ssh bind",
            vec![
                Arg::positional("node", ""),
                Arg::positional("label", ""),
                Arg::positional("kind", "").choices(&["tailscale", "external", "manual"]),
                Arg::positional("resource", ""),
                Arg::option(&["--level"], "level", "").choices(&["sessions", "network"]),
                Arg::option(&["--adapter"], "adapter", ""),
                Arg::flag(&["--approval-checked"], "approval_checked", "已核对设备审批和预授权入网密钥"),
                Arg::flag(&["--complete"], "complete", "控制点覆盖此级别所有相关流量"),
                Arg::option(&["--note"], "note", ""),
            ],
        ),
        "tunnel" => (
            "hb ssh tunnel",
            vec![
                Arg::positional("label", ""),
                Arg::positional("owner", ""),
                Arg::positional("unit", ""),
                Arg::positional("nodes", "").one_or_more(),
            ],
        ),
        "test" => (
            "hb ssh test",
            vec![
                Arg::positional("node", ""),
                Arg::option(&["--via"], "via", "").metavar("跳板"),
                Arg::option(&["--fingerprint"], "fingerprint", ""),
            ],
        ),
        "inventory" => ("hb ssh inventory", vec![Arg::flag(&["--json"], "json", "")]),
        _ => return None,
    };
    Some(Parser { prog, description: "", args })
}

const ACTIONS: [&str; 28] = [
    "init", "pin", "adopt", "key", "status", "enroll", "external", "rotate", "revoke", "sync", "plan", "apply", "retry", "isolate",
    "recover", "acknowledge", "bind", "tunnel", "test", "inventory", "credentials-init", "credential-set", "whip-host", "receive", "sessions", "logins", "disconnect", "standby",
];
const ACTION_HELP: [&str; 28] = [
    "初始化运维端，私钥用舰队 age 托管给 secrets 设备",
    "在当前节点固定核对过的运维签名公钥",
    "经 hc 固定签名公钥、安装运维连接公钥并暂存投递（默认只预览）",
    "输出本机专用登录公钥",
    "查看授权矩阵及接收端、线路回执",
    "登记已核对的 SSH 读写端点与账户",
    "外部发起端（手机、平板等不装 hb 的设备）",
    "登记新公钥，验证后再撤销旧公钥",
    "从策略撤销公钥指纹",
    "按舰队角色和角色目录同步 SSH 授权（默认只预览）",
    "预览策略应用或节点隔离",
    "暂存或应用签名策略并回读",
    "重试待应用的授权和隔离线路",
    "预览或执行三级隔离",
    "登记新身份并显式恢复隔离线路和授权",
    "记录外部控制台的实际回读",
    "登记隔离线路所用的机外控制点",
    "登记健康对端可停止的 systemd 用户隧道",
    "用专用密钥建立新 SSH 连接，核对规则与主机身份",
    "只读盘点各设备现有的 SSH 登录授权",
    "生成独立的运维 age 解密身份",
    "通过标准输入读取并加密运维令牌",
    "（内部）Whip 配对的目标机会话，经标准输入输出与运维端通信",
    "从标准输入读取签名策略并返回本机回执",
    "查看实时 SSH 会话",
    "查看各设备的 SSH 登录次数与内存占用",
    "断开指定 SSH 会话（默认只预览）",
    "备用机：凭手机动态码临时进入（不带选项时显示状态）",
];
const EXTERNAL: [&str; 4] = ["list", "add", "pair", "remove"];
const EXTERNAL_HELP: [&str; 4] = [
    "列出外部发起端及其可登录的机器",
    "登记外部发起端：公钥和舰队角色签入策略并投递",
    "显示 Whip 配对二维码，手机扫码后核对校验码并登记（不需要 whipair）",
    "撤销外部发起端，公钥指纹记入已撤销名单",
];

/// `hb ssh` 与 `hb ssh external` 这一层的解析：只在操作缺失、写错或要显示帮助时使用。
fn level_parse(prog: &'static str, choices: &'static [&'static str], help: &'static [&'static str], args: &[OsString]) -> i32 {
    let parser = Parser { prog, description: "", args: vec![Arg::subcommand("action", choices).metavar("<操作>").subhelp(help)] };
    match parser.parse(args) {
        // 合法的操作不会走到这里（调用方已直接分发）。
        Ok(_) => 2,
        Err(Exit::Code(code)) => code,
    }
}

/// type=int 的取值（Parser 已按 int() 的写法校验）。
fn int_value(text: &str) -> i64 {
    text.trim().replace('_', "").parse::<i64>().unwrap_or(0)
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    // 非 UTF-8 参数按替换字符处理（登记名等会因此按无效写法报错）。
    let argv: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut action = argv.first().cloned().unwrap_or_default();
    let mut rest = argv.get(1..).unwrap_or(&[]).to_vec();
    if !ACTIONS.contains(&action.as_str()) {
        return level_parse("hb ssh", &ACTIONS, &ACTION_HELP, args);
    }
    if action == "external" {
        match argv.get(1).map(String::as_str) {
            Some(sub) if EXTERNAL.contains(&sub) => {
                action = format!("external {sub}");
                rest = argv[2..].to_vec();
            }
            _ => return level_parse("hb ssh external", &EXTERNAL, &EXTERNAL_HELP, &args[1..]),
        }
    }
    // Whip 临时授权条目的 forced command（见 whip.rs）：只把请求转给配对会话。
    if action == "whip-host" && std::env::var(crate::whip::EXCHANGE_ENV).as_deref() == Ok("1") && rest.len() == 1 {
        return crate::whip::exchange(&rest[0]);
    }
    let Some(parser) = parser(&action) else { return level_parse("hb ssh", &ACTIONS, &ACTION_HELP, args) };
    let os: Vec<OsString> = rest.iter().map(OsString::from).collect();
    let parsed = if action == "external add" { parse_external_add(&parser, &os) } else { parser.parse(&os) };
    let m = match parsed {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    if action == "whip-host" {
        return crate::whip::host(m.value("ttl").map_or(crate::whip::DEFAULT_TTL, int_value));
    }
    if action == "receive" {
        return receive_main(m.value("mode").unwrap_or(""), m.value("node").unwrap_or(""));
    }
    if action == "logins" {
        let options = crate::ssh_logins::Options {
            node: m.value("node").unwrap_or("").into(),
            days: m.value("days").map_or(crate::ssh_logins::TREND_DAYS as i64, int_value).clamp(1, 70) as usize,
            json: m.flag("json"),
            refresh: m.flag("refresh"),
            install: m.flag("install"),
            uninstall: m.flag("uninstall"),
        };
        return match crate::ssh_logins::main(&options) {
            Ok(text) => { println!("{text}"); 0 }
            Err(e) => { eprintln!("hb: {e}"); 1 }
        };
    }
    if action == "sessions" || action == "disconnect" {
        let target = m.value("node").unwrap_or("");
        let result = if action == "sessions" {
            crate::ssh_live::sessions(target).map(|snapshot| {
                if m.flag("json") {
                    serde_json::json!({"sessions":snapshot.rows,"errors":snapshot.errors}).to_string()
                } else {
                    snapshot.rows.iter().map(crate::ssh_live::label).chain(snapshot.errors).collect::<Vec<_>>().join("\n")
                }
            })
        } else {
            let id = m.value("session").unwrap_or("");
            if m.flag("apply") {
                m.value("expect").filter(|value| !value.is_empty()).ok_or_else(|| "请提供预览中的 --expect".to_string())
                    .and_then(|expect| crate::ssh_live::disconnect(target, id, expect))
            } else {
                crate::ssh_live::sessions(target).and_then(|snapshot| {
                    snapshot.rows.iter().find(|row| row["id"] == id).map(|row| {
                        format!("{}\n断开会结束其承载的通道，托管连接可能重连。\n预览标识 --expect {}",
                            crate::ssh_live::label(row), row["expect"].as_str().unwrap_or(""))
                    }).ok_or_else(|| snapshot.errors.first().cloned().unwrap_or_else(|| format!("找不到 SSH 会话 {id}")))
                })
            }
        };
        return match result {
            Ok(value) => { println!("{value}"); 0 }
            Err(e) => { eprintln!("hb: {e}"); 1 }
        };
    }
    if action == "standby" {
        if m.flag("rebind") && !m.flag("setup") {
            eprintln!("hb ssh：--rebind 要和 --setup 一起用");
            return 2;
        }
        return match crate::standby::manage(m.value("node").unwrap_or(""), m.flag("setup"), m.flag("rebind"), m.flag("off")) {
            Ok(lines) => { lines.iter().for_each(|l| println!("{l}")); 0 }
            Err(e) => { eprintln!("hb ssh：{e}"); 1 }
        };
    }
    let port = m.value("port").map_or(0, int_value);
    config::hold_warnings();
    if action == "inventory" {
        // 出错时输出 `hb: 说明` 并退出 1。
        return match crate::ssh_ops::inventory(m.flag("json")) {
            Ok(text) => {
                proceed();
                println!("{text}");
                0
            }
            Err(e) => {
                proceed();
                eprintln!("hb: {e}");
                1
            }
        };
    }
    let result = match action.as_str() {
        "pin" => pin_cmd(m.value("public_key").unwrap_or(""), m.value("minimum")),
        "key" => {
            proceed();
            key_cmd(m.flag("new"))
        }
        "status" => status_cmd(m.flag("json")),
        "external list" => external_list(),
        "external pair" => {
            proceed();
            let ttl = m.value("ttl").map_or(crate::whip::DEFAULT_TTL, int_value);
            crate::whip::pair_cmd(m.value("name").unwrap_or(""), m.value("target").unwrap_or(""), m.values("role"), m.value("alias").unwrap_or(""), m.value("host").unwrap_or(""), ttl, m.value("herdr_session").unwrap_or(""))
                .map(|res| Outcome::Lines(res.lines, res.ok))
        }
        "plan" => preview(m.flag("activate"), m.value("isolate").unwrap_or(""), ssh_access::level_of(m.value("level").unwrap_or("keys"))),
        "isolate" if !m.flag("apply") => preview(false, m.value("node").unwrap_or(""), ssh_access::level_of(m.value("level").unwrap_or("keys"))),
        _ => write_cmd(&action, &m, port),
    };
    match result {
        Ok(Outcome::Lines(lines, ok)) => {
            proceed();
            for line in lines {
                println!("{line}");
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => {
            proceed();
            match e.strip_prefix(crate::ssh_ops::TRACEBACK) {
                Some(message) => eprintln!("hb: {message}"),
                None => eprintln!("hb ssh：{e}"),
            }
            1
        }
    }
}

fn ops(found: crate::ssh_ops::Run) -> Run {
    Ok(match found? {
        Some(res) => Outcome::Lines(res.lines, res.ok),
        // 回执日志结构异常（见 ssh_ops::Run）。
        None => return Err(format!("{}{}", crate::ssh_ops::TRACEBACK, crate::ssh_ops::LEDGER_UNUSUAL)),
    })
}

/// 读取内容参数（见 [`read_input`]）；给出提前结束的结果时直接返回。
macro_rules! input {
    ($value:expr) => {
        match read_input($value)? {
            Ok(text) => text,
            Err(outcome) => return Ok(outcome),
        }
    };
}

/// 运维端的写操作（ssh_ops）。
fn write_cmd(action: &str, m: &crate::args::Matches, port: i64) -> Run {
    use crate::ssh_ops;
    let value = |k: &str| m.value(k).unwrap_or("").to_string();
    match action {
        "init" => ops(ssh_ops::init()),
        "credentials-init" => ops(ssh_ops::credentials_init()),
        "credential-set" => {
            let token = match String::from_utf8(read_stdin()?) {
                Ok(t) => t,
                Err(_) => return Err("标准输入不是 UTF-8 文本".into()),
            };
            ops(ssh_ops::set_secret(&value("name"), &token))
        }
        "adopt" => ops(ssh_ops::adopt(&value("node"), m.flag("apply"))),
        "enroll" => {
            let local = m.flag("local_key");
            if local && (!value("public_key").is_empty() || ssh_access::resolve(&fleet()?, &value("node"))? != config::load_node().name) {
                return Err("--local-key 仅用于登记本机，且不能同时提供公钥文件".into());
            }
            let keys = match m.value("host_keys").filter(|v| !v.is_empty()) {
                Some(file) => Some(crate::roles::splitlines(&input!(file)).into_iter().map(str::to_string).collect()),
                None => None,
            };
            let public = if local { ssh_access::device_key(false)? } else { input!(&value("public_key")) };
            let inside = m.value("inside").unwrap_or("/run/keys/authorized_keys");
            ops(ssh_ops::enroll(&value("node"), &value("account"), &public, &value("host"), port, keys, inside))
        }
        "external add" => {
            let public = input!(&value("public_key"));
            ops(ssh_ops::add_external(&value("name"), &value("alias"), &public, &m.values("role")))
        }
        "external remove" => ops(ssh_ops::remove_external(&value("name"))),
        "rotate" => {
            let public = input!(&value("public_key"));
            ops(ssh_ops::rotate(&value("node"), &public, ""))
        }
        "revoke" => ops(ssh_ops::rotate(&value("node"), "", &value("fingerprint"))),
        "sync" => ops(ssh_ops::sync(m.flag("apply"), &value("node"))),
        "apply" => ops(ssh_ops::apply(m.flag("activate"), "")),
        "retry" => ops(ssh_ops::apply(false, &value("node"))),
        "isolate" => ops(ssh_ops::isolate(&value("node"), ssh_access::level_of(m.value("level").unwrap_or("keys")), &value("reason"))),
        "recover" => {
            let public = input!(&value("public_key"));
            let hosts = input!(&value("host_keys"));
            let keys: Vec<String> = crate::roles::splitlines(&hosts).into_iter().map(str::to_string).collect();
            ops(ssh_ops::recover(&value("node"), &public, &keys, m.flag("verified"), &value("tailscale_device")))
        }
        "acknowledge" => ops(ssh_ops::acknowledge(&value("node"), &value("line"), &value("evidence"), m.flag("restored"))),
        "bind" => {
            let binding = json!({
                "kind": value("kind"), "resource": value("resource"), "level": ssh_access::level_of(m.value("level").unwrap_or("network")),
                "adapter": value("adapter"), "approval_checked": m.flag("approval_checked"), "complete": m.flag("complete"), "note": value("note"),
            });
            ops(ssh_ops::bind(&value("node"), &value("label"), binding))
        }
        "tunnel" => ops(ssh_ops::tunnel(&value("label"), &value("owner"), &value("unit"), &m.values("nodes"))),
        "test" => ops(ssh_ops::test(&value("node"), &value("via"), &value("fingerprint"))),
        _ => unreachable!(),
    }
}

/// `hb ssh external add` 的用法行：必填选项的写法与取值分开折行，与 Parser 的排版不同，所以写死。
const EXTERNAL_ADD_USAGE: &str = "usage: hb ssh external add [-h] [--alias ALIAS] --role ROLE --public-key\n                           PUBLIC_KEY\n                           name";

/// 解析 external add 的参数：先截下帮助和用法错误的输出，把用法行换成 EXTERNAL_ADD_USAGE 再打印。
fn parse_external_add(parser: &Parser, os: &[OsString]) -> Result<crate::args::Matches, Exit> {
    use std::io::{Read, Seek, Write};
    use std::os::unix::io::AsRawFd;
    let capture = || -> Option<std::fs::File> {
        let dir = std::env::temp_dir();
        for i in 0..100 {
            let path = dir.join(format!(".hf-usage-{}-{i}", std::process::id()));
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path) {
                let _ = std::fs::remove_file(&path);
                return Some(f);
            }
        }
        None
    };
    let (Some(mut out), Some(mut err)) = (capture(), capture()) else { return parser.parse(os) };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let saved = unsafe { (libc::dup(1), libc::dup(2)) };
    unsafe {
        libc::dup2(out.as_raw_fd(), 1);
        libc::dup2(err.as_raw_fd(), 2);
    }
    let result = parser.parse(os);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::dup2(saved.0, 1);
        libc::dup2(saved.1, 2);
        libc::close(saved.0);
        libc::close(saved.1);
    }
    let usage = parser.usage();
    for (file, stdout) in [(&mut out, true), (&mut err, false)] {
        let mut text = String::new();
        let _ = file.seek(std::io::SeekFrom::Start(0));
        let _ = file.read_to_string(&mut text);
        let text = text.replacen(&usage, EXTERNAL_ADD_USAGE, 1);
        if stdout {
            print!("{text}");
        } else {
            eprint!("{text}");
        }
    }
    result
}

/// 打印读取配置时暂存的警告。
fn proceed() {
    config::release_warnings(true);
}

fn fleet() -> Result<Fleet, String> {
    config::load_fleet()
}

// ---- receive：远端调用入口 ----

/// 从标准输入读取签名策略并返回本机回执：stdout 一行按键排序的 JSON，出错时 {"error"} 并退出 1。
fn receive_main(mode: &str, expected: &str) -> i32 {
    let mut data = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut data) {
        return receive_error(&util::os_error(&e, None));
    }
    // BOM：HB 写出的签名策略里不会出现，直接报错。
    // 无效的 UTF-8 字节换成替换字符，不会通过后面的格式与验签核对；浮点数照常核对。
    let owned = String::from_utf8_lossy(&data).into_owned();
    let text = owned.as_str();
    if text.starts_with('\u{feff}') {
        return receive_error("Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)");
    }
    let document = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => m,
        // 不是 JSON 对象：核对本机签名公钥之后报“签名文件格式无效”，空对象走同一条路径。
        Ok(_) => Map::new(),
        Err(e) => {
            // NaN、Infinity 不是标准 JSON：换成占位字符串后照常走验签流程，验签时报“内容无效”。
            let marker = format!("\"{}\"", ssh_access::NONFINITE);
            let relaxed = regex::Regex::new(r"-?Infinity|NaN").unwrap().replace_all(text, marker.as_str()).into_owned();
            match serde_json::from_str::<Value>(&relaxed) {
                Ok(Value::Object(m)) if relaxed != text => m,
                Ok(_) if relaxed != text => Map::new(),
                _ => return receive_error(&pyjson::loads_error(text, &e)),
            }
        }
    };
    let fleet = match fleet() {
        Ok(f) => f,
        Err(e) => return receive_error(&e),
    };
    match crate::ssh_manage::receive(&document, mode, &fleet, expected) {
        Ok(reply) => {
            println!("{}", ssh_access::to_json(&Value::Object(reply)).trim_end());
            0
        }
        Err(e) => receive_error(&e),
    }
}

fn receive_error(message: &str) -> i32 {
    println!("{}", ssh_access::to_json(&json!({"error": message})).trim_end());
    1
}

// ---- pin、key ----

/// 读取内容参数：`-` 读标准输入，否则按 UTF-8 读文件；文件不是 UTF-8 时报错。
fn read_input(value: &str) -> Result<Result<String, Outcome>, String> {
    if value.is_empty() {
        return Ok(Ok(String::new()));
    }
    if value == "-" {
        let data = read_stdin()?;
        // 无效字节换成替换字符，在后续解析中不被接受。
        return Ok(Ok(String::from_utf8_lossy(&data).into_owned()));
    }
    let path = std::path::Path::new(value);
    let data = std::fs::read(path).map_err(|e| util::os_error(&e, Some(path)))?;
    // 统一换行。
    match String::from_utf8(data) {
        Ok(t) => Ok(Ok(t.replace("\r\n", "\n").replace('\r', "\n"))),
        Err(e) => Err(utf8_error(e.as_bytes(), e.utf8_error())),
    }
}

/// 不是 UTF-8 时的说明（'utf-8' codec can't decode byte …）。
fn utf8_error(bytes: &[u8], e: std::str::Utf8Error) -> String {
    let at = e.valid_up_to();
    let byte = bytes.get(at).copied().unwrap_or(0);
    let reason = match e.error_len() {
        None => "unexpected end of data",
        Some(_) if (0x80..0xc2).contains(&byte) || byte >= 0xf5 => "invalid start byte",
        Some(_) => "invalid continuation byte",
    };
    if e.error_len().is_none() && bytes.len() - at > 1 {
        return format!("'utf-8' codec can't decode bytes in position {at}-{}: {reason}", bytes.len() - 1);
    }
    format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: {reason}")
}

fn read_stdin() -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data).map_err(|e| util::os_error(&e, None))?;
    Ok(data)
}

fn pin_cmd(file: &str, minimum: Option<&str>) -> Run {
    let minimum = minimum.map_or(1, int_value);
    let text = match read_input(file)? {
        Ok(text) => text,
        Err(outcome) => return Ok(outcome),
    };
    Ok(Outcome::Lines(vec![format!("已固定运维签名公钥 {}", ssh_access::pin(&text, minimum)?)], true))
}

fn key_cmd(fresh: bool) -> Run {
    Ok(Outcome::Lines(vec![ssh_access::device_key(fresh)?], true))
}

// ---- status ----

fn operator() -> bool {
    ssh_access::signing_key().is_file() && ssh_access::authority_path().is_file()
}

fn adopt_hint(name: &str, detail: &str) -> String {
    if detail.contains("固定本机 SSH 运维签名公钥") || detail.contains("Permission denied") || detail.contains("缺少独立管理端点或运维私钥") {
        return format!("运行 hb ssh adopt {name} 预览，确认后加 --apply 补齐");
    }
    if detail.contains("独立管理端点当前不可达") {
        return format!("换一个运维端可直达的地址：hb ssh enroll {name} --host <地址> --port <端口>");
    }
    String::new()
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(py_str).collect()
}

fn roles_label(row: &Value) -> String {
    let text = strings(&row["roles"]).join("、");
    if text.is_empty() { "仅接收".into() } else { text }
}

fn keys_of(row: &Value) -> Vec<String> {
    ssh_access::login_keys(row).map(ssh_access::fingerprint).collect()
}

/// 矩阵、机器、公钥和带版本的回执。回执日志结构异常时返回 None。
pub(crate) fn status_data() -> Result<Option<Value>, String> {
    let fleet = fleet()?;
    let mut problem = String::new();
    let current: Option<Policy> = match ssh_access::desired() {
        Ok(found) => found.map(|(p, _)| p),
        Err(e) => {
            problem = e;
            match ssh_access::accepted(true, true)? {
                Some(Verified::Current(p)) => Some(p),
                _ => None,
            }
        }
    };
    let policy = match &current {
        Some(p) => Policy { data: p.data.clone() },
        None => Policy::new(ssh_access::new_policy())?,
    };
    let Some(journal) = Journal::load()? else { return Ok(None) };
    let grants = policy.data["grants"].as_object().cloned().unwrap_or_default();
    let isolation = policy.data["isolation"].as_object().cloned().unwrap_or_default();
    let mut names: Vec<String> = fleet.hosts().map(|n| n.name.clone()).chain(policy.devices().keys().cloned()).collect();
    names.sort();
    names.dedup();
    let mut devices = Map::new();
    for name in &names {
        let node = fleet.host(name);
        let row = policy.device(name);
        let external = ssh_access::is_external(row);
        let alias = if external {
            py_str(&row.unwrap()["alias"])
        } else {
            node.map(|n| n.display_name().to_string()).unwrap_or_else(|| name.clone())
        };
        let mut info = Map::new();
        info.insert("alias".into(), json!(alias));
        info.insert("enrolled".into(), json!(row.is_some()));
        info.insert("external".into(), json!(external));
        info.insert("roles".into(), row.map(|r| r["roles"].clone()).unwrap_or(json!([])));
        info.insert("workspace".into(), row.and_then(|r| r.get("workspace")).cloned().unwrap_or(Value::Null));
        info.insert("role_label".into(), json!(row.map(roles_label).unwrap_or_default()));
        let account = match row {
            Some(r) => r["account"].clone(),
            None => json!(node.map(|n| n.user.clone()).unwrap_or_default()),
        };
        info.insert("account".into(), account);
        info.insert("keys".into(), json!(row.map(keys_of).unwrap_or_default()));
        let kind = match row {
            Some(r) => r["kind"].clone(),
            None => json!(if fleet.ssh_hosts.iter().any(|h| h.name == *name) { "ssh" } else { "hf" }),
        };
        info.insert("kind".into(), kind);
        info.insert("endpoint".into(), row.and_then(|r| r.get("endpoint")).cloned().unwrap_or(Value::Null));
        info.insert("level".into(), json!(policy.level(name)));
        info.insert("receipt".into(), journal.get(&format!("keys/{name}"), policy.revision()));
        info.insert("network".into(), json!({}));
        info.insert("sessions".into(), json!({}));
        if external {
            info.insert("account".into(), json!(""));
            info.insert("receipt".into(), json!({"status": "外部", "detail": "外部发起端只发起登录，无需投递"}));
        } else if row.is_some() && info["receipt"].get("status").map(py_str).as_deref() != Some(VERIFIED) {
            let detail = info["receipt"].get("detail").map(py_str).unwrap_or_default();
            info.insert("hint".into(), json!(adopt_hint(name, &detail)));
        }
        if let (Some(row), Some(_)) = (row, node) {
            if !isolation.contains_key(name) {
                let (roles, workspace) = ssh_derive::device_fields(&fleet, name, &grants);
                let null = Value::Null;
                if json!(roles) != row["roles"] || workspace != *row.get("workspace").unwrap_or(&null) {
                    let text = roles.join("、");
                    info.insert(
                        "hint".into(),
                        json!(format!("舰队角色对应 {}，运行 hb ssh sync {name} --apply 同步", if text.is_empty() { "仅接收" } else { &text })),
                    );
                }
            }
        }
        let level = policy.level(name);
        if level != 0 {
            let mark = isolation[name]["since"].as_i64().unwrap_or(0);
            info.insert("reason".into(), isolation[name]["reason"].clone());
            let mut network = Map::new();
            for (label, binding) in ssh_derive::bindings(&fleet, &policy, name) {
                let mut receipt = journal.get(&format!("network/{name}/{label}"), mark);
                if receipt["status"] == WAITING && binding["kind"] == "manual" {
                    let note = binding.get("note").filter(|v| config::truthy(v)).cloned().unwrap_or(json!("请从机外核对并记录"));
                    receipt = json!({"status": MANUAL, "detail": note});
                }
                receipt.as_object_mut().unwrap().insert("kind".into(), binding["kind"].clone());
                network.insert(label, receipt);
            }
            info.insert("network".into(), Value::Object(network));
            if level >= 2 {
                let mut sessions = Map::new();
                for (other, device) in policy.devices() {
                    if policy.level(other) == 0 && device["kind"] != "ssh" && !ssh_access::is_external(Some(device)) {
                        sessions.insert(other.clone(), journal.get(&format!("sessions/{other}"), policy.revision()));
                    }
                }
                info.insert("sessions".into(), Value::Object(sessions));
            }
        }
        devices.insert(name.clone(), Value::Object(info));
    }
    let mut matrix = Map::new();
    for source in devices.keys() {
        let mut row = Map::new();
        for (target, device) in &devices {
            let decision = policy.decide(source, target);
            row.insert(
                target.clone(),
                json!({"allowed": decision.allowed, "reason": decision.reason, "account": device["account"], "status": device["receipt"]["status"]}),
            );
        }
        matrix.insert(source.clone(), Value::Object(row));
    }
    let initialized = current.is_some() || ssh_access::policy_path().is_file();
    let operator = operator();
    let drift = match &current {
        Some(_) => Value::Object(grants.clone()) != Value::Object(ssh_derive::catalog_grants()?),
        None => false,
    };
    Ok(Some(json!({
        "initialized": initialized, "active": policy.active(), "revision": if current.is_some() { policy.revision() } else { 0 },
        "operator": operator, "devices": devices, "matrix": matrix, "grants": grants, "grants_drift": drift, "problem": problem,
    })))
}

fn status_cmd(as_json: bool) -> Run {
    let Some(data) = status_data()? else { return Err(format!("{}{}", crate::ssh_ops::TRACEBACK, crate::ssh_ops::LEDGER_UNUSUAL)) };
    if as_json {
        return Ok(Outcome::Lines(vec![ssh_access::to_json_pretty(&data).trim_end().to_string()], true));
    }
    let state = if data["active"] == true {
        "已启用"
    } else if data["initialized"] == true {
        "准备阶段"
    } else {
        "尚未初始化"
    };
    let mut lines = vec![format!("SSH 策略 {} · {state}", data["revision"])];
    let problem = data["problem"].as_str().unwrap_or("");
    if !problem.is_empty() {
        lines.push(problem.to_string());
    }
    let grants = data["grants"].as_object().cloned().unwrap_or_default();
    if !grants.is_empty() {
        let mut roles: Vec<&String> = grants.keys().collect();
        roles.sort();
        let parts: Vec<String> = roles
            .iter()
            .map(|role| format!("{role} → {}", strings(&grants[*role]).iter().map(|t| ssh_access::target_label(t)).collect::<Vec<_>>().join("、")))
            .collect();
        lines.push(format!("角色授权：{}", parts.join("；")));
    }
    if data["grants_drift"] == true {
        lines.push("  下一步：角色目录中的 SSH 授权已变更，运行 hb ssh sync 预览，再加 --apply".into());
    }
    let devices = data["devices"].as_object().unwrap();
    for (name, info) in devices {
        let alias = py_str(&info["alias"]);
        if info["enrolled"] != true {
            lines.push(format!("{alias} · 未纳管"));
            continue;
        }
        let receipt = &info["receipt"];
        let who = if info["external"] == true { alias.clone() } else { format!("{alias} / {}", py_str(&info["account"])) };
        let field = |key: &str| receipt.get(key).map(py_str).unwrap_or_default();
        lines.push(format!("{who} · {} · {} · {}", py_str(&info["role_label"]), field("status"), field("detail")));
        if let Some(hint) = info.get("hint").map(py_str).filter(|h| !h.is_empty()) {
            lines.push(format!("  下一步：{hint}"));
        }
        lines.extend(strings(&info["keys"]).into_iter().map(|k| format!("  {k}")));
        for (target, cell) in data["matrix"][name].as_object().unwrap() {
            let device = &devices[target];
            // 外部发起端不接收登录，列出“拒绝”没有信息量；目标优先显示别名。
            if target != name && device["enrolled"] == true && device["external"] != true {
                let allowed = if cell["allowed"] == true { "允许" } else { "拒绝" };
                lines.push(format!("  → {} · {allowed} · {} · {}", py_str(&device["alias"]), py_str(&cell["reason"]), py_str(&cell["status"])));
            }
        }
        let level = info["level"].as_i64().unwrap_or(0);
        if level != 0 {
            lines.push(format!("  {} · {}", ssh_access::level_label(level), py_str(&info["reason"])));
            for (line, check) in info["network"].as_object().unwrap() {
                lines.push(format!("  线路 {line} · {} · {}", py_str(&check["status"]), py_str(&check["detail"])));
            }
            for (node, check) in info["sessions"].as_object().unwrap() {
                lines.push(format!("  对端会话 {node} · {} · {}", py_str(&check["status"]), py_str(&check["detail"])));
            }
        }
    }
    lines.extend(crate::standby::status_lines(&fleet()?));
    Ok(Outcome::Lines(lines, true))
}

// ---- 策略预览：external list、plan、isolate、sync ----

fn desired_policy() -> Result<Policy, String> {
    match ssh_access::desired()? {
        Some((policy, _)) => Ok(policy),
        None => Err(NO_INIT.into()),
    }
}

fn shown(fleet: &Fleet, target: &str) -> String {
    fleet.host(target).map(|n| n.display_name().to_string()).unwrap_or_else(|| target.to_string())
}

fn external_list() -> Run {
    let policy = desired_policy()?;
    let fleet = fleet()?;
    let mut rows = policy.externals();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.is_empty() {
        return Ok(Outcome::Lines(vec!["还没有外部发起端。登记：hb ssh external add <名称> --role <角色> --public-key <文件>".into()], true));
    }
    let mut lines = Vec::new();
    for (name, row) in rows {
        let targets: Vec<String> = policy.receivers().iter().filter(|t| policy.decide(&name, t).allowed).map(|t| shown(&fleet, t)).collect();
        let level = policy.level(&name);
        let state = if level != 0 { format!(" · {}", ssh_access::level_label(level)) } else { String::new() };
        let alias = py_str(&row["alias"]);
        let label = if alias == name { alias } else { format!("{alias}（{name}）") };
        lines.push(format!("{label} · 角色 {}{state}", strings(&row["roles"]).join("、")));
        lines.extend(row["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).map(ssh_access::fingerprint).map(|key| format!("  {key}")));
        let mut scoped: Vec<_> = ssh_access::whip_keys(&row).collect();
        scoped.sort_unstable();
        for (target, key) in scoped {
            let state = if ssh_access::whip_identity_current(&row) && policy.decide(&name, target).allowed { "" } else { " · 已停用" };
            lines.push(format!("  {} · Whip 专用 · {}{state}", ssh_access::fingerprint(key), shown(&fleet, target)));
        }
        let text = targets.join("、");
        lines.push(format!("  可登录：{}", if text.is_empty() { "无" } else { &text }));
    }
    Ok(Outcome::Lines(lines, true))
}

/// 舰队机器按登记名或别名解析；不在舰队中的再按策略里的外部发起端名称或显示名解析（device_name）。
fn device_name(fleet: &Fleet, name: &str, data: &Value) -> Result<String, String> {
    if fleet.host_by_name(name).is_some() {
        return ssh_access::resolve(fleet, name);
    }
    for (key, row) in data["devices"].as_object().into_iter().flatten() {
        if ssh_access::is_external(Some(row)) && (key == name || row["alias"] == name) {
            return Ok(key.clone());
        }
    }
    Err(format!("舰队中没有机器或外部发起端 {name}"))
}

/// 隔离操作的预览部分（原因固定为“预览”）。
fn isolate_data(data: &mut Value, name: &str, level: i64) -> Result<(), String> {
    let previous = data["isolation"].get(name).cloned();
    if let Some(prev) = previous.as_ref().filter(|p| config::truthy(p)) {
        if prev["level"].as_i64().unwrap_or(0) > level {
            return Err("当前等级更高，请通过恢复流程处理".into());
        }
    }
    let keys: Vec<Value> = ssh_access::login_keys(&data["devices"][name]).map(|k| json!(ssh_access::fingerprint(k))).collect();
    let retired = data["retired"].as_array_mut().unwrap();
    retired.extend(keys.iter().cloned());
    data["devices"][name]["keys"] = json!([]);
    data["devices"][name].as_object_mut().unwrap().shift_remove("whip_keys");
    let prev = previous.filter(|p| config::truthy(p));
    let had_key = !keys.is_empty() || prev.as_ref().and_then(|p| p.get("had_key")).is_some_and(config::truthy);
    let since = match &prev {
        Some(p) => p["since"].clone(),
        None => json!(data["revision"].as_i64().unwrap_or(0) + 1),
    };
    data["isolation"][name] = json!({"level": level, "reason": "预览", "had_key": had_key, "since": since});
    Ok(())
}

/// manage.preview 的预览文字（看板确认前显示）。
pub(crate) fn preview_lines(activate: bool, isolation: &str, level: i64) -> Result<Vec<String>, String> {
    let Outcome::Lines(lines, _) = preview(activate, isolation, level)?;
    Ok(lines)
}

fn preview(activate: bool, isolation: &str, level: i64) -> Run {
    let fleet = fleet()?;
    let policy = desired_policy()?;
    if !isolation.is_empty() {
        let name = device_name(&fleet, isolation, &policy.data)?;
        if !policy.active() || policy.device(&name).is_none() {
            return Err("请先启用策略并纳管要隔离的机器".into());
        }
        if ssh_access::is_external(policy.device(&name)) && level != 1 {
            return Err("外部发起端只能撤销授权（1 级）".into());
        }
        let mut data = policy.data.clone();
        isolate_data(&mut data, &name, level)?;
        data["revision"] = json!(data["revision"].as_i64().unwrap_or(0) + 1);
        let candidate = Policy::new(data)?;
        let targets: Vec<String> =
            candidate.devices().keys().filter(|n| **n != name && policy.incoming(n) != candidate.incoming(n)).cloned().collect();
        let joined = targets.join("、");
        let mut lines = vec![
            format!("{name} · {}", ssh_access::level_label(level)),
            "撤销这台机器的出入方向及旧公钥".to_string(),
            format!("受影响的授权接收端 {}", if joined.is_empty() { "无" } else { &joined }),
        ];
        let mut peers: Vec<String> = Vec::new();
        for cfg in fleet.hosts() {
            let parent = cfg.raw.get("parent").is_some_and(|p| *p == name.as_str());
            let routed = cfg.raw.get("routes").and_then(Value::as_array).into_iter().flatten().any(|route| {
                route.get("via").is_some_and(|v| *v == name.as_str())
                    || ssh_access::jump_node(&fleet, &route.get("jump").map(py_str).unwrap_or_default()).is_some_and(|j| j.name == name)
            });
            if parent || routed {
                peers.push(cfg.name.clone());
            }
        }
        for target in policy.data["forwarding"].get(&name).and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
            if !peers.contains(target) {
                peers.push(target.clone());
            }
        }
        if !peers.is_empty() {
            let mut sorted = peers.clone();
            sorted.sort();
            lines.push(format!("途经此节点的机器、跳板和容器 {}", sorted.join("、")));
        }
        let mut seen: Vec<String> = Vec::new();
        for n in std::iter::once(name.clone()).chain(peers.iter().cloned()) {
            if seen.contains(&n) {
                continue;
            }
            seen.push(n.clone());
            if let Some(cfg) = fleet.host(&n) {
                if let Some(services) = cfg.raw.get("services").filter(|s| config::truthy(s)) {
                    let names: Vec<String> = match services {
                        Value::Object(m) => m.keys().cloned().collect(),
                        Value::Array(a) => a.iter().map(py_str).collect(),
                        other => vec![py_str(other)],
                    };
                    lines.push(format!("{} 的服务 {}", cfg.display_name(), names.join("、")));
                }
            }
        }
        if level >= 2 {
            lines.push("停止相关 hc、桌面转发和登记的反向隧道".into());
        }
        if level == 3 {
            lines.push("切断登记的网络与业务流量，请确认带外救援入口".into());
        }
        for (label, binding) in ssh_derive::bindings(&fleet, &candidate, &name) {
            let note = binding.get("note").filter(|v| config::truthy(v)).unwrap_or(&binding["kind"]);
            lines.push(format!("线路 {label} · {}", py_str(note)));
        }
        return Ok(Outcome::Lines(lines, true));
    }
    let mut lines = vec![format!("策略 {} · {}", policy.revision(), if policy.active() { "已启用" } else { "准备阶段" })];
    let mut names: Vec<&String> = policy.devices().keys().collect();
    names.sort();
    for name in names {
        let row = &policy.devices()[name];
        if ssh_access::is_external(Some(row)) {
            let targets: Vec<String> = policy.receivers().into_iter().filter(|t| policy.decide(name, t).allowed).collect();
            let text = targets.join(", ");
            lines.push(format!("{}（外部发起端）· 可登录 {}", py_str(&row["alias"]), if text.is_empty() { "无" } else { &text }));
            continue;
        }
        let mut sources: Vec<String> = policy.incoming(name).into_iter().map(|(s, _)| s).collect();
        sources.sort();
        sources.dedup();
        let text = sources.join(", ");
        lines.push(format!("{name} / {} · 授权 {}", py_str(&row["account"]), if text.is_empty() { "无" } else { &text }));
    }
    if activate {
        lines.push("启用前回读所有接收端的暂存区块，核对后撤下旧控制端授权".into());
        let mut missing: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).filter(|n| policy.device(n).is_none()).collect();
        missing.sort();
        if !missing.is_empty() {
            lines.push(format!("尚待接入 {}", missing.join("、")));
        }
    }
    Ok(Outcome::Lines(lines, true))
}
