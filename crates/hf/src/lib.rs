//! hb 的全部实现。可执行文件的入口（main.rs）只调用这里的 `run`。
//!
//! 库目标供需要深度集成的扩展使用，不承诺接口稳定：这类扩展必须锁定同一个版本（见 docs/extensions.md）。

// 放在最前：后面的模块都用它的输出宏。
#[macro_use]
pub mod out;

pub mod agents;
pub mod apply;
pub mod args;
pub mod backup;
pub mod basic;
pub mod board;
pub mod clash;
pub mod clash_clients;
pub mod clash_compose;
pub mod clash_live;
pub mod clash_ops;
pub mod config;
pub mod config_cmd;
pub mod connect;
pub mod deploy_bundle;
pub mod derp;
pub mod gh_status;
pub mod desktop_access;
pub mod devcall;
pub mod easytier;
pub mod doctor;
pub mod connections;
pub mod daemon;
pub mod daemon_ctl;
pub mod daemon_loop;
pub mod daemon_ticks;
pub mod container_probe;
pub mod hc;
pub mod mirror;
pub mod internal;
pub mod internal_agent;
pub mod internal_punch;
pub mod internal_ssh_logins;
pub mod internal_traffic;
pub mod internal_clash_profile;
pub mod internal_derp_admit;
pub mod internal_misc;
pub mod internal_py;
pub mod hook;
pub mod jumps;
pub mod keep;
pub mod ext;
pub mod ext_daemon;
pub mod fleet_cmd;
pub mod fleet_ops;
pub mod fleet_sync;
pub mod fleetgit;
pub mod forward_cmd;
pub mod github_keys;
pub mod jump_relay;
pub mod latency;
pub mod latency_auth;
pub mod latency_prepare;
pub mod launch;
pub mod latency_target;
pub mod latency_worker;
pub mod monitor;
pub mod monitor_sample;
pub mod naming_cmd;
pub mod net;
pub mod node_install;
pub mod noderename;
pub mod open_cmd;
pub mod pane;
pub mod provision;
pub mod punch;
pub mod paths;
pub mod pyformat;
pub mod pyhttp;
pub mod patrol;
pub mod pyjson;
pub mod residue;
pub mod pyip;
pub mod pyos;
pub mod pyurl;
pub mod qr;
pub mod rdp;
mod rdp_display;
pub mod release;
pub mod restore;
pub mod role_apply;
pub mod role_catalog;
pub mod role_cmd;
pub mod role_handlers;
pub mod role_live;
pub mod role_overlay;
pub mod roles;
pub mod route_cmd;
pub mod route_probe;
pub mod routes;
pub mod rules_cmd;
pub mod secret;
pub mod services;
pub mod session_cmd;
pub mod session_write;
pub mod mountjobs;
pub mod mountroutes;
pub mod sessions;
pub mod shell;
pub mod skill;
pub mod spawn;
pub mod ssh_access;
pub mod ssh_cmd;
pub mod ssh_derive;
pub mod ssh_diag;
pub mod ssh_keyfiles;
pub mod ssh_manage;
pub mod ssh_live;
pub mod internal_ssh_live;
pub mod ssh_reuse;
pub mod ssh_ops;
pub mod sshconfig;
pub mod speedtest;
pub mod mesh_exit;
pub mod tailnet_gateway;
pub mod tailscale;
pub mod stale;
pub mod standby;
pub mod temp_control;
pub mod termqr;
pub mod tomlkit;
pub mod tomlkit_tables;
pub mod topology;
pub mod toplevel;
pub mod ssh_logins;
pub mod traffic;
pub mod upgrade;
pub mod util;
pub mod plist;
pub mod whip;
pub mod work;
pub mod work_cleanup;
pub mod work_cmd;
pub mod work_providers;
pub mod work_report;
pub mod work_scan;
pub mod yaml_dump;
pub mod yaml_load;

use std::env;
use std::ffi::OsString;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn text(args: &[OsString], i: usize) -> String {
    args.get(i).map(|a| a.to_string_lossy().into_owned()).unwrap_or_default()
}

/// 可执行文件的入口：按参数分派并以命令的退出码结束进程。
pub fn run() -> ! {
    // 看板“询问之前的会话”启动的后台键入进程（board::actions::ask）。
    if let Ok(payload) = env::var(board::actions::PREFILL_ENV) {
        // SAFETY: 单线程启动阶段；子进程（hc、herdr）不应再继承这个变量。
        unsafe { env::remove_var(board::actions::PREFILL_ENV) };
        std::process::exit(board::actions::prefill_main(&payload));
    }
    // 约定测试：从标准输入读 YAML（见 yaml_load::probe_main）。
    if let Ok(mode) = env::var(yaml_load::PROBE_ENV) {
        std::process::exit(yaml_load::probe_main(&mode));
    }
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let first = args.first().and_then(|a| a.to_str()).unwrap_or("");
    // 设备端内部子命令：只由 hb 自己在设备上调用，不经顶层参数解析，也不出现在帮助里。
    if first == "internal" {
        let rest: Vec<String> = args[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
        std::process::exit(internal::main(&rest));
    }
    // 在参数解析之前直接处理的入口不做顶层分类。
    let bypass = matches!(first, "launch" | "claude" | "codex" | "gemini" | "grok" | "via" | "upgrade" | "skill")
        || matches!((first, args.len()), ("latency-target", 1) | ("--skill", 1) | ("connect", 2 | 3) | ("proxy-connect", 4) | ("direct-connect", 3));
    if !bypass {
        if let Some(code) = args::root_ambiguity(&args) {
            std::process::exit(code);
        }
    }
    let code = match (first, args.len()) {
        ("--version", 1) => {
            println!("{VERSION}");
            0
        }
        ("upgrade", _) => upgrade::main(&args[1..]),
        ("--skill", 1) => {
            print!("{}", skill::render_hf());
            0
        }
        ("skill", _) => skill::main(&args[1..]),
        // 以下入口在参数解析之前按参数个数识别，参数原样透传。
        ("latency-target", 1) => latency_target::main(),
        ("proxy-connect", 4) => net::proxy_main(&text(&args, 1), &text(&args, 2), &text(&args, 3), false),
        ("direct-connect", 3) => net::proxy_main("", &text(&args, 1), &text(&args, 2), true),
        ("connect", 2 | 3) => connect::connect_main(&args[1..], &args),
        ("via", _) => connect::via_main(&args[1..]),
        ("launch", _) => launch::main(&args[1..]),
        ("claude" | "codex" | "gemini" | "grok", _) => ext::agent(first, &args[1..]).unwrap_or_else(|| launch::main(&args)),
        _ => match toplevel::parse(&args) {
            toplevel::Root::Exit(code) => code,
            toplevel::Root::Run { verbose, index } => {
                util::set_verbose(verbose);
                dispatch(&args[index..], &args)
            }
        },
    };
    std::process::exit(code);
}

/// 经顶层解析后的命令（`cmd` 以命令词开头；为空时打开看板）。
fn dispatch(cmd: &[OsString], args: &[OsString]) -> i32 {
    let first = cmd.first().and_then(|a| a.to_str()).unwrap_or("");
    let empty = || args::Parser { prog: "", description: "", args: vec![] };
    match first {
        "" => board::board_main(&[], args),
        // 经顶层解析到达这里的 claude/codex/latency-target（如 `hb -v claude`）不执行，只核对参数并返回 2。
        "claude" | "codex" => match (args::Parser { prog: if first == "claude" { "hb claude" } else { "hb codex" }, ..empty() }).parse(&cmd[1..]) {
            Ok(_) => 2,
            Err(args::Exit::Code(code)) => code,
        },
        "latency-target" => match (args::Parser { prog: "hb latency-target", ..empty() }).parse(&cmd[1..]) {
            Ok(_) => 2,
            Err(args::Exit::Code(code)) => code,
        },
        "skill" => skill::main(&cmd[1..]),
        "jump-relay" => jump_relay::main(&cmd[1..]),
        "latency-auth" => latency_auth::main(&cmd[1..]),
        "latency-worker" => latency_worker::main(&cmd[1..]),
        "latency" => latency::main(&cmd[1..], args),
        "hook" => hook::main(&cmd[1..]),
        "config" => config_cmd::main(&cmd[1..], args),
        "node" => basic::node_main(&cmd[1..]),
        "status" => basic::status_main(&cmd[1..]),
        "set" => basic::set_main(&cmd[1..]),
        "fleet" => fleet_cmd::main(&cmd[1..], args),
        "join" => fleet_cmd::join_main(&cmd[1..], args),
        "promote" => fleet_cmd::promote_main(&cmd[1..]),
        "demote" => fleet_cmd::demote_main(&cmd[1..], args),
        "route" => route_cmd::main(&cmd[1..], args),
        "daemon" => daemon::main(&cmd[1..], args),
        "role" => role_cmd::main(&cmd[1..], args),
        "open" => open_cmd::main(&cmd[1..]),
        "keep" => keep::main(&cmd[1..]),
        "spawn" => spawn::main(&cmd[1..]),
        "rules" => rules_cmd::main(&cmd[1..], args),
        "naming" => naming_cmd::main(&cmd[1..]),
        "forward" => forward_cmd::main(&cmd[1..]),
        "service" => services::service_main(&cmd[1..]),
        "expose" => services::expose_main(&cmd[1..]),
        "restore" => restore::main(&cmd[1..]),
        "secret" => secret::main(&cmd[1..]),
        "backup" => backup::main(&cmd[1..]),
        "doctor" => doctor::main(&cmd[1..]),
        "monitor" => monitor::main(&cmd[1..], args),
        "shell-path" => shell::shell_path_main(&cmd[1..]),
        "shell" => shell::shell_main(&cmd[1..]),
        "work" => work_cmd::main(&cmd[1..]),
        "standby" => standby::main(&cmd[1..]),
        "ssh" => ssh_cmd::main(&cmd[1..], args),
        "clash" => clash::main(&cmd[1..], args),
        "derp" => derp::main(&cmd[1..]),
        "gh" => gh_status::main(&cmd[1..]),
        "punch-guard" => punch::main(&cmd[1..]),
        "easytier" => easytier::main(&cmd[1..], args),
        "traffic" => traffic::main(&cmd[1..], args),
        "tailscale" => tailscale::main(&cmd[1..], args),
        "herdr" => session_cmd::herdr_main(&cmd[1..], args),
        "session" => session_cmd::session_main(&cmd[1..], args),
        "session-machines" => session_cmd::machines_main(&cmd[1..], args),
        "session-route" => session_cmd::route_main(&cmd[1..], args),
        "board" => board::board_main(&cmd[1..], args),
        "board-popup" => board::popup_main(&cmd[1..], args),
        "session-picker" => board::picker_main(&cmd[1..]),
        "pane-shell" => match (args::Parser { prog: "hb pane-shell", description: "", args: vec![] }).parse(&cmd[1..]) {
            Ok(_) => pane::main(),
            Err(args::Exit::Code(code)) => code,
        },
        // toplevel::parse 只放行 COMMANDS 中的命令和扩展登记的命令。
        other => ext::command(other, &cmd[1..]),
    }
}
