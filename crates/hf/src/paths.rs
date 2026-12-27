//! 目录与文件路径的约定。

use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;

pub fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, default: &str) -> PathBuf {
    match env::var_os(var) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => home().join(default),
    }
}

fn override_or(var: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    match env::var_os(var) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => fallback(),
    }
}

pub fn config_dir() -> PathBuf {
    override_or("HB_CONFIG_DIR", || xdg("XDG_CONFIG_HOME", ".config").join("hb"))
}

pub fn state_dir() -> PathBuf {
    override_or("HB_STATE_DIR", || xdg("XDG_STATE_HOME", ".local/state").join("hb"))
}

pub fn fleet_file() -> PathBuf {
    config_dir().join("fleet").join("fleet.toml")
}

/// 正式安装位置：远端各处都按 ~/.local/bin/hb 找 hb。
pub fn bin_dir() -> PathBuf {
    home().join(".local").join("bin")
}

static HF_EXE: OnceLock<PathBuf> = OnceLock::new();

/// 扩展使用本库时在启动处调用：指明核心可执行文件（`HB_BIN`）。之后库里执行 hb 自己的地方用它，而不是扩展的文件。
pub fn set_hf_exe(path: PathBuf) {
    let _ = HF_EXE.set(path);
}

/// hb 可执行文件的路径：默认是当前程序。
pub fn hf_exe() -> std::io::Result<PathBuf> {
    match HF_EXE.get() {
        Some(path) => Ok(path.clone()),
        None => env::current_exe(),
    }
}
