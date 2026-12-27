//! macOS 上把测试进程连同它启动的全部程序关进系统沙盒（Linux 上由桩、临时目录与 bwrap 隔离）。
//!
//! 设备脚本会把 Homebrew 等目录排在 PATH 前面，桩挡不住那里的真工具；macOS 又没有 PID 命名空间，
//! 按命令行查找并结束 `hb daemon` 的功能可能碰到宿主上真正的守护进程。所以这里禁止：
//! 给沙盒外的进程发信号、连接本机以外的地址、访问剪贴板、写宿主的 hb 配置与登录项，并隐藏那些目录里有桩的工具。
//! ps 与 top 带 setuid 位，沙盒内不能执行，单独放行。

use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::harness::{AGENT_COMMANDS, MACOS_STUBS, STUBS};

/// hb 会在 PATH 之外查找工具的目录（与 crates/hf/src/hc.rs 的 tool_dirs 一致）。
const TOOL_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];
/// 没有桩、但装没装会改变输出的工具。
const HOST_TOOLS: &[&str] = &["hb", "npm", "node", "herdr-app", "sdl3-freerdp", "sdl-freerdp3", "sdl-freerdp"];

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
}

fn quote(path: &Path) -> String {
    format!("\"{}\"", path.display().to_string().replace('\\', "\\\\").replace('"', "\\\""))
}

fn profile() -> String {
    let mut hidden = String::new();
    for dir in TOOL_DIRS {
        for name in STUBS.iter().chain(MACOS_STUBS).chain(AGENT_COMMANDS).chain(HOST_TOOLS) {
            let link = Path::new(dir).join(name);
            // 符号链接本身和它指向的文件都要隐藏：规则按解析后的路径判断。
            if let Ok(real) = link.canonicalize() {
                hidden.push_str(&format!(" (literal {}) (literal {})", quote(&link), quote(&real)));
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/var/empty".into());
    let private: String = [".config", ".ssh", ".local/share/hb", ".local/state", ".local/bin", "Library/LaunchAgents", "Library/Keychains"]
        .iter()
        .map(|d| format!(" (subpath {})", quote(&home.join(d))))
        .collect();
    let mut text = format!(
        "(version 1)\n(allow default)\n\
         (deny signal)\n(allow signal (target same-sandbox))\n\
         (deny network-outbound)\n(allow network-outbound (remote ip \"localhost:*\") (remote unix-socket))\n\
         (deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n\
         (deny file-write*{private})\n\
         (allow process-exec (with no-sandbox) (literal \"/bin/ps\") (literal \"/usr/bin/top\"))\n"
    );
    if !hidden.is_empty() {
        text.push_str(&format!("(deny file-read* process-exec*{hidden})\n"));
    }
    text
}

/// 每个测试进程执行一次；失败时停下，不在没有隔离的情况下继续。
pub fn confine() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let text = CString::new(profile()).unwrap();
        let mut error = std::ptr::null_mut();
        let rc = unsafe { sandbox_init(text.as_ptr(), 0, &mut error) };
        let why = if error.is_null() { String::new() } else { unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned() };
        assert_eq!(rc, 0, "无法隔离测试进程：{why}");
    });
}
