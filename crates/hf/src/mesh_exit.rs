//! 内网出口（角色 mesh-exit）：没有公网地址但能访问外网的设备，经 EasyTier 给其他舰队设备当代理出口。
//!
//! 首版只支持 macOS：用户级 LaunchAgent 运行固定版本的 ssserver，只监听本机的 EasyTier 地址，出站禁止访问内网。
//! 不改 fleet.toml 的格式：地址取自 role_params.<设备>.easytier.ip，密码存舰队机密。
//! 节点只在发布给舰队电脑的 Clash 订阅里出现（clash_compose::build），不进手机订阅和统一订阅。

use serde_json::{Value, json};

use crate::config::{Fleet, truthy};
use crate::devcall::{self, Fail};
use crate::pyos::py_str;
use crate::{easytier, secret};

pub const ROLE: &str = "mesh-exit";
pub const PORT: u16 = 24451;
const CIPHER: &str = "chacha20-ietf-poly1305";
const LABEL: &str = "com.hf.mesh-exit";
const VERSION: &str = "1.25.0";
const SHA_ARM: &str = "58e0caf0cc9266c4ea226f38aa20fb28c1be12efc87a73cf5903197867555208";
const SHA_X86: &str = "f4d7e8d9e3fe905c5c4a28e05593f2bcbd247e1618454c7996b81d951556282a";
/// deploy/easytier/install.sh 在 Linux 上建的网卡名。
const LINUX_INTERFACE: &str = "et-hf";

/// 出站禁止访问的网段：代理出口不能用来进内网。
pub const OUTBOUND_ACL: &str = "[outbound_block_list]
0.0.0.0/8
10.0.0.0/8
100.64.0.0/10
127.0.0.0/8
169.254.0.0/16
172.16.0.0/12
192.0.0.0/24
192.0.2.0/24
192.168.0.0/16
198.18.0.0/15
198.51.100.0/24
203.0.113.0/24
224.0.0.0/3
::/96
64:ff9b::/96
100::/64
2001:db8::/32
fc00::/7
fe80::/10
ff00::/8
";

pub fn secret_name(node: &str) -> String {
    format!("mesh-exit.{node}")
}

fn has_role(fleet: &Fleet, name: &str, role: &str) -> bool {
    fleet.host(name).is_some_and(|h| devcall::contains(h.raw.get("roles"), role))
}

/// 出口监听的 EasyTier 地址（去掉掩码）。
fn address(fleet: &Fleet, name: &str) -> Result<String, Fail> {
    let params = easytier::params_for(fleet, name)?;
    let ip = params.ip.split('/').next().unwrap_or_default().to_string();
    if ip.is_empty() {
        return Err(Fail::Rt(format!("{name} 没有登记 EasyTier 虚拟地址")));
    }
    Ok(ip)
}

fn require_mac(fleet: &Fleet, name: &str) -> Result<(), Fail> {
    if easytier::system_of(fleet, name)? != "darwin" {
        return Err(Fail::Rt(format!("{name} 不是 macOS，内网出口暂只支持 macOS")));
    }
    Ok(())
}

/// 幂等部署：密码从标准输入读取。二进制按固定摘要校验，已是同一版本时不重复下载。
fn deploy_script(address: &str) -> String {
    format!(
        r#"set -eu
umask 077
read -r pw
dir="$HOME/.local/share/hf/mesh-exit"; plist="$HOME/Library/LaunchAgents/{LABEL}.plist"
mkdir -p "$dir" "$HOME/Library/LaunchAgents"; cd "$dir"
case "$(uname -m)" in arm64) arch=aarch64; sum={SHA_ARM};; x86_64) arch=x86_64; sum={SHA_X86};; *) echo "不支持的架构" >&2; exit 3;; esac
if [ "$(cat version 2>/dev/null)" != "{VERSION}-$arch" ] || [ ! -x ssserver ]; then
  tmp=$(mktemp -d "$dir/tmp.XXXXXX"); trap 'rm -rf "$tmp"' EXIT
  curl -fsSL --retry 2 --connect-timeout 15 --max-time 240 -o "$tmp/a.tar.xz" "https://github.com/shadowsocks/shadowsocks-rust/releases/download/v{VERSION}/shadowsocks-v{VERSION}.$arch-apple-darwin.tar.xz" </dev/null
  echo "$sum  $tmp/a.tar.xz" | shasum -a 256 -c - >/dev/null || {{ echo "ssserver 校验不符" >&2; exit 4; }}
  tar -xJf "$tmp/a.tar.xz" -C "$tmp" ssserver
  chmod 700 "$tmp/ssserver"; mv -f "$tmp/ssserver" ssserver; echo "{VERSION}-$arch" > version
fi
printf '{{"server": "{address}", "server_port": {PORT}, "method": "{CIPHER}", "password": "%s", "mode": "tcp_and_udp"}}\n' "$pw" > ss.json
cat > outbound.acl <<'ACL'
{acl}ACL
cat > "$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array>
<string>$dir/ssserver</string><string>-c</string><string>$dir/ss.json</string><string>--acl</string><string>$dir/outbound.acl</string>
</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>30</integer>
<key>Nice</key><integer>10</integer>
<key>LowPriorityIO</key><true/>
<key>StandardOutPath</key><string>/dev/null</string>
<key>StandardErrorPath</key><string>/dev/null</string>
</dict></plist>
PLIST
u=$(id -u)
for domain in gui/$u user/$u; do launchctl bootout "$domain/{LABEL}" >/dev/null 2>&1 </dev/null || true; done
i=0; while launchctl print "gui/$u/{LABEL}" >/dev/null 2>&1 && [ $i -lt 10 ]; do i=$((i + 1)); sleep 1; done
launchctl bootstrap "gui/$u" "$plist" 2>/dev/null </dev/null || launchctl bootstrap "user/$u" "$plist" </dev/null
i=0; until nc -z -G 2 {address} {PORT} >/dev/null 2>&1; do i=$((i + 1)); [ $i -lt 10 ] || {{ echo "{address}:{PORT} 在本机连不上" >&2; exit 7; }}; sleep 1; done
echo "内网出口已在 {address}:{PORT} 运行"
"#,
        acl = OUTBOUND_ACL,
    )
}

fn remove_script() -> String {
    format!(
        r#"set -eu
u=$(id -u)
for domain in gui/$u user/$u; do launchctl bootout "$domain/{LABEL}" >/dev/null 2>&1 || true; done
i=0; while launchctl print "gui/$u/{LABEL}" >/dev/null 2>&1 || launchctl print "user/$u/{LABEL}" >/dev/null 2>&1; do i=$((i + 1)); [ $i -lt 10 ] || {{ echo "内网出口服务未停止" >&2; exit 5; }}; sleep 1; done
rm -f "$HOME/Library/LaunchAgents/{LABEL}.plist"
rm -rf "$HOME/.local/share/hf/mesh-exit"
"#
    )
}

fn run(fleet: &Fleet, name: &str, script: &str, input: Option<&str>, timeout: u64) -> Result<String, Fail> {
    let done = devcall::remote_sh(fleet, name, script, input, timeout)?;
    if done.code != 0 {
        let text = devcall::tail(devcall::strip(&format!("{}{}", done.stdout, done.stderr)), 200).to_string();
        return Err(Fail::Rt(if text.is_empty() { format!("{name} 执行失败（退出码 {}）", done.code) } else { text }));
    }
    Ok(devcall::strip(&done.stdout).to_string())
}

pub fn install(fleet: &Fleet, name: &str) -> Result<bool, Fail> {
    require_mac(fleet, name)?;
    let address = address(fleet, name)?;
    let mut data = secret::load_secrets().map_err(Fail::Rt)?;
    let key = secret_name(name);
    let mut password = data.get(&key).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    if password.is_empty() {
        password = crate::tailnet_gateway::token_urlsafe32();
        data.insert(key, json!(password));
        secret::save_secrets(&data).map_err(Fail::Rt)?;
        println!("▶ 已生成内网出口密码并存入舰队机密");
    }
    println!("▶ 部署内网出口");
    println!("{}", run(fleet, name, &deploy_script(&address), Some(&format!("{password}\n")), 300)?);
    println!("用 hb clash publish <设备> 重新发布电脑的 Clash 订阅后可选用");
    Ok(true)
}

pub fn remove(fleet: &Fleet, name: &str) -> Result<bool, Fail> {
    require_mac(fleet, name)?;
    run(fleet, name, &remove_script(), None, 60)?;
    println!("已停止并删除内网出口，机密保留；用 hb clash publish <设备> 重新发布电脑的 Clash 订阅");
    Ok(true)
}

/// 在出口本机核对监听；返回是否在运行。
pub fn running(fleet: &Fleet, name: &str) -> Result<bool, Fail> {
    require_mac(fleet, name)?;
    let address = address(fleet, name)?;
    let done = devcall::remote_sh(fleet, name, &format!("nc -z -G 3 {address} {PORT} >/dev/null 2>&1 && echo active || echo inactive"), None, 30)?;
    match devcall::strip(&done.stdout) {
        "active" => Ok(true),
        "inactive" => Ok(false),
        _ => Err(Fail::Rt("读取服务状态失败".into())),
    }
}

/// 设备的 Clash 能否直接使用内网出口：同在 EasyTier 的 Linux 电脑（macOS 的 EasyTier 网卡名不固定，首版不支持）。
fn usable_by(fleet: &Fleet, device: &str) -> bool {
    has_role(fleet, device, "easytier") && easytier::system_of(fleet, device).is_ok_and(|s| s == "linux")
}

/// 给 `device` 的订阅加入的节点；没有机密的出口跳过。
pub fn proxies(fleet: &Fleet, device: &str) -> Result<Vec<Value>, String> {
    if !usable_by(fleet, device) {
        return Ok(vec![]);
    }
    let mut names: Vec<String> = fleet.hosts().filter(|h| h.name != device && has_role(fleet, &h.name, ROLE)).map(|h| h.name.clone()).collect();
    if names.is_empty() {
        return Ok(vec![]);
    }
    names.sort();
    let data = secret::load_secrets()?;
    let mut out = Vec::new();
    for name in names {
        let Some(password) = data.get(&secret_name(&name)).filter(|v| truthy(v)) else { continue };
        let server = address(fleet, &name).map_err(|e| match e {
            Fail::Rt(e) | Fail::Crash(e) => e,
        })?;
        let label = fleet.host(&name).map(|h| h.display_name().to_string()).unwrap_or(name);
        out.push(proxy(&label, &server, password));
    }
    Ok(out)
}

/// interface-name：Clash 开着 TUN 时默认从物理网卡拨号，到不了 EasyTier 地址，要指定网卡。
fn proxy(label: &str, server: &str, password: &Value) -> Value {
    json!({"name": format!("{label}·内网"), "type": "ss", "server": server, "port": PORT, "cipher": CIPHER,
           "password": password, "udp": true, "interface-name": LINUX_INTERFACE})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_listens_on_mesh_only_and_blocks_lan() {
        let script = deploy_script("10.144.0.4");
        assert!(script.contains(r#""server": "10.144.0.4", "server_port": 24451"#));
        assert!(!script.contains("0.0.0.0\""));
        for net in ["10.0.0.0/8", "192.168.0.0/16", "172.16.0.0/12", "100.64.0.0/10", "127.0.0.0/8"] {
            assert!(script.contains(&format!("\n{net}\n")), "{net}");
        }
        assert!(script.contains("shasum -a 256 -c") && script.contains(SHA_ARM) && script.contains(SHA_X86));
        assert!(!script.contains("sudo"));
    }

    #[test]
    fn scripts_are_valid_shell() {
        for script in [deploy_script("10.144.0.4"), remove_script()] {
            let done = std::process::Command::new("sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        }
    }

    #[test]
    fn proxy_dials_through_easytier() {
        let item = proxy("mac-arm", "10.144.0.4", &json!("pw"));
        assert_eq!(item["name"], "mac-arm·内网");
        assert_eq!(item["interface-name"], "et-hf");
        assert_eq!(item["server"], "10.144.0.4");
    }
}
