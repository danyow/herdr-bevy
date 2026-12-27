//! 文件、系统错误说明、时间与日志的工具。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;

/// 先写同目录临时文件、fsync、设权限，再原子替换。
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.{}", std::process::id(), nanos()));
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 当前时间（纳秒），进程内每次取值都不同：临时文件名靠它区分，而 macOS 的时钟只精确到微秒，并行线程会撞名。
pub fn nanos() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    // 两条路径都让 LAST 变大并返回变大后的值，所以不会重复。
    if LAST.fetch_max(now, Relaxed) < now { now } else { LAST.fetch_add(1, Relaxed) + 1 }
}

/// 独占文件锁（flock），随返回值释放。
pub struct Lock(#[allow(dead_code)] File);

pub fn lock_exclusive(path: &Path, nofollow: bool) -> std::io::Result<Lock> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).mode(0o600);
    if nofollow {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Lock(file))
}

/// 描述系统错误：`[Errno 111] Connection refused`，
/// 带路径时为 `[Errno 2] No such file or directory: '/路径'`。非系统错误原样输出。
pub fn os_error(err: &std::io::Error, path: Option<&Path>) -> String {
    let Some(code) = err.raw_os_error() else {
        // 套接字超时。
        if err.kind() == std::io::ErrorKind::TimedOut && err.get_ref().is_none() {
            return "timed out".into();
        }
        return err.to_string();
    };
    let text = err.to_string();
    let description = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
    match path {
        Some(p) => format!("[Errno {code}] {description}: '{}'", p.display()),
        None => format!("[Errno {code}] {description}"),
    }
}

unsafe extern "C" {
    fn tzset();
}

/// 按格式写出本机时区的时间。
pub fn strftime_local(fmt: &str, ts: f64) -> String {
    let secs = ts.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        tzset();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return String::new();
        }
    }
    let Ok(cfmt) = std::ffi::CString::new(fmt) else { return String::new() };
    let mut buf = vec![0u8; 256];
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), cfmt.as_ptr(), &tm) };
    buf.truncate(n);
    String::from_utf8_lossy(&buf).into_owned()
}

/// 当前时间（秒，带小数）。
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `hb -v`：日志级别降到 DEBUG（setup_logging(verbose=True)）。
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_verbose(on: bool) {
    VERBOSE.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn verbose() -> bool {
    VERBOSE.load(std::sync::atomic::Ordering::SeqCst)
}

/// log.debug：只在 `hb -v` 时输出。
pub fn debug(message: &str) {
    if verbose() {
        log("DEBUG", message);
    }
}

/// 一行日志（`时间,毫秒 级别 hb: 说明`），写到 stderr。
pub fn log(level: &str, message: &str) {
    let now = now();
    let millis = ((now.fract()) * 1000.0) as u32;
    let line = format!("{},{millis:03} {level} hb: {message}\n", strftime_local("%Y-%m-%d %H:%M:%S", now));
    // 一次写出，不与其他进程的行交错；常驻服务在守护进程退出后写日志会遇到读端已关闭，不能因此崩溃。
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
}

/// 临时目录，随返回值删除。
pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    pub fn new() -> std::io::Result<TempDir> {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir();
        for attempt in 0..100u32 {
            let path = base.join(format!("tmp{}{}{attempt}", std::process::id(), nanos() % 1_000_000_000));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(TempDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
    }

    /// tempfile.mkdtemp(prefix=…, dir=base)：0700。
    pub fn with_prefix(base: &std::path::Path, prefix: &str) -> std::io::Result<TempDir> {
        use std::os::unix::fs::DirBuilderExt;
        for attempt in 0..100u32 {
            let path = base.join(format!("{prefix}{}{}{attempt}", std::process::id(), nanos() % 1_000_000_000));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(TempDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 普通文件且带可执行位。
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// 用系统随机源填满 buf（一次不超过 256 字节）。密码、令牌都从这里来：取不到随机数时中止，不能用可预测的值继续。
pub fn fill_random(buf: &mut [u8]) {
    for part in buf.chunks_mut(256) {
        // 系统调用不占用文件描述符，描述符用尽时也能取到。被信号打断时重试。
        while !random_part(part) {
            let e = std::io::Error::last_os_error();
            assert!(e.kind() == std::io::ErrorKind::Interrupted, "系统随机源不可用：{e}");
        }
    }
}

/// 不超过 256 字节时，系统保证一次填满。libc 库在 musl 目标上没有 getentropy，所以 Linux 用 getrandom。
#[cfg(target_os = "linux")]
fn random_part(part: &mut [u8]) -> bool {
    unsafe { libc::getrandom(part.as_mut_ptr().cast(), part.len(), 0) == part.len() as isize }
}

#[cfg(not(target_os = "linux"))]
fn random_part(part: &mut [u8]) -> bool {
    unsafe { libc::getentropy(part.as_mut_ptr().cast(), part.len()) == 0 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn random_fills_every_part() {
        let mut buf = [0u8; 600];
        super::fill_random(&mut buf);
        assert!(buf.chunks(100).all(|part| part.iter().any(|b| *b != 0)));
    }
}
