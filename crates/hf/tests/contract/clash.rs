//! 约定：hb clash。
//!
//! 每个场景在独立沙盒里准备 [clash] 配置、客户端配置文件、状态目录，以及假的 tailscale、ip、hc
//! （输出固定的 Tailnet 状态、App Connector 路由、网卡和路由），比较 stdout、stderr、退出码，
//! 以及沙盒里 HOME、配置目录和状态目录下的全部文件（含权限位，按 umask 022 归一）与 state/clash 下各目录的权限位。
//! 备份目录的修改时间会出现在 --json 输出里，统一设成固定值。
//!
//! 用例在 cases/clash.json；期望值在 golden/snapshots/clash.json。
//! 运行方式（run）也供 rcvw_clash.rs 使用。

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::OnceLock;

use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral};
use crate::cases::{exec, load, prepare, read_lossy, strs, walk};

/// traceback 随安装路径和版本变化，只保留异常所在的最后一行。
fn neutral_traceback(text: &str) -> String {
    let mark = "Traceback (most recent call last):\n";
    let Some(i) = text.find(mark) else { return text.to_string() };
    let tail = text[i + mark.len()..].trim_end_matches('\n');
    format!("{}<traceback>\n{}\n", &text[..i], tail.lines().last().unwrap_or(""))
}

/// 把路径的访问与修改时间设为 1700000000.5。
fn set_fixed_time(path: &Path) {
    let ts = libc::timespec { tv_sec: 1_700_000_000, tv_nsec: 500_000_000 };
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: c 是以 NUL 结尾的路径，times 指向两个有效的 timespec。
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [ts, ts].as_ptr(), 0) };
    assert_eq!(rc, 0, "无法设置 {} 的时间", path.display());
}

fn all_entries(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        out.push(p.clone());
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            all_entries(&p, out);
        }
    }
}

/// 本进程的 umask（Linux 读 /proc/self/status；读不到时按常见的 022）。
fn umask() -> u32 {
    static U: OnceLock<u32> = OnceLock::new();
    *U.get_or_init(|| {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Umask:").map(|v| v.trim().to_string())))
            .and_then(|v| u32::from_str_radix(&v, 8).ok())
            .unwrap_or(0o022)
    })
}

/// 权限位。按默认权限新建（0o666/0o777 去掉 umask）的，统一写成 umask 为 022 时的值，
/// 快照不随运行环境的 umask（常见 002 或 022）变化；显式设置的权限照原样。
fn mode_of(path: &Path) -> String {
    let meta = fs::metadata(path).unwrap();
    let mode = meta.permissions().mode() & 0o777;
    let base = if meta.is_dir() { 0o777 } else { 0o666 };
    let mode = if mode == base & !umask() { base & !0o022 } else { mode };
    format!("0o{mode:o}")
}

/// 准备沙盒、运行一次，返回 [退出码, stdout, stderr, 文件表 [路径, 权限, 内容], state/clash 目录权限表]。
pub fn run(data: &Value, files: &Value, argv: &[String]) -> Value {
    let b = Sandbox::new();
    prepare(&b, data, files);
    let mut backups = vec![];
    all_entries(&b.state.join("clash/backups"), &mut backups);
    for p in &backups {
        set_fixed_time(p);
    }
    let out = exec(&b, argv, None, &[]);
    let mut snapshot: Vec<(String, String, String)> = [&b.home, &b.config, &b.state]
        .iter()
        .flat_map(|d| walk(&b, d))
        .filter(|rel| {
            let name = rel.file_name().unwrap().to_string_lossy();
            name != "forward.jsonl" && !name.ends_with(".lock")
        })
        .map(|rel| {
            let p = b.root.join(&rel);
            (rel.display().to_string(), mode_of(&p), b.normalize(&read_lossy(&p)))
        })
        .collect();
    snapshot.sort();
    let mut dirs = vec![];
    all_entries(&b.state.join("clash"), &mut dirs);
    let mut modes: Vec<(String, String)> =
        dirs.iter().filter(|p| p.is_dir()).map(|p| (p.strip_prefix(&b.root).unwrap().display().to_string(), mode_of(p))).collect();
    modes.sort();
    json!([
        out.code,
        b.normalize(&out.stdout),
        neutral_traceback(&argparse_neutral(&b.normalize(&out.stderr))),
        snapshot.iter().map(|(a, m, t)| json!([a, m, t])).collect::<Vec<_>>(),
        modes.iter().map(|(a, m)| json!([a, m])).collect::<Vec<_>>(),
    ])
}

#[test]
fn clash() {
    let data = load("clash");
    let mut snap = Snapshots::open("clash");
    for case in data["cases"].as_array().unwrap() {
        snap.check(case["title"].as_str().unwrap(), run(&data, &case["files"], &strs(&case["argv"])));
    }
    snap.finish();
}
