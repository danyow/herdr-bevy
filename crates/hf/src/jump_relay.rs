//! `hb jump-relay`：跳板账户的 SSH 固定命令，只拨管理员登记的目标。
//! 请求来自 SSH_ORIGINAL_COMMAND：`capabilities <目标>` 或 `connect <目标> <出站> <主机> <端口>`。

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use crate::args::{Arg, Parser};
use crate::net;

pub const PROTOCOL_VERSION: u64 = 1;
pub const ERROR_PREFIX: &str = "hb jump-relay: ";
const DEFAULT_CONFIG: &str = "/etc/hf/jump-relay.toml";
/// 跳板到目标的出站方式。
const JUMP_EGRESS: [&str; 4] = ["system", "direct", "clash", "tailscale"];

fn parser() -> Parser {
    Parser {
        prog: "hb jump-relay",
        description: "",
        args: vec![
            Arg::option(&["--config"], "config", "跳板授权配置文件，默认 /etc/hf/jump-relay.toml"),
            Arg::flag(&["--check"], "check", "检查跳板授权配置"),
        ],
    }
}

fn valid_host(host: &str) -> bool {
    let simple = !host.is_empty()
        && host.len() <= 253
        && host.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && host.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    simple || (!host.contains('%') && host.parse::<IpAddr>().is_ok())
}

/// 本机 HTTP / SOCKS5 代理地址。
pub fn loopback_proxy(address: &str) -> bool {
    let Some((scheme, rest)) = address.split_once("://") else { return false };
    if !matches!(scheme, "http" | "socks5" | "socks5h") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let Ok(url) = net::parse_proxy(address) else { return false };
    if authority.rsplit_once(':').is_some_and(|(_, p)| p == "0") {
        return false;
    }
    url.host == "localhost" || url.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 目标和出站方式都保持配置文件里的顺序。
type Modes = Vec<(String, (String, u16))>;

struct RelayConfig {
    targets: Vec<(String, Modes)>,
    clash_proxy: String,
    tailscale_proxy: String,
}

impl RelayConfig {
    fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| crate::util::os_error(&e, Some(path)))?;
        let raw: toml::Table = text.parse().map_err(|e: toml::de::Error| e.message().to_string())?;
        if raw.keys().any(|k| !matches!(k.as_str(), "targets" | "clash_proxy" | "tailscale_proxy")) {
            return Err("跳板配置包含未知字段".into());
        }
        let mut proxies = std::collections::HashMap::new();
        for key in ["clash_proxy", "tailscale_proxy"] {
            let value = match raw.get(key) {
                None => String::new(),
                Some(toml::Value::String(s)) => s.clone(),
                Some(_) => return Err(format!("{key} 应为回环代理地址")),
            };
            if !value.is_empty() && !loopback_proxy(&value) {
                return Err(format!("{key} 应为回环代理地址"));
            }
            if key == "tailscale_proxy" && !value.is_empty() && !(value.starts_with("socks5://") || value.starts_with("socks5h://")) {
                return Err("tailscale_proxy 应为 SOCKS5 地址".into());
            }
            proxies.insert(key, value);
        }
        let targets = match raw.get("targets") {
            Some(toml::Value::Table(t)) if !t.is_empty() => t,
            _ => return Err("请登记跳板允许访问的 targets".into()),
        };
        let mut allowed = Vec::new();
        for (name, modes) in targets {
            let modes = match modes {
                toml::Value::Table(m) if valid_host(name) && !m.is_empty() && m.keys().all(|k| JUMP_EGRESS.contains(&k.as_str())) => m,
                _ => return Err(format!("targets.{name} 格式错误")),
            };
            let mut entry = Vec::new();
            for (mode, address) in modes {
                let table = match address {
                    toml::Value::Table(t) if t.len() == 2 && t.contains_key("host") && t.contains_key("port") => t,
                    _ => return Err(format!("targets.{name}.{mode} 需要有效的 host 和 port")),
                };
                let host = match &table["host"] {
                    toml::Value::String(h) if valid_host(h) => h.clone(),
                    _ => return Err(format!("targets.{name}.{mode} 需要有效的 host 和 port")),
                };
                let port = match &table["port"] {
                    toml::Value::Integer(p) if (1..=65535).contains(p) => *p as u16,
                    _ => return Err(format!("targets.{name}.{mode}.port 应为有效的 TCP 端口")),
                };
                entry.push((mode.clone(), (host, port)));
            }
            allowed.push((name.clone(), entry));
        }
        Ok(RelayConfig {
            targets: allowed,
            clash_proxy: proxies.remove("clash_proxy").unwrap_or_default(),
            tailscale_proxy: proxies.remove("tailscale_proxy").unwrap_or_default(),
        })
    }

    fn proxy(&self, mode: &str) -> &str {
        match mode {
            "clash" => &self.clash_proxy,
            "tailscale" => &self.tailscale_proxy,
            _ => "",
        }
    }

    fn problem(&self, mode: &str) -> String {
        if mode == "direct" && !net::uplink_supported() {
            return "跳板无法绑定上联网卡".into();
        }
        let proxy = self.proxy(mode);
        if mode == "clash" && proxy.is_empty() {
            return "跳板未配置本机 Clash 监听".into();
        }
        if !proxy.is_empty() {
            let reachable = net::parse_proxy(proxy).ok().is_some_and(|url| {
                use std::net::ToSocketAddrs;
                (url.host.as_str(), url.port)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next())
                    .is_some_and(|addr| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok())
            });
            if !reachable {
                return "跳板无法连接本机代理监听".into();
            }
        }
        String::new()
    }
}

fn run(path: &Path, check: bool) -> Result<i32, String> {
    let config = RelayConfig::load(path)?;
    if check {
        println!("跳板配置通过，已登记 {} 个目标", config.targets.len());
        return Ok(0);
    }
    let original = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    let request: Vec<&str> = original.split_whitespace().collect();
    if !matches!(request.len(), 2 | 5) || !matches!(request[0], "capabilities" | "connect") {
        return Err("仅接受指定目标的能力查询和转发请求".into());
    }
    let (action, target, arguments) = (request[0], request[1], &request[2..]);
    let modes = config.targets.iter().find(|(name, _)| name == target).map(|(_, m)| m).ok_or("目标未在跳板登记")?;
    if action == "capabilities" && arguments.is_empty() {
        let status: serde_json::Map<String, serde_json::Value> = modes
            .iter()
            .map(|(mode, (host, port))| {
                (mode.clone(), serde_json::json!({"host": host, "port": port, "error": config.problem(mode)}))
            })
            .collect();
        println!("{}", crate::pyjson::dumps(&serde_json::json!({"version": PROTOCOL_VERSION, "modes": status})));
        return Ok(0);
    }
    if action != "connect" || arguments.len() != 3 {
        return Err("转发请求需要出站方式、目标地址和端口".into());
    }
    let (mode, expected_host, expected_port) = (arguments[0], arguments[1], arguments[2]);
    let (host, port) = modes.iter().find(|(m, _)| m == mode).map(|(_, a)| a).ok_or("跳板未授权该目标的出站方式")?;
    if (expected_host, expected_port) != (host.as_str(), port.to_string().as_str()) {
        return Err("跳板与舰队登记的目标地址不一致".into());
    }
    let proxy = config.proxy(mode);
    if mode == "clash" && proxy.is_empty() {
        return Err("跳板未配置本机 Clash 监听".into());
    }
    let stream = if mode == "direct" {
        net::uplink_connect(host, *port, Duration::from_secs(8))
    } else {
        net::connect(host, *port, proxy, Duration::from_secs(8))
    }
    .map_err(|e| crate::util::os_error(&e, None))?;
    Ok(net::relay(stream, "", ""))
}

pub fn main(args: &[OsString]) -> i32 {
    let matches = match parser().parse(args) {
        Ok(m) => m,
        Err(crate::args::Exit::Code(code)) => return code,
    };
    let path = matches.value("config").unwrap_or(DEFAULT_CONFIG).to_string();
    match run(Path::new(&path), matches.flag("check")) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{ERROR_PREFIX}第二跳出站失败，{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_and_hosts() {
        assert!(loopback_proxy("http://127.0.0.1:7890"));
        assert!(loopback_proxy("socks5h://localhost:1080"));
        assert!(loopback_proxy("http://[::1]:8080"));
        assert!(!loopback_proxy("http://10.0.0.1:7890"));
        assert!(!loopback_proxy("https://127.0.0.1:7890"));
        assert!(!loopback_proxy("http://u@127.0.0.1:7890"));
        assert!(!loopback_proxy("http://127.0.0.1:0"));
        assert!(valid_host("mac-arm"));
        assert!(valid_host("192.0.2.10"));
        assert!(valid_host("::1"));
        assert!(!valid_host("-bad"));
        assert!(!valid_host("fe80::1%eth0"));
    }
}
