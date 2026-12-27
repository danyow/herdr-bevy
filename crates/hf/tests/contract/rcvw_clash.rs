//! 约定：hb clash 的 import、preview、verify --static、refresh 前置检查、compose 与 publish。
//!
//! 沿用 clash.rs 的沙盒与比较方式（假的 tailscale、ip），加上假的 age（加密时输出一行 FAKE-AGE 头再原样输出明文，
//! 解密时去掉第一行）、假的订阅节点（fake-sub）与 gh；比较 stdout、stderr、退出码，以及沙盒里 HOME、配置目录和
//! 状态目录下的全部文件（导入写出的加密 profile 即 safe_dump 的结果）。
//!
//! 用例在 cases/rcvw_clash.json（订阅缓存的抓取时间写成 `{now}`、`{now-60}`，运行时换成当前时间）；
//! 期望值在 golden/snapshots/rcvw_clash.json。

use crate::clash::run;
use crate::harness::Snapshots;
use crate::cases::{load, now_neutral, strs};

#[test]
fn rcvw_clash() {
    let data = load("rcvw_clash");
    let mut snap = Snapshots::open("rcvw_clash");
    for case in data["cases"].as_array().unwrap() {
        snap.check(case["title"].as_str().unwrap(), now_neutral(run(&data, &case["files"], &strs(&case["argv"]))));
    }
    snap.finish();
}
