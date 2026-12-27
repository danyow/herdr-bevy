// 移植自 CPython 3.12.3 的 Lib/urllib/request.py、Lib/http/client.py（https://github.com/python/cpython），用 Rust 改写，只保留 GET、POST、HTTP 代理和跳转，TLS 改用 rustls。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! HTTP(S) 客户端（GET/POST，连接即关）。
//!
//! 只支持 hb 用到的行为：环境变量代理（http 代理，CONNECT 隧道）、no_proxy、30x 跟随、非 2xx 作为 HTTPError 返回、
//! 连接阶段的错误归为 URLError、读状态行与正文时的错误原样返回，以及这些错误的类型名和说明文字（会出现在提示与状态文件里）。
//! TLS 用 rustls（ring），信任库按 OpenSSL 的默认路径与 SSL_CERT_FILE/SSL_CERT_DIR 读取。
//! 其余情形（TLS 握手与证书错误、无法识别的响应、带凭据或非 http 的代理、macOS 系统代理等）
//! 返回 `Error::Unsupported`，调用方在副作用之前报错。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// urlopen 抛出的异常。
pub enum Error {
    /// 连接阶段的错误，`text` 为原因。
    Url(String),
    /// 连接阶段的错误，原因来自 TLS 层（握手、证书），没有稳定的说明文字。
    UrlOpaque,
    /// HTTPError：状态码、原因短语与可继续读取正文的响应。
    Http(Box<Response>),
    /// 系统错误：类型名与说明。
    Os(&'static str, String),
    /// 不支持的情形。
    Unsupported,
}

impl Error {
    /// `type(exc).__name__`
    pub fn type_name(&self) -> &'static str {
        match self {
            Error::Url(_) | Error::UrlOpaque => "URLError",
            Error::Http(_) => "HTTPError",
            Error::Os(name, _) => name,
            Error::Unsupported => "",
        }
    }

    /// 说明文字。
    pub fn text(&self) -> String {
        match self {
            Error::Url(reason) => format!("<urlopen error {reason}>"),
            Error::Http(r) => format!("HTTP Error {}: {}", r.status, r.reason),
            Error::Os(_, text) => text.clone(),
            Error::UrlOpaque | Error::Unsupported => String::new(),
        }
    }
}

pub struct Request {
    pub method: String,
    pub url: String,
    /// 按 Request(headers=…) 给出的顺序。
    pub headers: Vec<(String, String)>,
    pub data: Option<Vec<u8>>,
    pub timeout: f64,
    /// false 时等同 `build_opener(ProxyHandler({}))`。
    pub env_proxy: bool,
    /// false 时等同去掉 HTTPRedirectHandler 的 opener：30x 直接作为 HTTPError。
    pub follow_redirects: bool,
}

impl Request {
    pub fn get(url: &str, headers: &[(&str, &str)], timeout: f64) -> Request {
        Request {
            method: "GET".into(),
            url: url.into(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            data: None,
            timeout,
            env_proxy: true,
            follow_redirects: true,
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

enum Framing {
    Length(u64),
    Chunked { left: u64, done: bool },
    Eof,
}

pub struct Response {
    pub status: u16,
    pub reason: String,
    /// geturl()：跟随重定向后的地址。
    pub url: String,
    pub headers: Vec<(String, String)>,
    reader: BufReader<Box<dyn Stream>>,
    framing: Framing,
}

impl Response {
    /// 取响应头：不区分大小写，取第一个。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// 最多读 amt 字节；按长度读时提前断开不报错。
    pub fn read(&mut self, amt: usize) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        while out.len() < amt {
            match &mut self.framing {
                Framing::Length(0) => break,
                Framing::Length(left) => {
                    let want = (amt - out.len()).min(*left as usize).min(65536);
                    let mut buf = vec![0u8; want];
                    let n = self.reader.read(&mut buf).map_err(read_error)?;
                    if n == 0 {
                        self.framing = Framing::Length(0);
                        break;
                    }
                    *left -= n as u64;
                    out.extend_from_slice(&buf[..n]);
                }
                Framing::Eof => {
                    let want = (amt - out.len()).min(65536);
                    let mut buf = vec![0u8; want];
                    let n = self.reader.read(&mut buf).map_err(read_error)?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Framing::Chunked { done: true, .. } => break,
                Framing::Chunked { left, done } => {
                    if *left == 0 {
                        let mut line = Vec::new();
                        self.reader.read_until(b'\n', &mut line).map_err(read_error)?;
                        let text = String::from_utf8_lossy(&line);
                        let size = text.split(';').next().unwrap_or("").trim();
                        // 分块长度无效。
                        let n = u64::from_str_radix(size, 16).map_err(|_| Error::Unsupported)?;
                        if n == 0 {
                            *done = true;
                            loop {
                                let mut trailer = Vec::new();
                                let got = self.reader.read_until(b'\n', &mut trailer).map_err(read_error)?;
                                if got == 0 || trailer == b"\r\n" || trailer == b"\n" {
                                    break;
                                }
                            }
                            break;
                        }
                        *left = n;
                    }
                    let want = (amt - out.len()).min(*left as usize).min(65536);
                    let mut buf = vec![0u8; want];
                    let n = self.reader.read(&mut buf).map_err(read_error)?;
                    if n == 0 {
                        return Err(Error::Unsupported);
                    }
                    *left -= n as u64;
                    out.extend_from_slice(&buf[..n]);
                    if *left == 0 {
                        let mut crlf = Vec::new();
                        self.reader.read_until(b'\n', &mut crlf).map_err(read_error)?;
                    }
                }
            }
        }
        Ok(out)
    }

    /// 读完正文。
    pub fn read_all(&mut self) -> Result<Vec<u8>, Error> {
        self.read(usize::MAX)
    }
}

/// 读状态行与正文时的错误。
fn read_error(err: std::io::Error) -> Error {
    if let Some(code) = err.raw_os_error() {
        return Error::Os(errno_class(code), crate::util::os_error(&err, None));
    }
    match err.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Error::Os("TimeoutError", "timed out".into()),
        // TLS 层的错误（含未发 close_notify 就断开）没有稳定的说明文字。
        _ => Error::Unsupported,
    }
}

fn errno_class(code: i32) -> &'static str {
    match code {
        libc::ECONNRESET => "ConnectionResetError",
        libc::ECONNREFUSED => "ConnectionRefusedError",
        libc::ECONNABORTED => "ConnectionAbortedError",
        libc::EPIPE | libc::ESHUTDOWN => "BrokenPipeError",
        libc::ETIMEDOUT => "TimeoutError",
        _ => "OSError",
    }
}

// ---- 地址 ----

struct Url {
    scheme: String,
    /// 原样的 netloc（Host 头用）。
    netloc: String,
    host: String,
    port: u16,
    /// 路径与查询（不含片段）。
    selector: String,
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

/// `scheme:` 开头时返回小写的 scheme。
fn split_type(url: &str) -> Option<(String, &str)> {
    let colon = url.find(':')?;
    let scheme = &url[..colon];
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), &url[colon + 1..]))
}

fn parse_url(url: &str) -> Result<Url, Error> {
    if !url.is_ascii() || url.chars().any(|c| c.is_ascii_control() || c == ' ') {
        return Err(Error::Unsupported);
    }
    let url = url.split('#').next().unwrap_or("");
    // 没有 scheme 的地址不支持。
    let Some((scheme, rest)) = split_type(url) else { return Err(Error::Unsupported) };
    if scheme != "http" && scheme != "https" {
        return Err(Error::Url(format!("unknown url type: {scheme}")));
    }
    let Some(rest) = rest.strip_prefix("//") else { return Err(Error::Url("no host given".into())) };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    let mut selector = rest[end..].to_string();
    if netloc.is_empty() {
        return Err(Error::Url("no host given".into()));
    }
    if netloc.contains('@') || netloc.contains('%') {
        return Err(Error::Unsupported);
    }
    if selector.is_empty() {
        selector = "/".into();
    } else if selector.starts_with('?') {
        // `http://主机?q` 这种没有路径只有查询串的地址很少见，不支持。
        return Err(Error::Unsupported);
    }
    let (host, port) = split_host_port(netloc, &scheme)?;
    Ok(Url { scheme, netloc: netloc.to_string(), host, port, selector })
}

/// http.client 的 _get_hostport。
fn split_host_port(netloc: &str, scheme: &str) -> Result<(String, u16), Error> {
    let (host, port) = if let Some(inner) = netloc.strip_prefix('[') {
        let close = inner.find(']').ok_or(Error::Unsupported)?;
        let after = &inner[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err(Error::Unsupported),
        };
        (inner[..close].to_string(), port)
    } else {
        match netloc.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (netloc.to_string(), None),
        }
    };
    let port = match port {
        None | Some("") => default_port(scheme),
        Some(p) if p.chars().all(|c| c.is_ascii_digit()) => p.parse::<u16>().map_err(|_| Error::Unsupported)?,
        // 端口无效。
        Some(_) => return Err(Error::Unsupported),
    };
    Ok((host, port))
}

// ---- 代理 ----

fn env_proxies() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let set = |out: &mut Vec<(String, String)>, k: String, v: Option<String>| {
        out.retain(|(name, _)| *name != k);
        if let Some(v) = v {
            out.push((k, v));
        }
    };
    let env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k.len() > 5 && k.as_bytes()[k.len() - 6] == b'_' && k[k.len() - 5..].eq_ignore_ascii_case("proxy"))
        .collect();
    for (name, value) in &env {
        if !value.is_empty() {
            set(&mut out, name[..name.len() - 6].to_lowercase(), Some(value.clone()));
        }
    }
    if std::env::var_os("REQUEST_METHOD").is_some() {
        out.retain(|(k, _)| k != "http");
    }
    for (name, value) in &env {
        if name.ends_with("_proxy") {
            let key = name[..name.len() - 6].to_lowercase();
            set(&mut out, key, (!value.is_empty()).then(|| value.clone()));
        }
    }
    out
}

fn bypass(host: &str, no_proxy: Option<&str>) -> bool {
    let Some(no_proxy) = no_proxy else { return false };
    if no_proxy == "*" {
        return true;
    }
    let host = host.to_lowercase();
    let hostonly = match host.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
        _ => host.clone(),
    };
    for name in no_proxy.split(',') {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let name = name.trim_start_matches('.').to_lowercase();
        if hostonly == name || host == name {
            return true;
        }
        let dotted = format!(".{name}");
        if hostonly.ends_with(&dotted) || host.ends_with(&dotted) {
            return true;
        }
    }
    false
}

/// 要经由的代理 `host:port`；不支持时返回 Unsupported。
fn proxy_for(url: &Url) -> Result<Option<String>, Error> {
    let proxies = env_proxies();
    if proxies.is_empty() {
        if cfg!(target_os = "macos") && macos_system_proxy() {
            return Err(Error::Unsupported);
        }
        return Ok(None);
    }
    let Some((_, proxy)) = proxies.iter().find(|(k, _)| *k == url.scheme) else { return Ok(None) };
    let no = proxies.iter().find(|(k, _)| k == "no").map(|(_, v)| v.as_str());
    if bypass(&url.netloc, no) {
        return Ok(None);
    }
    // 只支持 `http://主机:端口[/]` 或 `主机:端口` 形式、不带凭据的 HTTP 代理。
    let authority = match split_type(proxy) {
        Some((scheme, rest)) if rest.starts_with('/') => {
            if scheme != "http" || !rest.starts_with("//") {
                return Err(Error::Unsupported);
            }
            let r = &rest[2..];
            let end = r.find('/').unwrap_or(r.len());
            &r[..end]
        }
        _ => proxy.as_str(),
    };
    if authority.is_empty() || authority.contains(['@', '%']) || !authority.is_ascii() {
        return Err(Error::Unsupported);
    }
    Ok(Some(authority.to_string()))
}

/// macOS 上 getproxies() 在环境变量没有代理时读系统代理设置。
fn macos_system_proxy() -> bool {
    let Ok(out) = std::process::Command::new(crate::net::scutil()).arg("--proxy").output() else { return true };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().any(|l| {
        let l = l.trim();
        ["HTTPEnable : 1", "HTTPSEnable : 1", "FTPEnable : 1", "GopherEnable : 1", "SOCKSEnable : 1", "ProxyAutoConfigEnable : 1"].contains(&l)
    })
}

// ---- 连接 ----

fn gai_message(code: i32) -> String {
    // 域名解析失败的说明固定用 glibc 的文字（静态 musl 版的说法不同），各种构建的输出因此一致。
    #[cfg(target_os = "linux")]
    {
        let text = match code {
            -1 => "Bad value for ai_flags",
            -2 => "Name or service not known",
            -3 => "Temporary failure in name resolution",
            -4 => "Non-recoverable failure in name resolution",
            -5 => "No address associated with hostname",
            -6 => "ai_family not supported",
            -7 => "ai_socktype not supported",
            -8 => "Servname not supported for ai_socktype",
            -9 => "Address family for hostname not supported",
            -10 => "Memory allocation failure",
            -11 => "System error",
            -12 => "Argument buffer overflow",
            _ => "Unknown error",
        };
        text.to_string()
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        std::ffi::CStr::from_ptr(libc::gai_strerror(code)).to_string_lossy().into_owned()
    }
}

/// socket.getaddrinfo(host, port, 0, SOCK_STREAM)
fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
    if !host.is_ascii() || host.contains('\0') {
        return Err(Error::Unsupported);
    }
    let c_host = std::ffi::CString::new(host).map_err(|_| Error::Unsupported)?;
    let c_port = std::ffi::CString::new(port.to_string()).unwrap();
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    let rc = unsafe { libc::getaddrinfo(c_host.as_ptr(), c_port.as_ptr(), &hints, &mut res) };
    if rc != 0 {
        if rc == libc::EAI_SYSTEM {
            return Err(Error::Unsupported);
        }
        let code = gai_code(rc);
        return Err(Error::Url(format!("[Errno {code}] {}", gai_message(code))));
    }
    let mut out = Vec::new();
    let mut cur = res;
    while !cur.is_null() {
        let ai = unsafe { &*cur };
        unsafe {
            match ai.ai_family {
                libc::AF_INET => {
                    let sin = &*(ai.ai_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    out.push(SocketAddr::from((ip, u16::from_be(sin.sin_port))));
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ai.ai_addr as *const libc::sockaddr_in6);
                    let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    out.push(SocketAddr::V6(std::net::SocketAddrV6::new(ip, u16::from_be(sin6.sin6_port), sin6.sin6_flowinfo, sin6.sin6_scope_id)));
                }
                _ => {}
            }
        }
        cur = ai.ai_next;
    }
    unsafe { libc::freeaddrinfo(res) };
    Ok(out)
}

/// musl 与 glibc 的 EAI_* 数值一致（-2 等）；macOS 为正数，原样使用。
fn gai_code(rc: i32) -> i32 {
    rc
}

fn timeout_of(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.max(0.001))
}

/// socket.create_connection：依次尝试各地址，报最后一个错误（包成 URLError）。
fn connect(host: &str, port: u16, timeout: f64) -> Result<TcpStream, Error> {
    let addrs = resolve(host, port)?;
    let mut last: Option<Error> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout_of(timeout)) {
            Ok(stream) => {
                stream.set_read_timeout(Some(timeout_of(timeout))).ok();
                stream.set_write_timeout(Some(timeout_of(timeout))).ok();
                stream.set_nodelay(true).ok();
                return Ok(stream);
            }
            Err(e) => {
                last = Some(match e.raw_os_error() {
                    Some(code) if code != libc::ETIMEDOUT => Error::Url(crate::util::os_error(&e, None)),
                    _ if matches!(e.kind(), std::io::ErrorKind::TimedOut) => Error::Url("timed out".into()),
                    _ => Error::Unsupported,
                });
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::Url("getaddrinfo returns an empty list".into())))
}

fn load_pem_certs(path: &std::path::Path, store: &mut rustls::RootCertStore) {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    if let Ok(iter) = CertificateDer::pem_file_iter(path) {
        for cert in iter.flatten() {
            let _ = store.add(cert);
        }
    }
}

/// OpenSSL 默认信任路径：SSL_CERT_FILE 或默认证书包，加上 SSL_CERT_DIR 或默认证书目录。
fn root_store() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    match std::env::var_os("SSL_CERT_FILE") {
        Some(file) => load_pem_certs(std::path::Path::new(&file), &mut store),
        None => {
            for file in ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/ca-bundle.pem", "/etc/ssl/cert.pem", "/usr/lib/ssl/cert.pem"] {
                if std::path::Path::new(file).is_file() {
                    load_pem_certs(std::path::Path::new(file), &mut store);
                    break;
                }
            }
        }
    }
    if let Some(dir) = std::env::var_os("SSL_CERT_DIR") {
        for dir in std::env::split_paths(&dir) {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    load_pem_certs(&entry.path(), &mut store);
                }
            }
        }
    }
    store
}

fn tls_wrap(stream: TcpStream, host: &str) -> Result<Box<dyn Stream>, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Unsupported)?
        .with_root_certificates(root_store())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| Error::Unsupported)?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|_| Error::Unsupported)?;
    let mut tls = rustls::StreamOwned::new(conn, stream);
    // 握手失败（证书、协议、超时）没有稳定的说明文字。
    while tls.conn.is_handshaking() {
        if let Err(e) = tls.conn.complete_io(&mut tls.sock) {
            return Err(match e.raw_os_error() {
                Some(code) if code != libc::ETIMEDOUT && code != libc::EAGAIN => Error::Url(crate::util::os_error(&e, None)),
                _ => Error::UrlOpaque,
            });
        }
    }
    Ok(Box::new(Tls(tls)))
}

/// 对端未发 close_notify 就断开时，当作普通 EOF。
struct Tls(rustls::StreamOwned<rustls::ClientConnection, TcpStream>);

impl Read for Tls {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(0),
            other => other,
        }
    }
}

impl Write for Tls {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn header_name(name: &str) -> String {
    // 请求头名统一成首字母大写的写法。
    let cap: String = name.chars().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect();
    let mut out = String::new();
    let mut prev_alpha = false;
    for c in cap.chars() {
        out.push(if prev_alpha { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() });
        prev_alpha = c.is_alphabetic();
    }
    out
}

fn read_line(reader: &mut BufReader<Box<dyn Stream>>) -> Result<Vec<u8>, Error> {
    let mut line = Vec::new();
    let mut limited = reader.take(65537);
    limited.read_until(b'\n', &mut line).map_err(read_error)?;
    if line.len() > 65536 {
        return Err(Error::Unsupported);
    }
    Ok(line)
}

/// 读状态行与响应头。
fn read_head(reader: &mut BufReader<Box<dyn Stream>>, method: &str) -> Result<(u16, String, Vec<(String, String)>, Framing), Error> {
    let (status, reason) = loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            return Err(Error::Os("RemoteDisconnected", "Remote end closed connection without response".into()));
        }
        let text = String::from_utf8(line).map_err(|_| Error::Unsupported)?;
        let mut parts = text.splitn(3, |c: char| c.is_ascii_whitespace() && c != '\u{b}' && c != '\u{c}');
        let version = parts.next().unwrap_or("");
        let code = parts.next().unwrap_or("");
        let reason = parts.next().unwrap_or("");
        if version != "HTTP/1.1" && version != "HTTP/1.0" {
            return Err(Error::Unsupported);
        }
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Unsupported);
        }
        let status: u16 = code.parse().unwrap();
        if status < 100 {
            return Err(Error::Unsupported);
        }
        if status != 100 {
            break (status, reason.trim().to_string());
        }
        loop {
            let skip = read_line(reader)?;
            if skip.is_empty() || skip == b"\r\n" || skip == b"\n" {
                break;
            }
        }
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() || line == b"\r\n" || line == b"\n" {
            break;
        }
        if headers.len() >= 100 {
            return Err(Error::Unsupported);
        }
        // http.client 按 ISO-8859-1 解码响应头。
        let text: String = line.iter().map(|&b| b as char).collect();
        let text = text.trim_end_matches(['\r', '\n']);
        if text.starts_with([' ', '\t']) {
            if let Some(last) = headers.last_mut() {
                last.1.push_str(text);
            }
            continue;
        }
        let Some((k, v)) = text.split_once(':') else { continue };
        headers.push((k.to_string(), v.trim_start_matches([' ', '\t']).to_string()));
    }
    let get = |name: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    let framing = if get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        Framing::Chunked { left: 0, done: false }
    } else if status == 204 || status == 304 || (100..200).contains(&status) || method == "HEAD" {
        Framing::Length(0)
    } else {
        match get("content-length").and_then(|v| v.trim().parse::<i64>().ok()) {
            Some(n) if n >= 0 => Framing::Length(n as u64),
            _ => Framing::Eof,
        }
    };
    Ok((status, reason, headers, framing))
}

/// 一次请求（不处理重定向与状态码）。
fn open_once(req: &Request, url: &Url) -> Result<Response, Error> {
    let proxy = if req.env_proxy { proxy_for(url)? } else { None };
    let mut stream: Box<dyn Stream> = match &proxy {
        Some(authority) => {
            let (phost, pport) = split_host_port(authority, "http")?;
            let tcp = connect(&phost, pport, req.timeout)?;
            if url.scheme == "https" {
                let mut tcp = tcp;
                let target = if url.host.contains(':') { format!("[{}]", url.host) } else { url.host.clone() };
                let connect_line = format!("CONNECT {target}:{} HTTP/1.1\r\nHost: {target}:{}\r\n\r\n", url.port, url.port);
                tcp.write_all(connect_line.as_bytes()).map_err(|e| Error::Url(crate::util::os_error(&e, None)))?;
                let mut reader: BufReader<Box<dyn Stream>> = BufReader::with_capacity(1, Box::new(tcp.try_clone().map_err(|_| Error::Unsupported)?));
                let (code, message, _, _) = read_head(&mut reader, "CONNECT").map_err(|e| match e {
                    Error::Os(_, text) => Error::Url(text),
                    other => other,
                })?;
                if code != 200 {
                    return Err(Error::Url(format!("Tunnel connection failed: {code} {message}")));
                }
                tls_wrap(tcp, &url.host)?
            } else {
                Box::new(tcp)
            }
        }
        None => {
            let tcp = connect(&url.host, url.port, req.timeout)?;
            if url.scheme == "https" { tls_wrap(tcp, &url.host)? } else { Box::new(tcp) }
        }
    };
    let selector = if proxy.is_some() && url.scheme == "http" { format!("http://{}{}", url.netloc, url.selector) } else { url.selector.clone() };
    let mut head = format!("{} {} HTTP/1.1\r\nAccept-Encoding: identity\r\n", req.method, selector);
    let mut names: Vec<(String, String)> = Vec::new();
    let mut put = |k: String, v: String| {
        if !names.iter().any(|(n, _)| n.eq_ignore_ascii_case(&k)) {
            names.push((k, v));
        }
    };
    let user: Vec<(String, String)> = req.headers.iter().map(|(k, v)| (header_name(k), v.clone())).collect();
    if let Some(data) = &req.data {
        if !user.iter().any(|(k, _)| k == "Content-Type") {
            put("Content-Type".into(), "application/x-www-form-urlencoded".into());
        }
        if !user.iter().any(|(k, _)| k == "Content-Length") {
            put("Content-Length".into(), data.len().to_string());
        }
    }
    put("Host".into(), url.netloc.clone());
    if !user.iter().any(|(k, _)| k == "User-Agent") {
        put("User-Agent".into(), "Python-urllib/3.12".into());
    }
    for (k, v) in user {
        put(k, v);
    }
    names.retain(|(k, _)| k != "Connection");
    names.push(("Connection".into(), "close".into()));
    for (k, v) in &names {
        if v.contains(['\r', '\n']) {
            return Err(Error::Unsupported);
        }
        head += &format!("{k}: {v}\r\n");
    }
    head += "\r\n";
    let mut payload = head.into_bytes();
    if let Some(data) = &req.data {
        payload.extend_from_slice(data);
    }
    // 发送阶段的错误归为 URLError。
    if let Err(e) = stream.write_all(&payload).and_then(|_| stream.flush()) {
        return Err(match e.raw_os_error() {
            Some(_) => Error::Url(crate::util::os_error(&e, None)),
            None if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => Error::Url("timed out".into()),
            None => Error::Unsupported,
        });
    }
    let mut reader = BufReader::new(stream);
    let (status, reason, headers, framing) = read_head(&mut reader, &req.method)?;
    Ok(Response { status, reason, url: req.url.split('#').next().unwrap_or("").to_string(), headers, reader, framing })
}

// ---- http.client ----

/// http.client.HTTPConnection 的目标：TCP 主机与端口，或 Unix socket（Host 头为 localhost）。
pub enum Target {
    Tcp(String, u16),
    Unix(String),
}

fn os_class(err: &std::io::Error) -> &'static str {
    match err.raw_os_error() {
        Some(libc::ENOENT) => "FileNotFoundError",
        Some(libc::EACCES) | Some(libc::EPERM) => "PermissionError",
        Some(libc::ENOTDIR) => "NotADirectoryError",
        Some(code) => errno_class(code),
        None if matches!(err.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => "TimeoutError",
        None => "OSError",
    }
}

/// 发一次请求并读取正文：返回状态码与正文；出错时返回错误的类型名
/// （状态行无效记作 BadStatusLine，分块正文出错记作 IncompleteRead）。
pub fn client_request(target: &Target, method: &str, path: &str, body: Option<&[u8]>, headers: &[(String, String)], timeout: f64, limit: usize) -> Result<(u16, Vec<u8>), &'static str> {
    let t = Some(timeout_of(timeout));
    let (stream, host): (Box<dyn Stream>, String) = match target {
        Target::Tcp(host, port) => {
            let addrs = resolve(host, *port).map_err(|_| "gaierror")?;
            let mut last = "OSError";
            let mut found = None;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, timeout_of(timeout)) {
                    Ok(s) => {
                        found = Some(s);
                        break;
                    }
                    Err(e) => last = os_class(&e),
                }
            }
            let stream = found.ok_or(last)?;
            stream.set_read_timeout(t).ok();
            stream.set_write_timeout(t).ok();
            let shown = if host.contains(':') { format!("[{host}]") } else { host.clone() };
            (Box::new(stream), if *port == 80 { shown } else { format!("{shown}:{port}") })
        }
        Target::Unix(path) => {
            let stream = std::os::unix::net::UnixStream::connect(path).map_err(|e| os_class(&e))?;
            stream.set_read_timeout(t).ok();
            stream.set_write_timeout(t).ok();
            (Box::new(stream), "localhost".to_string())
        }
    };
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\n");
    match body {
        Some(b) => head += &format!("Content-Length: {}\r\n", b.len()),
        None if matches!(method, "PATCH" | "POST" | "PUT") => head += "Content-Length: 0\r\n",
        None => {}
    }
    for (k, v) in headers {
        head += &format!("{k}: {v}\r\n");
    }
    head += "\r\n";
    let mut payload = head.into_bytes();
    if let Some(b) = body {
        payload.extend_from_slice(b);
    }
    let mut stream = stream;
    stream.write_all(&payload).map_err(|e| os_class(&e))?;
    let mut reader = BufReader::new(stream);
    let (status, reason, headers, framing) = read_head(&mut reader, method).map_err(|e| match e {
        Error::Os(name, _) => name,
        _ => "BadStatusLine",
    })?;
    let mut resp = Response { status, reason, url: String::new(), headers, reader, framing };
    let data = resp.read(limit).map_err(|e| match e {
        Error::Os(name, _) => name,
        _ => "IncompleteRead",
    })?;
    Ok((status, data))
}

/// urljoin 的常见情形；其余返回 None。
fn join(base: &str, target: &str) -> Option<String> {
    if split_type(target).is_some_and(|(_, rest)| rest.starts_with("//")) {
        return Some(target.to_string());
    }
    let (scheme, rest) = split_type(base)?;
    let rest = rest.strip_prefix("//")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    if let Some(t) = target.strip_prefix("//") {
        return Some(format!("{scheme}://{t}"));
    }
    if target.starts_with('/') && !target.contains("/.") {
        return Some(format!("{scheme}://{netloc}{target}"));
    }
    None
}

/// 发请求：返回 2xx 的响应，否则返回错误。
pub fn urlopen(req: &Request) -> Result<Response, Error> {
    let mut current = Request {
        method: req.method.clone(),
        url: req.url.clone(),
        headers: req.headers.clone(),
        data: req.data.clone(),
        timeout: req.timeout,
        env_proxy: req.env_proxy,
        follow_redirects: req.follow_redirects,
    };
    let mut visited: Vec<(String, usize)> = Vec::new();
    loop {
        let url = parse_url(&current.url)?;
        let mut resp = open_once(&current, &url)?;
        if (200..300).contains(&resp.status) {
            return Ok(resp);
        }
        let code = resp.status;
        let redirect = current.follow_redirects && matches!(code, 301 | 302 | 303 | 307 | 308);
        let location = resp.header("location").or_else(|| resp.header("uri")).map(str::to_string);
        let Some(location) = location.filter(|_| redirect) else { return Err(Error::Http(Box::new(resp))) };
        let method_ok = matches!(current.method.as_str(), "GET" | "HEAD") || (matches!(code, 301 | 302 | 303) && current.method == "POST");
        if !method_ok {
            return Err(Error::Http(Box::new(resp)));
        }
        // 非 http(s) 的跳转、需要转义或复杂相对路径的地址、循环上限：不支持。
        if !location.is_ascii() || location.contains([' ', '#']) {
            return Err(Error::Unsupported);
        }
        if let Some((scheme, _)) = split_type(&location) {
            if scheme != "http" && scheme != "https" {
                return Err(Error::Unsupported);
            }
        }
        let Some(mut next) = join(&current.url, &location) else { return Err(Error::Unsupported) };
        if let Some((s, rest)) = split_type(&next) {
            if let Some(r) = rest.strip_prefix("//") {
                if !r.contains(['/', '?']) {
                    next = format!("{s}://{r}/");
                }
            }
        }
        let seen = visited.iter().find(|(u, _)| *u == next).map(|(_, n)| *n).unwrap_or(0);
        if seen >= 4 || visited.len() >= 10 {
            return Err(Error::Unsupported);
        }
        // 跟随前读完并丢弃跳转响应的正文。
        resp.read_all()?;
        match visited.iter_mut().find(|(u, _)| *u == next) {
            Some(slot) => slot.1 += 1,
            None => visited.push((next.clone(), 1)),
        }
        let drop_body = !(code == 307 || code == 308);
        current.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length") && !k.eq_ignore_ascii_case("content-type"));
        // 换了协议、主机或端口就不再带认证信息：只留下与身份无关的请求头。
        if origin(&current.url) != origin(&next) {
            current.headers.retain(|(k, _)| ["accept", "accept-language", "user-agent"].iter().any(|n| k.eq_ignore_ascii_case(n)));
        }
        current.url = next;
        if drop_body {
            current.data = None;
            if current.method == "POST" {
                current.method = "GET".into();
            }
        }
    }
}

/// 地址里的协议、主机和端口部分；端口省略与写明默认端口视为相同。
fn origin(url: &str) -> (String, String) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let scheme = scheme.to_ascii_lowercase();
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    let port = if scheme == "https" { ":443" } else { ":80" };
    (scheme, host.strip_suffix(port).map(str::to_string).unwrap_or(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_compares_scheme_host_port() {
        assert_eq!(origin("https://A.example/x"), origin("https://a.example:443/y?z"));
        assert_ne!(origin("https://a.example/"), origin("http://a.example/"));
        assert_ne!(origin("https://a.example/"), origin("https://a.example:8443/"));
        assert_ne!(origin("https://a.example/"), origin("https://a.example.evil/"));
    }

    #[test]
    fn header_names_like_urllib() {
        assert_eq!(header_name("x-api-key"), "X-Api-Key");
        assert_eq!(header_name("User-Agent"), "User-Agent");
        assert_eq!(header_name("subscription-userinfo"), "Subscription-Userinfo");
    }

    #[test]
    fn no_proxy_rules() {
        assert!(bypass("api.example.com", Some(".example.com")));
        assert!(bypass("example.com:443", Some("example.com")));
        assert!(!bypass("example.org", Some("example.com")));
        assert!(bypass("x", Some("*")));
    }

    #[test]
    fn url_errors() {
        assert!(matches!(parse_url("ftp://x/"), Err(Error::Url(t)) if t == "unknown url type: ftp"));
        assert!(matches!(parse_url("noscheme"), Err(Error::Unsupported)));
        let u = parse_url("https://[::1]:8443/v1/models").ok().unwrap();
        assert_eq!((u.host.as_str(), u.port, u.selector.as_str()), ("::1", 8443, "/v1/models"));
        let u = parse_url("http://h").ok().unwrap();
        assert_eq!((u.port, u.selector.as_str()), (80, "/"));
    }
}
