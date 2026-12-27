//! `hb easytier status`：查看各设备的 EasyTier 对端与连接方式。
//! `apply` 按当前参数重新部署已声明角色的设备，`bootstrap` 给 macOS 推送一次性提权脚本。
//! 部署包由 deploy_bundle 生成；EasyTier 发布包用 curl 下载、在本机解出二进制并按版本缓存。

use std::ffi::OsString;

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::devcall::{self, Fail};
use serde_json::Value;

use crate::pyos::{py_repr, py_str};

const ROLE: &str = "easytier";
pub const RPC: &str = "127.0.0.1:15888";
const MAC_APPLY: &str = "/opt/hf/libexec/easytier-apply";
const MAC_LABEL: &str = "com.hf.easytier";

/// 声明了角色或已登记参数的设备（按登记名排序）。
pub(crate) fn declared(fleet: &Fleet) -> Vec<String> {
    let table = devcall::role_params(fleet);
    let mut out: Vec<String> = fleet
        .hosts()
        .filter(|node| {
            devcall::contains(node.raw.get("roles"), ROLE)
                || table.get(&node.name).and_then(|v| v.as_object()).is_some_and(|t| t.contains_key(ROLE))
        })
        .map(|node| node.name.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// 舰队登记的 platform：darwin 或 linux（缺省）。
pub(crate) fn system_of(fleet: &Fleet, name: &str) -> Result<String, Fail> {
    let platform = fleet.host(name).and_then(|h| h.raw.get("platform")).filter(|v| config::truthy(v)).map(py_str).unwrap_or_else(|| "linux".into());
    if platform != "linux" && platform != "darwin" {
        return Err(Fail::Rt(format!("{name} 的系统 {platform} 不支持 EasyTier")));
    }
    Ok(platform)
}

/// 输出 active 表示服务在运行；macOS 未做 bootstrap 时输出 no-helper。
fn service_command(system: &str) -> String {
    if system == "darwin" {
        return format!(
            "if launchctl print system/{MAC_LABEL} >/dev/null 2>&1 && pgrep -f /opt/hf-easytier/easytier-core >/dev/null; then echo active; \
             elif [ -x {MAC_APPLY} ]; then echo inactive; else echo no-helper; fi"
        );
    }
    "systemctl is-active hf-easytier.service".into()
}

pub(crate) fn status(fleet: &Fleet, name: &str) -> Result<Vec<String>, Fail> {
    let script = format!("{}; /opt/hf-easytier/easytier-cli -p {RPC} peer 2>&1", service_command(&system_of(fleet, name)?));
    let done = devcall::remote_sh(fleet, name, &script, None, 30)?;
    let lines: Vec<String> = devcall::splitlines(devcall::strip(&done.stdout)).into_iter().map(str::to_string).collect();
    match lines.first() {
        Some(first) if first == "active" => Ok(lines[1..].to_vec()),
        first => Ok(vec![format!("服务 {}", first.map(String::as_str).unwrap_or("未知"))]),
    }
}

fn run(wanted: Option<&str>) -> Result<i32, Fail> {
    let fleet = config::load_fleet()?;
    let names = match wanted {
        Some(name) => vec![fleet.host_by_name(name).ok_or_else(|| Fail::Rt(format!("舰队中没有设备 {name}")))?.name.clone()],
        None => declared(&fleet),
    };
    if names.is_empty() {
        println!("没有设备声明 {ROLE} 角色");
        return Ok(0);
    }
    for name in names {
        println!("{}", fleet.host(&name).map(|n| n.display_name()).unwrap_or(&name));
        let rows = match status(&fleet, &name) {
            Ok(rows) => rows,
            Err(Fail::Rt(e)) => vec![e],
            Err(e) => return Err(e),
        };
        for line in rows {
            println!("  {line}");
        }
    }
    Ok(0)
}


// ---- 参数 ----

pub const SECRET_NAME: &str = "easytier-secret";
const VERSION: &str = "2.6.4";
const PORT: i64 = 11010;
/// 默认 STUN：三个公共服务（stun.miwifi.com、stun.chat.bilibili.com、stun.hitv.com）。
/// 写 IP 不写域名：设备开着 Clash 的 fake-ip 时，域名会解析成假地址，EasyTier 探测不到公网端点。
/// 这些地址由对方维护，可能更换；用 [role_params.<设备>.easytier].stun = ["地址:端口", …] 覆盖。
const STUN: [&str; 3] = ["111.206.174.2:3478", "106.13.248.6:3478", "116.162.157.194:3478"];
const RELEASE: &str = "https://github.com/EasyTier/EasyTier/releases/download/v{version}/easytier-{system}-{arch}-v{version}.zip";
/// VERSION 各平台发布包的 SHA-256。换版本时一起改：从官方 Release 下载后计算，并与 GitHub 登记的摘要核对。
const RELEASE_SHA256: [(&str, &str); 4] = [
    ("linux-x86_64", "61b659eaedba658fa66fe47d17e1426cdd77e5d02fa15fed447bb4357c09dfd6"),
    ("linux-aarch64", "f533ec25a7ea714e09f645615012200278058525795cc3bb690ff011aec1a70f"),
    ("macos-x86_64", "89fc28a6e6995259d76ce3f11775220e8a21c760e94df91a6a9db30a69b6982e"),
    ("macos-aarch64", "4be1882d1aa36d31c1d6ba0596f2cf8a097e371f8da124212324b2e0f8df7e4b"),
];
const MAC_PINS: &str = "/opt/hf/libexec/easytier.sha256";
const BOOTSTRAP_DIR: &str = ".local/share/hf/easytier-bootstrap";

pub(crate) struct Params {
    pub(crate) ip: String,
    hub: bool,
    public_ip: String,
    port: i64,
    version: String,
    /// 非默认版本的发布包 SHA-256。
    sha256: String,
    stun: Vec<String>,
    pub(crate) p2p: bool,
    tcp_punch: bool,
}

impl Params {
    /// 纯发现节点：没有虚拟地址，只监听公网端口。同时登记 ip 与 hub 的是兼任发现节点的成员。
    pub(crate) fn hub_only(&self) -> bool {
        self.hub && self.ip.is_empty()
    }
}

/// 报错里带引号的文本。
fn quoted(text: &str) -> String {
    py_repr(&serde_json::Value::String(text.to_string()))
}

/// IPv4Network 的掩码（前缀长度、点分掩码或反掩码）。
fn netmask(mask: &str) -> Result<(), String> {
    let invalid = || Err(format!("{} is not a valid netmask", quoted(mask)));
    if !mask.is_empty() && mask.chars().all(|c| c.is_ascii_digit()) {
        return if mask.parse::<u32>().is_ok_and(|n| n <= 32) { Ok(()) } else { invalid() };
    }
    if devcall::ipv4(mask).is_err() {
        return invalid();
    }
    let Some(value) = crate::pyip::parse_v4(mask) else { return invalid() };
    // 前缀掩码：从最低的 1 起往上全是 1（0 也算，前缀为 0）。
    let ok = |v: u32| {
        if v == 0 {
            return true;
        }
        let zeros = v.trailing_zeros();
        let prefix = 32 - zeros;
        let all = if prefix == 32 { u32::MAX } else { (1u32 << prefix) - 1 };
        v >> zeros == all
    };
    if ok(value) || ok(!value) { Ok(()) } else { invalid() }
}

/// 校验带前缀长度的 IPv4 地址，不合法时给出具体原因。
fn ipv4_interface(text: &str) -> Result<(), String> {
    let parts: Vec<&str> = text.split('/').collect();
    if parts.len() > 2 {
        return Err(format!("Only one '/' permitted in {}", quoted(text)));
    }
    devcall::ipv4(parts[0])?;
    match parts.get(1) {
        Some(mask) => netmask(mask),
        None => Ok(()),
    }
}

/// 取文本；缺失或为空值时为空串。
fn text_or_empty(value: Option<&Value>) -> String {
    value.filter(|v| config::truthy(v)).map(py_str).unwrap_or_default()
}

fn parse_params(raw: Option<&Value>, name: &str) -> Result<Params, Fail> {
    let Some(Value::Object(raw)) = raw else {
        return Err(Fail::Rt(format!("缺少 [role_params.{name}.{ROLE}]：成员登记 ip，发现节点登记 hub 与 public_ip")));
    };
    let hub = raw.get("hub").is_some_and(config::truthy);
    let ip = text_or_empty(raw.get("ip"));
    let public_ip = text_or_empty(raw.get("public_ip"));
    let checked = (|| {
        if !ip.is_empty() {
            ipv4_interface(&ip)?;
        }
        if !public_ip.is_empty() {
            devcall::ipv4(&public_ip)?;
        }
        Ok::<(), String>(())
    })();
    if let Err(e) = checked {
        return Err(Fail::Rt(format!("{name} 的 EasyTier 地址无效：{e}")));
    }
    if hub && public_ip.is_empty() {
        return Err(Fail::Rt(format!("{name} 是发现节点，需要登记 public_ip")));
    }
    if !hub && ip.is_empty() {
        return Err(Fail::Rt(format!("{name} 需要登记虚拟地址 ip（如 10.10.0.1/24）")));
    }
    let port = match raw.get("port") {
        None => PORT,
        Some(v) => devcall::py_int(v)?,
    };
    if !(0 < port && port < 65536) {
        return Err(Fail::Rt(format!("{name} 的 EasyTier 端口无效")));
    }
    let stun: Vec<String> = match raw.get("stun").filter(|v| config::truthy(v)) {
        None => STUN.iter().map(|s| s.to_string()).collect(),
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        Some(other) => return Err(Fail::Crash(format!("'{}' object is not iterable", devcall::py_type(other)))),
    };
    for item in &stun {
        let (host, number) = item.rsplit_once(':').unwrap_or(("", item));
        devcall::ipv4(host).map_err(Fail::Crash)?;
        devcall::py_int(&Value::String(number.to_string()))?;
    }
    let flag = |key: &str| -> Result<bool, Fail> {
        match raw.get(key) {
            None => Ok(true),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(Fail::Rt(format!("{name} 的 EasyTier {key} 应为 true 或 false"))),
        }
    };
    let (p2p, tcp_punch) = (flag("p2p")?, flag("tcp_punch")?);
    let version = raw.get("version").map(py_str).unwrap_or_else(|| VERSION.into());
    let sha256 = text_or_empty(raw.get("sha256")).to_ascii_lowercase();
    if !sha256.is_empty() && !(sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(Fail::Rt(format!("{name} 的 EasyTier sha256 应为 64 位十六进制")));
    }
    Ok(Params { ip, hub, public_ip, port, version, sha256, stun, p2p, tcp_punch })
}

pub(crate) fn params_for(fleet: &Fleet, name: &str) -> Result<Params, Fail> {
    let raw = devcall::role_params(fleet).get(name).cloned().unwrap_or(Value::Object(Default::default()));
    let entry = match &raw {
        Value::Object(map) => map.get(ROLE),
        _ => None,
    };
    parse_params(entry, name)
}

fn hubs(fleet: &Fleet) -> Result<Vec<(String, Params)>, Fail> {
    let mut out = Vec::new();
    for name in declared(fleet) {
        match params_for(fleet, &name) {
            Ok(p) if p.hub => out.push((name, p)),
            Ok(_) | Err(Fail::Rt(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn peer_urls(fleet: &Fleet, name: &str) -> Result<Vec<String>, Fail> {
    let mut urls = Vec::new();
    for (hub, p) in hubs(fleet)? {
        if hub != name {
            urls.push(format!("tcp://{}:{}", p.public_ip, p.port));
            urls.push(format!("udp://{}:{}", p.public_ip, p.port));
        }
    }
    Ok(urls)
}

/// 目标机上 deploy/easytier/install.sh 的调用；macOS 改为 bootstrap 安装的 root 受管入口。
fn install_command(action: &str, fleet: &Fleet, name: &str, p: &Params) -> Result<String, Fail> {
    let mut args: Vec<String> = vec![action.into(), name.into(), p.ip.clone(), p.port.to_string(), p.public_ip.clone()];
    args.extend(["--private-mode", "true", "--rpc-portal", RPC].map(String::from));
    if p.hub_only() {
        args.extend(["-l".into(), format!("tcp://{}:{}", p.public_ip, p.port), "-l".into(), format!("udp://{}:{}", p.public_ip, p.port)]);
    } else {
        args.extend(["-l".into(), format!("udp://0.0.0.0:{}", p.port), "-l".into(), format!("tcp://0.0.0.0:{}", p.port), "--latency-first".into()]);
        for url in peer_urls(fleet, name)? {
            args.extend(["-p".into(), url]);
        }
        args.push("--stun-servers".into());
        args.extend(p.stun.iter().cloned());
        if !p.p2p {
            args.extend(["--disable-p2p".into(), "true".into()]);
        }
        if !p.tcp_punch {
            args.extend(["--disable-tcp-hole-punching".into(), "true".into()]);
        }
    }
    if system_of(fleet, name)? == "darwin" {
        return Ok(format!("sudo -n {MAC_APPLY} --from \"$d/easytier\" {}", devcall::shlex_join(&args)));
    }
    // sudo 会清掉环境变量，所以经 env 传入；只有发现节点要开关端口。
    let firewall = if p.public_ip.is_empty() { String::new() } else { crate::ext::firewall_vars(name, ROLE) };
    let env = if firewall.is_empty() { "" } else { "env " };
    Ok(format!("r=; [ \"$(id -u)\" = 0 ] || r=\"sudo -n\"; $r {env}{firewall}sh \"$d/easytier/install.sh\" {}", devcall::shlex_join(&args)))
}

fn mac_ready_command() -> String {
    format!(
        "if [ ! -x {MAC_APPLY} ] || [ ! -f {MAC_PINS} ]; then echo no-helper; \
         elif sudo -n -l {MAC_APPLY} >/dev/null 2>&1; then echo ready; else echo no-sudo; fi"
    )
}

/// 网络密钥放在舰队机密里；首次部署时生成并发布（发布说明不输出）。
fn secret_value() -> Result<String, Fail> {
    let mut data = crate::secret::load_secrets()?;
    let value = data.get(SECRET_NAME).filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
    if !value.is_empty() {
        return Ok(value);
    }
    let mut bytes = [0u8; 24];
    crate::util::fill_random(&mut bytes);
    use base64::Engine;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    data.insert(SECRET_NAME.into(), Value::String(token.clone()));
    data.insert(format!("{SECRET_NAME}.set_at"), Value::from(crate::util::now() as i64));
    crate::secret::save_secrets(&data)?;
    Ok(token)
}

pub(crate) fn remote_arch(fleet: &Fleet, name: &str) -> Result<String, Fail> {
    let done = devcall::remote_sh(fleet, name, "uname -m", None, 30)?;
    if done.code != 0 {
        return Err(Fail::Rt(format!("无法读取 {name} 的架构")));
    }
    Ok(devcall::strip(&done.stdout).to_string())
}

/// 从官方发布页下载并按版本、系统和架构缓存 easytier-core 与 easytier-cli（按此顺序返回）。
fn binaries(version: &str, sha256: &str, arch: &str, system: &str) -> Result<Vec<(String, Vec<u8>)>, Fail> {
    let target = match arch {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        _ => return Err(Fail::Rt(format!("不支持的架构 {arch}"))),
    };
    let label = match system {
        "linux" => "linux",
        "darwin" => "macos",
        _ => return Err(Fail::Rt(format!("不支持的系统 {system}"))),
    };
    let platform = format!("{label}-{target}");
    let want = if version == VERSION {
        RELEASE_SHA256.iter().find(|(name, _)| *name == platform).map(|(_, sum)| *sum).unwrap_or_default()
    } else if sha256.is_empty() {
        return Err(Fail::Rt(format!("EasyTier {version} 不是默认版本 {VERSION}：核对发布包后，在 role_params 里用 sha256 登记 {platform} 包的 SHA-256")));
    } else {
        sha256
    };
    // 目录名带上哈希：没有核对过的旧缓存不再使用。
    let folder = crate::paths::state_dir().join("easytier").join(format!("{version}-{platform}-{}", &want[..12]));
    let names = ["easytier-core", "easytier-cli"];
    let os_err = |e: std::io::Error, p: &std::path::Path| Fail::Crash(crate::util::os_error(&e, Some(p)));
    if !names.iter().all(|n| folder.join(n).is_file()) {
        std::fs::create_dir_all(&folder).map_err(|e| os_err(e, &folder))?;
        let archive = folder.join("release.zip");
        let url = RELEASE.replace("{version}", version).replace("{system}", label).replace("{arch}", target);
        let argv: Vec<String> =
            vec!["curl".into(), "-fsSL".into(), "--retry".into(), "2".into(), "-o".into(), archive.to_string_lossy().into_owned(), url];
        let done = devcall::run(&argv, 300, None);
        if done.as_ref().is_none_or(|d| d.code != 0) {
            let detail = done.map(|d| d.stderr).unwrap_or_else(|| "超时".into());
            return Err(Fail::Rt(format!("下载 EasyTier {version} 失败：{}", devcall::tail(devcall::strip(&detail), 200))));
        }
        // 程序在节点上以 root 运行：哈希不符时，在解压之前停下。
        if crate::upgrade::sha256_file(&archive).map_err(Fail::Crash)? != want {
            let _ = std::fs::remove_file(&archive);
            return Err(Fail::Rt(format!("EasyTier {version} 发布包的 SHA-256 与登记的不符，没有安装")));
        }
        let data = std::fs::read(&archive).map_err(|e| os_err(e, &archive))?;
        let members = crate::deploy_bundle::zip_names(&data).map_err(Fail::Crash)?;
        for name in names {
            let suffix = format!("/{name}");
            let Some((_, method, size, offset)) = members.iter().find(|(m, ..)| m.ends_with(&suffix)) else {
                return Err(Fail::Rt(format!("EasyTier 发布包缺少 {name}")));
            };
            let content = crate::deploy_bundle::zip_read(&data, *method, *size, *offset).map_err(Fail::Crash)?;
            let path = folder.join(name);
            std::fs::write(&path, content).map_err(|e| os_err(e, &path))?;
        }
        std::fs::remove_file(&archive).map_err(|e| os_err(e, &archive))?;
    }
    let mut out = Vec::new();
    for name in names {
        let path = folder.join(name);
        out.push((name.to_string(), std::fs::read(&path).map_err(|e| os_err(e, &path))?));
    }
    Ok(out)
}

/// shasum -a 256 格式的哈希登记。
fn pins(files: &[(String, Vec<u8>)]) -> String {
    use sha2::{Digest, Sha256};
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort();
    sorted.iter().map(|(name, data)| format!("{:x}  {name}\n", Sha256::digest(data))).collect()
}

/// 输出取末尾 600 个字符打印，返回是否成功。
fn run_on_node(fleet: &Fleet, name: &str, script: &str, input: &str, timeout: u64) -> Result<bool, Fail> {
    let done = devcall::remote_sh(fleet, name, script, Some(input), timeout)?;
    let output = format!("{}{}", done.stdout, done.stderr);
    let output = devcall::strip(&output);
    if !output.is_empty() {
        println!("{}", devcall::tail(output, 600));
    }
    if let Some(why) = crate::ext::device_problem(name, done.code, &done.stderr) {
        return Err(Fail::Rt(why));
    }
    Ok(done.code == 0)
}

/// macOS 必须先完成 bootstrap，否则 sudo -n 会直接失败。
fn mac_ready(fleet: &Fleet, name: &str) -> Result<(), Fail> {
    if system_of(fleet, name)? != "darwin" {
        return Ok(());
    }
    let done = devcall::remote_sh(fleet, name, &mac_ready_command(), None, 30)?;
    let state = devcall::strip(&done.stdout);
    if state != "ready" {
        let reason = if state == "no-helper" { "受管入口未安装" } else { "受管入口未配置免密 sudo" };
        let display = fleet.host(name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.to_string());
        return Err(Fail::Rt(format!("{display}：{reason}；先执行 hb easytier bootstrap {name}，在该 Mac 的终端运行给出的命令")));
    }
    Ok(())
}

/// 推送 EasyTier 与网络密钥。
pub(crate) fn install(fleet: &Fleet, name: &str) -> Result<bool, Fail> {
    let p = params_for(fleet, name)?;
    if hubs(fleet)?.is_empty() {
        return Err(Fail::Rt("还没有 EasyTier 发现节点，先给一台公网机器登记 hub = true 并部署".into()));
    }
    if p.hub && system_of(fleet, name)? == "darwin" {
        return Err(Fail::Rt("发现节点只支持 Linux 公网机器".into()));
    }
    mac_ready(fleet, name)?;
    let secret = secret_value()?;
    let arch = remote_arch(fleet, name)?;
    let files = binaries(&p.version, &p.sha256, &arch, &system_of(fleet, name)?)?;
    let mut extra: Vec<(String, Vec<u8>, u32)> = files.into_iter().map(|(n, d)| (format!("easytier/{n}"), d, 0o755)).collect();
    extra.push(("easytier/secret".into(), secret.into_bytes(), 0o600));
    let bundle = crate::deploy_bundle::bundle(&["easytier", "firewall"], &extra)?;
    let command = install_command("on", fleet, name, &p)?;
    if !run_on_node(fleet, name, &crate::deploy_bundle::script(&command), &bundle, 300)? {
        return Ok(false);
    }
    println!("用 hb easytier status {name} 查看对端与连接方式");
    Ok(true)
}

/// 停用 EasyTier（部署包只含脚本，不带二进制与密钥）。
pub(crate) fn remove(fleet: &Fleet, name: &str) -> Result<bool, Fail> {
    let p = params_for(fleet, name)?;
    mac_ready(fleet, name)?;
    let command = install_command("off", fleet, name, &p)?;
    let bundle = crate::deploy_bundle::bundle(&["easytier", "firewall"], &[])?;
    run_on_node(fleet, name, &crate::deploy_bundle::script(&command), &bundle, 120)
}

/// 对已声明角色的设备重新执行安装；不改舰队配置。
fn redeploy(wanted: &str) -> Result<i32, Fail> {
    let fleet = config::load_fleet()?;
    let node = fleet.host_by_name(wanted).ok_or_else(|| Fail::Rt(format!("舰队中没有设备 {wanted}")))?;
    let roles = node.raw.get("roles").filter(|v| config::truthy(v));
    if !devcall::contains(roles, ROLE) {
        return Err(Fail::Rt(format!(
            "{} 还没有声明 {ROLE}；先执行 hb role change {} --add {ROLE} --apply --confirm",
            node.display_name(),
            node.name
        )));
    }
    let (devices, _) = crate::roles::load_declared(&fleet)?;
    if crate::roles::find(&devices, &node.name).is_none() {
        return Err(Fail::Crash(format!("KeyError: {}", quoted(&node.name))));
    }
    Ok(if install(&fleet, &node.name)? { 0 } else { 1 })
}

/// 把 macOS 一次性提权脚本和二进制哈希推送到设备，返回要在设备终端运行的命令。
fn bootstrap(wanted: &str) -> Result<i32, Fail> {
    let fleet = config::load_fleet()?;
    let node = fleet.host_by_name(wanted).ok_or_else(|| Fail::Rt(format!("舰队中没有设备 {wanted}")))?;
    let name = node.name.clone();
    if system_of(&fleet, &name)? != "darwin" {
        return Err(Fail::Rt(format!("{name} 不是 macOS；Linux 直接用 hb role change {name} --add {ROLE} 部署")));
    }
    let p = params_for(&fleet, &name)?;
    let arch = remote_arch(&fleet, &name)?;
    let files = binaries(&p.version, &p.sha256, &arch, "darwin")?;
    let bundle = crate::deploy_bundle::bundle(&["easytier"], &[("easytier/easytier.sha256".into(), pins(&files).into_bytes(), 0o644)])?;
    let script = format!(
        "d=\"$HOME/{BOOTSTRAP_DIR}\"; rm -rf \"$d\"; mkdir -p \"$d\" && base64 -d | tar -xz -C \"$d\" && echo \"$d/easytier/bootstrap-macos.sh\""
    );
    let done = devcall::remote_sh(&fleet, &name, &script, Some(&bundle), 120)?;
    let stripped = devcall::strip(&done.stdout);
    let path = devcall::splitlines(stripped).last().map(|s| s.to_string());
    let Some(path) = path.filter(|_| done.code == 0) else {
        let all = format!("{}{}", done.stderr, done.stdout);
        return Err(Fail::Rt(format!("推送到 {name} 失败：{}", devcall::tail(devcall::strip(&all), 200))));
    };
    println!("在 {} 的终端运行下面这行，输入一次管理员密码：", node.display_name());
    println!("sudo sh {}", crate::work::shell_quote(&path));
    println!("完成后执行 hb role change {name} --add {ROLE} --apply --confirm");
    Ok(0)
}

const ACTIONS: [&str; 3] = ["status", "apply", "bootstrap"];
const HELPS: [&str; 3] = [
    "查看各设备的 EasyTier 对端与连接方式",
    "按当前参数重新部署已声明角色的设备（参数或版本变化后使用）",
    "macOS：推送一次性提权脚本，在设备上输一次管理员密码",
];

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let action = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    if !ACTIONS.contains(&action.as_str()) {
        let top = Parser { prog: "hb easytier", description: "", args: vec![Arg::subcommand("action", &ACTIONS).metavar("<操作>").subhelp(&HELPS)] };
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(code)) => code,
        };
    }
    if action != "status" {
        let parser = Parser {
            prog: if action == "apply" { "hb easytier apply" } else { "hb easytier bootstrap" },
            description: "",
            args: vec![Arg::positional("node", "").metavar("设备")],
        };
        let m = match parser.parse(&args[1..]) {
            Ok(m) => m,
            Err(Exit::Code(code)) => return code,
        };
        let node = m.value("node").unwrap_or("");
        let result = if action == "apply" { redeploy(node) } else { bootstrap(node) };
        return match result {
            Ok(code) => code,
            Err(e) => devcall::report(e),
        };
    }
    let parser = Parser { prog: "hb easytier status", description: "", args: vec![Arg::positional("node", "").metavar("设备").optional()] };
    let m = match parser.parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match run(m.value("node")) {
        Ok(code) => code,
        Err(e) => devcall::report(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLEET: &str = r#"
[nodes.hub]
platform = "linux"
roles = ["easytier"]
[nodes.both]
platform = "linux"
roles = ["easytier"]
[nodes.pc]
platform = "linux"
roles = ["easytier"]
[role_params.hub.easytier]
hub = true
public_ip = "198.51.100.7"
[role_params.both.easytier]
ip = "10.144.0.6/24"
hub = true
public_ip = "198.51.100.8"
p2p = false
[role_params.pc.easytier]
ip = "10.144.0.1/24"
"#;

    fn command(name: &str) -> String {
        let fleet = config::parse_fleet(config::parse_text(FLEET).unwrap(), true).unwrap();
        let p = params_for(&fleet, name).unwrap_or_else(|_| panic!("参数无效"));
        install_command("on", &fleet, name, &p).unwrap_or_else(|_| panic!("命令无效"))
    }

    #[test]
    fn custom_version_needs_sha256() {
        let Err(Fail::Rt(why)) = binaries("9.9.9", "", "x86_64", "linux") else { panic!("没有登记哈希却没有拒绝") };
        assert!(why.contains("sha256") && why.contains("linux-x86_64"), "{why}");
        let raw = serde_json::json!({"ip": "10.144.0.1/24", "sha256": "abc"});
        assert!(matches!(parse_params(Some(&raw), "pc"), Err(Fail::Rt(e)) if e.contains("64 位十六进制")));
    }

    #[test]
    fn member_can_also_be_hub() {
        // 兼任者保留虚拟地址与成员参数，连接其他发现节点，不连自己。
        let both = command("both");
        assert!(both.contains("on both 10.144.0.6/24 11010 198.51.100.8 "), "{both}");
        assert!(both.contains("-l udp://0.0.0.0:11010 -l tcp://0.0.0.0:11010 --latency-first"), "{both}");
        assert!(both.contains("-p tcp://198.51.100.7:11010") && !both.contains("-p tcp://198.51.100.8"), "{both}");
        assert!(both.contains("--disable-p2p true"), "{both}");
        // 普通成员同时连接两个发现节点。
        let pc = command("pc");
        for url in ["tcp://198.51.100.7:11010", "udp://198.51.100.7:11010", "tcp://198.51.100.8:11010", "udp://198.51.100.8:11010"] {
            assert!(pc.contains(&format!("-p {url}")), "{pc}");
        }
        // 纯发现节点不变：只监听公网地址，不主动连接。
        let hub = command("hub");
        assert!(hub.contains("-l tcp://198.51.100.7:11010") && !hub.contains("-p ") && !hub.contains("--latency-first"), "{hub}");
    }
}
