//! 终端断开后结束进程。
//!
//! crossterm 0.29 读到 0 字节（终端已断开）时会在 `event::poll` 里一直循环，界面线程再也回不来，
//! 控制通道关闭也收不到，进程占满一个核空转。这里用单独的线程定期查看终端是否还在。

use std::io;
use std::sync::Once;
use std::time::Duration;

/// 与被 SIGHUP 结束时 shell 报告的退出码相同。
const EXIT: i32 = 128 + libc::SIGHUP;
const INTERVAL: Duration = Duration::from_millis(500);

/// 标准输入是否仍是可用的终端。两种查询缺一不可：主端关闭后 macOS 只在 poll 里报 POLLHUP，属性查询照常成功；
/// 会话首进程死亡后 macOS 撤销描述符，两者都报错。macOS 的 poll 要带 POLLIN 才报告断开。
fn connected() -> bool {
    let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: 只查询状态，结构由内核填写。
    unsafe {
        if libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return false;
        }
        let mut t: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut t) == 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    }
}

/// 开始监视；重复调用无效，标准输入一开始就不是终端时不监视。
pub(crate) fn watch() {
    static START: Once = Once::new();
    START.call_once(|| {
        if !connected() {
            return;
        }
        let _ = std::thread::Builder::new().name("hangup".into()).spawn(|| {
            while connected() {
                std::thread::sleep(INTERVAL);
            }
            // 界面线程可能正卡在 crossterm 里并持有锁，不能走正常的退出清理。
            unsafe { libc::_exit(EXIT) }
        });
    });
}
