//! 远程桌面：经舰队线路转发到本机回环，必要时先解锁目标机的物理桌面，再交给 RDP 客户端：
//! Linux 用 Remmina，macOS 用 FreeRDP。
//!
//! 证书核对：不引入 TLS 库，只发出 TLS 1.2 的 ClientHello，从明文的 Certificate 消息里取出
//! 第一张证书（DER），随即断开；目标机只支持 TLS 1.3 时取不到证书，报错退出。

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::config::Fleet;
use crate::routes::{self, Route, State};
use crate::services::{LOOPBACK, Service};
use crate::ssh_access::Policy;
use crate::{hc, paths, roles, util, work};

const UNLOCK_WAIT: i64 = 120;
const SECTION_MARK: &str = "hf-rdp-section ";
const SCOPE_COMMANDS: [(&str, &str); 2] =
    [("user", "grdctl status --show-credentials"), ("system", "sudo -n grdctl --system status --show-credentials")];
pub const SCOPE_HINTS: [(&str, &str); 3] = [
    ("user", "grdctl status --show-credentials"),
    ("system", "sudo grdctl --system status --show-credentials"),
    (REMOTR, "Remotr 设置 › 网络与安全"),
];
/// macOS 目标机上的 RDP 服务端。
const REMOTR: &str = "remotr";
const STORE_TIMEOUT: u64 = 30;

pub fn scope_hint(scope: &str) -> &'static str {
    SCOPE_HINTS.iter().find(|(k, _)| *k == scope).map(|(_, v)| *v).unwrap_or("")
}

pub struct Credential {
    pub user: String,
    pub password: String,
}

pub struct Prepared {
    pub fingerprints: BTreeSet<String>,
    pub credential: Option<Credential>,
    pub scope: String,
    pub display_note: &'static str,
    /// 目标机不登记指纹时，以转发端口上出示的证书为准：转发经过核对过主机密钥的 SSH，
    /// 另一头是目标机自己的地址，不会被中途替换。
    pub tunnel_certificate: bool,
    /// 转发在目标机上连接的地址。
    pub target: String,
}

/// 目标机上的准备脚本：按需解锁当前用户的物理桌面，并输出 GNOME 远程桌面的证书指纹。
fn prepare_script(port: i64, unlock: bool) -> String {
    let mut steps = format!(
        "set -eu\nexport XDG_RUNTIME_DIR=\"/run/user/$(id -u)\"\nexport DBUS_SESSION_BUS_ADDRESS=\"unix:path=$XDG_RUNTIME_DIR/bus\"\n\
if [ -z \"$(ss -lntH '( sport = :{port} )')\" ]; then\n    echo \"目标机的远程桌面没有监听端口 {port}\" >&2; exit 4\nfi\n"
    );
    if unlock {
        steps += &format!(
            r#"me=$(id -un)
session=$(loginctl show-seat seat0 -p ActiveSession --value 2>/dev/null || true)
if [ -z "$session" ] || [ "$(loginctl show-session "$session" -p Name --value)" != "$me" ]; then
    echo "目标机没有属于 $me 的活动物理桌面" >&2; exit 3
fi
# 连接准备期间暂时避免空闲锁屏，到时自动恢复。
systemd-run --user --collect --quiet --unit="hf-rdp-prep-$$" -- gnome-session-inhibit --app-id=hf-rdp \
    --reason=远程桌面连接准备 --inhibit=idle sleep {UNLOCK_WAIT} >/dev/null 2>&1 || true
# 无屏时解锁回执依赖显示输出，Mutter 又要先收到解锁请求才允许创建输出。
locked=$(loginctl show-session "$session" -p LockedHint --value)
case "$locked" in
    yes)
        loginctl unlock-session "$session"
        # 只回锁由本次请求解锁的桌面，准备成功后撤销。
        trap 'loginctl lock-session "$session" || echo "恢复锁屏失败" >&2' 0
        trap 'exit 1' HUP INT TERM
        ;;
    no) ;;
    *) echo "无法确认桌面锁屏状态" >&2; exit 5 ;;
esac
# 仅新版目标机在 Wayland 会话内按需补屏，旧版和其他桌面沿用原流程。
display=legacy
if [ "$(loginctl show-session "$session" -p Type --value)" = wayland ]; then
    h="$HOME/.local/bin/hb"
    [ -x "$h" ] || h=$(command -v hb || true)
    if [ -n "$h" ] && "$h" internal --has rdp-display >/dev/null 2>&1; then
        display=$("$h" internal rdp-display {port})
        echo "hb-rdp-display $display"
    fi
fi
i=0
while [ "$(loginctl show-session "$session" -p LockedHint --value)" != no ]; do
    if [ "$i" -ge 40 ]; then
        case "$display" in
            unknown) echo "等待目标机桌面解锁超时，未能读取 GNOME 显示状态" >&2 ;;
            created|reused) echo "临时虚拟屏已就绪，但等待目标机桌面解锁超时" >&2 ;;
            *) echo "等待目标机桌面解锁超时" >&2 ;;
        esac
        exit 5
    fi
    sleep 0.5; i=$((i + 1))
done
trap - 0 HUP INT TERM
"#
        );
    }
    for (scope, command) in SCOPE_COMMANDS {
        steps += &format!("echo '{SECTION_MARK}{scope}'\n{command} 2>/dev/null || true\n");
    }
    steps
}

/// macOS 目标机的准备脚本：只读 Remotr 的认证方式和它在该端口上监听的 IPv4 地址，不读取密码。
fn prepare_script_macos(port: i64) -> String {
    format!(
        r#"echo "auth $(defaults read com.remotr.app RemoteAuthenticationMode 2>/dev/null || true)"
netstat -an -p tcp | awk '$6 == "LISTEN" && $4 ~ /^[0-9.]+[.]{port}$/ {{ sub(/[.][0-9]+$/, "", $4); print "listen " $4 }}'
"#
    )
}

/// 选出转发终点。Remotr 不开账号认证时拒绝来自回环的连接，但接受本机连自己的局域网地址，
/// 所以免费版把终点设为它监听的私有地址，连接仍先经过 SSH 认证。
fn parse_macos(output: &str) -> Result<Prepared, String> {
    let mode = output.lines().find_map(|l| l.strip_prefix("auth ")).unwrap_or("").trim();
    if mode.is_empty() {
        return Err("无法确认 Remotr 的认证方式，请在目标 Mac 上打开 Remotr 检查“网络与安全”".into());
    }
    let open = mode == "disabled";
    let listen: Vec<std::net::Ipv4Addr> = output.lines().filter_map(|l| l.strip_prefix("listen ")?.trim().parse().ok()).collect();
    let target = listen
        .iter()
        .find(|ip| !open && ip.is_loopback())
        .or_else(|| listen.iter().find(|ip| ip.is_private()))
        .ok_or("Remotr 没有在可用的地址上监听，请检查它是否在运行，并在“网络与安全 › 监听地址”中勾选局域网地址")?;
    Ok(Prepared {
        fingerprints: BTreeSet::new(),
        // 服务端不校验账号，填占位值只为避免客户端弹出密码框。
        credential: open.then(|| Credential { user: REMOTR.into(), password: REMOTR.into() }),
        scope: REMOTR.into(),
        display_note: "",
        tunnel_certificate: true,
        target: target.to_string(),
    })
}

/// 目标是 macOS 上的远程桌面：转发终点要在每次连接前查询。
pub fn on_macos(fleet: &Fleet, svc: &Service) -> bool {
    svc.kind == "rdp" && fleet.host(&svc.node).is_some_and(|n| n.platform == "darwin")
}

/// 按行切分，不保留换行符。
fn splitlines(text: &str) -> Vec<&str> {
    roles::splitlines(text)
}

/// 经指定线路（未指定时用节点当前选路）准备目标机，返回读到的证书指纹与凭据。
pub fn prepare(fleet: &Fleet, svc: &Service, route: Option<&Route>, policy: Option<&Policy>) -> Result<Prepared, String> {
    let node = fleet.host(&svc.node).ok_or_else(|| format!("舰队中没有机器 {}", svc.node))?;
    let macos = node.platform == "darwin";
    if macos && svc.unlock {
        return Err(format!("{} 是 macOS，不支持 unlock，请从服务配置中去掉", node.display_name()));
    }
    let script = if macos { prepare_script_macos(svc.port) } else { prepare_script(svc.port, svc.unlock) };
    let line = ["sh", "-c", script.as_str()].iter().map(|t| work::shell_quote(t)).collect::<Vec<_>>().join(" ");
    let state = State::load();
    let argv = match route {
        None => routes::remote_argv(fleet, &svc.node, &line, &state, policy, &mut BTreeSet::new(), &BTreeSet::new())?,
        Some(route) => routes::route_argv(fleet, node, route, &line, &state, policy, &mut BTreeSet::new(), &BTreeSet::new())?,
    };
    let action = if svc.unlock { "解锁" } else { "连接" };
    let Some(result) = hc::run(&argv, Duration::from_secs(60), None) else {
        return Err(format!("{action} {} 的桌面超时", node.display_name()));
    };
    let code = roles::exit_code(&result.status);
    if code != 0 {
        // 只取标准错误：标准输出可能带有凭据。
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        let detail = splitlines(stderr.trim()).last().map(|s| s.to_string()).unwrap_or_else(|| format!("退出码 {code}"));
        return Err(format!("{action} {} 的桌面失败：{detail}", node.display_name()));
    }
    let output = String::from_utf8_lossy(&result.stdout);
    if macos { parse_macos(&output) } else { Ok(parse_status(&output, svc.port, svc.unlock)) }
}

/// 把准备脚本的输出拆成各服务 RDP 段的字段（按出现顺序）。
fn sections(output: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut current: Option<usize> = None;
    let mut block = String::new();
    for line in splitlines(output) {
        if let Some(rest) = line.strip_prefix(SECTION_MARK) {
            let name = rest.trim().to_string();
            current = Some(match sections.iter().position(|(n, _)| *n == name) {
                Some(i) => i,
                None => {
                    sections.push((name, Vec::new()));
                    sections.len() - 1
                }
            });
            block.clear();
            continue;
        }
        let Some(index) = current else { continue };
        if line.trim().is_empty() {
            continue;
        }
        if !line.chars().next().is_some_and(char::is_whitespace) {
            block = line.trim().trim_end_matches(':').to_string();
            continue;
        }
        if block != "RDP" {
            continue;
        }
        let stripped = line.trim();
        if let Some((name, value)) = stripped.split_once(':') {
            let value = if name == "Password" {
                let after = line.split_once(':').map(|(_, v)| v).unwrap_or("");
                after.strip_prefix(' ').unwrap_or(after).to_string()
            } else {
                value.trim().to_string()
            };
            let fields = &mut sections[index].1;
            match fields.iter_mut().find(|(k, _)| k == name) {
                Some(entry) => entry.1 = value,
                None => fields.push((name.to_string(), value)),
            }
        }
    }
    sections
}

fn field<'a>(fields: &'a [(String, String)], key: &str) -> &'a str {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("")
}

fn normal(fingerprint: &str) -> String {
    fingerprint.trim().replace(':', "").to_lowercase()
}

/// 从 grdctl 状态中取出全部证书指纹，并挑出端口对应服务的凭据。
fn parse_status(output: &str, port: i64, unlock: bool) -> Prepared {
    let sections = sections(output);
    let fingerprints = sections.iter().map(|(_, f)| field(f, "TLS fingerprint")).filter(|f| !f.is_empty()).map(normal).collect();
    let matched = sections.iter().find(|(_, f)| field(f, "Port") == port.to_string()).map(|(s, _)| s.clone());
    let scope = matched.unwrap_or_else(|| if unlock { "user".into() } else { "system".into() });
    let empty = Vec::new();
    let fields = sections.iter().find(|(s, _)| *s == scope).map(|(_, f)| f).unwrap_or(&empty);
    let (user, password) = (field(fields, "Username"), field(fields, "Password"));
    let hidden = ["", "(hidden)", "(empty)", "(null)"];
    let credential =
        (!hidden.contains(&user) && !hidden.contains(&password)).then(|| Credential { user: user.to_string(), password: password.to_string() });
    // 只识别准备阶段的固定标记，不能把 grdctl 的任意输出带进消息。
    let display_note = match output.lines().next() {
        Some("hb-rdp-display created") if unlock => "；已自动创建临时虚拟屏",
        Some("hb-rdp-display reused") if unlock => "；已复用临时虚拟屏",
        _ => "",
    };
    Prepared { fingerprints, credential, scope, display_note, tunnel_certificate: false, target: LOOPBACK.into() }
}

// ---- 证书 ----

fn tls_error(text: &str) -> String {
    format!("ssl.SSLError: {text}")
}

/// 只含 TLS 1.2 的 ClientHello（不带 SNI）。
fn client_hello() -> Vec<u8> {
    let mut random = [0u8; 32];
    crate::util::fill_random(&mut random);
    let suites: [u16; 14] = [0xc02f, 0xc030, 0xc02b, 0xc02c, 0xcca8, 0xcca9, 0x009e, 0x009f, 0xc013, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035];
    let mut ext = Vec::new();
    let mut push_ext = |kind: u16, data: &[u8]| {
        ext.extend(kind.to_be_bytes());
        ext.extend((data.len() as u16).to_be_bytes());
        ext.extend(data);
    };
    push_ext(0x000a, &[0x00, 0x06, 0x00, 0x1d, 0x00, 0x17, 0x00, 0x18]);
    push_ext(0x000b, &[0x01, 0x00]);
    let algs: [u16; 10] = [0x0804, 0x0805, 0x0806, 0x0401, 0x0501, 0x0601, 0x0403, 0x0503, 0x0603, 0x0201];
    let mut sig = ((algs.len() * 2) as u16).to_be_bytes().to_vec();
    for a in algs {
        sig.extend(a.to_be_bytes());
    }
    push_ext(0x000d, &sig);
    push_ext(0xff01, &[0x00]);
    push_ext(0x0017, &[]);
    let mut body = vec![0x03, 0x03];
    body.extend(random);
    body.push(0);
    body.extend(((suites.len() * 2) as u16).to_be_bytes());
    for s in suites {
        body.extend(s.to_be_bytes());
    }
    body.extend([0x01, 0x00]);
    body.extend((ext.len() as u16).to_be_bytes());
    body.extend(ext);
    let mut handshake = vec![0x01];
    handshake.extend(&(body.len() as u32).to_be_bytes()[1..]);
    handshake.extend(body);
    let mut record = vec![0x16, 0x03, 0x01];
    record.extend((handshake.len() as u16).to_be_bytes());
    record.extend(handshake);
    record
}

/// 从握手消息流中取出服务器的第一张证书；数据还不够时返回 None。
fn certificate_from(handshake: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut pos = 0;
    while handshake.len() >= pos + 4 {
        let kind = handshake[pos];
        let len = u32::from_be_bytes([0, handshake[pos + 1], handshake[pos + 2], handshake[pos + 3]]) as usize;
        if handshake.len() < pos + 4 + len {
            return Ok(None);
        }
        let body = &handshake[pos + 4..pos + 4 + len];
        match kind {
            2 => {}
            11 => {
                if body.len() < 3 {
                    return Err(tls_error("证书消息无效"));
                }
                let total = u32::from_be_bytes([0, body[0], body[1], body[2]]) as usize;
                if total == 0 {
                    return Ok(Some(Vec::new()));
                }
                if body.len() < 6 {
                    return Err(tls_error("证书消息无效"));
                }
                let first = u32::from_be_bytes([0, body[3], body[4], body[5]]) as usize;
                return body.get(6..6 + first).map(|d| Some(d.to_vec())).ok_or_else(|| tls_error("证书消息无效"));
            }
            _ => return Err(tls_error("服务器没有发送证书")),
        }
        pos += 4 + len;
    }
    Ok(None)
}

/// 经本机转发完成 RDP 协商并开始 TLS 握手，返回服务器证书（DER）。
fn server_certificate(port: i64) -> Result<Vec<u8>, String> {
    let timeout = Duration::from_secs(15);
    let addr = SocketAddr::from(([127, 0, 0, 1], port as u16));
    let mut sock = TcpStream::connect_timeout(&addr, timeout).map_err(|e| util::os_error(&e, None))?;
    let _ = sock.set_read_timeout(Some(timeout));
    let _ = sock.set_write_timeout(Some(timeout));
    // X.224 连接请求，声明支持 TLS 与 NLA（PROTOCOL_SSL | PROTOCOL_HYBRID）。
    let request = [0x03, 0x00, 0x00, 0x13, 0x0e, 0xe0, 0, 0, 0, 0, 0, 0x01, 0, 0x08, 0, 0x03, 0, 0, 0];
    sock.write_all(&request).map_err(|e| util::os_error(&e, None))?;
    let mut reply = [0u8; 64];
    let n = sock.read(&mut reply).map_err(|e| util::os_error(&e, None))?;
    if n < 19 || reply[11] != 0x02 {
        return Err("远程桌面没有接受 TLS 协商".into());
    }
    sock.write_all(&client_hello()).map_err(|e| util::os_error(&e, None))?;
    let mut buffer: Vec<u8> = Vec::new();
    let mut handshake: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        while buffer.len() >= 5 {
            let len = u16::from_be_bytes([buffer[3], buffer[4]]) as usize;
            if buffer.len() < 5 + len {
                break;
            }
            let record: Vec<u8> = buffer.drain(..5 + len).collect();
            match record[0] {
                22 => handshake.extend(&record[5..]),
                21 => return Err(tls_error("服务器拒绝了握手")),
                _ => return Err(tls_error("握手消息无效")),
            }
            if let Some(der) = certificate_from(&handshake)? {
                return Ok(der);
            }
        }
        let n = sock.read(&mut chunk).map_err(|e| util::os_error(&e, None))?;
        if n == 0 {
            return Err(tls_error("连接在握手期间关闭"));
        }
        buffer.extend(&chunk[..n]);
    }
}

pub fn certificate_path(port: i64) -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".config"));
    base.join("freerdp").join("server").join(format!("127.0.0.1.{port}_{port}.pem"))
}

/// ssl.DER_cert_to_PEM_cert
fn pem(der: &[u8]) -> String {
    let text = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = text.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect()
}

/// 只读取一次证书。macOS 通过 SSH 隧道取得证书，GNOME 沿用预先取得的指纹。
pub fn pin(port: i64, prepared: &mut Prepared) -> Result<(), String> {
    if !prepared.tunnel_certificate && (prepared.fingerprints.is_empty() || uses_freerdp()) {
        // FreeRDP 在连接时自行核对目标机提供的指纹。
        return Ok(());
    }
    let der = server_certificate(port)?;
    if der.is_empty() {
        return Err("远程桌面没有提供证书".into());
    }
    if prepared.tunnel_certificate {
        prepared.fingerprints.insert(fingerprint(&der));
    } else if !prepared.fingerprints.contains(&fingerprint(&der)) {
        return Err("转发端口上的远程桌面证书与目标机登记的不一致，已停止连接".into());
    }
    if !uses_freerdp() {
        let path = certificate_path(port);
        util::atomic_write(&path, pem(&der).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
    }
    Ok(())
}

// ---- Remmina ----

fn profile_dir() -> PathBuf {
    let base =
        std::env::var("XDG_DATA_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".local").join("share"));
    base.join("remmina")
}

pub fn profile_path(svc: &Service) -> PathBuf {
    profile_dir().join(format!("hf-{}-{}.remmina", svc.node, svc.name))
}

/// 本机 Remmina 是否装了 secret 插件（/usr/lib*/*/remmina/plugins 或 /usr/lib*/remmina/plugins）。
fn secret_plugin() -> bool {
    let Ok(entries) = std::fs::read_dir("/usr") else { return false };
    let rel = "remmina/plugins/remmina-plugin-secret.so";
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("lib") {
            continue;
        }
        let base = entry.path();
        if base.join(rel).exists() {
            return true;
        }
        if let Ok(subs) = std::fs::read_dir(&base) {
            for sub in subs.flatten() {
                if !sub.file_name().to_string_lossy().starts_with('.') && sub.path().join(rel).exists() {
                    return true;
                }
            }
        }
    }
    false
}

/// Remmina secret 插件的条目属性（libsecret 的 org.remmina.Password 模式；secret-tool 按属性显式带上 xdg:schema）。
fn secret_attrs(path: &str) -> Vec<String> {
    ["xdg:schema", "org.remmina.Password", "filename", path, "key", "password"].iter().map(|s| s.to_string()).collect()
}

/// 把 Remmina 连接文件的密码写入 GNOME 钥匙环，成功返回 None，否则返回原因（密码经标准输入传给 secret-tool）。
pub fn store_password(path: &std::path::Path, password: &str) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return Some("本机不是 Linux".into());
    }
    if !secret_plugin() {
        return Some("本机 Remmina 没有 secret 插件（sudo apt install remmina-plugin-secret）".into());
    }
    let Some(tool) = hc::which("secret-tool") else {
        return Some("本机没有 secret-tool（sudo apt install libsecret-tools）".into());
    };
    let tool = tool.to_string_lossy().into_owned();
    let path = path.to_string_lossy().into_owned();
    let timeout = Duration::from_secs(STORE_TIMEOUT);
    // 钥匙环里已是这个密码时不重写；写入后再读回核对。
    let lookup = || -> Option<Option<String>> {
        let argv: Vec<String> = [vec![tool.clone(), "lookup".into()], secret_attrs(&path)].concat();
        hc::run(&argv, timeout, None).map(|o| o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned()))
    };
    let failed = || Some("写入钥匙环失败，钥匙环可能未解锁".to_string());
    match lookup() {
        None => return Some("写入钥匙环超时".into()),
        Some(Some(current)) if current == password => return None,
        Some(_) => {}
    }
    let argv: Vec<String> = [vec![tool.clone(), "store".into(), format!("--label=Remmina: {path} - password")], secret_attrs(&path)].concat();
    match hc::run(&argv, timeout, Some(password)) {
        None => return Some("写入钥匙环超时".into()),
        Some(o) if !o.status.success() => return failed(),
        Some(_) => {}
    }
    match lookup() {
        None => Some("写入钥匙环超时".into()),
        Some(Some(current)) if current == password => None,
        Some(_) => failed(),
    }
}

/// 生成或更新 Remmina 连接文件；已有文件只改服务器和名称，保留其余字段。
pub fn write_profile(svc: &Service, port: i64, title: &str, user: &str, credential_user: Option<&str>) -> Result<PathBuf, String> {
    let path = profile_path(svc);
    let server = format!("127.0.0.1:{port}");
    let mut managed: Vec<(&str, String)> = vec![("name", title.to_string()), ("server", server.clone())];
    if let Some(u) = credential_user {
        managed.push(("username", u.to_string()));
        managed.push(("password", ".".into()));
    }
    let mut lines: Vec<String> = match std::fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| format!("'utf-8' codec can't decode {}", path.display()))?;
            splitlines(&text).into_iter().map(str::to_string).collect()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![
            "[remmina]".into(),
            format!("name={title}"),
            "protocol=RDP".into(),
            format!("server={server}"),
            format!("username={user}"),
            "cert_ignore=0".into(),
            "ssh_tunnel_enabled=0".into(),
            "viewmode=1".into(),
            "window_maximize=1".into(),
            "timeout=90000".into(),
        ],
        Err(e) => return Err(util::os_error(&e, Some(&path))),
    };
    let mut seen: Vec<&str> = Vec::new();
    for text in lines.iter_mut() {
        if let Some((name, _)) = text.split_once('=') {
            if let Some((key, value)) = managed.iter().find(|(k, _)| *k == name) {
                *text = format!("{key}={value}");
                seen.push(key);
            }
        }
    }
    for (name, value) in &managed {
        if !seen.contains(name) {
            lines.push(format!("{name}={value}"));
        }
    }
    util::atomic_write(&path, (lines.join("\n") + "\n").as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
    Ok(path)
}

// ---- FreeRDP（macOS）----

/// macOS 上的 FreeRDP 客户端，按优先级。xfreerdp 在 macOS 上要 X11，不用。
const FREERDP_CLIENTS: [&str; 3] = ["sdl3-freerdp", "sdl-freerdp3", "sdl-freerdp"];
/// 启动后观察多久：这段时间内就退出的客户端视为启动失败。
const FREERDP_SETTLE: Duration = Duration::from_millis(1500);

/// 本机用哪个 RDP 客户端：macOS 用 FreeRDP，其余用 Remmina。
pub fn uses_freerdp() -> bool {
    cfg!(target_os = "macos")
}

/// 给用户看的客户端名称。
pub fn client_name() -> &'static str {
    if uses_freerdp() { "FreeRDP" } else { "Remmina" }
}

/// 本机的 FreeRDP 图形客户端（PATH 与 Homebrew、MacPorts 的目录）。
pub fn freerdp_client() -> Option<PathBuf> {
    FREERDP_CLIENTS.iter().find_map(|name| hc::find_tool(name))
}

pub const FREERDP_INSTALL_HINT: &str = "本机没有 FreeRDP 客户端（MacPorts：sudo port install FreeRDP；Homebrew：brew install freerdp）";

/// 交给 FreeRDP 的参数。证书指纹来自目标机登记的 SHA-256，由 FreeRDP 自己核对，不符就拒绝连接。
/// 凭据不在这里：它们只经标准输入传给客户端（见 [`freerdp_input`]），不进命令行。
pub fn freerdp_args(port: i64, title: &str, user: &str, fingerprints: &BTreeSet<String>) -> Vec<String> {
    let mut args = vec![format!("/v:127.0.0.1:{port}"), format!("/t:{title}"), format!("/u:{user}"), "+clipboard".into(), "+dynamic-resolution".into()];
    if !fingerprints.is_empty() {
        // deny：指纹不在名单里就直接退出。不带它时 FreeRDP 会停下来等人确认，可能被点掉而绕过核对。
        let list: Vec<String> = fingerprints.iter().map(|f| format!("fingerprint:sha256:{f}")).collect();
        args.push(format!("/cert:deny,{}", list.join(",")));
    }
    args
}

/// `/args-from:stdin` 的输入：一行一个参数。值里有换行会破坏分行，直接拒绝。
pub fn freerdp_input(args: &[String], password: Option<&str>) -> Result<String, String> {
    let mut lines: Vec<String> = args.to_vec();
    if let Some(password) = password {
        lines.push(format!("/p:{password}"));
    }
    if lines.iter().any(|l| l.contains(['\n', '\r'])) {
        return Err("RDP 参数或密码里含有换行，无法交给 FreeRDP".into());
    }
    Ok(lines.join("\n") + "\n")
}

/// 后台启动 FreeRDP，参数和凭据经标准输入传入；启动后短暂观察，立即失败时报告退出码。
pub fn launch_freerdp(client: &std::path::Path, input: &str) -> Result<(), String> {
    let mut command = Command::new(client);
    command.arg("/args-from:stdin").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| util::os_error(&e, Some(client)))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).map_err(|e| util::os_error(&e, None))?;
    }
    let deadline = std::time::Instant::now() + FREERDP_SETTLE;
    while std::time::Instant::now() < deadline {
        if let Some(status) = child.try_wait().map_err(|e| util::os_error(&e, None))? {
            // 退出码 0 也算：客户端没有留下窗口。
            return Err(format!("FreeRDP 启动后立即退出（{}），多半是证书指纹、凭据或目标机远程桌面有问题", roles::exit_code(&status)));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// 后台启动 Remmina；已在运行时由现有实例打开这条连接。
pub fn launch(path: &std::path::Path) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("远程桌面目前只支持在 Linux 上用 Remmina 连接".into());
    }
    let binary = hc::which("remmina").ok_or("本机没有安装 Remmina（sudo apt install remmina remmina-plugin-rdp）")?;
    let mut command = Command::new(binary);
    command.args(["-c".as_ref(), path.as_os_str()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map_err(|e| util::os_error(&e, None))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlock_request_precedes_display_and_only_rolls_back_its_own_unlock() {
        // 子进程仅使用测试函数。模拟无屏时必须先请求解锁，再补屏才会收到解锁回执。
        let stubs = r#"
id() { echo demo; }
ss() { echo LISTEN; }
systemd-run() { :; }
sleep() { :; }
grdctl() { :; }
sudo() { :; }
loginctl() {
    case "$*" in
        *ActiveSession*) echo 42 ;;
        *Name*) echo demo ;;
        *Type*) echo wayland ;;
        *LockedHint*) if [ "$initial" = no ] || { [ "$mode" = ok ] && [ "${display:-}" = created ]; }; then echo no; else echo yes; fi ;;
        unlock-session*) echo unlock >&2; requested=yes ;;
        lock-session*) echo lock >&2 ;;
    esac
}
hb() {
    if [ "$2" = --has ]; then return 0; fi
    echo display >&2
    [ "$initial" = no ] || [ "$requested" = yes ] || return 2
    [ "$mode" != fail ] || return 1
    echo created
}
requested=no
"#;
        for (unlock, initial, mode, code, expected) in [
            (true, "yes", "ok", 0, "unlock\ndisplay\n"),
            (true, "yes", "fail", 1, "unlock\ndisplay\nlock\n"),
            (true, "yes", "timeout", 5, "unlock\ndisplay\n临时虚拟屏已就绪，但等待目标机桌面解锁超时\nlock\n"),
            (true, "no", "fail", 1, "display\n"),
            (false, "yes", "ok", 0, ""),
        ] {
            let script = prepare_script(3390, unlock);
            let out = Command::new("/bin/bash")
                .env_clear()
                .env("HOME", "/dev/null")
                .env("PATH", "/dev/null")
                .env("initial", initial)
                .env("mode", mode)
                .arg("-c")
                .arg(format!("{stubs}\n{script}"))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stderr), expected);
            assert_eq!(out.status.code(), Some(code));
        }
    }

    #[test]
    fn parses_grdctl_sections() {
        let out = "hf-rdp-section user\nOverall:\n\tUnit status: active\nRDP:\n\tStatus: enabled\n\tPort: 3390\n\tTLS fingerprint: AB:cd:01\n\tUsername: me\n\tPassword:  p:w \nVNC:\n\tPort: 5900\nhf-rdp-section system\nRDP:\n\tPort: 3389\n\tUsername: (hidden)\n";
        let p = parse_status(out, 3390, false);
        assert_eq!(p.scope, "user");
        assert_eq!(p.fingerprints.into_iter().collect::<Vec<_>>(), vec!["abcd01".to_string()]);
        let c = p.credential.unwrap();
        assert_eq!((c.user.as_str(), c.password.as_str()), ("me", " p:w "));
        let p = parse_status(out, 1, false);
        assert_eq!(p.scope, "system");
        assert!(p.credential.is_none());
    }

    #[test]
    fn macos_target_follows_auth_mode() {
        let listen = "listen 127.0.0.1\nlisten 192.168.7.9\n";
        // 不开认证时避开回环，并填占位凭据。
        let p = parse_macos(&format!("auth disabled\n{listen}")).unwrap();
        assert_eq!(p.target, "192.168.7.9");
        assert!(p.credential.is_some() && p.tunnel_certificate && p.fingerprints.is_empty());
        // 开了认证走回环，账号由用户输入。
        let p = parse_macos(&format!("auth remotr\n{listen}")).unwrap();
        assert_eq!(p.target, "127.0.0.1");
        assert!(p.credential.is_none());
        assert_eq!(parse_macos("auth remotr\nlisten 10.0.0.3\n").unwrap().target, "10.0.0.3");
        // 认证方式不明、没有监听、只有回环或公网地址时都不连接。
        for bad in ["", "auth \nlisten 192.168.7.9\n", "auth disabled\n", "auth disabled\nlisten 127.0.0.1\n", "auth disabled\nlisten 203.0.113.5\n"] {
            assert!(parse_macos(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_status("", 3389, false).target, "127.0.0.1");
    }

    #[test]
    fn macos_script_checks_the_port() {
        let script = prepare_script_macos(3390);
        assert!(script.contains("[.]3390$") && !script.contains("grdctl") && !script.contains("loginctl"));
    }

    #[test]
    fn freerdp_args_pin_the_certificate_and_keep_secrets_out() {
        let fingerprints: BTreeSet<String> = ["aa11".to_string(), "bb22".to_string()].into();
        let args = freerdp_args(3390, "alice 主桌面", "me", &fingerprints);
        assert!(args.contains(&"/v:127.0.0.1:3390".to_string()));
        assert!(args.contains(&"/u:me".to_string()));
        assert!(args.contains(&"/cert:deny,fingerprint:sha256:aa11,fingerprint:sha256:bb22".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("/p:")));
        // 没有指纹时不带 /cert，交给 FreeRDP 自己询问。
        assert!(!freerdp_args(1, "t", "u", &BTreeSet::new()).iter().any(|a| a.starts_with("/cert")));
    }

    #[test]
    fn freerdp_input_carries_the_password_line_by_line() {
        let args = vec!["/v:127.0.0.1:1".to_string(), "/u:me".to_string()];
        assert_eq!(freerdp_input(&args, Some("p w:1")).unwrap(), "/v:127.0.0.1:1\n/u:me\n/p:p w:1\n");
        assert_eq!(freerdp_input(&args, None).unwrap(), "/v:127.0.0.1:1\n/u:me\n");
        assert!(freerdp_input(&args, Some("a\nb")).is_err());
        assert!(freerdp_input(&["/t:a\rb".to_string()], None).is_err());
    }

    #[test]
    fn pem_wraps() {
        let text = pem(&[0u8; 60]);
        assert!(text.starts_with("-----BEGIN CERTIFICATE-----\nAAAA"));
        assert_eq!(text.lines().nth(1).unwrap().len(), 64);
    }
}
