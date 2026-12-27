//! 核心与扩展之间的看板控制通道：一对 Unix 套接字，双方各发一行一个 JSON。
//!
//! 核心把描述符编号写在环境变量 `HB_BOARD_CONTROL` 里交给扩展。套接字关闭等同 `quit`。

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ENV: &str = "HB_BOARD_CONTROL";

/// `leave` 的 code，直接以退出码结束的扩展用同一套值。
pub mod code {
    pub const BACK: i32 = 0;
    pub const QUIT: i32 = 10;
    pub const PREV: i32 = 11;
    pub const NEXT: i32 = 12;
    pub const SHOW: i32 = 13;
    pub const EXEC: i32 = 14;
}

/// 交还终端时告诉核心接下来去哪里。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Leave {
    #[serde(default)]
    pub code: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub show: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exec: Vec<String>,
    /// 各顶层页签当前的子页签。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub current: BTreeMap<String, String>,
    /// 是否处于最大化；省略时核心保持原样。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximized: Option<bool>,
}

impl Leave {
    pub fn code(code: i32) -> Leave {
        Leave { code, ..Default::default() }
    }
}

/// 核心发给扩展的消息。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum ToExt {
    Show {
        tab: String,
        #[serde(default)]
        context: Value,
    },
    Context {
        context: Value,
    },
    Quit,
}

/// 扩展发给核心的消息。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum ToCore {
    Notify {
        /// info、warn、error。
        #[serde(default)]
        level: String,
        #[serde(default)]
        text: String,
    },
    Leave(Leave),
}

/// 收到的一项：消息，或对方已关闭。
#[derive(Debug, PartialEq)]
pub enum Got<T> {
    Msg(T),
    Closed,
}

/// 一行一个 JSON 的收发端。读不阻塞界面：`recv` 最多等 timeout。
pub struct Channel {
    stream: UnixStream,
    buffer: Vec<u8>,
    closed: bool,
}

/// 单条消息的上限，超出视为对方出错。
const MAX_LINE: usize = 1 << 20;

impl Channel {
    pub fn new(stream: UnixStream) -> io::Result<Channel> {
        stream.set_nonblocking(true)?;
        Ok(Channel { stream, buffer: Vec::new(), closed: false })
    }

    /// 扩展启动时取得控制通道：立即设 CLOEXEC 并删除环境变量，不让子进程继承。
    /// 没有这个变量（在终端里直接运行）时返回 None。
    pub fn from_env() -> Option<Channel> {
        let fd: i32 = std::env::var(ENV).ok()?.parse().ok()?;
        // SAFETY: 单线程启动阶段；描述符由核心专为本进程打开，除这里外没有别的使用者。
        let stream = unsafe {
            std::env::remove_var(ENV);
            if fd < 3 || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                return None;
            }
            UnixStream::from_raw_fd(fd)
        };
        Channel::new(stream).ok()
    }

    pub fn raw_fd(&self) -> i32 {
        self.stream.as_raw_fd()
    }

    fn wait(&self, events: i16, timeout: Duration) -> bool {
        let mut p = libc::pollfd { fd: self.stream.as_raw_fd(), events, revents: 0 };
        unsafe { libc::poll(&mut p, 1, timeout.as_millis().min(i32::MAX as u128) as i32) > 0 }
    }

    pub fn send<T: Serialize>(&mut self, msg: &T) -> io::Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        let mut rest = &line[..];
        while !rest.is_empty() {
            match self.stream.write(rest) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // 对方长时间不读视为已失去响应，不让界面一直等。
                    if !self.wait(libc::POLLOUT, Duration::from_secs(2)) {
                        self.closed = true;
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                }
                Err(e) => {
                    self.closed = true;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let end = self.buffer.iter().position(|b| *b == b'\n')?;
        let line: Vec<u8> = self.buffer.drain(..=end).collect();
        Some(line)
    }

    /// 取下一条消息；读不懂的行忽略（对方可能是更新的版本）。
    pub fn recv<T: for<'a> Deserialize<'a>>(&mut self, timeout: Duration) -> Option<Got<T>> {
        use std::io::Read;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            while let Some(line) = self.take_line() {
                if let Ok(msg) = serde_json::from_slice(&line) {
                    return Some(Got::Msg(msg));
                }
            }
            if self.closed {
                return Some(Got::Closed);
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => self.closed = true,
                Ok(n) => {
                    self.buffer.extend_from_slice(&chunk[..n]);
                    if self.buffer.len() > MAX_LINE {
                        self.closed = true;
                        self.buffer.clear();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() || !self.wait(libc::POLLIN, left) {
                        return None;
                    }
                }
                Err(_) => self.closed = true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_round_trip() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut core, mut ext) = (Channel::new(a).unwrap(), Channel::new(b).unwrap());
        assert_eq!(ext.recv::<ToExt>(Duration::ZERO), None);
        core.send(&ToExt::Show { tab: "hello".into(), context: json!({"header": "正常"}) }).unwrap();
        core.send(&json!({"op": "以后才有的消息"})).unwrap();
        core.send(&ToExt::Quit).unwrap();
        assert_eq!(ext.recv(Duration::ZERO), Some(Got::Msg(ToExt::Show { tab: "hello".into(), context: json!({"header": "正常"}) })));
        assert_eq!(ext.recv(Duration::ZERO), Some(Got::Msg(ToExt::Quit)));
        let leave = Leave { code: code::SHOW, show: "machines".into(), ..Default::default() };
        ext.send(&ToCore::Leave(leave.clone())).unwrap();
        assert_eq!(serde_json::to_value(ToCore::Leave(leave.clone())).unwrap(), json!({"op": "leave", "code": 13, "show": "machines"}));
        drop(ext);
        assert_eq!(core.recv(Duration::ZERO), Some(Got::Msg(ToCore::Leave(leave))));
        assert_eq!(core.recv::<ToCore>(Duration::ZERO), Some(Got::Closed));
    }
}
