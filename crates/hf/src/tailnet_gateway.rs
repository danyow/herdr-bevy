//! 局域网 Tailnet 网关：手机与舰队机器同在一个局域网时，经这台机器直达 Tailnet。
//!
//! 网关在机器的局域网地址上跑一个 Shadowsocks 服务端，出站只允许 Tailnet 地址。这里包括：
//! 解析登记（gateways）、读取当前地址与容器绑定（status）、地址变化时重建容器并更新登记（deploy、refresh）。
//! 重新发布设了 tailnet_via 的手机订阅由 clash_compose 合成带网关节点的配置（失败时记下这台设备的说明）。
//! 重建后要改写的 fleet.toml 登记超出 tomlkit.rs 的改写范围时，在重建之前报错（守护进程记日志）。

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{self, Fleet, Node, truthy};
use crate::pyos::py_str;
use crate::{config_cmd, hc, pyip, secret};

pub const CONTAINER: &str = "hf-tailnet-gw";
const DIR: &str = "\"$HOME/.local/share/hf/tailnet-gw\"";
pub const DEFAULT_PORT: i64 = 24450;
pub(crate) const CIPHER: &str = "chacha20-ietf-poly1305";
// 与订阅出口使用同一个固定摘要的 ssserver-rust 镜像。
const IMAGE: &str = "ghcr.io/shadowsocks/ssserver-rust@sha256:22240c07d8ce3a36421ede770bd775dcc5fc56d5d829943196957b05452dc36f";
const TAILNET_V4: &str = "100.64.0.0/10";
const TAILNET_V6: &str = "fd7a:115c:a1e0::/48";

pub fn secret_name(node: &str) -> String {
    format!("tailnet-gateway.{node}")
}

#[derive(Clone, Debug)]
pub struct Gateway {
    pub node: String,
    pub address: String,
    pub port: i64,
}

/// tailnet_gateway.parse
pub fn parse(node: &str, raw: &Value) -> Result<Gateway, String> {
    let Some(map) = raw.as_object().filter(|m| m.keys().all(|k| k == "address" || k == "port")) else {
        return Err(format!("nodes.{node}.tailnet_gateway 只接受 address 与 port"));
    };
    let address = map.get("address").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    if !lan_address_ok(&address) {
        return Err(format!("nodes.{node}.tailnet_gateway.address 应为局域网 IPv4 地址"));
    }
    let port = match map.get("port") {
        None => DEFAULT_PORT,
        Some(Value::Number(n)) if n.is_i64() && (1024..=65535).contains(&n.as_i64().unwrap_or(0)) => n.as_i64().unwrap_or(0),
        Some(_) => return Err(format!("nodes.{node}.tailnet_gateway.port 应为 1024–65535")),
    };
    Ok(Gateway { node: node.to_string(), address, port })
}

/// 已部署（登记了地址）的网关，按登记名排序。
pub fn gateways(fleet: &Fleet) -> Result<Vec<Gateway>, String> {
    let mut hosts: Vec<&Node> = fleet.hosts().collect();
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    let mut found = Vec::new();
    for node in hosts {
        if let Some(raw) = node.raw.get("tailnet_gateway") {
            found.push(parse(&node.name, raw)?);
        }
    }
    Ok(found)
}

/// IPv4Address.is_private（按特殊用途地址表与其中的例外）。
fn v4_private(addr: u32) -> bool {
    const PRIVATE: [(u32, u32); 14] = [
        (0x00000000, 8),
        (0x0a000000, 8),
        (0x7f000000, 8),
        (0xa9fe0000, 16),
        (0xac100000, 12),
        (0xc0000000, 24),
        (0xc00000aa, 31),
        (0xc0000200, 24),
        (0xc0a80000, 16),
        (0xc6120000, 15),
        (0xc6336400, 24),
        (0xcb007100, 24),
        (0xf0000000, 4),
        (0xffffffff, 32),
    ];
    let inside = |net: u32, prefix: u32| addr & (u32::MAX << (32 - prefix)) == net;
    PRIVATE.iter().any(|(n, p)| inside(*n, *p)) && addr != 0xc0000009 && addr != 0xc000000a
}

/// 局域网 IPv4：私有地址，且不是 Tailnet（100.64.0.0/10）或 Mihomo 的假地址段（198.18.0.0/15）。
pub fn lan_address_ok(value: &str) -> bool {
    let Some(addr) = pyip::parse_v4(value) else { return false };
    let inside = |net: u32, prefix: u32| addr & (u32::MAX << (32 - prefix)) == net;
    v4_private(addr) && !inside(0x64400000, 10) && !inside(0xc6120000, 15)
}

/// 默认路由所在网卡上的第一个 IPv4 地址；只看 main 表，避开 Mihomo 等 TUN 的策略路由。
const LAN_SCRIPT: &str = "dev=$(ip -4 route show table main default 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == \"dev\") {print $(i + 1); exit}}')\n\
[ -n \"$dev\" ] || { echo \"没有默认路由\" >&2; exit 3; }\n\
ip -4 -o addr show dev \"$dev\" scope global | awk '{split($4, a, \"/\"); print a[1]; exit}'\n";

/// 给 shell 参数加引号。
fn quote(text: &str) -> String {
    crate::work::shell_quote(text)
}

/// 幂等部署：每次按标准输入里的密码重建容器，只监听局域网地址（tailnet_gateway.deploy_script）。
///
/// 容器用 host 网络：机器上开着 Clash 等 TUN（auto-route）时，bridge 网络里的容器回给其他网段手机的包
/// 会被 TUN 的策略路由接走，连接建不起来；本机进程发出的回包按主路由表从网卡出去。
/// host 网络下 Docker 不接受 --dns，MagicDNS 由 ssserver 自己的 dns 配置解析。
fn deploy_script(address: &str, port: i64) -> String {
    // ss.json 用默认分隔符的 JSON 写法；端口检测用 hb internal port-check。
    let config = format!(
        "{{\"server\": \"{address}\", \"server_port\": {port}, \"method\": \"{CIPHER}\", \"password\": \"%s\", \"mode\": \"tcp_and_udp\", \"dns\": \"100.100.100.100\"}}\\n"
    );
    format!(
        "set -eu\n{find}{port_fn}\
command -v docker >/dev/null || {{ echo \"目标设备没有 Docker\" >&2; exit 3; }}\n\
umask 077\n\
mkdir -p {DIR}; cd {DIR}\n\
read -r pw || true\n\
printf {} \"$pw\" > ss.json\n\
cat > outbound.acl <<'ACL'\n\
[outbound_block_all]\n\
\n\
[outbound_allow_list]\n\
{TAILNET_V4}\n\
{TAILNET_V6}\n\
ACL\n\
docker rm -f {CONTAINER} >/dev/null 2>&1 || true\n\
docker run -d --name {CONTAINER} --restart unless-stopped --read-only --cap-drop ALL \\\n  \
--security-opt no-new-privileges:true --pids-limit 32 --memory 64m --user \"$(id -u):$(id -g)\" \\\n  \
--network host \\\n  \
-v \"$PWD/ss.json:/vpn/ss.json:ro\" -v \"$PWD/outbound.acl:/vpn/outbound.acl:ro\" \\\n  \
--entrypoint ssserver {IMAGE} --log-without-time -c /vpn/ss.json --acl /vpn/outbound.acl >/dev/null\n\
sleep 2\n\
[ \"$(docker inspect -f '{{{{.State.Running}}}}' {CONTAINER})\" = true ] || {{ echo \"容器没有保持运行\" >&2; exit 6; }}\n\
rc=0; hf_port_open {} {port} 5 || rc=$?\n\
[ $rc -ne {missing} ] || exit {missing}\n\
[ $rc -eq 0 ] || {{ echo \"{address}:{port} 在本机连不上\" >&2; exit 7; }}\n\
echo ok\n",
        quote(&config),
        quote(address),
        find = crate::provision::FIND,
        port_fn = crate::internal::port_open_fn(),
        missing = crate::internal::MISSING_CODE,
    )
}

/// 容器实际监听的地址：host 网络下读 ss.json；早期用 bridge 网络的容器读不出，视为需要重建（迁移到 host 网络）。
const BOUND: &str = "sed -n 's/.*\"server\": *\"\\([^\"]*\\)\".*\"server_port\": *\\([0-9]*\\).*/\\1:\\2/p' \"$HOME/.local/share/hf/tailnet-gw/ss.json\"";

/// 一次调用读出当前局域网地址和容器实际监听的地址，没有变化时不访问网络。
fn status_script() -> String {
    LAN_SCRIPT.replace("exit 3; }", "exit 0; }")
        + &format!(
            "mode=$(docker inspect -f '{{{{.State.Running}}}} {{{{.HostConfig.NetworkMode}}}}' {CONTAINER} 2>/dev/null || true)\n\
bound=; [ \"$mode\" = \"true host\" ] && bound=$({BOUND} 2>/dev/null || true)\n\
echo \"bound=$bound\"\n"
        )
}

/// 远程（或本机）执行的结果：(退出码, 标准输出, 标准错误)；超时或命令不存在时为 None。
fn remote(fleet: &Fleet, node: &Node, script: &str, input: Option<&str>, timeout: u64) -> Result<Option<(i32, String, String)>, String> {
    let argv = crate::devcall::node_argv(fleet, node, &["sh".to_string(), "-c".to_string(), script.to_string()])?;
    Ok(hc::run(&argv, Duration::from_secs(timeout), input).map(|o| {
        (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    }))
}

fn detect_address(fleet: &Fleet, node: &Node) -> Result<String, String> {
    let address = match remote(fleet, node, LAN_SCRIPT, None, 30)? {
        Some((0, out, _)) => crate::devcall::strip(&out).to_string(),
        _ => String::new(),
    };
    if !lan_address_ok(&address) {
        let shown = if address.is_empty() { "空" } else { &address };
        return Err(format!("{} 没有可用的局域网 IPv4 地址（读到 {shown}）", node.display_name()));
    }
    Ok(address)
}

/// 32 字节随机数的 URL 安全 base64（无填充）。
pub fn token_urlsafe32() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 32];
    crate::util::fill_random(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 探测局域网地址、生成或沿用机密、部署容器，全部通过后登记到舰队配置。
pub fn deploy(fleet: &Fleet, node: &Node, port: i64, log: &mut dyn FnMut(String)) -> Result<Gateway, String> {
    let address = detect_address(fleet, node)?;
    log(format!("▶ 局域网地址 {address}，端口 {port}"));
    let mut data = secret::load_secrets()?;
    let name = secret_name(&node.name);
    let mut password = data.get(&name).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    if password.is_empty() {
        password = token_urlsafe32();
        data.insert(name, json!(password));
        secret::save_secrets(&data)?;
        log("▶ 已生成网关密码并存入舰队机密".into());
    }
    log("▶ 部署网关容器".into());
    let script = deploy_script(&address, port);
    let mut result = remote(fleet, node, &script, Some(&format!("{password}\n")), 240)?;
    // 设备上没有可用的 hb（也没有 nc）检测端口时，从发布仓库安装 hb 后重新部署一次。
    if let Some((code, _, err)) = &result {
        if crate::internal::missing(*code, err) {
            crate::internal::ensure_hf(&node.name, |s| match remote(fleet, node, s, None, 600) {
                Ok(Some((0, out, _))) => Ok(out),
                Ok(Some((c, out, err))) => {
                    let text = crate::devcall::tail(format!("{out}{err}").trim(), 160);
                    Err(if text.is_empty() { format!("退出码 {c}") } else { text })
                }
                Ok(None) => Err("连接超时".into()),
                Err(e) => Err(e),
            })?;
            result = remote(fleet, node, &script, Some(&format!("{password}\n")), 240)?;
        }
    }
    match &result {
        Some((0, _, _)) => {}
        _ => {
            let stderr = result.as_ref().map(|r| r.2.clone()).unwrap_or_default();
            let lines: Vec<&str> = crate::roles::splitlines(&stderr).into_iter().filter(|l| !crate::devcall::strip(l).is_empty()).collect();
            let last = lines.last().map(|l| l.chars().take(160).collect::<String>()).unwrap_or_else(|| "连接超时".into());
            return Err(format!("部署失败：{last}"));
        }
    }
    let wanted = json!({"address": address, "port": port});
    if node.raw.get("tailnet_gateway") != Some(&wanted) {
        let value = crate::pyjson::dumps(&wanted);
        config_cmd::set_value(&format!("nodes.{}.tailnet_gateway", node.name), Some(&value))?;
        log(format!("▶ 已登记 nodes.{}.tailnet_gateway", node.name));
    }
    log(format!("✔ {} 的局域网网关已就绪；用 hb clash publish <手机> 重新发布设备订阅", node.display_name()));
    Ok(Gateway { node: node.name.clone(), address, port })
}

/// 网关的当前状态。
pub struct Status {
    pub gateway: Gateway,
    pub current: String,
    pub bound: String,
    pub error: String,
}

impl Status {
    /// 地址变了，或容器没有绑定在当前地址上。读不到当前地址时不动（可能只是暂时断网）。
    pub fn changed(&self) -> bool {
        if !self.error.is_empty() || self.current.is_empty() {
            return false;
        }
        self.current != self.gateway.address || self.bound != format!("{}:{}", self.current, self.gateway.port)
    }
}

impl Status {
    /// Status.line：给人看的一行状态。
    pub fn line(&self, fleet: &Fleet) -> String {
        let label = fleet.host(&self.gateway.node).map(|h| h.display_name().to_string()).unwrap_or_else(|| self.gateway.node.clone());
        if !self.error.is_empty() {
            return format!("{label}：读取失败（{}）", self.error);
        }
        let state = if self.changed() { "需要更新" } else { "正常" };
        format!(
            "{label}：{state} · 登记 {}:{} · 当前 {} · 容器 {}",
            self.gateway.address,
            self.gateway.port,
            if self.current.is_empty() { "未知" } else { &self.current },
            if self.bound.is_empty() { "未运行" } else { &self.bound }
        )
    }
}

fn failed(gateway: &Gateway, error: String) -> Status {
    Status { gateway: gateway.clone(), current: String::new(), bound: String::new(), error }
}

pub fn parse_status(gateway: &Gateway, output: &str) -> Status {
    let (mut current, mut bound) = (String::new(), String::new());
    for line in crate::roles::splitlines(output) {
        let line = crate::devcall::strip(line);
        if let Some(rest) = line.strip_prefix("bound=") {
            bound = rest.to_string();
        } else if !line.is_empty() && current.is_empty() {
            current = line.to_string();
        }
    }
    if !current.is_empty() && !lan_address_ok(&current) {
        return failed(gateway, format!("读到的地址 {current} 不是局域网 IPv4"));
    }
    Status { gateway: gateway.clone(), current, bound, error: String::new() }
}

pub fn status(fleet: &Fleet, gateway: &Gateway) -> Result<Status, String> {
    let Some(node) = fleet.host(&gateway.node) else { return Ok(failed(gateway, "舰队中没有这台机器".into())) };
    Ok(match remote(fleet, node, &status_script(), None, 30)? {
        None => failed(gateway, "连接失败".into()),
        Some((0, out, _)) => parse_status(gateway, &out),
        Some((_, _, err)) => {
            let text: Vec<char> = crate::devcall::strip(&err).chars().collect();
            let tail: String = text[text.len().saturating_sub(80)..].iter().collect();
            failed(gateway, if tail.is_empty() { "执行失败".into() } else { tail })
        }
    })
}

/// 重新发布所有设了 tailnet_via 的设备订阅；订阅地址不变，手机刷新即可拿到新网关地址。
/// 每台设备的失败记一行说明后继续；配置读不出或 [clash] 无效时返回 Err。
fn republish_devices(log: &mut dyn FnMut(String)) -> Result<(), String> {
    let fleet = config::load_fleet()?;
    let names = crate::clash_compose::tailnet_via_devices(&fleet).map_err(crate::clash_ops::Fail::text)?;
    for name in names {
        match crate::clash_compose::republish(&fleet, &name)? {
            Ok(()) => log(format!("✔ 已重新发布 {name} 的设备订阅")),
            Err(e) => log(format!("✘ 重新发布 {name} 失败：{}", e.text())),
        }
    }
    Ok(())
}

/// 重建有变化的网关并更新登记，发布配置后重新发布手机订阅；返回是否有改动。
pub fn refresh(fleet: &Fleet, items: &[Status], log: &mut dyn FnMut(String)) -> Result<bool, String> {
    let changed: Vec<&Status> = items.iter().filter(|s| s.changed()).collect();
    for item in &changed {
        log(format!("▶ {}：{} → {}", item.gateway.node, item.gateway.address, item.current));
        let node = fleet.host(&item.gateway.node).ok_or_else(|| format!("'{}'", item.gateway.node))?;
        deploy(fleet, node, item.gateway.port, log)?;
    }
    if changed.is_empty() {
        return Ok(false);
    }
    let what: Vec<String> = changed.iter().map(|i| format!("{} {}", i.gateway.node, i.current)).collect();
    config_cmd::publish(&format!("局域网网关地址变化：{}", what.join("、")));
    republish_devices(log)?;
    Ok(true)
}

/// 登记能否写回 fleet.toml（试做一遍，不写文件）。
fn registration_exact(node: &str, address: &str, port: i64) -> bool {
    let value = crate::pyjson::dumps(&json!({"address": address, "port": port}));
    config_cmd::set_value_exact(&format!("nodes.{node}.tailnet_gateway"), Some(&value))
}

/// 重建之前核对：有变化的网关的登记都能由 tomlkit.rs 改写；否则返回说明（不做任何改动）。
fn check_registrations(items: &[Status]) -> Result<(), String> {
    for s in items.iter().filter(|s| s.changed()) {
        if !registration_exact(&s.gateway.node, &s.current, s.gateway.port) {
            return Err(format!(
                "fleet.toml 中 nodes.{}.tailnet_gateway 的登记写法超出本程序的改写范围，未重建网关",
                s.gateway.node
            ));
        }
    }
    Ok(())
}

/// 守护进程定时调用：只检查本机的网关，有变化时重建并重新发布。
/// 返回 Err 时守护进程记一条错误。
pub fn tick() -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let mine: Vec<Gateway> = gateways(&fleet)?.into_iter().filter(|g| g.node == me).collect();
    if mine.is_empty() {
        return Ok(String::new());
    }
    let items = mine.iter().map(|g| status(&fleet, g)).collect::<Result<Vec<_>, _>>()?;
    // 重建后要改写 fleet.toml 的登记：tomlkit.rs 改写不了时，在任何改动之前报错（守护进程记“局域网网关检查失败”）。
    check_registrations(&items)?;
    let mut notes: Vec<String> = Vec::new();
    if refresh(&fleet, &items, &mut |line| notes.push(line))? {
        return Ok(notes.join("；"));
    }
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_uses_host_network() {
        // host 网络：回包按主路由表从网卡出去，不被本机 Clash TUN 接走。
        let script = deploy_script("192.168.70.100", 24450);
        assert!(script.contains("--network host"));
        assert!(!script.contains("--dns") && !script.contains(":8388/tcp"));
        assert!(script.contains("\"server\": \"192.168.70.100\", \"server_port\": 24450"));
        assert!(script.contains("\"dns\": \"100.100.100.100\""));
        assert!(!script.contains("python3"));
        assert!(status_script().contains("[ \"$mode\" = \"true host\" ]"));
    }

    #[test]
    fn lan_addresses() {
        assert!(lan_address_ok("192.168.1.5"));
        assert!(lan_address_ok("10.0.0.2"));
        assert!(!lan_address_ok("100.64.1.2"));
        assert!(!lan_address_ok("198.18.0.1"));
        assert!(!lan_address_ok("8.8.8.8"));
        assert!(!lan_address_ok("192.168.01.5"));
        assert!(!lan_address_ok(""));
    }
}

// ---- hb clash gateways ----

/// `hb clash gateways [--refresh]`。--refresh 时登记的改写超出 tomlkit.rs 范围，在任何输出与改动之前报错。
pub fn gateways_main(args: &[std::ffi::OsString], _all: &[std::ffi::OsString]) -> i32 {
    use crate::args::{Arg, Exit, Parser};
    let parser = Parser {
        prog: "hb clash gateways",
        description: "",
        args: vec![Arg::flag(&["--refresh"], "refresh", "重建地址有变化的网关并重新发布手机设备订阅")],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    config::hold_warnings();
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let run = || -> Result<Option<i32>, String> {
        let items = gateways(&fleet)?.iter().map(|g| status(&fleet, g)).collect::<Result<Vec<_>, _>>()?;
        if m.flag("refresh") {
            check_registrations(&items)?;
        }
        config::release_warnings(true);
        if items.is_empty() {
            println!("还没有局域网网关：hb role change <设备> --add tailnet-gateway --apply --confirm");
            return Ok(Some(0));
        }
        for item in &items {
            println!("{}", item.line(&fleet));
        }
        if m.flag("refresh") {
            if !refresh(&fleet, &items, &mut |line| println!("{line}"))? {
                println!("没有需要更新的网关");
            }
        } else if items.iter().any(Status::changed) {
            println!("加 --refresh 重建并重新发布手机设备订阅");
        }
        Ok(Some(0))
    };
    match run() {
        Ok(Some(code)) => code,
        Ok(None) => 0,
        Err(e) => {
            config::release_warnings(true);
            eprintln!("hb: {e}");
            1
        }
    }
}
