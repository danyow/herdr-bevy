//! 原桌面没有显示器时，在目标机的用户会话中按需补一块虚拟屏。
//! 旧版目标机走原流程。常规桌面只查 Mutter，不依赖 Python、GStreamer。

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::hc;

const UNIT: &str = "hb-rdp-display";
const WORKER: &str = include_str!("rdp_display.py");

/// 只把两个列表均为空的有效答复当作无屏。未知或已有屏幕时不能改布局。
fn empty_display(data: &[u8]) -> Option<bool> {
    let reply: Value = serde_json::from_slice(data).ok()?;
    let state = reply.get("data")?.as_array()?;
    state.first()?.as_u64()?;
    let monitors = state.get(1)?.as_array()?;
    let logical = state.get(2)?.as_array()?;
    Some(monitors.is_empty() && logical.is_empty())
}

fn run(args: &[&str], seconds: u64) -> Option<Vec<u8>> {
    let argv = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    hc::run(&argv, Duration::from_secs(seconds), None)
        .filter(|r| r.status.success())
        .map(|r| r.stdout)
}

fn no_screen() -> Option<bool> {
    let data = run(
        &[
            "busctl",
            "--user",
            "--json=short",
            "call",
            "org.gnome.Mutter.DisplayConfig",
            "/org/gnome/Mutter/DisplayConfig",
            "org.gnome.Mutter.DisplayConfig",
            "GetCurrentState",
        ],
        3,
    )?;
    empty_display(&data)
}

/// 服务独占运行目录，退出时 systemd 自动删除。重复打开刷新回收倒计时。
fn renew() -> bool {
    let Some(root) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    let path = PathBuf::from(root).join(UNIT).join("ready");
    std::fs::File::open(path).and_then(|f| f.set_modified(SystemTime::now())).is_ok()
}

fn prepare(port: u16) -> Result<&'static str, &'static str> {
    match no_screen() {
        None => return Ok("unknown"),
        Some(false) => return Ok(if renew() { "reused" } else { "present" }),
        Some(true) => {}
    }
    if run(&["/usr/bin/python3", "-I", "-c", "from gi.repository import Gio, GLib"], 3).is_none() {
        return Err("目标机无屏，创建临时虚拟屏需要系统 Python 3 和 python3-gi");
    }
    if hc::which("gst-launch-1.0").is_none() || run(&["gst-inspect-1.0", "pipewiresrc"], 3).is_none() {
        return Err("目标机无屏，缺少 GStreamer 工具或 pipewiresrc 插件");
    }
    // 固定单元名让并发打开也只建一块屏。抢先启动的调用和后来的调用等待同一个就绪标记。
    let created = run(
        &[
            "systemd-run",
            "--user",
            "--collect",
            "--quiet",
            "--description=远程桌面临时虚拟屏",
            "--unit",
            UNIT,
            "--property=RuntimeDirectory=hb-rdp-display",
            "--property=RuntimeDirectoryMode=0700",
            "--",
            "/usr/bin/python3",
            "-I",
            "-u",
            "-c",
            WORKER,
            &port.to_string(),
        ],
        5,
    )
    .is_some();
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if renew() {
            return Ok(if created { "created" } else { "reused" });
        }
        if run(&["systemctl", "--user", "is-active", "--quiet", UNIT], 2).is_none() {
            // 用户在探测后接回了显示器。
            if no_screen() == Some(false) {
                return Ok("present");
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("目标机无屏，临时虚拟屏未就绪，请查看 journalctl --user -u hb-rdp-display")
}

/// 只管理显示输出，不接触桌面解锁和 RDP 凭据。
pub fn main(args: &[String]) -> i32 {
    let port = match args {
        [s] => s.parse::<u16>().ok().filter(|p| *p != 0),
        _ => None,
    };
    let Some(port) = port else {
        eprintln!("需要指定有效的远程桌面端口");
        return 2;
    };
    match prepare(port) {
        Ok(state) => {
            println!("{state}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在有系统 Python 的 Linux 上随常规测试验收回收策略，不依赖 GNOME。
    #[cfg(target_os = "linux")]
    #[test]
    fn 虚拟屏回收策略() {
        let Some(python) = hc::which("python3") else {
            eprintln!("跳过虚拟屏回收测试，未安装 Python 3");
            return;
        };
        let test = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/rdp_display_test.py");
        let result = std::process::Command::new(python).args(["-I", test]).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn 只有明确的双空列表才创建临时屏() {
        assert_eq!(empty_display(br#"{"data":[12,[],[],{}]}"#), Some(true));
        for state in [r#"{"data":[12,[{}],[],{}]}"#, r#"{"data":[12,[],[{}],{}]}"#] {
            assert_eq!(empty_display(state.as_bytes()), Some(false));
        }
        for state in ["", "{}", r#"{"data":[12,[]]}"#, r#"{"data":[12,null,[],{}]}"#] {
            assert_eq!(empty_display(state.as_bytes()), None);
        }
    }
}
