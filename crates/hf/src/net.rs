//! ssh ProxyCommand 用到的连接与转发。
//!
//! - `hb proxy-connect <代理> <主机> <端口>`：经 HTTP CONNECT 或 SOCKS5 代理连接；
//! - `hb direct-connect <主机> <端口>`：绑定上联网卡直连，绕开系统 TUN 路由；
//! 连上后在 stdin/stdout 与套接字之间转发原始字节。
//!
//! 目标非空时（ssh 的 ProxyCommand），连上后限时等对端第一个字节：SSH 服务端会先发版本行。
//! 代理或 Clash/Mihomo 的 TUN 会先在本地完成握手、再替我们拨号，目标到不了时要等它自己放弃（可能超过两分钟），
//! 有了时限后约 15 秒就能报错。

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

pub struct ProxyUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

/// 解析 `scheme://host[:port]`（与 urlparse 的用法一致，忽略路径）。
pub fn parse_proxy(proxy: &str) -> io::Result<ProxyUrl> {
    let (scheme, rest) = proxy.split_once("://").ok_or_else(|| other(format!("代理地址无效：{proxy}")))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| other(format!("代理地址无效：{proxy}")))?;
        (host.to_string(), tail.strip_prefix(':').map(str::to_string))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p.to_string())),
            None => (authority.to_string(), None),
        }
    };
    let scheme = scheme.to_ascii_lowercase();
    let default = if scheme.starts_with("socks") { 1080 } else { 8080 };
    let port = match port.filter(|p| !p.is_empty()) {
        Some(p) => p.parse::<u16>().map_err(|_| other(format!("代理端口无效：{proxy}")))?,
        None => default,
    };
    Ok(ProxyUrl { scheme, host: host.to_ascii_lowercase(), port })
}

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn connect_host(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| other(format!("无法解析 {host}"))))
}

/// 经代理（或直接）连接目标。
pub fn connect(host: &str, port: u16, proxy: &str, timeout: Duration) -> io::Result<TcpStream> {
    if proxy.is_empty() {
        return connect_host(host, port, timeout);
    }
    let url = parse_proxy(proxy)?;
    let mut stream = connect_host(&url.host, url.port, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    if url.scheme.starts_with("socks") {
        socks_connect(&mut stream, host, port)?;
    } else {
        http_connect(&mut stream, host, port)?;
    }
    stream.set_read_timeout(None)?;
    Ok(stream)
}

fn read_exact(stream: &mut TcpStream, size: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; size];
    let mut filled = 0;
    while filled < size {
        let n = stream.read(&mut buf[filled..])?;
        if n == 0 {
            return Err(other("代理关闭了连接"));
        }
        filled += n;
    }
    Ok(buf)
}

fn socks_connect(stream: &mut TcpStream, host: &str, port: u16) -> io::Result<()> {
    stream.write_all(b"\x05\x01\x00")?;
    if read_exact(stream, 2)? != b"\x05\x00" {
        return Err(other("socks5 握手失败"));
    }
    let name = host.as_bytes();
    if name.len() > 255 {
        return Err(other("socks5 目标地址过长"));
    }
    let mut request = vec![5, 1, 0, 3, name.len() as u8];
    request.extend_from_slice(name);
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request)?;
    let head = read_exact(stream, 4)?;
    if head[0] != 5 || head[1] != 0 {
        return Err(other("socks5 连接被拒绝"));
    }
    let size = match head[3] {
        3 => read_exact(stream, 1)?[0] as usize,
        1 => 4,
        4 => 16,
        _ => return Err(other("socks5 返回了未知的地址类型")),
    };
    read_exact(stream, size + 2)?;
    Ok(())
}

/// 逐字节读响应头，代理响应之后同包到达的 SSH 横幅留在套接字里。
fn read_line(stream: &mut TcpStream, limit: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < limit {
        if stream.read(&mut byte)? == 0 {
            break;
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    Ok(line)
}

fn http_connect(stream: &mut TcpStream, host: &str, port: u16) -> io::Result<()> {
    let authority = if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    stream.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())?;
    let status = read_line(stream, 8192)?;
    let code = String::from_utf8_lossy(&status);
    if code.split_whitespace().nth(1) != Some("200") {
        return Err(other(format!("代理拒绝：{}", code.trim())));
    }
    let mut remaining: isize = 65536;
    while remaining > 0 {
        let header = read_line(stream, remaining as usize)?;
        if header == b"\r\n" {
            return Ok(());
        }
        if header.is_empty() {
            return Err(other("代理关闭了连接"));
        }
        remaining -= header.len() as isize;
    }
    Err(other("代理响应头过长"))
}

/// 在 stdin/stdout 与套接字之间转发；target 非空时，对端一字节未回就关闭或重置会给出说明并返回 1。
/// 连上后等对端第一个字节的默认时限（秒）。
const FIRST_BYTE_TIMEOUT: f64 = 15.0;

/// 第一个字节的时限：HB_FIRST_BYTE_TIMEOUT（秒，正的有限数）可调整，供测试使用。
fn first_byte_timeout() -> f64 {
    std::env::var("HB_FIRST_BYTE_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(FIRST_BYTE_TIMEOUT)
}

pub fn relay(stream: TcpStream, target: &str, via: &str) -> i32 {
    let started = Instant::now();
    // 目标为空（跳板上的 jump_relay）时不限时，也不补充诊断。
    let limit = (!target.is_empty()).then(first_byte_timeout);
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("hb proxy-connect: {err}");
            return 1;
        }
    };
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0u8; 65536];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = writer.shutdown(Shutdown::Write);
                    return;
                }
                Ok(n) => {
                    if writer.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut reader = stream;
    // 读超时是套接字选项，对克隆出的写端也生效；写端只写，不受影响。
    if let Some(limit) = limit {
        let _ = reader.set_read_timeout(Some(Duration::from_secs_f64(limit)));
    }
    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 65536];
    let mut received = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if !received && !target.is_empty() {
                    eprintln!(
                        "hb proxy-connect: 经{via}，连接 {target} 后 {:.1} 秒内没有收到任何数据就被关闭（出口无法到达目标或被拦截）",
                        started.elapsed().as_secs_f64()
                    );
                    return 1;
                }
                return 0;
            }
            Ok(n) => {
                if !received && limit.is_some() {
                    let _ = reader.set_read_timeout(None);
                }
                received = true;
                if stdout.write_all(&buf[..n]).and_then(|_| stdout.flush()).is_err() {
                    return 0;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) && !received && limit.is_some() => {
                eprintln!(
                    "hb proxy-connect: 经{via}，连接 {target} 后 {} 秒内没有收到任何数据（SSH 服务端连上后会先发版本行；可能是代理或 TUN 先接下了连接，出口却到不了目标）",
                    limit.unwrap_or_default()
                );
                return 1;
            }
            Err(_) => {
                if !received && !target.is_empty() {
                    eprintln!("hb proxy-connect: 经{via}，连接 {target} 后被重置");
                    return 1;
                }
                return 0;
            }
        }
    }
}

// ---- 绑定上联网卡 ----

pub fn uplink_supported() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    cfg!(target_os = "linux") && which("ip")
}

fn which(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| crate::util::is_executable(&d.join(name))))
        .unwrap_or(false)
}

fn ip_json(args: &[&str]) -> io::Result<serde_json::Value> {
    let output = Command::new("ip").arg("-j").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let output = output.map_err(|_| other("无法读取 Linux 路由或网卡"))?;
    if !output.status.success() {
        return Err(other("无法读取 Linux 路由或网卡"));
    }
    serde_json::from_slice(&output.stdout).map_err(|_| other("无法解析 Linux 路由或网卡"))
}

fn prefix_len(dst: &str) -> u32 {
    dst.split_once('/').and_then(|(_, p)| p.parse().ok()).unwrap_or(if dst.contains(':') { 128 } else { 32 })
}

fn linux_interface(address: IpAddr) -> io::Result<String> {
    let links: Vec<String> = ip_json(&["-d", "link", "show"])?
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| {
            l["link_type"] == "ether"
                && l["flags"].as_array().is_some_and(|f| f.iter().any(|x| x == "UP"))
                && !matches!(l["linkinfo"]["info_kind"].as_str(), Some("tun") | Some("wireguard"))
        })
        .filter_map(|l| l["ifname"].as_str().map(str::to_string))
        .collect();
    let (family, bits) = if address.is_ipv4() { ("-4", 32) } else { ("-6", 128) };
    let target = format!("{address}/{bits}");
    let routes = ip_json(&[family, "route", "show", "table", "main", "match", &target])?;
    routes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| {
            r["dev"].as_str().is_some_and(|d| links.iter().any(|l| l == d))
                && !r["flags"].as_array().is_some_and(|f| f.iter().any(|x| x == "linkdown"))
        })
        .min_by_key(|r| {
            let dst = r["dst"].as_str().unwrap_or("default");
            let prefix = if dst == "default" { 0 } else { -(prefix_len(dst) as i64) };
            (prefix, r["metric"].as_i64().unwrap_or(0))
        })
        .and_then(|r| r["dev"].as_str().map(str::to_string))
        .ok_or_else(|| other("没有可用于该目标的上联网卡"))
}

/// macOS 的 scutil。它在 /usr/sbin，launchd 启动的守护进程的 PATH 里没有这个目录，找不到时用绝对路径。
pub fn scutil() -> std::path::PathBuf {
    crate::hc::which("scutil").unwrap_or_else(|| "/usr/sbin/scutil".into())
}

fn darwin_interface(v6: bool) -> io::Result<String> {
    let mut child = Command::new(scutil())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| other("没有可用于该目标的 macOS 上联网卡"))?;
    let query = format!("show State:/Network/Global/IPv{}\n", if v6 { 6 } else { 4 });
    let _ = child.stdin.take().map(|mut s| s.write_all(query.as_bytes()));
    let output = child.wait_with_output().map_err(|e| other(e.to_string()))?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("PrimaryInterface"))
        .filter_map(|rest| rest.trim_start().strip_prefix(':'))
        .map(|name| name.trim().to_string())
        .find(|name| {
            ["en", "bridge", "bond", "vlan"].iter().any(|p| {
                name.strip_prefix(p).is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
            })
        })
        .ok_or_else(|| other("没有可用于该目标的 macOS 上联网卡"))
}

fn bind(socket: &Socket, address: IpAddr) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let interface = if address.is_loopback() { "lo".to_string() } else { linux_interface(address)? };
        return socket.bind_device(Some(interface.as_bytes()));
    }
    #[cfg(target_os = "macos")]
    {
        let interface = if address.is_loopback() { "lo0".to_string() } else { darwin_interface(address.is_ipv6())? };
        let name = std::ffi::CString::new(interface).map_err(|e| other(e.to_string()))?;
        let index = std::num::NonZeroU32::new(unsafe { libc::if_nametoindex(name.as_ptr()) })
            .ok_or_else(|| other("找不到上联网卡"))?;
        return if address.is_ipv4() { socket.bind_device_by_index_v4(Some(index)) } else { socket.bind_device_by_index_v6(Some(index)) };
    }
    #[allow(unreachable_code)]
    {
        let _ = (socket, address, linux_interface, darwin_interface);
        Err(other("本机缺少绑定上联网卡所需的系统支持"))
    }
}

/// 直连套接字只使用选中的上联网卡。
pub fn uplink_connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    if !uplink_supported() {
        return Err(other("本机缺少绑定上联网卡所需的系统支持"));
    }
    let deadline = Instant::now() + timeout;
    let mut error: Option<io::Error> = None;
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().map_err(|e| other(format!("本机直连 {host}:{port} 失败，{e}")))?.collect();
    for addr in addrs {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        let attempt = (|| {
            bind(&socket, addr.ip())?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "本机直连超时"));
            }
            socket.connect_timeout(&addr.into(), remaining)
        })();
        match attempt {
            Ok(()) => return Ok(socket.into()),
            Err(err) => {
                error = Some(err);
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    Err(other(format!(
        "本机直连 {host}:{port} 失败，{}",
        error.map(|e| crate::util::os_error(&e, None)).unwrap_or_else(|| "没有可用的目标地址".into())
    )))
}

/// `hb proxy-connect`、`hb direct-connect` 的入口（参数个数已由调用方检查）。
pub fn proxy_main(proxy: &str, host: &str, port: &str, bind_uplink: bool) -> i32 {
    let Ok(port) = port.parse::<u16>() else {
        eprintln!("hb proxy-connect: 端口无效：{port}");
        return 1;
    };
    let result = if bind_uplink {
        uplink_connect(host, port, Duration::from_secs(10))
    } else {
        connect(host, port, proxy, Duration::from_secs(15))
    };
    match result {
        Ok(stream) => {
            let via = if bind_uplink { "本机网卡".to_string() } else { format!("代理 {proxy}") };
            relay(stream, &format!("{host}:{port}"), &via)
        }
        Err(err) => {
            eprintln!("hb proxy-connect: {}", crate::util::os_error(&err, None));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_urls() {
        let u = parse_proxy("http://127.0.0.1:7890").unwrap();
        assert_eq!((u.scheme.as_str(), u.host.as_str(), u.port), ("http", "127.0.0.1", 7890));
        let u = parse_proxy("socks5h://localhost").unwrap();
        assert_eq!((u.scheme.as_str(), u.host.as_str(), u.port), ("socks5h", "localhost", 1080));
        let u = parse_proxy("http://[::1]:8080/").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 8080));
        assert_eq!(parse_proxy("http://h").unwrap().port, 8080);
        assert!(parse_proxy("nonsense").is_err());
    }
}
