//! `hb latency-target`：协议 1 旧接收端的固定探测命令。
//! 回显每行标记；`__hf_latency_bandwidth__` 回 256 KiB 零字节和结束标记；`__hf_latency_exit__` 退出 0。

use std::io::{self, BufRead, Read, Write};

const EXIT_TOKEN: &[u8] = b"__hf_latency_exit__";
const BANDWIDTH_START: &[u8] = b"__hf_latency_bandwidth__";
const BANDWIDTH_DONE: &[u8] = b"__hf_latency_bandwidth_done__";
const BANDWIDTH_BYTES: usize = 256 * 1024;
const BANDWIDTH_CHUNK: usize = 64 * 1024;

pub fn main() -> i32 {
    if std::env::var_os("SSH_ORIGINAL_COMMAND").is_some_and(|v| !v.is_empty()) {
        return 2;
    }
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut line = Vec::with_capacity(4097);
    for _ in 0..10000 {
        line.clear();
        // 与 readline(4097) 一致：最多读 4097 字节，超长或缺换行视为违规。
        match Read::by_ref(&mut stdin).take(4097).read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return 1,
        }
        if line.len() > 4096 || !line.ends_with(b"\n") {
            return 2;
        }
        let mut token = &line[..line.len() - 1];
        if token.ends_with(b"\r") {
            token = &token[..token.len() - 1];
        }
        let result = if token == EXIT_TOKEN {
            return 0;
        } else if token == BANDWIDTH_START {
            let chunk = vec![0u8; BANDWIDTH_CHUNK];
            (0..BANDWIDTH_BYTES / BANDWIDTH_CHUNK)
                .try_for_each(|_| stdout.write_all(&chunk))
                .and_then(|_| stdout.write_all(b"\n"))
                .and_then(|_| stdout.write_all(BANDWIDTH_DONE))
                .and_then(|_| stdout.write_all(b"\n"))
                .and_then(|_| stdout.flush())
        } else {
            stdout.write_all(token).and_then(|_| stdout.write_all(b"\n")).and_then(|_| stdout.flush())
        };
        if result.is_err() {
            return 1;
        }
    }
    0
}
