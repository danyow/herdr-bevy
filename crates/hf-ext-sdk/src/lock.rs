//! 文件锁。定时任务的进程自己持锁直到结束，守护进程重启后不会出现新旧两份同时写。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// 独占文件锁，随进程结束或释放而解除。
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    /// 立即取锁；已被占用时返回 None。
    pub fn try_acquire(path: &Path) -> io::Result<Option<FileLock>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(FileLock(file)));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock { Ok(None) } else { Err(err) }
    }
}
