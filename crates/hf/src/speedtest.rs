//! 在已建立的 SSH 连接上测量交互延迟、抖动、重传和下行吞吐。
//!
//! 一次测速只认证一次：同一条 SSH 会话先回显冷启动与交互样本，再读取固定大小的下行数据。
//! 守护进程与看板可直接调用 [`measure`]，一行结果文字见 [`SpeedResult::summary`]。

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::ssh_diag;

pub const SAMPLE_COUNT: usize = 12;
const BANDWIDTH_START: &str = "__hf_bandwidth__";
const BANDWIDTH_DONE: &[u8] = b"__hf_bandwidth_done__";
const EXIT: &str = "__hf_exit__";
const REMOTE_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    __hf_bandwidth__)
      dd if=/dev/zero bs=65536 count=8 2>/dev/null
      printf '\n__hf_bandwidth_done__\n'
      ;;
    __hf_exit__)
      exit 0
      ;;
    *)
      printf '%s\n' "$line"
      ;;
  esac
done
"#;

/// 线性插值百分位；空样本返回 0。
pub fn percentile(values: &[f64], percent: f64) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if ordered.is_empty() {
        return 0.0;
    }
    let position = (ordered.len() - 1) as f64 * percent.clamp(0.0, 100.0) / 100.0;
    let lower = position as usize;
    let upper = (lower + 1).min(ordered.len() - 1);
    ordered[lower] + (ordered[upper] - ordered[lower]) * (position - lower as f64)
}

/// 相邻样本绝对差的均值（毫秒）。
pub fn jitter(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    values.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (values.len() - 1) as f64
}

/// 一次完整测速的结构化结果。
#[derive(Clone, Debug, Default)]
pub struct SpeedResult {
    pub cold_start_ms: f64,
    pub samples_ms: Vec<f64>,
    pub timeouts: usize,
    pub attempted: usize,
    pub throughput_kbps: Option<f64>,
    #[allow(dead_code)]
    pub transferred_bytes: usize,
    pub tcp_retransmits: Option<i64>,
}

impl SpeedResult {
    pub fn p50_ms(&self) -> f64 {
        percentile(&self.samples_ms, 50.0)
    }

    pub fn p95_ms(&self) -> f64 {
        percentile(&self.samples_ms, 95.0)
    }

    pub fn p99_ms(&self) -> f64 {
        percentile(&self.samples_ms, 99.0)
    }

    pub fn jitter_ms(&self) -> f64 {
        jitter(&self.samples_ms)
    }

    pub fn timeout_percent(&self) -> f64 {
        if self.attempted == 0 { 0.0 } else { self.timeouts as f64 / self.attempted as f64 * 100.0 }
    }

    /// 看板和命令行共用的单行摘要。
    pub fn summary(&self) -> String {
        let cold = format!("{:.1}s", self.cold_start_ms / 1000.0);
        if self.samples_ms.is_empty() {
            return format!("冷启动 {cold} · 交互样本全部超时");
        }
        let retrans = self.tcp_retransmits.map(|r| r.to_string()).unwrap_or_else(|| "—".into());
        let quality = format!(
            "P50/95/99 {:.0}/{:.0}/{:.0}ms · 抖动 {:.0}ms · 超时 {:.0}% · 重传 {retrans}",
            self.p50_ms(),
            self.p95_ms(),
            self.p99_ms(),
            self.jitter_ms(),
            self.timeout_percent()
        );
        let throughput = match self.throughput_kbps {
            None => "下行 —".to_string(),
            Some(kbps) => format!("下行 {}", format_rate(kbps)),
        };
        format!("{quality} · {throughput} · 冷启动 {cold}")
    }
}

pub(crate) fn format_rate(kbps: f64) -> String {
    if kbps >= 1024.0 {
        format!("{:.1}MB/s", kbps / 1024.0)
    } else if kbps >= 10.0 {
        format!("{kbps:.0}KB/s")
    } else {
        format!("{kbps:.1}KB/s")
    }
}

/// 测速参数；默认值与 speedtest.measure 相同。
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub cold_timeout: f64,
    pub sample_count: usize,
    pub sample_interval: f64,
    pub sample_timeout: f64,
    pub bandwidth_timeout: f64,
    pub bandwidth: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { cold_timeout: 15.0, sample_count: SAMPLE_COUNT, sample_interval: 0.05, sample_timeout: 2.5, bandwidth_timeout: 30.0, bandwidth: true }
    }
}

/// 读写过程中的失败：超时、对端关闭或系统错误。
enum Failure {
    Timeout,
    Eof,
    Os(String),
}

struct Session {
    child: Child,
    buffer: Vec<u8>,
}

impl Session {
    fn fill(&mut self, deadline: Instant) -> Result<(), Failure> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::Timeout);
        }
        let out = self.child.stdout.as_mut().ok_or(Failure::Eof)?;
        let mut pfd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(Failure::Os(crate::util::os_error(&err, None)));
        }
        if ready == 0 {
            return Err(Failure::Timeout);
        }
        let mut chunk = vec![0u8; 65536];
        match out.read(&mut chunk) {
            Ok(0) => Err(Failure::Eof),
            Ok(n) => {
                self.buffer.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(e) => Err(Failure::Os(crate::util::os_error(&e, None))),
        }
    }

    /// 读取一行，跳过远端可能输出的无关行。
    fn read_line(&mut self, deadline: Instant, expected: &[u8]) -> Result<(), Failure> {
        loop {
            while let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=pos).take(pos).collect();
                if expected.is_empty() || line == expected {
                    return Ok(());
                }
            }
            self.fill(deadline)?;
        }
    }

    fn send(&mut self, text: &str) -> Result<(), Failure> {
        let stdin = self.child.stdin.as_mut().ok_or_else(|| Failure::Os("[Errno 32] Broken pipe".into()))?;
        stdin.write_all(format!("{text}\n").as_bytes()).and_then(|_| stdin.flush()).map_err(|e| Failure::Os(crate::util::os_error(&e, None)))
    }

    fn exchange(&mut self, token: &str, timeout: f64) -> Result<f64, Failure> {
        let started = Instant::now();
        self.send(token)?;
        self.read_line(started + Duration::from_secs_f64(timeout.max(0.0)), token.as_bytes())?;
        Ok(started.elapsed().as_secs_f64() * 1000.0)
    }

    fn wait(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 关闭远端回显进程，确保测速不会遗留后台 SSH。
    fn cleanup(&mut self) {
        drop(self.child.stdin.take());
        if !self.wait(Duration::from_secs(2)) {
            unsafe {
                libc::killpg(self.child.id() as i32, libc::SIGTERM);
            }
            self.wait(Duration::from_secs(2));
        }
        drop(self.child.stdout.take());
    }

    /// 进程结束后读取简短错误（最多 8192 字节）。
    fn stderr(&mut self) -> String {
        let Some(err) = self.child.stderr.as_mut() else { return String::new() };
        let mut out = vec![0u8; 8192];
        let mut total = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pfd = libc::pollfd { fd: err.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        while total < out.len() {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
            if left <= 0 || unsafe { libc::poll(&mut pfd, 1, left) } <= 0 {
                break;
            }
            match err.read(&mut out[total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
        String::from_utf8_lossy(&out[..total]).trim().to_string()
    }
}

/// SSH 及 ProxyCommand 子进程所用套接字的累计 TCP 重传。
fn process_retransmits(root: u32) -> Option<i64> {
    let ss = crate::hc::which("ss")?;
    let mut pids = vec![root];
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) else { continue };
        let Ok(children) = text.split_whitespace().map(|c| c.parse::<u32>()).collect::<Result<Vec<_>, _>>() else { continue };
        for child in children {
            if !pids.contains(&child) {
                pids.push(child);
                pending.push(child);
            }
        }
    }
    let mut command = Command::new(ss);
    command.arg("-tinp").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = command.output().ok().filter(|o| o.status.success())?;
    parse_ss_retransmits(&String::from_utf8_lossy(&out.stdout), &pids)
}

/// 从 `ss -tinp` 输出汇总指定进程套接字的累计重传次数（parse_ss_retransmits）。
pub fn parse_ss_retransmits(text: &str, pids: &[u32]) -> Option<i64> {
    let (mut matched_socket, mut matched_any, mut total) = (false, false, 0i64);
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            matched_socket = pids.iter().any(|p| line.contains(&format!("pid={p},")) || line.contains(&format!("pid={p})")));
            matched_any |= matched_socket;
        }
        if !matched_socket || !line.contains("retrans:") {
            continue;
        }
        let value = line.split_once("retrans:").map(|(_, v)| v).and_then(|v| v.split_whitespace().next()).unwrap_or("").trim_end_matches(',');
        if let Some(n) = value.split_once('/').and_then(|(_, n)| n.trim().parse::<i64>().ok()) {
            total += n;
        }
    }
    matched_any.then_some(total)
}

/// 运行一次同连接测速；`argv` 是尚未附加远端命令的 SSH 参数（可带前置的 `env K=V`）。
/// 失败时返回 None；`on_error` 收到最后一条错误（含吞吐测量失败）。
pub fn measure(argv: &[String], options: Options, on_error: &mut dyn FnMut(String)) -> Option<SpeedResult> {
    assert!(!argv.is_empty(), "测速命令不能为空");
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).arg(REMOTE_SCRIPT).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).env("LC_ALL", "C");
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut session = match command.spawn() {
        Ok(child) => Session { child, buffer: Vec::new() },
        Err(e) => {
            let fallback = crate::util::os_error(&e, None) + &format!(": '{}'", argv[0]);
            let fallback = if e.raw_os_error().is_some() { fallback } else { e.to_string() };
            on_error(ssh_diag::summarize("", false, Some(options.cold_timeout), "", &fallback).reason);
            return None;
        }
    };
    let mut errors: Vec<String> = Vec::new();
    let outcome = (|| -> Result<SpeedResult, Failure> {
        // 第一次回显包含 TCP、SSH 认证和远端 shell 就绪时间，单独作为冷启动。
        let cold = session.exchange(&format!("hf-cold-{}", std::process::id()), options.cold_timeout)?;
        for index in 0..2 {
            session.exchange(&format!("hf-warm-{index}"), options.sample_timeout)?;
        }
        let (mut samples, mut attempted, mut timeouts) = (Vec::new(), 0, 0);
        for index in 0..options.sample_count.max(1) {
            if options.sample_interval > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(options.sample_interval));
            }
            attempted += 1;
            match session.exchange(&format!("hf-sample-{index}"), options.sample_timeout) {
                Ok(ms) => samples.push(ms),
                Err(Failure::Timeout) => {
                    timeouts += 1;
                    if timeouts >= 3 {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let (mut throughput, mut transferred, mut retransmits) = (None, 0, None);
        if options.bandwidth {
            let band = (|| -> Result<(f64, usize), Failure> {
                let started = Instant::now();
                session.send(BANDWIDTH_START)?;
                let deadline = started + Duration::from_secs_f64(options.bandwidth_timeout);
                loop {
                    if let Some(marker) = session.buffer.windows(BANDWIDTH_DONE.len()).position(|w| w == BANDWIDTH_DONE) {
                        let mut size = marker;
                        // 远端在数据后另发一个换行，不能把它算入吞吐。
                        if size > 0 && session.buffer[size - 1] == b'\n' {
                            size -= 1;
                        }
                        session.buffer.drain(..marker + BANDWIDTH_DONE.len());
                        let elapsed = started.elapsed().as_secs_f64().max(0.001);
                        return Ok((size as f64 / elapsed / 1024.0, size));
                    }
                    session.fill(deadline)?;
                }
            })();
            match band {
                Ok((kbps, size)) => {
                    throughput = Some(kbps);
                    transferred = size;
                    retransmits = process_retransmits(session.child.id());
                }
                Err(Failure::Timeout | Failure::Eof) => errors.push("下行吞吐测量失败：".into()),
                Err(Failure::Os(e)) => errors.push(format!("下行吞吐测量失败：{e}")),
            }
        }
        let _ = session.send(EXIT);
        Ok(SpeedResult { cold_start_ms: cold, samples_ms: samples, timeouts, attempted, throughput_kbps: throughput, transferred_bytes: transferred, tcp_retransmits: retransmits })
    })();
    session.cleanup();
    let result = match outcome {
        Ok(result) => Some(result),
        Err(failure) => {
            let (timed_out, fallback) = match failure {
                Failure::Timeout => (true, String::new()),
                Failure::Eof => (false, String::new()),
                Failure::Os(e) => (false, e),
            };
            let stderr = session.stderr();
            errors.push(ssh_diag::summarize(&stderr, timed_out, Some(options.cold_timeout), "", &fallback).reason);
            None
        }
    };
    if let Some(last) = errors.pop() {
        on_error(last);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries() {
        let r = SpeedResult { cold_start_ms: 1250.0, samples_ms: vec![10.0, 20.0, 30.0], attempted: 4, timeouts: 1, throughput_kbps: Some(2048.0), ..Default::default() };
        assert_eq!(r.summary(), "P50/95/99 20/29/30ms · 抖动 10ms · 超时 25% · 重传 — · 下行 2.0MB/s · 冷启动 1.2s");
        let empty = SpeedResult { cold_start_ms: 3000.0, ..Default::default() };
        assert_eq!(empty.summary(), "冷启动 3.0s · 交互样本全部超时");
        assert_eq!(format_rate(9.95), "9.9KB/s");
        assert_eq!(format_rate(12.5), "12KB/s");
        let ss = "ESTAB 0 0 a b users:((\"ssh\",pid=42,fd=3))\n\t cubic retrans:0/7 rtt:1\nESTAB 0 0 c d users:((\"x\",pid=9,fd=3))\n\t retrans:0/5\n";
        assert_eq!(parse_ss_retransmits(ss, &[42]), Some(7));
        assert_eq!(parse_ss_retransmits(ss, &[1]), None);
    }
}
