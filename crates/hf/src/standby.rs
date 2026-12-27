//! 备用机：平时没有任何登录权限的设备，输对手机动态码后，从控制端的机器列表里选一台登录。
//!
//! 三个部分：
//! - 控制端 `hb ssh standby <设备> [--setup|--off]`：绑定手机验证器，登记或停用入口；
//! - 备用机 `hb standby`：用单独的密钥连到控制端；
//! - 控制端 `hb internal standby-gate <设备>`：`authorized_keys` 里的强制命令，核对动态码后显示机器列表。
//!
//! 动态码密钥和计数只存在控制端的 `standby/<设备>.json`；备用机上的密钥单独用不了，丢了也只能走到输码这一步。
//! 到各台机器的登录都由控制端发起，备用机拿不到控制端的密钥。

use std::io::{BufRead, IsTerminal, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use hf_tui::app::{self, Cx, Host, Layer, MenuLayer};
use hf_tui::ui;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node};
use crate::{paths, pyjson, roles, routes, ssh_access, ssh_keyfiles, util};

/// 设备端辅助命令：生成备用密钥、写入或删除控制端登记。
pub const DEVICE: &str = "standby-device";
/// 控制端的强制命令。
pub const GATE: &str = "standby-gate";

const MARKER: &str = "hb-standby:";
const HOST_ALIAS: &str = "hb-standby";
/// 连续输错这么多次后锁定。
const TRIES: u64 = 5;
const LOCK_SECONDS: f64 = 900.0;
const STEP: f64 = 30.0;
/// 单次登录最长时间，以及列表和命令行的空闲时间。
const SESSION: Duration = Duration::from_secs(2 * 3600);
const IDLE: Duration = Duration::from_secs(15 * 60);

// ---- 动态码（RFC 6238：SHA-1、6 位、30 秒） ----

fn code_at(key: &[u8], step: u64) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let tag = ring::hmac::sign(&key, &step.to_be_bytes());
    let mac = tag.as_ref();
    let at = usize::from(mac[mac.len() - 1] & 15);
    let number = u32::from_be_bytes([mac[at], mac[at + 1], mac[at + 2], mac[at + 3]]) & 0x7fff_ffff;
    format!("{:06}", number % 1_000_000)
}

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32(bytes: &[u8]) -> String {
    let (mut out, mut bits, mut held) = (String::new(), 0u32, 0);
    for b in bytes {
        bits = (bits << 8) | u32::from(*b);
        held += 8;
        while held >= 5 {
            held -= 5;
            out.push(BASE32[(bits >> held) as usize & 31] as char);
        }
    }
    if held > 0 {
        out.push(BASE32[(bits << (5 - held)) as usize & 31] as char);
    }
    out
}

fn unbase32(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for c in text.trim().bytes() {
        bits = (bits << 5) | BASE32.iter().position(|b| *b == c)? as u32;
        held += 5;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
        }
    }
    Some(out)
}

/// 相符的时间步；允许手机与控制端差一步。比较不因首个不同的字符提前结束。
fn matching(key: &[u8], text: &str, now: f64) -> Option<u64> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let step = (now / STEP) as u64;
    let same = |a: &str| a.len() == text.len() && a.bytes().zip(text.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0;
    [step + 1, step, step.saturating_sub(1)].into_iter().filter(|s| same(&code_at(key, *s))).max()
}

/// 核对一次并更新计数。同一个码只能用一次，连续输错后锁定一段时间。
fn check(entry: &mut Map<String, Value>, text: &str, now: f64) -> Result<(), String> {
    let until = entry.get("until").and_then(Value::as_f64).unwrap_or(0.0);
    if now < until {
        return Err(format!("输错次数过多，{} 分钟后再试", ((until - now) / 60.0) as u64 + 1));
    }
    let key = entry.get("secret").and_then(Value::as_str).and_then(unbase32).filter(|k| k.len() >= 16).ok_or("动态码密钥已损坏，请在控制端重新绑定")?;
    let last = entry.get("last").and_then(Value::as_u64).unwrap_or(0);
    if let Some(step) = matching(&key, text, now).filter(|s| *s > last) {
        entry.extend([("last".into(), json!(step)), ("fails".into(), json!(0)), ("until".into(), json!(0))]);
        return Ok(());
    }
    let fails = entry.get("fails").and_then(Value::as_u64).unwrap_or(0) + 1;
    let locked = fails >= TRIES;
    entry.insert("fails".into(), json!(if locked { 0 } else { fails }));
    if locked {
        entry.insert("until".into(), json!(now + LOCK_SECONDS));
    }
    Err("动态码不对或已经用过".into())
}

// ---- 控制端的登记 ----

fn folder() -> PathBuf {
    paths::config_dir().join("standby")
}

fn entry_path(device: &str) -> Result<PathBuf, String> {
    if !ssh_access::name_ok(device) {
        return Err(format!("设备名无效：{device}"));
    }
    Ok(folder().join(format!("{device}.json")))
}

fn load(device: &str) -> Result<Option<Map<String, Value>>, String> {
    let path = entry_path(device)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(Value::Object(m)) => Ok(Some(m)),
            _ => Err(format!("{} 不是有效的登记", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(util::os_error(&e, Some(&path))),
    }
}

fn save(device: &str, entry: &Map<String, Value>) -> Result<(), String> {
    let path = entry_path(device)?;
    util::atomic_write(&path, format!("{}\n", pyjson::dumps(&Value::Object(entry.clone()))).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))
}

fn lock() -> Result<util::Lock, String> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = folder();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| util::os_error(&e, Some(&dir)))?;
    let path = dir.join(".lock");
    util::lock_exclusive(&path, true).map_err(|e| util::os_error(&e, Some(&path)))
}

/// 本控制端登记的备用机。
fn enrolled() -> Vec<String> {
    let Ok(found) = std::fs::read_dir(folder()) else { return Vec::new() };
    let mut names: Vec<String> = found.flatten().filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".json").map(str::to_string)).collect();
    names.sort();
    names
}

/// 不经跳板和代理、能直接连到这台设备的地址。
fn direct_hosts(fleet: &Fleet, node: &Node) -> Vec<(String, i64)> {
    let plain = |r: &routes::Route| matches!(r.kind.as_str(), "ssh" | "tailscale") && r.jump.is_empty() && r.proxy.is_empty() && !r.host.is_empty();
    let mut out: Vec<(String, i64)> = Vec::new();
    for r in routes::routes_for(fleet, node).into_iter().filter(plain) {
        if !out.contains(&(r.host.clone(), r.port)) {
            out.push((r.host, r.port));
        }
    }
    out
}

/// 备用机登录时会用的来源地址。有任何一个主机名解析不出来就报错，避免临时的解析失败改掉已有登记。
fn addresses(fleet: &Fleet, node: &Node) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for (host, _) in direct_hosts(fleet, node) {
        let found = (host.as_str(), 22u16).to_socket_addrs().map_err(|e| format!("解析不出 {host}：{e}"))?;
        out.extend(found.map(|a| a.ip()).filter(|ip| !ip.is_loopback() && !fake_ip(ip)).map(|ip| ip.to_string()));
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(format!("{} 没有可以直接连接的地址，请先在舰队配置里登记", node.display_name()));
    }
    Ok(out)
}

/// Clash 的 fake-ip，不是真实地址。
fn fake_ip(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v) if v.octets()[0] == 198 && v.octets()[1] & 0xfe == 18)
}

fn entry_line(exe: &str, device: &str, from: &[String], public: &str) -> Result<String, String> {
    if exe.chars().any(|c| c.is_whitespace() || "\"\\'$`;&|<>()*?".contains(c)) {
        return Err(format!("hb 的路径含有特殊字符，不能写进授权：{exe}"));
    }
    if from.iter().any(|a| a.parse::<IpAddr>().is_err()) || !crate::apply::key_ok(public) {
        return Err("备用机的地址或公钥无效".into());
    }
    Ok(format!("from=\"{}\",restrict,pty,command=\"{exe} internal {GATE} {device}\" {public} {MARKER}{device}\n", from.join(",")))
}

/// 去掉这台设备的入口，再按需要加上新的。
fn with_line(text: &str, device: &str, line: Option<&str>) -> String {
    let mark = format!("{MARKER}{device}");
    let mut out: String = text.split_inclusive('\n').filter(|l| l.split_whitespace().last() != Some(mark.as_str())).collect();
    if let Some(line) = line {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

fn publish(fleet: &Fleet, device: &str, entry: &mut Map<String, Value>) -> Result<bool, String> {
    let node = fleet.node(device).ok_or_else(|| format!("舰队中没有设备 {device}"))?;
    let from = addresses(fleet, node)?;
    let public = entry.get("public").and_then(Value::as_str).unwrap_or_default().to_string();
    let exe = routes::hf_bin();
    let line = entry_line(&exe, device, &from, &public)?;
    let changed = entry.get("from") != Some(&json!(from));
    entry.insert("from".into(), json!(from));
    ssh_keyfiles::edit_authorized(&|text| with_line(text, device, Some(&line)))?;
    Ok(changed)
}

/// 舰队配置变化后更新入口：地址变了就改写，设备已从舰队移除或本机不再是控制端就撤掉。
pub fn refresh(fleet: &Fleet) -> Vec<String> {
    let mut notes = Vec::new();
    for device in enrolled() {
        let result = (|| -> Result<Option<String>, String> {
            let _lock = lock()?;
            let Some(mut entry) = load(&device)? else { return Ok(None) };
            if fleet.node(&device).is_none() || !config::load_node().controller {
                ssh_keyfiles::edit_authorized(&|text| with_line(text, &device, None))?;
                return Ok(Some(format!("已撤掉备用机 {device} 的入口")));
            }
            let changed = publish(fleet, &device, &mut entry)?;
            if changed {
                save(&device, &entry)?;
            }
            Ok(changed.then(|| format!("已更新备用机 {device} 的来源地址")))
        })();
        match result {
            Ok(note) => notes.extend(note),
            Err(e) => notes.push(format!("⚠ 备用机 {device} 的入口没有更新：{e}")),
        }
    }
    notes
}

/// `hb ssh status` 里的说明。
pub fn status_lines(fleet: &Fleet) -> Vec<String> {
    enrolled().iter().map(|device| describe(fleet, device)).collect()
}

fn describe(fleet: &Fleet, device: &str) -> String {
    let name = fleet.node(device).map_or(device, |n| n.display_name());
    match load(device) {
        Ok(Some(entry)) => {
            let from: Vec<&str> = entry.get("from").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            let locked = entry.get("until").and_then(Value::as_f64).unwrap_or(0.0) > util::now();
            format!("备用机 {name} · 已启用{} · 只能从 {} 登录", if locked { "，输错次数过多，暂时锁定" } else { "" }, from.join("、"))
        }
        Ok(None) => format!("备用机 {name} · 没有启用"),
        Err(e) => format!("备用机 {name} · {e}"),
    }
}

// ---- 控制端：绑定与停用 ----

/// 在备用机上执行辅助命令，返回结果对象。
fn on_device(fleet: &Fleet, node: &Node, task: &Value) -> Result<Value, String> {
    let name = node.display_name();
    let out = crate::devcall::run_installed(fleet, node, DEVICE, Some(&pyjson::dumps(task)), Duration::from_secs(60))
        .map_err(|e| format!("{name}：{e}"))?
        .ok_or_else(|| format!("{name} 没有响应"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().last().and_then(|l| serde_json::from_str::<Value>(l).ok()) {
        Some(reply) if reply["ok"] == true => Ok(reply),
        Some(reply) => Err(format!("{name}：{}", reply["message"].as_str().unwrap_or("执行失败"))),
        None => Err(format!("{name}：{}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("没有返回结果"))),
    }
}

pub fn manage(name: &str, setup: bool, rebind: bool, off: bool) -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let node = fleet.host_by_name(name).ok_or_else(|| format!("舰队中没有设备 {name}"))?;
    if !setup && !off {
        return Ok(vec![describe(&fleet, &node.name)]);
    }
    if let Some(p) = crate::temp_control::operator_problem(&fleet) {
        return Err(p);
    }
    if off { disable(&fleet, node) } else { enable(&fleet, node, rebind) }
}

fn enable(fleet: &Fleet, node: &Node, rebind: bool) -> Result<Vec<String>, String> {
    let (device, name, me) = (&node.name, node.display_name(), config::load_node());
    if *device == me.name || fleet.node(device).is_none() {
        return Err(format!("{name} 不能作为本机的备用机：请选另一台装了 hb 的设备"));
    }
    if roles::declared_roles(&node.raw).iter().any(|r| roles::CONTROL_ROLES.contains(&r.as_str())) {
        return Err(format!("{name} 已经是控制端，不需要备用机入口"));
    }
    addresses(fleet, node)?;
    let host_key = crate::whip::host_public_key(std::path::Path::new("/etc/ssh"))?;
    let public = on_device(fleet, node, &json!({"action": "key"}))?["public"].as_str().unwrap_or_default().to_string();
    if !crate::apply::key_ok(&public) {
        return Err(format!("{name} 返回的公钥无效"));
    }
    let bound = load(device)?.filter(|_| !rebind);
    let mut lines = Vec::new();
    let mut entry = match bound {
        Some(entry) => {
            lines.push("沿用已绑定的手机验证器；要换手机，加 --rebind".into());
            entry
        }
        None => bind_phone(device)?,
    };
    {
        let _lock = lock()?;
        // 等待输码期间计数可能变化：沿用旧绑定时重新读取。
        if entry.contains_key("public") {
            entry = load(device)?.ok_or("登记已被删除，请重新执行")?;
        }
        entry.insert("public".into(), json!(public));
        publish(fleet, device, &mut entry)?;
        save(device, &entry)?;
    }
    on_device(fleet, node, &json!({"action": "enter", "controller": me.name, "user": ssh_keyfiles::account_name(), "host_key": host_key}))?;
    lines.push(describe(fleet, device));
    lines.push(format!("在 {name} 上运行 hb standby，输入手机动态码后选择要登录的机器"));
    Ok(lines)
}

/// 显示二维码并核对一次动态码，返回新的登记（还没有公钥）。
fn bind_phone(device: &str) -> Result<Map<String, Value>, String> {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err("绑定手机要在终端里执行".into());
    }
    let mut key = [0u8; 20];
    util::fill_random(&mut key);
    let secret = base32(&key);
    println!("{}", crate::termqr::qr_text(&format!("otpauth://totp/hb:{device}?secret={secret}&issuer=hb"))?);
    println!("用手机验证器（谷歌验证器等）扫上面的二维码，也可以手工输入密钥：{secret}");
    for _ in 0..5 {
        let text = prompt("手机上显示的 6 位码：", true)?;
        if let Some(step) = matching(&key, &text, util::now()) {
            println!("已绑定。请清屏，不要把二维码截图留在电脑上。");
            return Ok(json!({"secret": secret, "last": step, "fails": 0, "until": 0}).as_object().cloned().unwrap_or_default());
        }
        println!("不对，再试一次");
    }
    Err("没有绑定，原来的设置没有变化".into())
}

fn disable(fleet: &Fleet, node: &Node) -> Result<Vec<String>, String> {
    let name = node.display_name();
    {
        let _lock = lock()?;
        ssh_keyfiles::edit_authorized(&|text| with_line(text, &node.name, None))?;
        let path = entry_path(&node.name)?;
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(util::os_error(&e, Some(&path))),
        }
    }
    let mut lines = vec![format!("已停用 {name} 的备用机入口，正在进行的登录不受影响")];
    // 入口已经撤掉，设备离线也不影响结果。
    if let Err(e) = on_device(fleet, node, &json!({"action": "leave", "controller": config::load_node().name})) {
        lines.push(format!("⚠ 设备上的登记没有清理（已经不能登录）：{e}"));
    }
    Ok(lines)
}

/// 在终端里读一行；`echo` 为假时不显示输入。
fn prompt(label: &str, echo: bool) -> Result<String, String> {
    print!("{label}");
    let _ = std::io::stdout().flush();
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: saved 在调用期间有效；读不到终端属性时不修改。
    let hidden = !echo && unsafe { libc::tcgetattr(0, &mut saved) } == 0;
    if hidden {
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
    }
    let mut text = String::new();
    let read = std::io::stdin().lock().read_line(&mut text);
    if hidden {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
        println!();
    }
    match read {
        Ok(0) => Err("没有输入".into()),
        Ok(_) => Ok(text),
        Err(e) => Err(util::os_error(&e, None)),
    }
}

// ---- 控制端：输码与选机 ----

fn note(text: &str) {
    let _ = Command::new("logger").args(["-t", HOST_ALIAS, "--", text]).status();
}

pub fn gate_main(args: &[String]) -> i32 {
    let Some(device) = args.first() else { return 2 };
    match gate(device) {
        Ok(()) => 0,
        Err(e) => {
            println!("{e}");
            1
        }
    }
}

fn gate(device: &str) -> Result<(), String> {
    let source = std::env::var("SSH_CONNECTION").unwrap_or_default().split(' ').next().unwrap_or_default().to_string();
    if load(device)?.is_none() || !config::load_node().controller {
        return Err("这台备用机没有启用".into());
    }
    if ssh_access::runtime()?.is_some_and(|p| p.level(device) > 0) {
        note(&format!("拒绝 {device}：设备已隔离，来自 {source}"));
        return Err("这台设备已被隔离".into());
    }
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err("需要终端：在备用机上运行 hb standby".into());
    }
    // SAFETY: 只设置信号的处理方式与定时；两分钟内没有通过就由 SIGALRM 结束进程。
    unsafe {
        libc::signal(libc::SIGTSTP, libc::SIG_IGN);
        libc::alarm(120);
    }
    for _ in 0..3 {
        let text = prompt("手机动态码：", false)?;
        let result = {
            let _lock = lock()?;
            let mut entry = load(device)?.ok_or("这台备用机没有启用")?;
            let result = check(&mut entry, &text, util::now());
            save(device, &entry)?;
            result
        };
        match result {
            Ok(()) => {
                unsafe { libc::alarm(0) };
                note(&format!("通过 {device}，来自 {source}"));
                return choose(device);
            }
            Err(e) => {
                note(&format!("拒绝 {device}，来自 {source}"));
                println!("{e}");
                if e.starts_with("输错次数") {
                    break;
                }
            }
        }
    }
    Err("没有登录".into())
}

/// 正在运行的登录进程，到时限时结束它。
static CHILD: AtomicI32 = AtomicI32::new(0);

fn limit_session() {
    std::thread::spawn(|| {
        std::thread::sleep(SESSION);
        for signal in [libc::SIGHUP, libc::SIGKILL] {
            let pid = CHILD.load(Ordering::SeqCst);
            if pid > 0 {
                // SAFETY: 只向本进程刚启动、还没有回收的子进程发信号。
                unsafe { libc::kill(pid, signal) };
                std::thread::sleep(Duration::from_secs(3));
            }
        }
        std::process::exit(1);
    });
}

const SHELL: &str = "\0shell";
const BOARD: &str = "\0board";

/// 机器列表；登录退出后回到这里，直到选择退出、空闲太久或到时限。
fn choose(device: &str) -> Result<(), String> {
    limit_session();
    // SAFETY: Ctrl-C 由打开的程序处理，不能连同列表一起结束。
    unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let (mut at, mut message) = (String::new(), format!("最长 {} 小时，空闲 {} 分钟自动退出", SESSION.as_secs() / 3600, IDLE.as_secs() / 60));
    loop {
        // 每次重新读取，新登记的机器和刚生效的隔离都会反映出来。
        let fleet = config::load_fleet()?;
        if load(device)?.is_none() || ssh_access::runtime()?.is_some_and(|p| p.level(device) > 0) {
            return Err("这台备用机已停用".into());
        }
        let me = config::load_node().name;
        let Some(key) = pick(items(&fleet, &me, &states()), &at, &message)? else { return Ok(()) };
        let (show, argv) = target(&fleet, &me, &key);
        note(&format!("{device} 打开 {show}"));
        println!("正在打开 {show}，输入 exit 回到列表");
        let failed = open(&argv)?;
        message = if failed { format!("{show} 没有连上，或连接中断") } else { format!("已从 {show} 退出") };
        if failed {
            // 留出时间看清 ssh 的报错，再切回列表。
            std::thread::sleep(Duration::from_secs(2));
        }
        at = key;
    }
}

fn states() -> Map<String, Value> {
    let argv = [paths::bin_dir().join("hc").to_string_lossy().into_owned(), "machine".into(), "ls".into(), "--json".into()];
    let data = crate::hc::run(&argv, Duration::from_secs(10), None).and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok()).unwrap_or_default();
    data["machines"].as_array().into_iter().flatten().filter_map(|m| Some((m["name"].as_str()?.to_string(), m["state"].clone()))).collect()
}

fn pad(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width()).max(2)))
}

fn items(fleet: &Fleet, me: &str, states: &Map<String, Value>) -> Vec<ui::Item> {
    use unicode_width::UnicodeWidthStr;
    let hosts: Vec<&Node> = fleet.hosts().filter(|n| n.name != me).collect();
    let width = hosts.iter().map(|n| n.display_name().width()).max().unwrap_or(0) + 2;
    let mut out = vec![ui::Item::Header("选择要登录的机器".into())];
    for node in hosts {
        let state = match states.get(node.hc()).and_then(Value::as_str) {
            Some("connected") => "在线",
            Some(_) => "连不上",
            None => "",
        };
        let real = if node.name == node.display_name() { "" } else { &node.name };
        let label = format!("{}{}{real}", pad(node.display_name(), width), pad(state, 8));
        out.push(ui::Item::Choice { key: node.name.clone(), label: label.trim_end().into(), enabled: true });
    }
    let here = fleet.host_by_name(me).map_or(me, |n| n.display_name());
    out.push(ui::Item::Choice { key: SHELL.into(), label: format!("控制端 {here} 的命令行"), enabled: true });
    out.push(ui::Item::Choice { key: BOARD.into(), label: "hb 看板".into(), enabled: true });
    out
}

fn target(fleet: &Fleet, me: &str, key: &str) -> (String, Vec<String>) {
    let shown = |name: &str| fleet.host_by_name(name).map_or(name.to_string(), |n| n.display_name().to_string());
    let shell = format!("exec env TMOUT={} \"${{SHELL:-/bin/sh}}\" -l", IDLE.as_secs());
    match key {
        SHELL => (shown(me), vec!["/bin/sh".into(), "-c".into(), shell]),
        BOARD => ("看板".into(), vec![routes::hf_bin(), "board".into()]),
        name => (shown(name), vec!["ssh".into(), "-t".into(), format!("{name}.hf"), shell]),
    }
}

/// 在前台运行；返回是否是 ssh 自己失败（255）。
fn open(argv: &[String]) -> Result<bool, String> {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    // SAFETY: 子进程里只恢复信号的默认处理。
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| format!("打不开 {}：{e}", argv[0]))?;
    CHILD.store(child.id() as i32, Ordering::SeqCst);
    let status = child.wait();
    CHILD.store(0, Ordering::SeqCst);
    Ok(argv[0] == "ssh" && status.is_ok_and(|s| s.code() == Some(255)))
}

/// 选机菜单：复用通用菜单，另加空闲退出。
struct Picker {
    menu: MenuLayer,
    used: Instant,
}

impl Layer for Picker {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.menu.draw(buf, area);
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        self.used = Instant::now();
        self.menu.key(k, cx)
    }
    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        self.used = Instant::now();
        self.menu.click(x, y, double, cx);
    }
    fn tick(&mut self, cx: &mut Cx) {
        if self.used.elapsed() >= IDLE {
            cx.exit();
        }
    }
}

fn pick(items: Vec<ui::Item>, at: &str, message: &str) -> Result<Option<String>, String> {
    let chosen = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = chosen.clone();
    let mut menu = MenuLayer::new(items, format!("\n↑↓ 选择　Enter 登录　q 退出\n{message}"), Box::new(move |key, _| *slot.borrow_mut() = Some(key)));
    menu.menu.select_key(at);
    let mut host = Host::new(Box::new(app::Blank));
    host.exit_when_empty = true;
    host.layers.push(Box::new(Picker { menu, used: Instant::now() }));
    host.run().map_err(|e| util::os_error(&e, None))?;
    let key = chosen.borrow_mut().take();
    Ok(key)
}

// ---- 备用机 ----

fn device_key() -> PathBuf {
    paths::home().join(".ssh").join("hb_standby")
}

/// 备用机上记下的控制端：{控制端: {user, host_key}}。
fn device_file() -> PathBuf {
    paths::config_dir().join("standby.json")
}

fn controllers() -> Result<Map<String, Value>, String> {
    let path = device_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|_| format!("{} 已损坏，请在控制端重新执行 hb ssh standby <本机> --setup", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(util::os_error(&e, Some(&path))),
    }
}

/// `hb internal standby-device`：标准输入一行任务，标准输出一行回执。
pub fn device_main(_args: &[String]) -> i32 {
    let mut text = String::new();
    let _ = std::io::stdin().lock().read_line(&mut text);
    let result = (|| -> Result<Value, String> {
        let task: Value = serde_json::from_str(&text).map_err(|_| "任务不是有效的 JSON".to_string())?;
        let get = |k: &str| task[k].as_str().unwrap_or_default().to_string();
        let action = get("action");
        if action == "key" {
            return Ok(json!({"ok": true, "public": ssh_access::ensure_pair(&device_key(), HOST_ALIAS)?}));
        }
        let (name, user, host_key) = (get("controller"), get("user"), get("host_key"));
        if !ssh_access::name_ok(&name) {
            return Err("控制端的登记名无效".into());
        }
        let mut all = controllers()?;
        match action.as_str() {
            "enter" if config::ssh_user(&user) && crate::apply::key_ok(&host_key) => {
                all.insert(name, json!({"user": user, "host_key": host_key}));
            }
            "leave" => {
                all.remove(&name);
            }
            _ => return Err("任务无效".into()),
        }
        let path = device_file();
        util::atomic_write(&path, format!("{}\n", pyjson::dumps(&Value::Object(all))).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
        Ok(json!({"ok": true}))
    })();
    let reply = result.unwrap_or_else(|e| json!({"ok": false, "message": e}));
    println!("{}", pyjson::dumps(&reply));
    i32::from(reply["ok"] != true)
}

/// `hb standby [控制端]`。
pub fn main(args: &[std::ffi::OsString]) -> i32 {
    let parser = Parser { prog: "hb standby", description: "", args: vec![Arg::positional("controller", "登记了多个控制端时，指定连哪一个").optional()] };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match enter(m.value("controller").unwrap_or("")) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb standby：{e}");
            1
        }
    }
}

fn enter(wanted: &str) -> Result<i32, String> {
    let all = controllers()?;
    if all.is_empty() {
        return Err("本机还不是备用机。在控制端运行 hb ssh standby <本机> --setup".into());
    }
    let fleet = config::load_fleet()?;
    let name = if wanted.is_empty() {
        if all.len() > 1 {
            return Err(format!("登记了多个控制端，请指定一个：{}", all.keys().cloned().collect::<Vec<_>>().join("、")));
        }
        all.keys().next().cloned().unwrap_or_default()
    } else {
        fleet.host_by_name(wanted).map_or(wanted.to_string(), |n| n.name.clone())
    };
    let entry = all.get(&name).ok_or_else(|| format!("没有登记控制端 {name}"))?;
    let node = fleet.node(&name).ok_or_else(|| format!("舰队配置里没有控制端 {name}"))?;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err("需要在终端里运行".into());
    }
    let known = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let file = known.0.join("known_hosts");
    let text = |k: &str| entry[k].as_str().unwrap_or_default();
    std::fs::write(&file, format!("{HOST_ALIAS} {}\n", text("host_key"))).map_err(|e| util::os_error(&e, Some(&file)))?;
    // 地址取自舰队配置，控制端换地址后不用重新登记。
    for (host, port) in direct_hosts(&fleet, node) {
        let started = Instant::now();
        let status = Command::new("ssh").args(ssh_args(&file.to_string_lossy(), text("user"), &host, port)).status().map_err(|e| format!("运行 ssh 失败：{e}"))?;
        // 很快以 255 结束说明这条线路连不上或被拒绝，换下一个地址；用了一会儿才断开的不再重连。
        if status.code() != Some(255) || started.elapsed() > Duration::from_secs(12) {
            return Ok(status.code().unwrap_or(1));
        }
    }
    Err(format!("连不上控制端 {}：确认它在线，且本机的地址与舰队配置一致", node.display_name()))
}

fn ssh_args(known: &str, user: &str, host: &str, port: i64) -> Vec<String> {
    let mut out: Vec<String> = vec!["-F".into(), "/dev/null".into(), "-tt".into(), "-i".into(), device_key().to_string_lossy().into_owned(), "-p".into(), port.to_string()];
    let known = format!("UserKnownHostsFile=\"{known}\"");
    let alias = format!("HostKeyAlias={HOST_ALIAS}");
    for option in [
        "IdentitiesOnly=yes", "IdentityAgent=none", "PreferredAuthentications=publickey", "StrictHostKeyChecking=yes", "GlobalKnownHostsFile=/dev/null",
        "ForwardAgent=no", "ClearAllForwardings=yes", "ConnectTimeout=5", "ServerAliveInterval=15", "LogLevel=ERROR", &known, &alias,
    ] {
        out.extend(["-o".into(), option.into()]);
    }
    out.extend(["--".into(), format!("{user}@{host}")]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"12345678901234567890";

    fn entry() -> Map<String, Value> {
        json!({"secret": base32(KEY), "last": 0, "fails": 0, "until": 0}).as_object().cloned().unwrap()
    }

    #[test]
    fn codes_match_rfc_6238() {
        for (now, code) in [(59u64, "287082"), (1111111109, "081804"), (1234567890, "005924"), (20000000000, "353130")] {
            assert_eq!(code_at(KEY, now / 30), code);
        }
        assert_eq!(base32(KEY), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(unbase32(&base32(KEY)).unwrap(), KEY);
        assert_eq!(unbase32("0!"), None);
    }

    #[test]
    fn a_code_works_once_and_within_one_step() {
        let now = 1111111109.0;
        let code = code_at(KEY, (now / STEP) as u64);
        let mut e = entry();
        assert!(check(&mut e, &format!("{} {}\n", &code[..3], &code[3..]), now).is_ok());
        assert!(check(&mut e, &code, now).is_err(), "同一个码不能再用");
        assert!(check(&mut entry(), &code, now + 30.0).is_ok());
        assert!(check(&mut entry(), &code, now + 90.0).is_err());
        assert!(check(&mut entry(), "", now).is_err());
    }

    #[test]
    fn repeated_failures_lock_even_the_right_code() {
        let now = 1111111109.0;
        let right = code_at(KEY, (now / STEP) as u64);
        let mut e = entry();
        for _ in 0..TRIES {
            assert_eq!(check(&mut e, "000000", now).unwrap_err(), "动态码不对或已经用过");
        }
        assert!(check(&mut e, &right, now).unwrap_err().starts_with("输错次数过多，16 分钟"));
        let later = now + LOCK_SECONDS + 1.0;
        assert!(check(&mut e, &code_at(KEY, (later / STEP) as u64), later).is_ok());
    }

    #[test]
    fn damaged_secret_is_refused() {
        for bad in ["", "AAAA", "!!"] {
            let mut e = entry();
            e.insert("secret".into(), json!(bad));
            assert!(check(&mut e, "000000", 1.0).unwrap_err().contains("重新绑定"));
        }
    }

    #[test]
    fn entry_line_is_restricted_and_replaced_in_place() {
        let public = "ssh-ed25519 AAAAC3Nz";
        let line = entry_line("/home/a/.local/bin/hb", "box", &["10.0.0.2".into()], public).unwrap();
        assert_eq!(line, "from=\"10.0.0.2\",restrict,pty,command=\"/home/a/.local/bin/hb internal standby-gate box\" ssh-ed25519 AAAAC3Nz hb-standby:box\n");
        let other = "ssh-ed25519 BBBB hb-standby:box-2\n";
        let text = with_line(&format!("ssh-ed25519 CCCC me\n{other}"), "box", Some(&line));
        assert_eq!(with_line(&text, "box", Some(&line)), text, "重复执行不会多出一行");
        assert_eq!(with_line(&text, "box", None), format!("ssh-ed25519 CCCC me\n{other}"));
        assert!(entry_line("/tmp/a b/hb", "box", &["10.0.0.2".into()], public).is_err());
        assert!(entry_line("/hb", "box", &["*".into()], public).is_err());
        assert!(entry_line("/hb", "box", &["10.0.0.2".into()], "ssh-ed25519 A\nB").is_err());
    }
}
