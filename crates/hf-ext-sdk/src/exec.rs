//! 执行已校验的文件，以及限时收集子进程的输出。

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::PREFIX;
use crate::verify::{FileId, Verified};

/// 生成执行命令。Linux 经 `/proc/self/fd/<描述符>` 执行刚校验过的那个文件，路径随后被替换也不受影响；
/// 没有 /proc 的系统（macOS）在这里重新核对路径上的文件标识，剩下的窗口很小。
/// 返回的命令只在 v 存活期间有效。
pub fn command(v: &Verified) -> Result<Command, String> {
    let by_fd = format!("/proc/self/fd/{}", v.file.as_raw_fd());
    let mut command = if cfg!(target_os = "linux") && std::path::Path::new(&by_fd).exists() {
        Command::new(by_fd)
    } else {
        let now = std::fs::symlink_metadata(&v.path).map_err(|e| format!("{}：{e}", v.path.display()))?;
        if FileId::of(&now) != v.id {
            return Err(format!("{} 在校验之后被替换", v.path.display()));
        }
        Command::new(&v.path)
    };
    command.arg0(format!("{PREFIX}{}", v.name));
    Ok(command)
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    Start(String),
    Timeout,
    TooLarge,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Start(why) => write!(f, "无法启动：{why}"),
            Failure::Timeout => f.write_str("超时"),
            Failure::TooLarge => f.write_str("输出过大"),
        }
    }
}

/// 读到结尾或超过 limit 为止。
fn read_limited(mut from: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let n = from.by_ref().take(limit as u64 + 1).read_to_end(&mut out)?;
    Ok((out, n > limit))
}

/// 执行并收集输出；超时或标准输出超过 limit 时终止子进程。
/// input 为 None 时标准输入接 /dev/null。标准错误最多留 64 KB。
pub fn capture(mut command: Command, input: Option<&[u8]>, timeout: Duration, limit: usize) -> Result<Output, Failure> {
    command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn().map_err(|e| Failure::Start(e.to_string()))?;
    if let (Some(mut stdin), Some(data)) = (child.stdin.take(), input) {
        let data = data.to_vec();
        // 对方可以不读完输入就结束，写失败不算错。
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let (tx, rx) = mpsc::channel();
    let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let out_tx = tx.clone();
    std::thread::spawn(move || {
        let _ = out_tx.send((true, read_limited(stdout, limit).unwrap_or_default()));
    });
    std::thread::spawn(move || {
        let mut stderr = stderr;
        let kept = read_limited(&mut stderr, 64 << 10).unwrap_or_default();
        let _ = tx.send((false, kept));
        // 继续排空，避免对方写标准错误时堵住。
        let _ = io::copy(&mut stderr, &mut io::sink());
    });
    let (mut out, mut err) = (None, None);
    let mut failure = None;
    while failure.is_none() && (out.is_none() || err.is_none()) {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((true, (_, true))) => failure = Some(Failure::TooLarge),
            Ok((true, (data, false))) => out = Some(data),
            Ok((false, (data, _))) => err = Some(data),
            Err(_) => failure = Some(Failure::Timeout),
        }
    }
    // 输出已经读完，进程可能还在收尾。
    while failure.is_none() {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Output { status, stdout: out.unwrap(), stderr: err.unwrap() }),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => failure = Some(Failure::Timeout),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(failure.unwrap())
}

/// 标准错误里最后一行非空文字，作为失败原因。
pub fn last_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

/// 退出状态的说明。
pub fn describe(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("退出码 {code}"),
        (None, Some(signal)) => format!("被信号 {signal} 终止"),
        _ => "异常结束".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn capture_limits() {
        let out = capture(sh("cat; echo 原因 >&2; exit 3"), Some(b"x"), Duration::from_secs(10), 100).unwrap();
        assert_eq!((out.status.code(), out.stdout.as_slice(), last_line(&out.stderr).as_str()), (Some(3), b"x".as_slice(), "原因"));
        assert_eq!(capture(sh("exec sleep 30"), None, Duration::from_millis(100), 100).err(), Some(Failure::Timeout));
        assert_eq!(capture(sh("exec yes"), None, Duration::from_secs(10), 100).err(), Some(Failure::TooLarge));
    }
}
