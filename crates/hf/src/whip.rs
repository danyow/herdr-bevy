// 配对码的格式、字段校验和 Base45 编码参照 whipair-protocol（https://github.com/kosumic/whip 的 crates/whipair-protocol）改写。
// MIT，Copyright (c) 2026 kosumic and Whip contributors。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! Whip 扫码配对（WP4 协议）：hb 生成二维码，手机提交的公钥按外部发起端签名登记。
//!
//! 协议与 kosumic/whip 的 whipair 一致：
//! - 二维码是 `WP4:` 加 Base45 编码的二进制：地址类型、主机、端口、用户名、临时 Ed25519 种子、主机公钥 SHA-256。
//! - 目标机受管账户的 authorized_keys 临时加入 `restrict,command=...` 条目，只能把请求转给配对会话。
//! - Whip 用临时密钥登录后，从 stdin 发一行 JSON `{"device_name","public_key"}`，stdout 收一行 JSON 回复。
//!
//! 目标机上由 `hb ssh whip-host` 会话持有临时授权和本地 socket，与运维端用 JSON 行通信。
//!
//! 临时条目的 forced command 是 `/usr/bin/env HB_WHIP_EXCHANGE=1 <hb> ssh whip-host <socket>`
//! （`hb ssh whip-host` 见到该环境变量时只做转发）。
//! 条目以 `hf-whip-pair:<令牌>` 结尾，socket 路径是命令的最后一个词，清理时据此识别；
//! 临时条目只在配对会话期间存在，会话结束（含被强行结束后下次清理）即删除，已配对的手机不受影响。

use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config;
use crate::pyos::py_str;
use crate::ssh_access;

pub const PREFIX: &str = "WP4:";
const BASE45: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";
const ADDRESS_IPV4: u8 = 1;
const ADDRESS_IPV6: u8 = 2;
const ADDRESS_HOSTNAME: u8 = 3;
/// 与 whipair 的 MAX_MESSAGE_BYTES 一致。
const MAX_MESSAGE: usize = 16 * 1024;
/// 临时条目的注释前缀，后接本次会话的令牌。
const MARKER: &str = "hf-whip-pair:";
pub const DEFAULT_TTL: i64 = 600;
/// Whip 的偏好顺序。
const HOST_KEY_FILES: [&str; 3] = ["ssh_host_ed25519_key.pub", "ssh_host_ecdsa_key.pub", "ssh_host_rsa_key.pub"];
/// forced command 经它进入转发模式（见模块说明）。
pub const EXCHANGE_ENV: &str = "HB_WHIP_EXCHANGE";

// ---------- WP4 编码 ----------

pub fn base45_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(2) {
        if chunk.len() == 2 {
            let value = chunk[0] as usize * 256 + chunk[1] as usize;
            for v in [value % 45, value / 45 % 45, value / 2025] {
                out.push(BASE45[v] as char);
            }
        } else {
            out.push(BASE45[chunk[0] as usize % 45] as char);
            out.push(BASE45[chunk[0] as usize / 45] as char);
        }
    }
    out
}

/// 生成 Whip 能扫的配对码；字段校验与 whipair-protocol 的 validate_payload 一致。
pub fn encode_code(host: &str, port: i64, user: &str, seed: &[u8], digest: &[u8]) -> Result<String, String> {
    if seed.len() != 32 || digest.len() != 32 {
        return Err("临时种子和主机公钥摘要都必须是 32 字节".into());
    }
    if !(0 < port && port < 65536) || user.is_empty() || user.len() > 255 || host.is_empty() {
        return Err("配对码缺少主机、端口或用户名".into());
    }
    for value in [host, user] {
        if !value.is_ascii() || value.chars().any(|c| c.is_ascii_whitespace() || c.is_ascii_control()) {
            return Err("主机和用户名须为不含空白的可打印 ASCII".into());
        }
    }
    let mut body: Vec<u8> = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => [vec![ADDRESS_IPV4], a.octets().to_vec()].concat(),
        Ok(std::net::IpAddr::V6(a)) => [vec![ADDRESS_IPV6], a.octets().to_vec()].concat(),
        Err(_) => {
            if host.len() > 253 {
                return Err("主机名过长".into());
            }
            [vec![ADDRESS_HOSTNAME, host.len() as u8], host.as_bytes().to_vec()].concat()
        }
    };
    body.extend((port as u16).to_be_bytes());
    body.push(user.len() as u8);
    body.extend(user.as_bytes());
    body.extend(seed);
    body.extend(digest);
    Ok(format!("{PREFIX}{}", base45_encode(&body)))
}

fn blob(key: &str) -> Result<Vec<u8>, String> {
    let value = key.split_whitespace().nth(1).ok_or("公钥格式无效")?;
    let padded = format!("{value}{}", "=".repeat((4 - value.len() % 4) % 4));
    base64::engine::general_purpose::STANDARD.decode(padded).map_err(|_| "公钥编码无效".to_string())
}

/// OpenSSH 公钥（类型 + Base64）的 SHA-256，Whip 用它固定主机身份。
pub fn key_digest(key: &str) -> Result<Vec<u8>, String> {
    Ok(Sha256::digest(blob(key)?).to_vec())
}

pub fn fingerprint(key: &str) -> String {
    let digest = key_digest(key).unwrap_or_default();
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest))
}

/// 与 Whip 屏幕上一致的 6 位校验码：公钥 SHA-256 前 4 字节大端取模 10^6。
pub fn verification_code(key: &str) -> String {
    let d = key_digest(key).unwrap_or_else(|_| vec![0; 4]);
    let value = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000;
    let digits = format!("{value:06}");
    format!("{}-{}", &digits[..3], &digits[3..])
}

pub fn ttl_label(seconds: i64) -> String {
    if seconds >= 60 && seconds % 60 == 0 { format!("{} 分钟", seconds / 60) } else { format!("{seconds} 秒") }
}

// ---------- 行读取（可被信号或取消打断） ----------

/// 收到 SIGTERM/SIGHUP（目标机会话）或 SIGINT（命令行配对）后置位。
static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

fn install(signals: &[libc::c_int]) {
    for &sig in signals {
        // SAFETY: 处理函数只写一个原子变量。
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

fn poll_in(fds: &[RawFd], timeout_ms: i32) -> Vec<bool> {
    let mut items: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: items 在调用期间有效。
    let n = unsafe { libc::poll(items.as_mut_ptr(), items.len() as libc::nfds_t, timeout_ms) };
    if n <= 0 {
        return vec![false; fds.len()];
    }
    items.iter().map(|p| p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0).collect()
}

/// 按行读取一个文件描述符；等待期间每 200 毫秒检查一次停止条件。
struct Lines {
    fd: RawFd,
    buf: Vec<u8>,
    eof: bool,
}

enum Got {
    Line(String),
    Eof,
    Stopped,
}

impl Lines {
    fn new(fd: RawFd) -> Lines {
        Lines { fd, buf: Vec::new(), eof: false }
    }

    fn read_line(&mut self, stop: &dyn Fn() -> bool) -> Got {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=i).collect();
                return Got::Line(String::from_utf8_lossy(&line).into_owned());
            }
            if self.eof {
                if self.buf.is_empty() {
                    return Got::Eof;
                }
                let line = std::mem::take(&mut self.buf);
                return Got::Line(String::from_utf8_lossy(&line).into_owned());
            }
            if stop() {
                return Got::Stopped;
            }
            if !poll_in(&[self.fd], 200)[0] {
                continue;
            }
            self.fill();
        }
    }

    /// 读一次（调用方已确认可读）。
    fn fill(&mut self) {
        let mut chunk = [0u8; 4096];
        // SAFETY: chunk 是有效的可写缓冲区。
        let n = unsafe { libc::read(self.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            if n == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                self.eof = true;
            }
        } else {
            self.buf.extend_from_slice(&chunk[..n as usize]);
        }
    }
}

// ---------- 目标机：临时密钥与授权条目 ----------

fn read_string(data: &[u8], at: usize) -> Result<(&[u8], usize), String> {
    let bad = || "ssh-keygen 输出的私钥格式无法识别".to_string();
    let size = u32::from_be_bytes(data.get(at..at + 4).ok_or_else(bad)?.try_into().unwrap()) as usize;
    Ok((data.get(at + 4..at + 4 + size).ok_or_else(bad)?, at + 4 + size))
}

/// 用 ssh-keygen 生成一次性 Ed25519 密钥，返回 32 字节种子和公钥行。
fn temporary_key() -> Result<(Vec<u8>, String), String> {
    let dir = crate::util::TempDir::with_prefix(&std::env::temp_dir(), "hf-whip-key-").map_err(|e| crate::util::os_error(&e, None))?;
    let path = dir.0.join("key");
    let out = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "hf-whip", "-f"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| crate::util::os_error(&e, Some(Path::new("ssh-keygen"))))?;
    if !out.status.success() {
        return Err(format!("ssh-keygen 生成临时密钥失败：{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| crate::util::os_error(&e, Some(&path)))?;
    let pub_path = path.with_extension("pub");
    let public_text = std::fs::read_to_string(&pub_path).map_err(|e| crate::util::os_error(&e, Some(&pub_path)))?;
    let public: String = public_text.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    let body: String = text.trim().lines().filter(|l| !l.starts_with("-----")).collect();
    let data = base64::engine::general_purpose::STANDARD.decode(body).map_err(|_| "ssh-keygen 输出的私钥格式无法识别".to_string())?;
    let magic = b"openssh-key-v1\0";
    if !data.starts_with(magic) {
        return Err("ssh-keygen 输出的私钥格式无法识别".into());
    }
    let at = magic.len();
    let (cipher, at) = read_string(&data, at)?;
    let (_, at) = read_string(&data, at)?;
    let (_, at) = read_string(&data, at)?;
    let count = u32::from_be_bytes(data.get(at..at + 4).ok_or("私钥过短")?.try_into().unwrap());
    if cipher != b"none" || count != 1 {
        return Err("ssh-keygen 生成了加密或多把私钥".into());
    }
    let (_, at) = read_string(&data, at + 4)?;
    let (private, _) = read_string(&data, at)?;
    let (kind, p) = read_string(private, 8)?;
    let (pub_bytes, p) = read_string(private, p)?;
    let (secret, _) = read_string(private, p)?;
    let blob_tail = blob(&public)?;
    if kind != b"ssh-ed25519" || secret.len() != 64 || &secret[32..] != pub_bytes || blob_tail.len() < 32 || &blob_tail[blob_tail.len() - 32..] != pub_bytes {
        return Err("临时 Ed25519 私钥结构不符".into());
    }
    Ok((secret[..32].to_vec(), public))
}

/// 本机 sshd 主机公钥，按 Whip 协商的偏好取第一把。
pub fn host_public_key(directory: &Path) -> Result<String, String> {
    for name in HOST_KEY_FILES {
        let Ok(text) = std::fs::read_to_string(directory.join(name)) else { continue };
        let fields: Vec<&str> = text.split_whitespace().collect();
        if fields.len() >= 2 {
            return Ok(fields[..2].join(" "));
        }
    }
    Err(format!("{} 下找不到 sshd 主机公钥", directory.display()))
}

/// 本机 Tailnet IPv4；读不到时返回空串，由运维端指定地址。
fn tailnet_address() -> String {
    for command in ["tailscale", "/Applications/Tailscale.app/Contents/MacOS/Tailscale"] {
        let argv = vec![command.to_string(), "ip".into(), "-4".into()];
        let Some(out) = crate::hc::run(&argv, Duration::from_secs(10), None) else { continue };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if let Some(first) = text.split_whitespace().next().filter(|_| out.status.success()) {
            return first.to_string();
        }
    }
    String::new()
}

/// 从临时条目的 forced command 中取出 socket 路径（命令的最后一个词）。
fn entry_socket(line: &str) -> String {
    let Some(start) = line.find("command=\"") else { return String::new() };
    let Some(end) = line[start + 9..].find('"').map(|e| start + 9 + e) else { return String::new() };
    line[start + 9..end].rsplit(' ').next().unwrap_or("").to_string()
}

fn without_entries(text: &str, keep: &dyn Fn(&str) -> bool) -> String {
    text.split_inclusive('\n').filter(|line| !line.contains(MARKER) || keep(line)).collect()
}

/// socket 仍有配对会话在监听；进程被强杀后 socket 文件可能还在，但连不上。
fn alive(path: &str) -> bool {
    !path.is_empty() && UnixStream::connect(path).is_ok()
}

/// 删掉已没有会话监听的旧临时条目：上次会话被强行结束时留下的。
fn stale_cleanup(text: &str) -> String {
    without_entries(text, &|line| alive(&entry_socket(line)))
}

fn entry_line(hf: &str, sock: &str, public: &str, token: &str) -> Result<String, String> {
    for value in [hf, sock] {
        if value.contains(['"', '\\']) || value.chars().any(char::is_whitespace) {
            return Err(format!("路径不能含引号、反斜杠或空白：{value}"));
        }
    }
    Ok(format!("restrict,command=\"/usr/bin/env {EXCHANGE_ENV}=1 {hf} ssh whip-host {sock}\" {public} {MARKER}{token}\n"))
}

fn runtime_dir() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(base) if !base.is_empty() && Path::new(&base).is_dir() => PathBuf::from(base),
        _ => std::env::temp_dir(),
    }
}

fn emit(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", crate::pyjson::dumps(value));
    let _ = out.flush();
}

fn token_hex() -> String {
    let mut bytes = [0u8; 8];
    crate::util::fill_random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 读一行请求（至多 MAX_MESSAGE 字节），超时按截止时间。
fn read_request(conn: &mut UnixStream, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    while !data.ends_with(b"\n") {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
        conn.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
        let mut chunk = [0u8; 4096];
        let n = conn.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if data.len() > MAX_MESSAGE {
            return Err("请求过大".into());
        }
    }
    Ok(data)
}

fn reply(conn: &mut UnixStream, value: &Value) {
    let _ = conn.write_all(format!("{}\n", crate::pyjson::dumps_ascii(value)).as_bytes());
    let _ = conn.shutdown(std::net::Shutdown::Write);
}

/// 是否可显示：排除控制字符、格式字符与除空格外的空白。
fn printable(c: char) -> bool {
    c == ' ' || !(c.is_control() || c.is_whitespace() || matches!(c as u32, 0xad | 0x600..=0x605 | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 | 0xfeff))
}

/// 目标机会话（`hb ssh whip-host`）：持有临时授权与 socket，把 Whip 的请求转给运维端，按运维端的回复应答。
pub fn host(ttl: i64) -> i32 {
    let ttl = ttl.clamp(30, 3600);
    install(&[libc::SIGTERM, libc::SIGHUP]);
    let token = token_hex();
    let folder = match crate::util::TempDir::with_prefix(&runtime_dir(), "hf-whip-") {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hb: {}", crate::util::os_error(&e, None));
            return 1;
        }
    };
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&folder.0, std::fs::Permissions::from_mode(0o700));
    let sock_path = folder.0.join("s").to_string_lossy().into_owned();
    let mut installed = false;
    let result = (|| -> Result<i32, String> {
        let server = UnixListener::bind(&sock_path).map_err(|e| crate::util::os_error(&e, Some(Path::new(&sock_path))))?;
        let (seed, public) = temporary_key()?;
        let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?.to_string_lossy().into_owned();
        let line = entry_line(&exe, &sock_path, &public, &token)?;
        crate::ssh_keyfiles::edit_authorized(&|text: &str| {
            let text = stale_cleanup(text);
            let gap = if !text.is_empty() && !text.ends_with('\n') { "\n" } else { "" };
            format!("{text}{gap}{line}")
        })?;
        installed = true;
        let seed_hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
        emit(&json!({"event": "ready", "seed": seed_hex, "host_key": host_public_key(Path::new("/etc/ssh"))?, "address": tailnet_address(),
                     "user": crate::ssh_keyfiles::account_name(), "ttl": ttl, "target_keys": true, "herdr": herdr_state()}));
        let deadline = Instant::now() + Duration::from_secs(ttl as u64);
        let mut stdin = Lines::new(0);
        loop {
            if SIGNALLED.load(Ordering::SeqCst) {
                return Ok(1);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                emit(&json!({"event": "expired"}));
                return Ok(0);
            }
            let ready = poll_in(&[server.as_raw_fd(), 0], left.as_millis().min(200) as i32);
            if ready[1] {
                stdin.fill();
                if stdin.eof && stdin.buf.is_empty() {
                    return Ok(0); // 运维端取消或断开
                }
                stdin.buf.clear();
                continue;
            }
            if !ready[0] {
                continue;
            }
            let Ok((mut conn, _)) = server.accept() else { continue };
            match serve(&mut conn, &mut stdin, deadline) {
                Served::Done(message) => {
                    let mut event = json!({"event": "done"});
                    let name = message.get("herdr_session").and_then(Value::as_str).unwrap_or("");
                    if !name.is_empty() && message["reply"].get("approved").is_some_and(config::truthy) {
                        event["herdr"] = link_whip_session(name);
                    }
                    emit(&event);
                    return Ok(0);
                }
                Served::Next => {}
                Served::Exit(code) => return Ok(code),
            }
        }
    })();
    if installed {
        let mark = format!("{MARKER}{token}");
        if let Err(e) = crate::ssh_keyfiles::edit_authorized(&|text: &str| without_entries(text, &|line| !line.trim_end().ends_with(&mark))) {
            eprintln!("hb: {e}");
        }
    }
    drop(folder);
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

// ---------- Whip 默认会话（目标机） ----------

/// Whip 的 Legacy 后端在会话名为空时固定连 $HOME/.config/herdr/herdr.sock 与同目录的 herdr-client.sock
/// （kosumic/whip herdr_connection.rs 的 session_socket_suffix）；WP4 二维码带不了会话名，
/// 所以配对时把这两个默认路径链接到所选会话，扫码添加的主机不用改设置就进入该会话。
pub fn whip_socket() -> PathBuf {
    crate::paths::home().join(".config").join("herdr").join("herdr.sock")
}

fn client_socket(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{}-client.sock", name.strip_suffix(".sock").unwrap_or(&name)))
}

fn socket_alive(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

fn is_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

/// 正被 `herdr session attach <名>` 使用的会话。
fn attached_sessions() -> std::collections::BTreeSet<String> {
    let mut found = std::collections::BTreeSet::new();
    let Ok(out) = Command::new("ps").args(["-axo", "args="]).stdin(Stdio::null()).stderr(Stdio::null()).output() else { return found };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        for i in 0..words.len().saturating_sub(3) {
            let base = words[i].rsplit('/').next().unwrap_or("");
            if base == "herdr" && words[i + 1] == "session" && words[i + 2] == "attach" {
                found.insert(words[i + 3].to_string());
            }
        }
    }
    found
}

fn real(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// 目标机上 Whip 默认会话的现状，随 ready 事件报给运维端。
pub fn herdr_state() -> Value {
    let running: Vec<crate::sessions::HerdrSession> =
        crate::sessions::herdr_sessions().unwrap_or_default().into_iter().filter(|s| s.running && !s.default).collect();
    let names: Vec<String> = running.iter().map(|s| s.name.clone()).collect();
    let path = whip_socket();
    let mut linked = String::new();
    if path.is_symlink() {
        if let Some(mine) = real(&path) {
            linked = running.iter().find(|s| real(Path::new(&s.socket_path)).as_ref() == Some(&mine)).map(|s| s.name.clone()).unwrap_or_default();
        }
    }
    let native = !path.is_symlink() && socket_alive(&path);
    let mut suggested = if names.len() == 1 { names[0].clone() } else { String::new() };
    if suggested.is_empty() {
        let attached = attached_sessions();
        let hits: Vec<&String> = names.iter().filter(|n| attached.contains(*n)).collect();
        suggested = if hits.len() == 1 { hits[0].clone() } else { linked.clone() };
    }
    json!({"sessions": names, "suggested": suggested, "linked": linked, "native": native})
}

/// 把 Whip 的默认 socket 指向会话 name；真实运行的默认会话和非 socket 文件保持不动。
pub fn link_whip_session(name: &str) -> Value {
    let found = crate::sessions::herdr_sessions().unwrap_or_default().into_iter().find(|s| s.name == name && s.running && !s.default);
    let Some(session) = found else { return json!({"session": name, "result": "missing"}) };
    let path = whip_socket();
    let dest = PathBuf::from(&session.socket_path);
    let pairs = [(path.clone(), dest.clone()), (client_socket(&path), client_socket(&dest))];
    if !path.is_symlink() && path.exists() && socket_alive(&path) {
        return json!({"session": name, "result": "native"});
    }
    for (link, _) in &pairs {
        if !link.is_symlink() && link.exists() && !is_socket(link) {
            return json!({"session": name, "result": "blocked", "path": link.to_string_lossy()});
        }
    }
    let made = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        for (link, dest) in &pairs {
            let parent = link.parent().unwrap_or(Path::new("/"));
            let target = dest.strip_prefix(parent).map(Path::to_path_buf).unwrap_or_else(|_| dest.clone());
            let file = link.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let tmp = parent.join(format!(".{file}.hf-{}", std::process::id()));
            match std::fs::remove_file(&tmp) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            std::os::unix::fs::symlink(&target, &tmp)?;
            std::fs::rename(&tmp, link)?;
        }
        Ok(())
    })();
    match made {
        Ok(()) => json!({"session": name, "result": "linked"}),
        Err(e) => json!({"session": name, "result": "failed", "error": crate::util::os_error(&e, None)}),
    }
}

enum Served {
    /// 运维端回复了 done，附带这条回复。
    Done(Value),
    Next,
    Exit(i32),
}

/// 处理一次 Whip 请求；运维端回复 done 时返回 Done（带回复内容）。
fn serve(conn: &mut UnixStream, stdin: &mut Lines, deadline: Instant) -> Served {
    let request = match read_request(conn, deadline) {
        Ok(raw) if raw.is_empty() => return Served::Next, // 其他配对会话检测存活时的空连接
        Ok(raw) => std::str::from_utf8(&raw).ok().and_then(|t| serde_json::from_str::<Value>(t).ok()),
        Err(_) => None,
    };
    let Some(request) = request.filter(|r| r.get("public_key").is_some_and(Value::is_string)) else {
        reply(conn, &json!({"approved": false, "code": "invalid_request", "message": "request is not valid JSON"}));
        return Served::Next;
    };
    let raw_name = match request.get("device_name") {
        None => String::new(),
        Some(v) => py_str(v),
    };
    let name: String = raw_name.chars().filter(|c| printable(*c)).take(80).collect();
    let public = request["public_key"].as_str().unwrap_or("").trim().to_string();
    emit(&json!({"event": "request", "device_name": name, "public_key": public}));
    let answer = match stdin.read_line(&|| SIGNALLED.load(Ordering::SeqCst)) {
        Got::Line(l) => l,
        Got::Stopped => return Served::Exit(1),
        Got::Eof => {
            reply(conn, &json!({"approved": false, "code": "cancelled", "message": "pairing was cancelled on the host"}));
            return Served::Exit(0);
        }
    };
    let Ok(message) = serde_json::from_str::<Value>(&answer) else { return Served::Exit(1) };
    reply(conn, message.get("reply").unwrap_or(&Value::Null));
    if message.get("done").is_some_and(config::truthy) { Served::Done(message) } else { Served::Next }
}

/// forced command：把 Whip 在 stdin 发来的请求转给配对会话，回复写到 stdout。
pub fn exchange(sock_path: &str) -> i32 {
    let mut data = Vec::new();
    let _ = std::io::stdin().lock().take(MAX_MESSAGE as u64 + 1).read_to_end(&mut data);
    if data.len() > MAX_MESSAGE {
        eprintln!("request too large");
        return 1;
    }
    let limit = Duration::from_secs(DEFAULT_TTL as u64 + 60);
    let result = (|| -> Result<Vec<u8>, String> {
        let mut conn = UnixStream::connect(sock_path).map_err(|e| e.to_string())?;
        conn.set_write_timeout(Some(limit)).map_err(|e| e.to_string())?;
        let mut body = data.clone();
        while body.ends_with(b"\n") {
            body.pop();
        }
        body.push(b'\n');
        conn.write_all(&body).map_err(|e| e.to_string())?;
        conn.shutdown(std::net::Shutdown::Write).map_err(|e| e.to_string())?;
        read_request(&mut conn, Instant::now() + limit)
    })();
    let reply = match result {
        Ok(r) => r,
        Err(_) => {
            eprintln!("pairing session is no longer running on this host");
            return 1;
        }
    };
    if reply.is_empty() {
        eprintln!("pairing session closed without a reply");
        return 1;
    }
    let mut out = reply;
    while out.ends_with(b"\n") {
        out.pop();
    }
    out.push(b'\n');
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(&out);
    let _ = stdout.flush();
    0
}

// ---------- 运维端 ----------

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub device_name: String,
    pub public_key: String,
    pub fingerprint: String,
    pub code: String,
    /// new 待登记手机，target 待批准工作站专用公钥，present 已登记。
    pub state: String,
    /// 收到配对请求时的策略版本，用于检测核对校验码期间的变更。
    revision: i64,
}

const RENAME_HINT: &str = "Whip 里的主机名是地址，可以改成工作站名。";

/// 按目标机报告的 Herdr 会话决定 Whip 默认进入哪个会话：(会话名, 给用户的提示)；指定的会话不可用时报错。
pub fn herdr_plan(requested: &str, state: Option<&Value>) -> Result<(String, String), String> {
    let Some(state) = state.filter(|s| s.is_object()) else {
        if !requested.is_empty() {
            return Err("目标工作站的 hb 版本较旧，不能指定 Herdr 会话，请先升级".into());
        }
        return Ok((String::new(), format!("扫码后在 Whip 中把这台主机的后端改成 Herdr Core。{RENAME_HINT}")));
    };
    let names: Vec<String> = state.get("sessions").and_then(Value::as_array).into_iter().flatten().map(py_str).collect();
    if state.get("native").is_some_and(config::truthy) {
        if !requested.is_empty() {
            return Err(format!("目标工作站的默认 Herdr 会话正在运行，Whip 会进入它，不能再指向 {requested}"));
        }
        return Ok((String::new(), format!("目标工作站的默认 Herdr 会话正在运行，扫码后 Whip 用默认设置即可进入。{RENAME_HINT}")));
    }
    if !requested.is_empty() && !names.iter().any(|n| n == requested) {
        let running = if names.is_empty() { "（没有运行中的会话）".to_string() } else { format!("（运行中：{}）", names.join("、")) };
        return Err(format!("目标工作站没有运行中的 Herdr 会话 {requested}{running}"));
    }
    let chosen = if requested.is_empty() { state.get("suggested").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default() } else { requested.to_string() };
    if !chosen.is_empty() {
        let hint = format!("Herdr 会话 {chosen}：扫码后保持 Whip 默认的 Legacy 后端即可进入，只显示这个会话。{RENAME_HINT}");
        return Ok((chosen, hint));
    }
    if !names.is_empty() {
        return Ok((String::new(), format!("目标工作站有多个 Herdr 会话（{}），未指定会话；扫码后在 Whip 里填写会话名。{RENAME_HINT}", names.join("、"))));
    }
    Ok((String::new(), format!("目标工作站没有运行中的 Herdr 会话，扫码后可在 Whip 中把后端改成 Herdr Core。{RENAME_HINT}")))
}

pub fn herdr_result_text(name: &str, result: Option<&Value>) -> String {
    let Some(result) = result.filter(|r| r.is_object()) else { return format!("目标工作站没有回报 Herdr 会话 {name} 的链接结果") };
    match result.get("result").and_then(Value::as_str).unwrap_or("") {
        "linked" => format!("Whip 的默认 Herdr 会话已指向 {name}"),
        "native" => "目标工作站的默认 Herdr 会话正在运行，未改动".into(),
        "missing" => format!("Herdr 会话 {name} 已不在运行，未建立链接；扫码后在 Whip 里填写会话名"),
        "blocked" => format!("{} 不是 socket，未改动；扫码后在 Whip 里填写会话名 {name}", result.get("path").map(py_str).unwrap_or_default()),
        kind => {
            let why = result.get("error").filter(|e| config::truthy(e)).map(py_str).unwrap_or_else(|| kind.to_string());
            format!("Whip 的默认 Herdr 会话没有指向 {name}：{why}")
        }
    }
}

/// 运维端的一次配对：启动目标机会话、出码、核对请求并登记外部发起端。
pub struct Pairing {
    pub name: String,
    pub target: String,
    pub roles: Vec<String>,
    pub alias: String,
    pub address: String,
    pub ttl: i64,
    /// 指定 Whip 默认进入的 Herdr 会话；留空用目标机上正在使用的会话。
    pub herdr_session: String,
    pub code: String,
    pub info: Map<String, Value>,
    pub lines: Vec<String>,
    pub finished: bool,
    /// 置位后等待中的读取立即结束（看板 Esc）。
    pub cancel: Arc<AtomicBool>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<(ChildStdout, Lines)>,
    tmp: Option<crate::util::TempDir>,
    herdr_pending: bool,
}

impl Pairing {
    pub fn new(name: &str, target: &str, roles: Vec<String>, alias: &str, address: &str, ttl: i64) -> Pairing {
        Pairing {
            name: name.into(),
            target: target.into(),
            roles,
            alias: alias.into(),
            address: address.into(),
            ttl,
            herdr_session: String::new(),
            code: String::new(),
            info: Map::new(),
            lines: vec![],
            finished: false,
            cancel: Arc::new(AtomicBool::new(false)),
            child: None,
            stdin: None,
            stdout: None,
            tmp: None,
            herdr_pending: false,
        }
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || SIGNALLED.load(Ordering::SeqCst)
    }

    pub fn start(&mut self) -> Result<String, String> {
        if !crate::ssh_ops::operator() {
            return Err("请在可信运维端扫码登记".into());
        }
        let policy = ssh_access::desired()?.ok_or(crate::ssh_ops::NO_INIT)?.0;
        let fleet = config::load_fleet()?;
        let local = config::load_node().name;
        let mut target = if self.target.is_empty() { local.clone() } else { self.target.clone() };
        if policy.device(&target).is_none() {
            target = crate::ssh_ops::device_name_of(&fleet, &target)?;
        }
        let row = policy.device(&target).cloned().ok_or_else(|| format!("SSH 策略中没有 {target}"))?;
        let shown = fleet.host(&target).map(|n| n.display_name().to_string()).unwrap_or_else(|| target.clone());
        if row.get("kind").and_then(Value::as_str) != Some("hf") || ssh_access::is_external(Some(&row)) {
            return Err(format!("{target} 不是 hb 接收端，Whip 只能扫码添加运行 hb 的工作站"));
        }
        if policy.level(&target) != 0 {
            return Err(format!("{target} 已隔离"));
        }
        if !policy.active() {
            return Err("SSH 策略尚未启用，登记的公钥还不会投递到接收端".into());
        }
        // 已登记的手机也可以用显示名指代。
        if policy.device(&self.name).is_none() {
            if let Some((name, _)) = policy.externals().into_iter().find(|(_, other)| other["alias"].as_str() == Some(self.name.as_str())) {
                self.name = name;
            }
        }
        if !ssh_access::name_ok(&self.name) {
            return Err("登记名只能用字母、数字、点、下划线和连字符".into());
        }
        let existing = policy.device(&self.name).cloned();
        if existing.as_ref().is_some_and(|e| !ssh_access::is_external(Some(e))) {
            return Err(format!("{} 是舰队机器，不能作为手机登记名", self.name));
        }
        if policy.level(&self.name) != 0 {
            return Err("隔离中的外部发起端请通过恢复流程登记新公钥".into());
        }
        let roles: Vec<String> = match &existing {
            Some(e) => e["roles"].as_array().into_iter().flatten().map(py_str).collect(),
            None => self.roles.clone(),
        };
        let target_roles: Vec<String> = row["roles"].as_array().into_iter().flatten().map(py_str).collect();
        let grants = &policy.data["grants"];
        let reachable = roles.iter().any(|role| {
            grants.get(role).and_then(Value::as_array).into_iter().flatten().map(py_str).any(|spec| spec == ssh_access::ALL || target_roles.contains(&spec))
        });
        if !reachable {
            return Err(format!("角色 {} 登录不了 {shown}，换一台工作站或角色", roles.join("、")));
        }
        self.target = target.clone();
        self.roles = roles;
        let ttl = self.ttl.to_string();
        let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?;
        let mut command = if target == local {
            let mut c = Command::new(exe);
            c.args(["ssh", "whip-host", "--ttl", &ttl]);
            c
        } else {
            let tmp = crate::util::TempDir::with_prefix(&std::env::temp_dir(), "hf-whip-ops-").map_err(|e| crate::util::os_error(&e, None))?;
            let argv: Vec<String> = ["sh", "-c", crate::ssh_ops::REMOTE_HF, "hf", "ssh", "whip-host", "--ttl", &ttl].map(str::to_string).to_vec();
            let full = crate::ssh_ops::management_ssh(&policy, &target, &argv, &tmp.0)?;
            self.tmp = Some(tmp);
            let mut c = Command::new(&full[0]);
            c.args(&full[1..]);
            c
        };
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        self.stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let fd = stdout.as_raw_fd();
        self.stdout = Some((stdout, Lines::new(fd)));
        self.child = Some(child);
        let ready = self.event();
        if ready.get("event").and_then(Value::as_str) != Some("ready") {
            let why = ready.get("error").filter(|e| config::truthy(e)).map(py_str).unwrap_or_else(|| crate::pyos::py_repr(&ready));
            self.close();
            return Err(format!("{shown} 没有开启配对会话：{why}"));
        }
        let host_key = ready.get("host_key").map(py_str).unwrap_or_default();
        let expected: Vec<String> = row["host_keys"].as_array().into_iter().flatten().map(|k| py_str(k).split_whitespace().take(2).collect::<Vec<_>>().join(" ")).collect();
        if !expected.is_empty() && !expected.contains(&host_key) {
            self.close();
            return Err(format!("{shown} 的 sshd 主机公钥与签名策略登记的不符，已取消"));
        }
        let address = if self.address.is_empty() { ready.get("address").map(py_str).unwrap_or_default() } else { self.address.clone() };
        if address.is_empty() {
            self.close();
            return Err(format!("读不到 {shown} 的 Tailnet 地址，请用 --host 指定手机连接的地址"));
        }
        let (chosen, hint) = match herdr_plan(&self.herdr_session, ready.get("herdr")) {
            Ok(plan) => plan,
            Err(e) => {
                self.close();
                return Err(e);
            }
        };
        let port = row.get("endpoint").filter(|e| config::truthy(e)).and_then(|e| e.get("port")).filter(|p| config::truthy(p)).map(|p| crate::backup::py_int(p)).transpose()?.unwrap_or(22);
        let user = ready.get("user").map(py_str).unwrap_or_default();
        let seed_hex = ready.get("seed").map(py_str).unwrap_or_default();
        let seed: Vec<u8> = (0..seed_hex.len() / 2).filter_map(|i| u8::from_str_radix(seed_hex.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
        let digest = key_digest(&host_key)?;
        let code = match encode_code(&address, port, &user, &seed, &digest) {
            Ok(c) => c,
            Err(e) => {
                self.close();
                return Err(e);
            }
        };
        self.code = code.clone();
        let mut info = Map::new();
        info.insert("alias".into(), json!(shown));
        info.insert("address".into(), json!(address));
        info.insert("port".into(), json!(port));
        info.insert("user".into(), json!(user));
        info.insert("ttl".into(), ready.get("ttl").cloned().unwrap_or(json!(self.ttl)));
        info.insert("host_key".into(), json!(fingerprint(&host_key)));
        info.insert("device_alias".into(), existing.as_ref().map(|r| r["alias"].clone()).unwrap_or(json!(self.name)));
        info.insert("target_keys".into(), json!(ready["target_keys"] == true));
        info.insert("herdr_session".into(), json!(chosen));
        info.insert("herdr_hint".into(), json!(hint));
        self.info = info;
        Ok(code)
    }

    pub fn info_text(&self, key: &str) -> String {
        self.info.get(key).map(py_str).unwrap_or_default()
    }

    /// 终端和看板共用批准提示，显示此次公钥实际可登录的范围。
    pub fn request_summary(&self, request: &Request) -> String {
        let who = if request.device_name.is_empty() { "未命名设备" } else { &request.device_name };
        if request.state == "target" {
            let target = self.info_text("alias");
            format!("{who} 请求为 {} 添加 {target}\n这把公钥只授权登录 {target}", self.info_text("device_alias"))
        } else {
            let policy = ssh_access::desired().ok().flatten().map(|(policy, _)| policy);
            let reach = match policy.map(|p| p.role_targets(&self.roles)) {
                None => "（读不到 SSH 策略，无法列出）".to_string(),
                Some(names) if names.is_empty() => "（没有）".to_string(),
                Some(names) => names.join("、"),
            };
            format!("{who} 请求登记为 {}\n这把公钥按角色 {} 授权，可登录：{reach}", self.name, self.roles.join("、"))
        }
    }

    /// 目标机发来的文字会显示在批准提示里：这一侧也要过滤，不能只靠目标机自己过滤。
    fn event(&mut self) -> Value {
        crate::out::clean_value(self.raw_event())
    }

    fn raw_event(&mut self) -> Value {
        let stopped = self.stopped();
        let Some((_, lines)) = self.stdout.as_mut() else { return json!({"event": "closed", "error": "已取消"}) };
        if stopped {
            return json!({"event": "closed", "error": "已取消"});
        }
        let cancel = self.cancel.clone();
        let got = lines.read_line(&|| cancel.load(Ordering::SeqCst) || SIGNALLED.load(Ordering::SeqCst));
        match got {
            Got::Stopped => json!({"event": "closed", "error": "已取消"}),
            Got::Line(line) => serde_json::from_str(&line).unwrap_or_else(|_| json!({"event": "closed", "error": line.trim()})),
            Got::Eof => {
                let mut error = String::new();
                let mut code = String::from("None");
                if let Some(child) = self.child.as_mut() {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while Instant::now() < deadline {
                        if let Ok(Some(status)) = child.try_wait() {
                            code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "-1".into());
                            let mut text = String::new();
                            if let Some(mut err) = child.stderr.take() {
                                let _ = err.read_to_string(&mut text);
                            }
                            error = text.trim().lines().last().unwrap_or("").to_string();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                json!({"event": "closed", "error": if error.is_empty() { format!("退出码 {code}") } else { error }})
            }
        }
    }

    fn send(&mut self, reply: Value, done: bool) {
        let chosen = self.info_text("herdr_session");
        let with_session = done && reply.get("approved").is_some_and(config::truthy) && !chosen.is_empty();
        let mut message = json!({"reply": reply, "done": done});
        if with_session {
            message["herdr_session"] = json!(chosen);
        }
        if let Some(stdin) = self.stdin.as_mut() {
            let text = crate::pyjson::dumps_ascii(&message);
            let _ = writeln!(stdin, "{text}").and_then(|_| stdin.flush());
        }
        if done {
            self.finished = true;
            self.herdr_pending = with_session;
        }
    }

    /// 批准时带了会话名：读目标机的 done 事件，记下默认 socket 的链接结果。
    fn herdr_result(&mut self) {
        if !self.herdr_pending {
            return;
        }
        self.herdr_pending = false;
        let event = self.event();
        let result = if event.get("event").and_then(Value::as_str) == Some("done") { event.get("herdr") } else { None };
        let line = herdr_result_text(&self.info_text("herdr_session"), result);
        self.lines.push(line);
    }

    /// 等下一条需要人工批准的请求；已登记的公钥直接完成，返回 None 表示会话结束（过期、取消或完成）。
    pub fn wait(&mut self) -> Result<Option<Request>, String> {
        loop {
            let event = self.event();
            let kind = event.get("event").and_then(Value::as_str).unwrap_or("").to_string();
            if kind == "expired" {
                self.lines.push("配对码已过期".into());
                return Ok(None);
            }
            if kind != "request" {
                if !self.finished {
                    let why = event.get("error").filter(|e| config::truthy(e)).map(py_str).unwrap_or(kind);
                    self.lines.push(format!("配对会话已结束：{why}"));
                }
                return Ok(None);
            }
            let mut request = Request {
                device_name: event.get("device_name").map(py_str).unwrap_or_default().chars().filter(|c| printable(*c)).take(80).collect(),
                public_key: event.get("public_key").map(py_str).unwrap_or_default(),
                state: "new".into(),
                ..Default::default()
            };
            let shown_name = if request.device_name.is_empty() { "未命名设备".to_string() } else { request.device_name.clone() };
            let key = match crate::latency_auth::public_key(&request.public_key, true) {
                Ok(k) => k,
                Err(e) => {
                    self.send(json!({"approved": false, "code": "invalid_key", "message": "only Ed25519 public keys are accepted by this fleet"}), false);
                    self.lines.push(format!("拒绝 {shown_name}：{e}（只接受 Ed25519）"));
                    continue;
                }
            };
            request.fingerprint = fingerprint(&key);
            request.code = verification_code(&key);
            request.public_key = key.clone();
            let (policy, document) = ssh_access::desired()?.ok_or(crate::ssh_ops::NO_INIT)?;
            let revoked = ["retired", "legacy"].iter().any(|field| {
                policy.data[*field].as_array().into_iter().flatten().any(|f| f.as_str() == Some(request.fingerprint.as_str()))
            });
            if revoked {
                self.send(json!({"approved": false, "code": "invalid_key", "message": "this key was revoked"}), false);
                self.lines.push(format!("拒绝 {}：已撤销的公钥不能再次登记", request.fingerprint));
                continue;
            }
            let mine = policy.device(&self.name);
            if !policy.active()
                || !policy.device(&self.target).is_some_and(|row| row["kind"] == "hf" && !ssh_access::is_external(Some(row)))
                || policy.level(&self.target) != 0
                || mine.is_some_and(|row| !ssh_access::is_external(Some(row)) || !policy.decide(&self.name, &self.target).allowed)
            {
                let why = "手机或目标工作站的授权已变更，请重新开启配对";
                self.send(json!({"approved": false, "code": "rejected", "message": why}), true);
                self.lines.push(why.into());
                return Ok(None);
            }
            if mine.is_some() && policy.incoming(&self.target).iter().any(|(name, public)| name == &self.name && public == &key) {
                if let Err(e) = crate::ssh_ops::read_whip_target(&policy, &document, &self.target) {
                    let why = format!("{} 的授权回读失败：{e}", self.info_text("alias"));
                    self.send(json!({"approved": false, "code": "enrollment_failed", "message": why}), true);
                    self.lines.push(why);
                    return Ok(None);
                }
                self.send(json!({"approved": true, "fingerprint": request.fingerprint, "already_present": true}), true);
                request.state = "present".into();
                self.lines.push(format!("{} 的公钥已登记，{} 已加入 Whip", self.info_text("device_alias"), self.info_text("alias")));
                self.herdr_result();
                return Ok(Some(request));
            }
            if let Some((other, row)) = policy.devices().iter().find(|(_, row)| ssh_access::login_keys(row).any(|public| public == key)) {
                let why = if other == &self.name {
                    "这把 Whip 公钥无法用于当前工作站，请生成新密钥".into()
                } else {
                    let fleet = config::load_fleet()?;
                    let shown = row["alias"].as_str().or_else(|| fleet.host(other).map(|n| n.display_name())).unwrap_or(other);
                    format!("这把公钥已属于 {shown}")
                };
                self.send(json!({"approved": false, "code": "rejected", "message": why}), false);
                self.lines.push(format!("拒绝：{why}"));
                continue;
            }
            if mine.is_some() {
                if self.info["target_keys"] != true {
                    let why = format!("请先升级 {} 的 hb，再为已登记的手机扫码添加工作站", self.info_text("alias"));
                    self.send(json!({"approved": false, "code": "enrollment_failed", "message": why}), true);
                    self.lines.push(why);
                    return Ok(None);
                }
                request.state = "target".into();
                request.revision = policy.revision();
            }
            return Ok(Some(request));
        }
    }

    /// 签名登记并投递；投递成功才告诉 Whip 已批准。
    pub fn approve(&mut self, request: &Request) -> bool {
        let alias = [self.alias.as_str(), request.device_name.as_str(), self.name.as_str()].into_iter().find(|s| !s.is_empty()).unwrap_or("").to_string();
        let operation = if request.state == "target" {
            crate::ssh_ops::add_whip_key(&self.name, &self.target, &request.public_key, request.revision)
        } else {
            crate::ssh_ops::add_external(&self.name, &alias, &request.public_key, &self.roles)
        };
        let result = match operation {
            Ok(Some(res)) => res,
            Ok(None) => crate::ssh_ops::Res::with(vec![crate::ssh_ops::LEDGER_UNUSUAL.into()], false),
            Err(e) => crate::ssh_ops::Res::with(vec![e.strip_prefix(crate::ssh_ops::TRACEBACK).unwrap_or(&e).to_string()], false),
        };
        self.lines.extend(result.lines);
        if result.ok {
            self.send(json!({"approved": true, "fingerprint": request.fingerprint, "already_present": false}), true);
            self.lines.push(format!("已登记 {} 的公钥，{} 已加入 Whip", self.info_text("device_alias"), self.info_text("alias")));
            self.herdr_result();
        } else {
            self.send(json!({"approved": false, "code": "enrollment_failed", "message": "the fleet could not register this key; see the host terminal"}), true);
        }
        result.ok
    }

    pub fn reject(&mut self, request: &Request) {
        self.send(json!({"approved": false, "code": "rejected", "message": "the host user rejected enrollment"}), false);
        let who = if request.device_name.is_empty() { &request.fingerprint } else { &request.device_name };
        self.lines.push(format!("已拒绝 {who}，配对码仍有效"));
    }

    /// 关闭标准输入让目标机会话撤下临时授权并退出；15 秒内没退出则结束它。
    pub fn close(&mut self) {
        self.stdin = None;
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                if Instant::now() >= deadline {
                    // SAFETY: 向自己启动的子进程发信号。
                    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.stdout = None;
        self.tmp = None;
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.close();
    }
}

/// `hb ssh external pair`：终端里扫码登记——打印二维码，等手机提交公钥，核对校验码后登记。
pub fn pair_cmd(name: &str, target: &str, roles: Vec<String>, alias: &str, address: &str, ttl: i64, herdr_session: &str) -> Result<crate::ssh_ops::Res, String> {
    let roles = if roles.is_empty() { vec!["mobile".to_string()] } else { roles };
    let mut pairing = Pairing::new(name, target, roles, alias, address, ttl);
    pairing.herdr_session = herdr_session.to_string();
    install(&[libc::SIGINT]);
    pairing.start()?;
    let qr = crate::termqr::qr_text(&pairing.code)?;
    print!("{qr}");
    println!("在 Whip 新建主机时选择扫码：{} · {}@{}:{}", pairing.info_text("alias"), pairing.info_text("user"), pairing.info_text("address"), pairing.info_text("port"));
    let ttl_shown = pairing.info.get("ttl").and_then(Value::as_i64).unwrap_or(ttl);
    println!("主机公钥 {} · {}内有效 · Ctrl+C 取消", pairing.info_text("host_key"), ttl_label(ttl_shown));
    println!("{}", pairing.info_text("herdr_hint"));
    let cancelled = || crate::ssh_ops::Res::with(vec!["已取消配对，临时授权已撤下".into()], false);
    let mut input = Lines::new(0);
    loop {
        let request = pairing.wait()?;
        if SIGNALLED.load(Ordering::SeqCst) {
            pairing.close();
            return Ok(cancelled());
        }
        for line in pairing.lines.drain(..) {
            println!("{line}");
        }
        let request = match request {
            None => return Ok(crate::ssh_ops::Res::with(vec![], false)),
            Some(r) if r.state == "present" => return Ok(crate::ssh_ops::Res::with(vec![], true)),
            Some(r) => r,
        };
        println!("{}", pairing.request_summary(&request));
        println!("  公钥 {}", request.fingerprint);
        println!("  校验码 {}（与手机屏幕上的一致才批准）", request.code);
        print!("批准？输入 y 批准，其他键拒绝：");
        let _ = std::io::stdout().flush();
        let answer = match input.read_line(&|| SIGNALLED.load(Ordering::SeqCst)) {
            Got::Line(l) => l,
            Got::Eof | Got::Stopped => {
                pairing.close();
                return Ok(cancelled());
            }
        };
        if answer.trim().to_lowercase() == "y" {
            let ok = pairing.approve(&request);
            return Ok(crate::ssh_ops::Res::with(std::mem::take(&mut pairing.lines), ok));
        }
        pairing.reject(&request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base45_matches_python() {
        // base45_encode(b'AB') == 'BB8'；b'Hello!!' == '%69 VD92EX0'（RFC 9285 示例）
        assert_eq!(base45_encode(b"AB"), "BB8");
        assert_eq!(base45_encode(b"Hello!!"), "%69 VD92EX0");
        assert_eq!(base45_encode(b"base-45"), "UJCLQE7W581");
    }

    #[test]
    fn code_layout() {
        let code = encode_code("100.64.0.1", 22, "agent", &[1; 32], &[2; 32]).unwrap();
        assert!(code.starts_with(PREFIX));
        assert!(encode_code("host name", 22, "u", &[1; 32], &[2; 32]).is_err());
        assert!(encode_code("h", 0, "u", &[1; 32], &[2; 32]).is_err());
    }

    #[test]
    fn verification_and_ttl() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        let code = verification_code(key);
        assert_eq!(code.len(), 7);
        assert_eq!(&code[3..4], "-");
        assert!(fingerprint(key).starts_with("SHA256:"));
        assert_eq!(ttl_label(600), "10 分钟");
        assert_eq!(ttl_label(90), "90 秒");
    }

    #[test]
    fn herdr_plan_matches_python() {
        let state = json!({"sessions": ["main", "vb"], "suggested": "main", "linked": "", "native": false});
        let (chosen, hint) = herdr_plan("", Some(&state)).unwrap();
        assert_eq!(chosen, "main");
        assert!(hint.contains("Legacy"), "{hint}");
        assert_eq!(herdr_plan("vb", Some(&state)).unwrap().0, "vb");
        assert!(herdr_plan("x", Some(&state)).unwrap_err().contains("没有运行中的 Herdr 会话 x（运行中：main、vb）"));
        let mut open = state.clone();
        open["suggested"] = json!("");
        let (chosen, hint) = herdr_plan("", Some(&open)).unwrap();
        assert_eq!(chosen, "");
        assert!(hint.contains("main、vb"), "{hint}");
        let mut native = state.clone();
        native["native"] = json!(true);
        assert_eq!(herdr_plan("", Some(&native)).unwrap().0, "");
        assert!(herdr_plan("main", Some(&native)).is_err());
        assert!(herdr_plan("main", None).unwrap_err().contains("版本较旧"));
        assert!(herdr_plan("", None).unwrap().1.contains("Herdr Core"));
        assert_eq!(herdr_result_text("main", Some(&json!({"result": "linked"}))), "Whip 的默认 Herdr 会话已指向 main");
        assert!(herdr_result_text("main", None).contains("没有回报"));
        assert_eq!(client_socket(Path::new("/h/.config/herdr/herdr.sock")), PathBuf::from("/h/.config/herdr/herdr-client.sock"));
    }

    #[test]
    fn linked_default_session_counts_as_stopped() {
        let dir = crate::util::TempDir::with_prefix(&std::env::temp_dir(), "hf-whip-alias-").unwrap();
        let base = dir.0.clone();
        std::fs::create_dir_all(base.join("sessions/main")).unwrap();
        let real = base.join("sessions/main/herdr.sock");
        let _server = UnixListener::bind(&real).unwrap();
        std::os::unix::fs::symlink("sessions/main/herdr.sock", base.join("herdr.sock")).unwrap();
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        let mut list = vec![("default".to_string(), s(base.join("herdr.sock")), true), ("main".to_string(), s(real.clone()), true)];
        crate::apply::mark_aliases(&mut list, |x| &x.1, |x| &mut x.2);
        assert_eq!(list.iter().map(|x| x.2).collect::<Vec<_>>(), vec![false, true]);
        assert!(!crate::apply::socket_alias(&s(base.join("herdr.sock")), &[s(base.join("herdr.sock"))]));
    }

    #[test]
    fn entries_of_both_versions_are_recognized() {
        let py = "restrict,command=\"/usr/bin/python3 -m hf.whip_pair exchange /run/user/1/hf-whip-x/s\" ssh-ed25519 AAAA hf-whip-pair:abc\n";
        let rs = entry_line("/home/u/.local/bin/hb", "/run/user/1/hf-whip-y/s", "ssh-ed25519 AAAA", "def").unwrap();
        assert_eq!(entry_socket(py), "/run/user/1/hf-whip-x/s");
        assert_eq!(entry_socket(&rs), "/run/user/1/hf-whip-y/s");
        let text = format!("ssh-ed25519 KEEP me\n{py}{rs}");
        assert_eq!(stale_cleanup(&text), "ssh-ed25519 KEEP me\n");
        assert!(entry_line("/a b/hf", "/s", "k", "t").is_err());
    }
}
