//! 看板：ratatui + crossterm 实现。
//!
//! 结构：
//! - `app`、`ui`、`select`、`forms`、`tree`：在 `crates/hf-tui`，核心与扩展共用，这里重导出。
//! - `tabs`：内置的页签分组与子页签，启动时合并扩展的页签。
//! - 各页签：`work`（工作台），`usage_monitor`/`usage_traffic`（用量：资源、流量，共用 `usage`），以及插件独立入口 `picker`（挂载远程会话）。
//! - `actions`：会话跳转与恢复。
//!
//! 插件的入口也在这里：工作台（`--tab work-trees/work-sessions`）、一键回收（`--reclaim`）、
//! `session-picker` 与 `board-popup`。

#![allow(dead_code)] // 框架的部分接口（如切换子页签、截断工具）供后续接入的页签使用。

pub mod actions;
pub mod choices;
pub mod clash_legacy;
pub mod desktops;
pub mod ext_page;
pub mod fleetdata;
pub mod github;
pub mod help;
pub mod latency;
pub mod machine_settings;
pub mod machines;
mod mirrors;
pub mod mesh;
pub mod mesh_keys;
pub mod network;
pub mod overview;
pub mod picker;
pub mod role_change;
pub mod roles;
pub mod routemenu;
pub mod pystream;
pub mod sessforms;
pub mod sessions;
pub mod ssh;
pub mod tabs;
pub mod topo;
pub mod treepage;
pub mod usage;
pub mod usage_monitor;
pub mod usage_ssh;
pub mod usage_traffic;
pub mod work;

use std::ffi::OsString;

// 界面库在 hf-tui 里（核心与扩展共用），这里按原路径重导出，各页面的写法不变。
pub use hf_tui::{app, forms, select, tree, ui};

use crate::args::{Arg, Exit, Parser};

/// 有对应页面的子页签组件。
fn ported(pane: &str) -> bool {
    matches!(
        pane,
        "pane-work"
            | "pane-overview"
            | "pane-machines"
            | "pane-roles"
            | "pane-github"
            | "pane-sessions"
            | "pane-desktops"
            | "pane-ssh"
            | "pane-monitor"
            | "pane-traffic"
            | "pane-logins"
            | "pane-subscriptions"
            | "pane-latency"
            | "pane-mesh"
            | "pane-mesh-keys"
    ) || ext_page::is_ext(pane)
}

fn factory(pane: &str) -> Option<Box<dyn app::Page>> {
    match pane {
        "pane-work" => Some(work::page()),
        "pane-overview" => Some(overview::page()),
        "pane-machines" => Some(machines::page()),
        "pane-roles" => Some(roles::page()),
        "pane-github" => Some(github::page()),
        "pane-sessions" => Some(sessions::page()),
        "pane-desktops" => Some(desktops::page()),
        "pane-ssh" => Some(ssh::page()),
        "pane-subscriptions" => Some(network::page()),
        "pane-latency" => Some(latency::page()),
        "pane-mesh" => Some(mesh::page()),
        "pane-mesh-keys" => Some(mesh_keys::page()),
        "pane-monitor" => Some(usage_monitor::page()),
        "pane-traffic" => Some(usage_traffic::page()),
        "pane-logins" => Some(usage_ssh::page()),
        _ if ext_page::is_ext(pane) => Some(ext_page::page(pane)),
        _ => None,
    }
}

/// 按核心的页签表、标题与帮助建立看板。
pub fn new_board(factory: app::Factory, ported: app::Ported) -> app::Board {
    let mut board = app::Board::new(tabs::table(), factory, ported);
    board.title = format!("herdr-bevy — hb {}", crate::VERSION);
    let pages = help::pages();
    board.help_pages = pages.to_json();
    board.help = Box::new(move |key, _| pages.blocks(key, &tabs::title(key), ""));
    board
}

fn run(host: app::Host) -> i32 {
    match host.run() {
        // 全部页签都有页面，正常情况下走不到这里。
        Ok(Some(args)) => {
            eprintln!("hb: 本程序没有页签 {}", args.get(2).cloned().unwrap_or_default());
            1
        }
        // 页面在退出前登记的后续操作（如 attach 到终端）。
        Ok(None) => app::take_after_exit().map(|f| f()).unwrap_or(0),
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

/// `hb board-popup`：在 Herdr 中经插件入口打开临时覆盖窗格，不在 Herdr 中时直接运行看板。
pub fn popup_main(args: &[OsString], all: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb board-popup", description: "", args: vec![] };
    if let Err(Exit::Code(code)) = parser.parse(args) {
        return code;
    }
    match crate::apply::herdr_bin() {
        Some(exe) if std::env::var_os("HERDR_SOCKET_PATH").is_some() => {
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(&exe)
                .args(["plugin", "pane", "open", "--plugin", "herdr.bevy", "--entrypoint", "board"])
                .exec();
            eprintln!("hb: {}", crate::util::os_error(&err, Some(&exe)));
            1
        }
        _ => board_main(&[], all),
    }
}

/// `hb board [--tab TAB] [--reclaim] [--popup]`
pub fn board_main(args: &[OsString], all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb board",
        description: "",
        args: vec![
            Arg::option(&["--tab"], "tab", "启动后显示的子页签，例如 work-trees、work-sessions"),
            Arg::flag(&["--reclaim"], "reclaim", "打开工作台后直接进入一键回收"),
            Arg::flag(&["--popup"], "popup", "在 Herdr 弹窗中运行：跳转到会话后关闭看板"),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let reclaim = m.flag("reclaim");
    let tab = m.value("tab").filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| if reclaim { "work-trees".into() } else { String::new() });
    let _ = all;
    if m.flag("popup") {
        // SAFETY: 单线程启动阶段设置，之后才创建后台线程。
        unsafe { std::env::set_var("HB_BOARD_POPUP", "1") };
    }
    let extended = ext_page::install();
    let mut board = new_board(factory, ported);
    board.header = Some(overview::header());
    let mut cx = app::Cx::default();
    board.start(&tab, if reclaim { "reclaim" } else { "" }, &mut cx);
    let mut host = app::Host::new(Box::new(board));
    host.apply_start(cx);
    if extended {
        host.foreign = Some(Box::new(ext_page::Hub::default()));
    }
    run(host)
}

/// `hb session-picker`：在本机会话中勾选要挂载的远程会话。
pub fn picker_main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb session-picker", description: "", args: vec![] };
    if let Err(Exit::Code(code)) = parser.parse(args) {
        return code;
    }
    let session = std::env::var("HERDR_SOCKET_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| crate::pane::session_name_from_socket(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".into());
    let fleet = match crate::config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let mut host = app::Host::new(Box::new(app::Blank));
    host.exit_when_empty = true;
    host.layers.push(Box::new(picker::Picker::new(&session, fleet)));
    run(host)
}
