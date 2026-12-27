//! `hb open`。
//!
//! 列出全部网页服务、参数校验、`--stop` 停止本地转发、打开本机上的服务（直接用本机回环地址）；
//! 其他节点上的服务与显式线路（含远程桌面、SSH 授权策略、桌面使用方）见 forward_cmd::open_service。

use std::ffi::OsString;
use std::time::Duration;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::services::{self, pad};
use crate::{config, forward_cmd, hc, pyjson};

fn fail(e: &str) -> i32 {
    eprintln!("hb: {e}");
    1
}

/// 用本机浏览器打开；没有图形环境时只返回地址。
fn open_url(url: &str) -> &'static str {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    match hc::run(&[opener.to_string(), url.to_string()], Duration::from_secs(10), None) {
        Some(o) if o.status.success() => "已在浏览器中打开",
        _ => "请手动打开",
    }
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb open",
        description: "",
        args: vec![
            Arg::positional("service", "").optional(),
            Arg::flag(&["--json"], "json", "不带服务名时输出 JSON 列表"),
            Arg::option(&["--via"], "via", "本次通过指定的舰队节点做 SSH 跳板").metavar("节点").exclusive(1),
            Arg::option(&["--route"], "local_route", "本次选用本机直连、本机 Clash 或 Tailscale").choices(&["direct", "clash", "tailscale"]).exclusive(1),
            Arg::option(&["--entry"], "entry", "配合 --via 指定本机到跳板的方式").choices(&config::JUMP_ENTRY),
            Arg::option(&["--egress"], "egress", "配合 --via 指定跳板到目标的方式").choices(&config::JUMP_EGRESS),
            Arg::flag(&["--no-browser"], "no_browser", ""),
            Arg::flag(&["--terminal"], "terminal", "打开支持网页终端的容器服务"),
            Arg::option(&["--resolution"], "resolution", "桌面分辨率：auto 或宽x高").metavar("尺寸"),
            Arg::flag(&["--stop"], "stop", "停止对应线路的本地转发"),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let (via, local_route, entry, egress) = (m.value("via"), m.value("local_route"), m.value("entry"), m.value("egress"));
    if (entry.is_some() || egress.is_some()) && via.is_none() {
        return fail("首跳和出站方式需要同时指定 --via 跳板");
    }
    let Some(key) = m.value("service") else {
        if via.is_some() || local_route.is_some() || m.flag("stop") || m.flag("terminal") || m.value("resolution").is_some() {
            return fail("请指定要操作的桌面服务，例如 hb open vps-east/chromium");
        }
        let fleet = match config::load_fleet() {
            Ok(f) => f,
            Err(e) => return fail(&e),
        };
        let list = services::services(&fleet);
        if m.flag("json") {
            let rows: Vec<Value> = list.iter().map(|s| json!({"service": s.display_key(), "label": s.label, "port": s.port, "local_port": s.local_port, "tailnet": s.tailnet})).collect();
            println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
            return 0;
        }
        for s in list {
            println!("{} {} 端口 {} 本地 {}{}", pad(&s.display_key(), 28), pad(&s.label, 12), pad(&s.port.to_string(), 6), s.local_port, if s.tailnet { "  tailnet" } else { "" });
        }
        return 0;
    };
    if m.value("resolution").is_some() && (m.flag("terminal") || m.flag("stop")) {
        return fail("--resolution 只能在打开桌面时使用");
    }
    if m.flag("stop") {
        let stopped = config::load_fleet().and_then(|fleet| {
            let key = if m.flag("terminal") { services::for_terminal(&fleet, services::find(&fleet, key)?)?.key() } else { key.to_owned() };
            services::stop_forward(&fleet, &key, via, local_route, entry, egress)
        });
        return match stopped {
            Ok(stopped) => {
                println!("{}", if stopped { "已停止转发" } else { "没有运行中的转发" });
                0
            }
            Err(e) => fail(&e),
        };
    }
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => return fail(&e),
    };
    let mut svc = match services::find(&fleet, key) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    if m.flag("terminal") {
        svc = match services::for_terminal(&fleet, svc) {
            Ok(svc) => svc,
            Err(err) => return fail(&err),
        };
    }
    let mut server_size = None;
    if let Some(value) = m.value("resolution") {
        if !services::desktop_tools(&fleet, &svc) {
            return fail("此服务未启用看板分辨率设置");
        }
        match services::resolution(value) {
            Ok(value) if services::server_resolution(&svc) => server_size = Some(value),
            Ok(value) => svc.path = services::resolution_path(&svc.path, &value),
            Err(err) => return fail(&err),
        }
    }
    if let Err(err) = crate::desktop_access::require_terminal(&fleet, &svc) {
        return fail(&err);
    }
    let local = svc.node == config::load_node().name;
    if svc.kind == "rdp" && local {
        return fail(&format!("{} 是本机的远程桌面，请从其他设备连接", svc.display_key()));
    }
    // 先改远端画面再打开，浏览器连上时已是新尺寸。
    let resized = match server_size {
        Some(size) => match services::apply_server_resolution(&fleet, &svc, &size, local) {
            Ok(line) => format!("{line}\n"),
            Err(err) => return fail(&err),
        },
        None => String::new(),
    };
    let sel = forward_cmd::Selection {
        via: via.map(str::to_string),
        local_route: local_route.map(str::to_string),
        entry: entry.map(str::to_string),
        egress: egress.map(str::to_string),
    };
    let explicit = via.is_some() || local_route.is_some() || entry.is_some() || egress.is_some();
    if !local || explicit {
        return match forward_cmd::open_service(&fleet, &svc, !m.flag("no_browser"), &sel, open_url) {
            Ok(line) => {
                println!("{resized}{line}");
                0
            }
            Err(e) => fail(&e),
        };
    }
    // 服务就在本机回环上，直接打开，不经 SSH 连回自己。
    let url = format!("http://127.0.0.1:{}{}", svc.port, svc.path);
    let note = if m.flag("no_browser") { "" } else { open_url(&url) };
    println!("{resized}{}", format!("{}：{url}  {note}", svc.label).trim_end());
    0
}
