//! 约定测试：只通过 hb 可执行文件做黑盒调用，固定命令行、输出和文件格式。
//!
//!     cargo test --release --test contract
//!
//! 被测程序默认是本次构建的 hb；`HB_BIN=<可执行文件>` 可换成别的程序核对金样。
//! `HB_CONTRACT_UPDATE=1` 按当前输出重写金样与快照，只在有意改变输出、且改动经过评审时使用。
//! 公共设施在 crates/hf-testkit，扩展的测试也用它：harness.rs（沙盒、桩、归一化、金样与快照）和 ptyscreen.rs（伪终端与看板截屏）。

use hf_testkit::{harness, ptyscreen};

mod board;
mod board_a;
mod board_b_latency;
mod board_b_mesh;
mod board_b_usage;
mod board_bc_common;
mod board_c;
mod cases;
mod clash;
mod cli_surface;
mod config_state;
mod connect;
mod daemon;
mod daemon_controller;
mod daemon_fakes;
mod daemon_loop;
mod daemon_parity;
mod derp_traffic;
mod docs_examples;
mod example_fleet;
mod ext;
mod fleet;
mod fleet_write;
mod harness_self;
mod install_binary;
mod install_script;
mod json_outputs;
mod licenses;
mod misc_rest;
mod misc_rest_http;
mod misc_rest_open;
mod no_defaults;
mod no_silent_install;
mod parity;
mod plugin_manifest;
mod probes;
mod rcvw_clash;
mod rcvw_easytier;
mod remote_protocol;
mod replay;
mod role_live;
mod role_rest;
mod services;
mod safety;
mod session;
mod session_write;
mod ssh;
mod ssh_write;
mod standby;
mod work;
mod zero_cli;
mod zero_forward;
mod zero_role;
mod zero_tomlkit;
mod zero_yaml;
