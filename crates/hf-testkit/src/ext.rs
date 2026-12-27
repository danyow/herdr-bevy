//! 在沙盒里安装和登记扩展。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::harness::{Sandbox, run_command};

/// 扩展目录，相对沙盒根目录。
pub const DIR: &str = "home/.local/share/hb/ext";
/// 舰队配置，相对沙盒根目录。
pub const FLEET: &str = "config/fleet/fleet.toml";

pub fn sha256(path: &Path) -> String {
    hf_ext_sdk::verify::sha256(&std::fs::read(path).unwrap())
}

/// 把可执行文件复制到沙盒的扩展目录。由子进程写，原因同 `harness::write_exec`。
pub fn place(b: &Sandbox, from: &Path, name: &str) -> PathBuf {
    let dir = b.root.join(DIR);
    std::fs::create_dir_all(&dir).unwrap();
    let to = dir.join(name);
    let _ = std::fs::remove_file(&to);
    let out = run_command(Command::new("cp").arg(from).arg(&to), None, Duration::from_secs(30));
    assert_eq!(out.code, 0, "{}", out.stderr);
    to
}

/// 在文件末尾追加一段。
pub fn append(b: &Sandbox, rel: &str, text: &str) {
    let old = b.read(rel).unwrap_or_default();
    b.write(rel, &format!("{old}\n{text}\n"));
}

/// 在舰队配置里登记；`claims` 是 `sha256` 之外的字段。
pub fn register(b: &Sandbox, name: &str, sha: &str, claims: &str) {
    append(b, FLEET, &format!("[ext.{name}]\nsha256 = [\"{sha}\"]\n{claims}"));
}

/// 安装并登记。
pub fn install(b: &Sandbox, name: &str, bin: &Path, claims: &str) {
    let file = place(b, bin, &format!("hb-x-{name}"));
    register(b, name, &sha256(&file), claims);
}
