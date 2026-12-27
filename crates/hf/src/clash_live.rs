//! `hb clash` 中要启动临时 Mihomo 内核或访问本机 Mihomo 控制器的部分。
//!
//! 隔离验证：在临时目录里写入去掉真实入口的候选配置，先 `-t` 静态校验，再启动内核、等待 /version、
//! 试切 selector，最后结束进程。只经回环 HTTP 访问（不走环境变量代理）。
//! 回复的写法超出 pyhttp 的支持范围时，先结束内核、删掉临时目录，再输出 `hb: 说明`。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::clash::{self, ClashDevice};
use crate::clash_ops::{Fail, R, Report};
use crate::pyhttp::{self, Error, Request};
use crate::{hc, paths, pyos, yaml_dump};

/// 回环 HTTP 遇到 pyhttp 无法处理的结果（少见的响应写法、无法识别的地址写法）。
const LOOPBACK_UNSUPPORTED: &str = "隔离 Mihomo 的回环 HTTP 遇到本程序无法处理的回复或地址写法";

fn path_of(device: &ClashDevice, key: &str) -> String {
    clash::adapter_paths(device).into_iter().find(|(k, _)| *k == key).map(|(_, v)| v).unwrap_or_default()
}

/// Clash Verge 的配置目录。
fn verge_dir() -> String {
    let home = pyos::pure_path(&paths::home().to_string_lossy());
    if cfg!(target_os = "macos") {
        return format!("{home}/Library/Application Support/io.github.clash-verge-rev.clash-verge-rev");
    }
    let data = std::env::var("XDG_DATA_HOME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| format!("{home}/.local/share"));
    pyos::pure_path(&format!("{data}/io.github.clash-verge-rev.clash-verge-rev"))
}

/// 移除隔离实例所有会接管真实系统的入口；已有的键保持原位，新键追加在末尾。
fn isolated_config(data: &Value, port: u16) -> Value {
    let mut out = data.as_object().cloned().unwrap_or_default();
    out.insert("external-controller".into(), json!(format!("127.0.0.1:{port}")));
    out.insert("secret".into(), json!(""));
    out.shift_remove("external-controller-unix");
    out.insert("allow-lan".into(), json!(false));
    for key in ["port", "socks-port", "mixed-port", "redir-port", "tproxy-port"] {
        out.shift_remove(key);
    }
    for key in ["tun", "dns"] {
        let entry = out.entry(key).or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(map) = entry {
            map.insert("enable".into(), json!(false));
        }
    }
    Value::Object(out)
}

/// 内核可读时直接执行，否则试 `sudo -n test -x`。
fn isolated_core(core: &str) -> Option<Vec<String>> {
    // macOS 没有默认的内核路径；空路径会被 test -x 当成当前目录而误判为可用。
    if core.is_empty() {
        return None;
    }
    if Path::new(core).is_file() {
        return Some(vec![core.to_string()]);
    }
    let argv: Vec<String> = ["sudo", "-n", "test", "-x", core].iter().map(|s| s.to_string()).collect();
    match hc::run(&argv, Duration::from_secs(5), None) {
        Some(o) if o.status.success() => Some(vec!["sudo".into(), "-n".into(), core.to_string()]),
        _ => None,
    }
}

/// tempfile.mkdtemp(prefix='hf-clash-')
fn temp_dir() -> std::io::Result<PathBuf> {
    let base = std::env::var("TMPDIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/tmp".into());
    for _ in 0..100 {
        let name = format!("hf-clash-{}", &pyos::uuid4_hex()[..8]);
        let path = Path::new(&base).join(name);
        match fs::create_dir(&path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
}

fn local(url: String, timeout: f64) -> Request {
    let mut req = Request::get(&url, &[], timeout);
    req.env_proxy = false;
    req
}

/// isolated_verify：启动临时 Mihomo 验证 selector；不启用 TUN、系统代理或真实端口。
pub(crate) fn isolated_verify(device: &ClashDevice, data: &Value) -> R<Report> {
    let core = path_of(device, "core");
    let Some(core_argv) = isolated_core(&core) else {
        return Ok(Report { ok: false, lines: vec!["错误 找不到可执行的隔离验证内核，请配置 devices.<名>.core 或 sudo -n 权限".into()] });
    };
    let runtime = path_of(device, "runtime_file");
    let source_dir = if runtime.is_empty() {
        verge_dir()
    } else {
        let parent = pyos::dirname(&runtime);
        if parent.is_empty() { ".".into() } else { parent }
    };
    let root = temp_dir().map_err(|e| Fail::Error(crate::util::os_error(&e, None)))?;
    let result = run_isolated(device, data, &core_argv, &source_dir, &root);
    let _ = fs::remove_dir_all(&root);
    result
}

fn run_isolated(device: &ClashDevice, data: &Value, core_argv: &[String], source_dir: &str, root: &Path) -> R<Report> {
    for name in ["geoip.dat", "geosite.dat", "Country.mmdb", "ASN.mmdb"] {
        let _ = std::os::unix::fs::symlink(format!("{source_dir}/{name}"), root.join(name));
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| Fail::Fatal(crate::util::os_error(&e, None)))?;
    let candidate = isolated_config(data, port);
    let root_text = root.to_string_lossy().into_owned();
    let path = format!("{root_text}/config.yaml");
    fs::write(&path, yaml_dump::safe_dump(&candidate, 80)).map_err(|e| Fail::Error(crate::util::os_error(&e, None)))?;
    let mut check: Vec<String> = core_argv.to_vec();
    check.extend(["-t".into(), "-d".into(), root_text.clone(), "-f".into(), path.clone()]);
    if !hc::run(&check, Duration::from_secs(20), None).is_some_and(|o| o.status.success()) {
        return Ok(Report { ok: false, lines: vec!["错误 候选配置未通过 Mihomo 静态校验".into()] });
    }
    let mut report = Report::new();
    report.add(true, "隔离配置通过 Mihomo 静态校验");
    let stderr = fs::File::create(root.join("stderr.log")).map_err(|e| Fail::Error(crate::util::os_error(&e, None)))?;
    let mut child = match Command::new(&core_argv[0])
        .args(&core_argv[1..])
        .args(["-d", &root_text, "-f", &path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
    {
        Ok(child) => child,
        // 内核启动不了：不参与退回，直接报错。
        Err(e) => return Err(Fail::Fatal(crate::util::os_error(&e, Some(Path::new(&core_argv[0]))))),
    };
    let outcome = probe_core(device, port, &mut child, &mut report);
    // 先发 SIGTERM，5 秒内不退出再强制结束。
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    outcome.map(|()| report)
}

fn probe_core(device: &ClashDevice, port: u16, child: &mut std::process::Child, report: &mut Report) -> R<()> {
    let mut started = false;
    let mut exited = false;
    for _ in 0..50 {
        if !matches!(child.try_wait(), Ok(None)) {
            exited = true;
            break;
        }
        match pyhttp::urlopen(&local(format!("http://127.0.0.1:{port}/version"), 0.3)) {
            Ok(resp) if resp.status == 200 => {
                report.add(true, "隔离 Mihomo API 已启动");
                started = true;
                break;
            }
            Ok(_) => {}
            Err(Error::Unsupported | Error::UrlOpaque) => return Err(Fail::Fatal(LOOPBACK_UNSUPPORTED.into())),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    if !started && !exited {
        report.add(false, "隔离 Mihomo API 启动超时");
    }
    if !device.selector.is_empty() {
        let mut options = vec![device.home_option.clone()];
        if device.office_option != device.home_option {
            options.push(device.office_option.clone());
        }
        for option in options {
            let mut body = Map::new();
            body.insert("name".into(), json!(option));
            let mut req = local(format!("http://127.0.0.1:{port}/proxies/{}", device.selector), 3.0);
            req.method = "PUT".into();
            req.data = Some(crate::pyjson::dumps_ascii_sorted(&Value::Object(body)).into_bytes());
            req.headers = vec![("Content-Type".into(), "application/json".into())];
            match pyhttp::urlopen(&req) {
                Ok(resp) => report.add(resp.status < 400, &format!("selector {} 可切换到 {option}", device.selector)),
                Err(Error::Unsupported | Error::UrlOpaque) => return Err(Fail::Fatal(LOOPBACK_UNSUPPORTED.into())),
                Err(_) => report.add(false, &format!("selector {} 无法切换到 {option}", device.selector)),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_config_keeps_order() {
        let data = json!({"port": 1, "external-controller": "x", "dns": {"enable": true}, "tun": null, "mode": "rule"});
        let out = isolated_config(&data, 9);
        assert_eq!(
            crate::pyjson::dumps(&out),
            r#"{"external-controller": "127.0.0.1:9", "dns": {"enable": false}, "tun": null, "mode": "rule", "secret": "", "allow-lan": false}"#
        );
    }
}

// ---- 本机 Mihomo 控制器 ----

/// 解析 JSON 回复；失败时返回错误类型名（NaN 等非标准写法按 JSONDecodeError 计）。
fn json_bytes(data: &[u8]) -> Result<Value, &'static str> {
    if data.starts_with(&[0xef, 0xbb, 0xbf]) {
        return Err("JSONDecodeError");
    }
    let text = std::str::from_utf8(data).map_err(|_| "UnicodeDecodeError")?;
    serde_json::from_str(text).map_err(|_| "JSONDecodeError")
}

/// 经回环 HTTP 或 Clash Verge 的 Unix socket 访问 Mihomo；出错时返回说明。
pub(crate) fn controller(device: &ClashDevice, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let target = if !device.controller.is_empty() {
        let parts = crate::pyurl::urlsplit(&device.controller).map_err(|e| e.to_string())?;
        let hostinfo = parts.netloc.rsplit_once('@').map(|(_, h)| h).unwrap_or(&parts.netloc).to_string();
        let (host, port) = match hostinfo.strip_prefix('[') {
            Some(rest) => {
                let (h, after) = rest.split_once(']').unwrap_or((rest, ""));
                (h.to_string(), after.strip_prefix(':').unwrap_or("").to_string())
            }
            None => match hostinfo.split_once(':') {
                Some((h, p)) => (h.to_string(), p.to_string()),
                None => (hostinfo.clone(), String::new()),
            },
        };
        let port = if port.is_empty() {
            9090
        } else {
            match port.parse::<u32>() {
                Ok(p) if p <= 65535 && port.chars().all(|c| c.is_ascii_digit()) => if p == 0 { 9090 } else { p as u16 },
                _ => return Err(format!("Port could not be cast to integer value as {}", pyos::py_repr(&json!(port)))),
            }
        };
        let host = if host.is_empty() { "127.0.0.1".to_string() } else { host.to_lowercase() };
        pyhttp::Target::Tcp(host, port)
    } else {
        let sock = path_of(device, "controller_socket");
        if sock.is_empty() || !Path::new(&sock).exists() {
            return Err("Clash 控制器不可达；请核对 controller 或 controller_socket".into());
        }
        pyhttp::Target::Unix(sock)
    };
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if !device.secret.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {}", device.secret)));
    }
    let payload = body.map(|b| crate::pyjson::dumps_ascii_sorted(b).into_bytes());
    let fail = |name: &str| format!("Clash 控制器请求失败：{name}");
    let (status, data) = pyhttp::client_request(&target, method, path, payload.as_deref(), &headers, 8.0, 4 * 1024 * 1024).map_err(fail)?;
    if status >= 400 {
        return Err(format!("Clash 控制器返回 HTTP {status}"));
    }
    if data.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    json_bytes(&data).map_err(fail)
}

/// 按登记模式启停 Clash Verge 服务。
fn process_control(device: &ClashDevice, action: &str) -> Result<(), String> {
    if device.process_mode == "api" {
        return Ok(());
    }
    let mut argv: Vec<String> = vec!["systemctl".into(), action.into(), device.process_unit.clone()];
    if device.process_mode == "systemd-user" {
        argv.insert(1, "--user".into());
    } else {
        argv.splice(0..0, ["sudo".to_string(), "-n".to_string()]);
    }
    match hc::run(&argv, Duration::from_secs(30), None) {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => {
            let err = String::from_utf8_lossy(&o.stderr).into_owned();
            let text = if err.is_empty() { String::from_utf8_lossy(&o.stdout).into_owned() } else { err };
            Err(format!("无法{action} {}：{}", device.process_unit, crate::devcall::strip(&text)))
        }
        None => Err(format!("无法{action} {}：超时", device.process_unit)),
    }
}

/// 等待重启后的 Mihomo 控制接口可用。
fn wait_controller(device: &ClashDevice) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = String::new();
    while Instant::now() < deadline {
        match controller(device, "GET", "/version", None) {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = e;
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    Err(format!("Clash 控制接口启动超时：{last}"))
}

fn read_target(path: &str, privileged: bool) -> R<String> {
    crate::clash_ops::read_text(path, privileged)
}

fn run_ok(argv: &[&str], seconds: u64) -> Option<std::process::Output> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    hc::run(&argv, Duration::from_secs(seconds), None).filter(|o| o.status.success())
}

/// 非提权时原子写入 0600；提权时按原属主与权限经 sudo install 再 mv 替换。
fn write_target(path: &str, text: &str, privileged: bool) -> Result<(), String> {
    if !privileged {
        return crate::util::atomic_write(Path::new(path), text.as_bytes(), 0o600).map_err(|e| crate::util::os_error(&e, None));
    }
    let Some(status) = run_ok(&["sudo", "-n", "stat", "-c", "%u %g %a", "--", path], 10) else {
        return Err(format!("无法读取目标配置权限：{path}"));
    };
    let base = std::env::var("TMPDIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/tmp".into());
    let temporary = format!("{base}/hf-clash-{}", &pyos::uuid4_hex()[..8]);
    fs::write(&temporary, text).map_err(|e| crate::util::os_error(&e, None))?;
    let name = pyos::basename(path);
    let parent = pyos::dirname(path);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let staged_name = format!(".{name}.hf-{}-{nanos}", std::process::id());
    let staged = if parent.is_empty() { staged_name } else { format!("{parent}/{staged_name}") };
    let stdout = String::from_utf8_lossy(&status.stdout).into_owned();
    let fields: Vec<&str> = stdout.split_whitespace().collect();
    let result = (|| {
        let [uid, gid, mode] = fields[..] else { return Err("not enough values to unpack".to_string()) };
        if run_ok(&["sudo", "-n", "install", "-o", uid, "-g", gid, "-m", mode, &temporary, &staged], 20).is_none() {
            return Err(format!("无法写入目标配置：{path}"));
        }
        if run_ok(&["sudo", "-n", "mv", "-f", "--", &staged, path], 20).is_none() {
            return Err(format!("无法替换目标配置：{path}"));
        }
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    let argv: Vec<String> = ["sudo", "-n", "rm", "-f", "--", &staged].iter().map(|s| s.to_string()).collect();
    let _ = hc::run(&argv, Duration::from_secs(10), None);
    result
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = crate::pyjson::dumps_indent(value, 2) + "\n";
    crate::util::atomic_write(path, text.as_bytes(), 0o600).map_err(|e| crate::util::os_error(&e, None))
}

/// 拿到锁时返回打开的文件（持有到丢弃）。
fn try_lock(path: &Path) -> Result<Option<fs::File>, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| crate::util::os_error(&e, None))?;
    }
    let file = fs::OpenOptions::new().append(true).create(true).open(path).map_err(|e| crate::util::os_error(&e, None))?;
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    Ok(Some(file))
}

/// 追加一行审计记录（超过 512 KiB 时按保留期压缩）。
fn audit(name: &str, event: &str, details: Vec<(&str, Value)>) {
    let path = clash::clash_state("audit.jsonl");
    let mut row = Map::new();
    row.insert("time".into(), json!(pyos::now()));
    row.insert("device".into(), json!(name));
    row.insert("event".into(), json!(event));
    for (k, v) in details {
        row.insert(k.into(), v);
    }
    let Ok(Some(_lock)) = try_lock_blocking(&clash::clash_state("audit.lock")) else { return };
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).open(&path) {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        let _ = f.write_all((crate::pyjson::dumps(&Value::Object(row)) + "\n").as_bytes());
    }
    if fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        compact_audit(&path);
    }
}

fn try_lock_blocking(path: &Path) -> Result<Option<fs::File>, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| crate::util::os_error(&e, None))?;
    }
    let file = fs::OpenOptions::new().append(true).create(true).open(path).map_err(|e| crate::util::os_error(&e, None))?;
    use std::os::unix::io::AsRawFd;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    Ok(Some(file))
}

/// 成功记录保留 90 天，失败与回退保留一年。
fn compact_audit(path: &Path) {
    let now = pyos::now();
    let Ok(text) = fs::read_to_string(path) else { return };
    let mut kept = Vec::new();
    for line in text.lines() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        let event = row.get("event").filter(|v| crate::config::truthy(v)).map(pyos::py_str).unwrap_or_default();
        let at = match row.get("time") {
            None => now,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(now),
            _ => continue,
        };
        let failure = event.contains("failed") || event.contains("rollback");
        if now - at <= if failure { 365.0 * 86400.0 } else { 90.0 * 86400.0 } {
            kept.push(crate::pyjson::dumps(&Value::Object(row)));
        }
    }
    let text = if kept.is_empty() { String::new() } else { kept.join("\n") + "\n" };
    let _ = crate::util::atomic_write(path, text.as_bytes(), 0o600);
}

fn backup_versions(name: &str) -> Vec<String> {
    let dir = clash::clash_state(&format!("backups/{name}"));
    let mut out: Vec<String> = fs::read_dir(&dir)
        .map(|it| {
            it.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.reverse();
    out.into_iter().map(|n| format!("{}/{n}", dir.to_string_lossy())).collect()
}

// ---- rollback ----

fn rollback(config: &clash::ClashSettings, name: &str, version: i128) -> R<String> {
    let Some(device) = config.device(name) else { return Err(Fail::Error(format!("没有登记 Clash 设备 {name}"))) };
    if !config.enabled || device.mode != "managed" || device.adapter != "clash-verge" {
        return Err(Fail::Error(format!("{name} 当前没有启用 HB 的 Clash 管理")));
    }
    if crate::config::load_node().name != name {
        return Err(Fail::Error("首版只允许在目标设备本机回退配置".into()));
    }
    let backups = backup_versions(name);
    if !(1 <= version && version <= backups.len() as i128) {
        return Err(Fail::Error(format!("{name} 没有第 {version} 个可回退版本")));
    }
    let directory = backups[(version - 1) as usize].clone();
    let index = clash::load_json(Path::new(&format!("{directory}/index.json")));
    if index.is_empty() {
        return Err(Fail::Error("备份目录缺少恢复映射".into()));
    }
    let mut previous: Vec<(String, String)> = Vec::new();
    for label in index.keys() {
        let path = format!("{directory}/{label}.yaml");
        if !clash::exists_312(&path).map_err(|_| Fail::Fatal(format!("无法检查 {path} 是否存在")))? {
            return Err(Fail::Error(format!("备份缺少 {label} 配置")));
        }
        previous.push((label.clone(), read_target(&path, false)?));
    }
    // 只用于类型核对与摘要，别名共用对象不影响结果。
    let candidate = crate::yaml_load::load_shared(&previous[0].1).map_err(|e| crate::clash_ops::yaml_fail(e, "备份配置的 YAML 无效："))?;
    if !candidate.is_object() {
        return Err(Fail::Error("备份配置无效".into()));
    }
    let loaded = previous.iter().find(|(l, t)| l == "runtime" && !t.is_empty()).map(|(_, t)| t.clone()).unwrap_or_else(|| previous[0].1.clone());
    let mut current = Vec::new();
    for (label, target) in clash::apply_targets(device) {
        if label.is_empty() {
            continue;
        }
        let privileged = device.service_mode && label == "runtime";
        current.push((label, target.clone(), read_target(&target, privileged)?));
    }
    if current.is_empty() {
        return Err(Fail::Error(format!("{name} 没有可应用的 Clash 配置路径")));
    }
    // 目标路径：index.json 中的值按文本读取。
    let targets: Vec<(String, String)> = index.iter().map(|(k, v)| (k.clone(), pyos::py_str(v))).collect();
    let attempt = (|| -> Result<(), String> {
        for (label, target) in &targets {
            let Some((_, text)) = previous.iter().find(|(l, _)| l == label) else { continue };
            write_target(target, text, device.service_mode && label == "runtime")?;
        }
        if device.process_mode != "api" {
            process_control(device, "restart")?;
            wait_controller(device)?;
        }
        controller(device, "PUT", "/configs?force=true", Some(&json!({"payload": loaded})))?;
        Ok(())
    })();
    if let Err(exc) = attempt {
        for (label, target, text) in &current {
            write_target(target, text, device.service_mode && *label == "runtime").map_err(Fail::Error)?;
        }
        let _ = (|| -> Result<(), String> {
            if device.process_mode != "api" {
                process_control(device, "restart")?;
                wait_controller(device)?;
            }
            let restored = current.iter().find(|(l, _, _)| *l == "runtime").map(|(_, _, t)| t.clone()).unwrap_or_else(|| current[0].2.clone());
            controller(device, "PUT", "/configs?force=true", Some(&json!({"payload": restored})))?;
            Ok(())
        })();
        audit(name, "rollback_failed", vec![("error", json!(exc)), ("backup", json!(directory))]);
        return Err(Fail::Error(format!("回退失败，已恢复当前配置：{exc}")));
    }
    let mut state = clash::device_state_pub(name);
    state.insert("digest".into(), json!(clash::digest(&candidate)));
    state.insert("rolled_back_at".into(), json!(pyos::now()));
    state.insert("backup".into(), json!(directory));
    write_json(&clash::clash_state(&format!("devices/{name}.json")), &Value::Object(state)).map_err(Fail::Error)?;
    audit(name, "rollback", vec![("backup", json!(directory))]);
    Ok(format!("已恢复 {name} 的上一份备份"))
}

// ---- scene ----

fn infer_scene(device: &ClashDevice) -> (String, Vec<String>) {
    let mut evidence = Vec::new();
    let text = |argv: &[&str]| run_ok(argv, 4).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let mut ssid = String::new();
    if let Some(out) = text(&["nmcli", "-t", "-f", "ACTIVE,SSID", "dev", "wifi"]) {
        if let Some(line) = clash_lines(&out).into_iter().find(|l| l.starts_with("yes:")) {
            ssid = line.split_once(':').map(|(_, r)| r.to_string()).unwrap_or_default();
        }
    }
    if !ssid.is_empty() {
        evidence.push(format!("SSID {ssid}"));
        if device.office_ssids.contains(&ssid) {
            return ("office".into(), evidence);
        }
    }
    let domain_text = clash::casefold(&text(&["resolvectl", "domain"]).unwrap_or_default());
    for suffix in &device.office_dns_suffixes {
        let hit = domain_text.contains(suffix.as_str());
        evidence.push(format!("DNS 后缀 {suffix} {}", if hit { "匹配" } else { "未匹配" }));
        if hit {
            return ("office".into(), evidence);
        }
    }
    let route_text = text(&["ip", "route", "show", "default"]).unwrap_or_default();
    for gateway in &device.office_gateways {
        let hit = route_text.contains(gateway.as_str());
        evidence.push(format!("网关 {gateway} {}", if hit { "匹配" } else { "未匹配" }));
        if hit {
            return ("office".into(), evidence);
        }
    }
    (if ssid.is_empty() { "unknown" } else { "home" }.into(), evidence)
}

/// 按行切分的常见分隔符（换行已统一为 \n）。
fn clash_lines(text: &str) -> Vec<String> {
    text.split(['\n', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'])
        .map(String::from)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .skip_while(|l| l.is_empty())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn get_str(value: &Value, key: &str) -> Result<Option<Value>, String> {
    match value {
        Value::Object(m) => Ok(m.get(key).cloned()),
        other => Err(format!("'{}' object has no attribute 'get'", type_name(other))),
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn scene(config: &clash::ClashSettings, name: &str) -> R<String> {
    let Some(device) = config.device(name).filter(|d| !d.selector.is_empty()) else { return Ok("没有配置场景 selector".into()) };
    if !config.enabled || device.mode != "managed" {
        return Err(Fail::Error(format!("{name} 当前不是可管理的 Clash 设备")));
    }
    if crate::config::load_node().name != name {
        return Err(Fail::Error("首版只允许在目标设备本机切换场景".into()));
    }
    let (scene, evidence) = infer_scene(device);
    if scene == "unknown" {
        let text = if evidence.is_empty() { "没有网络证据".to_string() } else { evidence.join("；") };
        return Ok(format!("场景未确认：{text}"));
    }
    let option = if scene == "office" { device.office_option.clone() } else { device.home_option.clone() };
    let state_path = clash::clash_state(&format!("scenes/{name}.json"));
    let state = clash::load_json(&state_path);
    if state.get("scene") == Some(&json!(scene)) && state.get("option") == Some(&json!(option)) {
        return Ok(format!("场景 {scene} 已生效"));
    }
    let selector = format!("/proxies/{}", device.selector);
    let mut previous = Value::Object(Map::new());
    let attempt = (|| -> Result<(), String> {
        previous = controller(device, "GET", &selector, None)?;
        controller(device, "PUT", &selector, Some(&json!({"name": option})))?;
        let current = controller(device, "GET", &selector, None)?;
        // 回复不是对象时直接报错，不回退 selector（以 \0 开头标记）。
        if get_str(&current, "now").map_err(|e| format!("\u{0}{e}"))? != Some(json!(option)) {
            return Err("selector 回读不一致".into());
        }
        Ok(())
    })();
    if let Err(e) = attempt {
        if let Some(raw) = e.strip_prefix('\u{0}') {
            return Err(Fail::Error(raw.to_string()));
        }
        match get_str(&previous, "now") {
            Ok(Some(Value::String(old))) if !old.is_empty() => {
                let _ = controller(device, "PUT", &selector, Some(&json!({"name": old})));
            }
            Ok(_) => {}
            Err(attr) => return Err(Fail::Error(attr)),
        }
        return Err(Fail::Error(e));
    }
    let mut row = Map::new();
    row.insert("scene".into(), json!(scene));
    row.insert("option".into(), json!(option));
    row.insert("evidence".into(), json!(evidence));
    row.insert("time".into(), json!(pyos::now()));
    write_json(&state_path, &Value::Object(row)).map_err(Fail::Error)?;
    audit(name, "scene", vec![("scene", json!(scene)), ("option", json!(option)), ("evidence", json!(evidence))]);
    Ok(format!("场景 {scene} 已切换到 {option}"))
}

// ---- 探针与 DNS 验收 ----

/// TCP、HTTP(S) 或 DNS 探针；耗时按毫秒取整。`strict` 时无法识别的 HTTP 结果报错（Fail::Fatal）。
pub(crate) fn probe(p: &clash::ClashProbe, strict: bool) -> R<Report> {
    let mut report = Report::new();
    let start = Instant::now();
    let host_of = |target: &str| -> String {
        crate::pyurl::urlsplit(&format!("//{target}"))
            .ok()
            .map(|parts| {
                let hostinfo = parts.netloc.rsplit_once('@').map(|(_, h)| h.to_string()).unwrap_or(parts.netloc.clone());
                match hostinfo.split_once('[') {
                    Some((_, b)) => b.split(']').next().unwrap_or("").to_lowercase(),
                    None => hostinfo.split(':').next().unwrap_or("").to_lowercase(),
                }
            })
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| target.to_string())
    };
    let port = if p.port != 0 { p.port as u16 } else { 443 };
    let result: Result<(), &'static str> = match p.kind.as_str() {
        "tcp" => tcp_connect(&host_of(&p.target), port, p.timeout),
        "http" | "https" => match pyhttp::urlopen(&Request::get(&p.target, &[("User-Agent", "herdr-bevy/clash")], p.timeout)) {
            Ok(resp) if resp.status >= 400 => Err("OSError"),
            Ok(_) => Ok(()),
            Err(Error::Unsupported) if strict => return Err(Fail::Fatal(format!("{} 的探测遇到本程序无法处理的 HTTP 结果", p.name))),
            Err(e) => Err(if matches!(e, Error::Unsupported) { "OSError" } else { e.type_name() }),
        },
        _ => resolve_only(&p.target, port),
    };
    match result {
        Ok(()) => {
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            report.add(true, &format!("{} 通过（{ms:.0} ms）", p.name));
        }
        Err(name) => report.add(false, &format!("{} 失败：{name}", p.name)),
    }
    Ok(report)
}

fn gai(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, &'static str> {
    use std::net::ToSocketAddrs;
    if host.contains('\0') || !host.is_ascii() {
        return Err("UnicodeError");
    }
    (host, port).to_socket_addrs().map(|a| a.collect()).map_err(|_| "gaierror")
}

fn tcp_connect(host: &str, port: u16, timeout: f64) -> Result<(), &'static str> {
    let addrs = gai(host, port)?;
    let mut last = "OSError";
    for addr in addrs {
        match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs_f64(timeout.max(0.001))) {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = match e.raw_os_error() {
                    Some(libc::ECONNREFUSED) => "ConnectionRefusedError",
                    Some(libc::ECONNRESET) => "ConnectionResetError",
                    Some(libc::ECONNABORTED) => "ConnectionAbortedError",
                    Some(libc::ETIMEDOUT) => "TimeoutError",
                    None if e.kind() == std::io::ErrorKind::TimedOut => "TimeoutError",
                    _ => "OSError",
                }
            }
        }
    }
    Err(last)
}

fn resolve_only(host: &str, port: u16) -> Result<(), &'static str> {
    gai(host, port).map(|_| ())
}

/// 表单编码：空格写成 `+`，其余保留字符写成 %XX。
fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out += &format!("%{b:02X}"),
        }
    }
    out
}

fn fake_address(value: &str) -> bool {
    let Ok(addr) = value.parse::<std::net::IpAddr>() else { return false };
    let addr = match addr {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map(std::net::IpAddr::V4).unwrap_or(std::net::IpAddr::V6(v6)),
        v4 => v4,
    };
    match addr {
        std::net::IpAddr::V4(v4) => (u32::from(v4) >> 17) == (u32::from(std::net::Ipv4Addr::new(198, 18, 0, 0)) >> 17),
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0
        }
    }
}

fn dns_addresses(device: &ClashDevice, name: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for kind in ["A", "AAAA"] {
        let data = controller(device, "GET", &format!("/dns/query?name={}&type={kind}", quote_plus(name)), None)?;
        let answers = get_str(&data, "Answer").map_err(|e| format!("\u{0}{e}"))?;
        let answers = match answers {
            Some(Value::Array(a)) => a,
            Some(v) if !crate::config::truthy(&v) => vec![],
            None => vec![],
            Some(Value::Object(m)) => m.keys().map(|k| json!(k)).collect(),
            Some(Value::String(t)) => t.chars().map(|c| json!(c.to_string())).collect(),
            Some(other) => return Err(format!("\u{0}'{}' object is not iterable", type_name(&other))),
        };
        for answer in answers {
            if let Value::Object(m) = &answer {
                if let Some(d) = m.get("data").filter(|d| crate::config::truthy(d)) {
                    out.push(pyos::py_str(d));
                }
            }
        }
    }
    Ok(out)
}

fn hostname_of(url: &str) -> String {
    crate::pyurl::urlsplit(url)
        .ok()
        .map(|parts| {
            let hostinfo = parts.netloc.rsplit_once('@').map(|(_, h)| h.to_string()).unwrap_or(parts.netloc.clone());
            match hostinfo.split_once('[') {
                Some((_, b)) => b.split(']').next().unwrap_or("").to_lowercase(),
                None => hostinfo.split(':').next().unwrap_or("").to_lowercase(),
            }
        })
        .unwrap_or_default()
}

fn matches_domain(host: &str, root: &str) -> bool {
    let host = clash::casefold(host);
    let host = host.trim_end_matches('.');
    host == root || host.ends_with(&format!(".{root}"))
}

/// 核对舰队 `.hf` 别名与内网探针没有落入 fake-IP。Err 表示核对无法进行。
fn dns_verify(device: &ClashDevice, config: &clash::ClashSettings, fleet: &crate::config::Fleet) -> Result<Report, String> {
    let mut report = Report::new();
    let me = crate::config::load_node().name;
    let mut seen: Vec<&str> = Vec::new();
    let check = |report: &mut Report, name: &str, prefix: &str, company: bool| -> Result<(), String> {
        match dns_addresses(device, name) {
            Err(e) if e.starts_with('\u{0}') => return Err(e[1..].to_string()),
            Err(e) => report.add(false, &format!("{prefix}DNS 查询 {name} 失败：{e}")),
            Ok(addresses) => {
                let bad: Vec<String> = addresses.iter().filter(|a| fake_address(a)).cloned().collect();
                if company {
                    let text = if addresses.is_empty() {
                        "未解析到内网地址".to_string()
                    } else if !bad.is_empty() {
                        format!("仍解析到 fake-IP：{}", bad.join(", "))
                    } else {
                        "解析结果正常".into()
                    };
                    report.add(!addresses.is_empty() && bad.is_empty(), &format!("{name} {text}"));
                } else {
                    let text = if bad.is_empty() { "未落入 fake-IP".to_string() } else { format!("仍解析到 fake-IP：{}", bad.join(", ")) };
                    report.add(bad.is_empty(), &format!("{name} {text}"));
                }
            }
        }
        Ok(())
    };
    for host in fleet.hosts() {
        if seen.contains(&host.name.as_str()) {
            continue;
        }
        seen.push(&host.name);
        if host.name == me {
            continue;
        }
        check(&mut report, &format!("{}.hf", host.name), "", false)?;
    }
    let roots: Vec<&String> = config.networks.iter().filter(|n| n.kind == "app_connector").flat_map(|n| n.domains.iter()).collect();
    let mut names: Vec<String> = Vec::new();
    for item in &config.probes {
        if ["http", "https", "dns"].contains(&item.kind.as_str()) {
            let host = if item.kind == "dns" { item.target.clone() } else { hostname_of(&item.target) };
            if !host.is_empty() && roots.iter().any(|r| matches_domain(&host, r)) && !names.contains(&host) {
                names.push(host);
            }
        }
    }
    for name in names {
        check(&mut report, &name, "内网 ", true)?;
    }
    Ok(report)
}

/// verify --live：静态、资源、隔离（未加 --static 时）之后，再做 DNS 验收与业务探针。
pub(crate) fn live_checks(device: &ClashDevice, config: &clash::ClashSettings, fleet: &crate::config::Fleet, report: &mut Report) -> R<()> {
    report.extend(dns_verify(device, config, fleet).map_err(Fail::Error)?);
    for item in &config.probes {
        report.extend(probe(item, true)?);
    }
    Ok(())
}

// ---- apply ----

fn committed_version() -> Result<String, String> {
    if !crate::fleetgit::is_repo() {
        return Err("Clash 自动应用需要 Git 配置仓库".into());
    }
    let status = crate::fleetgit::git(&["status", "--porcelain"], false, 60)?;
    if !crate::devcall::strip(&status.stdout).is_empty() {
        return Err("配置仓库有未提交修改，先审阅并提交".into());
    }
    let version = crate::fleetgit::head();
    if version.is_empty() {
        return Err("配置仓库没有提交".into());
    }
    Ok(version)
}

/// 按一次应用建立备份目录（0700），保存目标文件与恢复映射，只留最近 5 份。
fn save_backup(name: &str, targets: &[(&'static str, String, String)]) -> Result<String, String> {
    let os = |e: std::io::Error| crate::util::os_error(&e, None);
    let parent = clash::clash_state(&format!("backups/{name}"));
    fs::create_dir_all(&parent).map_err(os)?;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).map_err(os)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let directory = parent.join(nanos.to_string());
    fs::create_dir(&directory).map_err(os)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(os)?;
    let mut index = Map::new();
    for (label, target, text) in targets {
        crate::util::atomic_write(&directory.join(format!("{label}.yaml")), text.as_bytes(), 0o600).map_err(os)?;
        index.insert(label.to_string(), json!(target));
    }
    write_json(&directory.join("index.json"), &Value::Object(index))?;
    let mut versions: Vec<PathBuf> = fs::read_dir(&parent).map_err(os)?.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    versions.sort();
    versions.reverse();
    for old in versions.iter().skip(5) {
        for child in fs::read_dir(old).map_err(os)?.flatten() {
            let _ = fs::remove_file(child.path());
        }
        fs::remove_dir(old).map_err(os)?;
    }
    Ok(directory.to_string_lossy().into_owned())
}

fn loaded_rule_key(row: &Map<String, Value>) -> (String, String, String) {
    let text = |key: &str| row.get(key).filter(|v| crate::config::truthy(v)).map(pyos::py_str).unwrap_or_default();
    let kind = match row.get("type").map(pyos::py_str).unwrap_or_default().as_str() {
        "Domain" => "DOMAIN",
        "DomainSuffix" => "DOMAIN-SUFFIX",
        "DomainWildcard" => "DOMAIN-WILDCARD",
        "IPCIDR" => "IP-CIDR",
        "IPCIDR6" => "IP-CIDR6",
        _ => "",
    };
    let (payload, proxy) = (text("payload"), text("proxy"));
    if kind.is_empty() || payload.is_empty() || proxy.is_empty() {
        return (text("type"), payload, proxy);
    }
    (kind.into(), payload, proxy)
}

fn text_rule_key(rule: &str) -> (String, String, String) {
    let mut fields: Vec<String> = rule.split(',').map(String::from).collect();
    while fields.len() < 3 {
        fields.push(String::new());
    }
    (fields[0].clone(), fields[1].clone(), fields[2].clone())
}

/// 写入并加载候选配置；回读、DNS 或探针失败时恢复原文件。
fn install(name: &str, device: &ClashDevice, config: &clash::ClashSettings, fleet: &crate::config::Fleet, candidate: &Value, report: &mut Report) -> R<String> {
    let targets = clash::apply_targets(device);
    if targets.is_empty() {
        return Err(Fail::Error(format!("{name} 没有可应用的 Clash 配置路径")));
    }
    let mut previous = Vec::new();
    for (label, target) in targets {
        let privileged = device.service_mode && label == "runtime";
        let text = read_target(&target, privileged)?;
        previous.push((label, target, text));
    }
    let backup = save_backup(name, &previous).map_err(Fail::Error)?;
    let text = yaml_dump::safe_dump(candidate, 80);
    let attempt = (|| -> Result<(), String> {
        if device.process_mode != "api" {
            process_control(device, "stop")?;
        }
        for (label, target, _) in &previous {
            write_target(target, &text, device.service_mode && *label == "runtime")?;
        }
        if device.process_mode != "api" {
            process_control(device, "start")?;
            wait_controller(device)?;
        }
        controller(device, "PUT", "/configs?force=true", Some(&json!({"payload": text})))?;
        let rules = controller(device, "GET", "/rules", None)?;
        let loaded = match get_str(&rules, "rules")? {
            None => vec![],
            Some(Value::Array(a)) => a,
            Some(Value::Object(m)) => m.keys().map(|k| json!(k)).collect(),
            Some(Value::String(t)) => t.chars().map(|c| json!(c.to_string())).collect(),
            Some(other) => return Err(format!("'{}' object is not iterable", type_name(&other))),
        };
        let keys: Vec<(String, String, String)> = loaded.iter().filter_map(|r| r.as_object()).map(loaded_rule_key).collect();
        if !crate::clash_ops::managed_rules(config).iter().map(|r| text_rule_key(r)).all(|k| keys.contains(&k)) {
            return Err("Mihomo 回读没有加载全部舰队放行规则".into());
        }
        let dns = dns_verify(device, config, fleet)?;
        if !dns.ok {
            return Err(dns.message());
        }
        for item in &config.probes {
            let probe_report = probe(item, false).map_err(|_| "OSError".to_string())?;
            report.lines.extend(probe_report.lines.clone());
            if !probe_report.ok {
                return Err(probe_report.message());
            }
        }
        Ok(())
    })();
    if let Err(exc) = attempt {
        for (label, target, old) in &previous {
            write_target(target, old, device.service_mode && *label == "runtime").map_err(Fail::Error)?;
        }
        let _ = (|| -> Result<(), String> {
            if device.process_mode != "api" {
                process_control(device, "restart")?;
                wait_controller(device)?;
            }
            let restored = previous.iter().find(|(l, _, _)| *l == "runtime").map(|(_, _, t)| t.clone()).unwrap_or_else(|| previous[0].2.clone());
            controller(device, "PUT", "/configs?force=true", Some(&json!({"payload": restored})))?;
            Ok(())
        })();
        audit(name, "apply_failed", vec![("error", json!(exc)), ("backup", json!(backup))]);
        return Err(Fail::Error(format!("应用失败，已恢复原配置：{exc}")));
    }
    Ok(backup)
}

fn apply(fleet: &crate::config::Fleet, config: &clash::ClashSettings, name: &str, verify_first: bool) -> R<Report> {
    let Some(device) = config.device(name) else { return Err(Fail::Error(format!("没有登记 Clash 设备 {name}"))) };
    if !config.enabled {
        return Err(Fail::Error("Clash 网络配置尚未启用".into()));
    }
    if device.mode != "managed" || device.adapter != "clash-verge" {
        return Err(Fail::Error(format!("{name} 当前不是 HB 可管理的 Clash Verge 设备")));
    }
    if device.profile.is_empty() {
        return Err(Fail::Error(format!("{name} 没有绑定加密 profile")));
    }
    if crate::config::load_node().name != name {
        return Err(Fail::Error("首版只允许在目标设备本机应用配置".into()));
    }
    let version = committed_version().map_err(Fail::Error)?;
    let (candidate, insecure) = crate::clash_ops::load_candidate(device, config)?;
    if insecure {
        return Err(Fail::Error("拒绝应用明文 profile；先执行 hb clash import".into()));
    }
    let mut report = crate::clash_ops::static_verify(&candidate, config)?;
    if !report.ok {
        return Ok(report);
    }
    // 资源与隔离验证失败时只追加说明行，report.ok 不变。
    let data = clash::tailscale_status();
    let mut resources = Report::new();
    for (net, row) in clash::network_status(config, &data) {
        let detail = row.get("detail").map(pyos::py_str).unwrap_or_default();
        resources.add(row.get("online").is_some_and(crate::config::truthy), &format!("{net}：{detail}"));
    }
    report.lines.extend(resources.lines);
    if !resources.ok {
        return Ok(report);
    }
    if verify_first {
        let isolated = isolated_verify(device, &candidate)?;
        report.lines.extend(isolated.lines);
        if !isolated.ok {
            return Ok(report);
        }
    }
    let backup = install(name, device, config, fleet, &candidate, &mut report)?;
    let digest = clash::digest(&candidate);
    let subscription = config.subscriptions.iter().find(|s| s.profile == device.profile).map(|s| s.name.clone()).unwrap_or_default();
    let mut state = Map::new();
    state.insert("version".into(), json!(version));
    state.insert("digest".into(), json!(digest));
    state.insert("applied_at".into(), json!(pyos::now()));
    state.insert("backup".into(), json!(backup));
    state.insert("rules".into(), json!(crate::clash_ops::managed_rules(config)));
    state.insert("subscription".into(), json!(subscription));
    write_json(&clash::clash_state(&format!("devices/{name}.json")), &Value::Object(state)).map_err(Fail::Error)?;
    audit(name, "apply", vec![("version", json!(version)), ("digest", json!(digest))]);
    report.add(true, &format!("已应用配置版本 {}", &version[..version.len().min(8)]));
    Ok(report)
}

// ---- inspect ----

const CLASH_SCRIPT: &str = r#"
ps -axo comm= 2>/dev/null | sed 's#.*/##' | grep -i -E '^(verge-)?mihomo|clash' | sort -u | sed 's/^/running=/'
for n in mihomo verge-mihomo clash-meta clash clash-verge; do
  command -v "$n" >/dev/null 2>&1 && echo "installed=$n"
done
ls /Applications 2>/dev/null | grep -i -E 'clash|mihomo' | sed 's/\.app$//; s/^/installed=/'
for f in "$HOME/.config/mihomo/config.yaml" "$HOME/.config/clash/config.yaml" \
  "$HOME/.local/share/io.github.clash-verge-rev.clash-verge-rev/clash-verge.yaml" \
  "$HOME/Library/Application Support/io.github.clash-verge-rev.clash-verge-rev/clash-verge.yaml"; do
  [ -r "$f" ] || continue
  echo "config=$f"
  sed -n 's/^mixed-port: *\([0-9]*\).*/port=\1/p; s/^mode: *\([A-Za-z]*\).*/mode=\1/p' "$f" | head -2
  break
done
exit 0
"#;
/// 检测本机端口是否在监听：优先 `hb internal port-check`，没有可用的 hb 时退回 `nc -z`。
fn port_script(port: u128) -> String {
    format!("{}{}hf_port_open 127.0.0.1 {port} 2 >/dev/null 2>&1 && echo listening=yes\n", crate::provision::FIND, crate::internal::port_open_fn())
}

struct ClashState {
    device: String,
    error: String,
    installed: Vec<String>,
    running: Vec<String>,
    config: String,
    port: u128,
    mode: String,
    listening: bool,
}

fn parse_clash(device: &str, text: &str) -> Result<ClashState, String> {
    let mut state = ClashState { device: device.into(), error: String::new(), installed: vec![], running: vec![], config: String::new(), port: 0, mode: String::new(), listening: false };
    for line in crate::roles::splitlines(text) {
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        match key {
            "running" if !state.running.iter().any(|r| r == value) => state.running.push(value.into()),
            "installed" if !state.installed.iter().any(|r| r == value) => state.installed.push(value.into()),
            "config" => state.config = value.into(),
            // 端口认 Unicode 十进制数字；上标等其余数字字符无法解析，报错。
            "port" if !value.is_empty() && value.chars().all(|c| c.is_numeric()) => {
                let digits: Option<Vec<u32>> = value.chars().map(crate::args::py_decimal).collect();
                let port = digits.and_then(|d| d.iter().try_fold(0u128, |acc, x| acc.checked_mul(10)?.checked_add(*x as u128)));
                match port {
                    Some(p) => state.port = p,
                    None => return Err(format!("{device} 回报的 Clash 端口 {value} 无法解析")),
                }
            }
            "mode" => state.mode = value.into(),
            "listening" => state.listening = true,
            _ => {}
        }
    }
    Ok(state)
}

fn inspect(as_json: bool) -> R<String> {
    let fleet = crate::config::load_fleet().map_err(Fail::Fatal)?;
    let connected = crate::roles::connected_machines();
    let local = crate::config::load_node().name;
    let names: Vec<String> = fleet.hosts().map(|n| n.name.clone()).collect();
    let mut rows: Vec<Result<ClashState, String>> = Vec::new();
    for chunk in names.chunks(6) {
        let batch: Vec<Result<ClashState, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|name| {
                    let (fleet, connected, local) = (&fleet, &connected, &local);
                    scope.spawn(move || {
                        let (text, error) = crate::residue::read(fleet, name, CLASH_SCRIPT, connected, local, 20);
                        if !error.is_empty() {
                            return Ok(ClashState { device: name.clone(), error, installed: vec![], running: vec![], config: String::new(), port: 0, mode: String::new(), listening: false });
                        }
                        let mut state = parse_clash(name, &text)?;
                        if state.port != 0 {
                            let (probe, _) = crate::residue::read(fleet, name, &port_script(state.port), connected, local, 20);
                            state.listening = probe.contains("listening=yes");
                        }
                        Ok(state)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("盘点线程")).collect()
        });
        rows.extend(batch);
    }
    let rows: Vec<ClashState> = rows.into_iter().collect::<Result<_, _>>().map_err(Fail::Fatal)?;
    if as_json {
        let data: Vec<Value> = rows
            .iter()
            .map(|r| {
                let mut m = Map::new();
                m.insert("device".into(), json!(r.device));
                m.insert("error".into(), json!(r.error));
                m.insert("installed".into(), json!(r.installed));
                m.insert("running".into(), json!(r.running));
                m.insert("config".into(), json!(r.config));
                m.insert("port".into(), serde_json::from_str(&r.port.to_string()).unwrap_or(json!(0)));
                m.insert("mode".into(), json!(r.mode));
                m.insert("listening".into(), json!(r.listening));
                Value::Object(m)
            })
            .collect();
        return Ok(crate::pyjson::dumps_indent(&Value::Array(data), 2));
    }
    let mut lines = vec!["各设备 Clash 现状（只读）".to_string()];
    for row in &rows {
        if !row.error.is_empty() {
            lines.push(format!("{}：无法读取 · {}", row.device, row.error));
        } else if row.installed.is_empty() && row.running.is_empty() && row.config.is_empty() {
            lines.push(format!("{}：未安装", row.device));
        } else {
            let state = if row.running.is_empty() { "未运行".to_string() } else { format!("运行中（{}）", row.running.join(", ")) };
            let port = if row.port != 0 { format!("端口 {}{}", row.port, if row.listening { "可连接" } else { "不通" }) } else { "端口未知".into() };
            let mode = if row.mode.is_empty() { "未知" } else { &row.mode };
            let config = if row.config.is_empty() { "未找到配置" } else { &row.config };
            lines.push(format!("{}：{state} · {port} · 模式 {mode} · {config}", row.device));
        }
    }
    Ok(lines.join("\n"))
}

// ---- 命令行 ----

fn parser(action: &str) -> crate::args::Parser {
    use crate::args::{Arg, Parser};
    let target = Arg::positional("target", "").metavar("设备");
    match action {
        "inspect" => Parser { prog: "hb clash inspect", description: "", args: vec![Arg::flag(&["--json"], "json", "")] },
        "rollback" => Parser { prog: "hb clash rollback", description: "", args: vec![target, Arg::option(&["--version"], "version", "").int()] },
        "apply" => Parser {
            prog: "hb clash apply",
            description: "",
            args: vec![target, Arg::flag(&["--skip-isolated"], "skip_isolated", "仅供故障排查，跳过临时内核验证")],
        },
        _ => Parser { prog: "hb clash scene", description: "", args: vec![target] },
    }
}

/// int(text)：十进制（允许首尾空白、正负号与数字间单个下划线）；超出范围或非 ASCII 数字时返回 None。
fn py_int(text: &str) -> Option<i128> {
    let t = text.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(d) => (-1, d),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    digits.replace('_', "").parse::<i128>().ok().map(|v| sign * v)
}

/// `hb clash apply/rollback/scene`：args 是动作之后的参数。
pub fn main(action: &str, args: &[std::ffi::OsString]) -> i32 {
    let m = match parser(action).parse(args) {
        Ok(m) => m,
        Err(crate::args::Exit::Code(code)) => return code,
    };
    let version = match m.value("version") {
        None => 1,
        Some(v) => match py_int(v) {
            Some(n) => n,
            // 超出 128 位的整数：直接说明。
            None => {
                eprintln!("hb: 回退版本 {} 超出范围", v.trim());
                return 1;
            }
        },
    };
    if action == "inspect" {
        crate::config::hold_warnings();
        return match inspect(m.flag("json")) {
            Ok(text) => {
                crate::config::release_warnings(true);
                println!("{text}");
                0
            }
            Err(e) => {
                crate::config::release_warnings(true);
                eprintln!("hb: {}", e.text());
                1
            }
        };
    }
    let (fleet, config) = match clash::load() {
        Ok(found) => found,
        Err(e) => {
            crate::config::release_warnings(true);
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let name = crate::clash_ops::device_name(&fleet, m.value("target").unwrap_or(""));
    let lock = clash::clash_state(&format!("{}/{name}.lock", if action == "scene" { "scenes" } else { "devices" }));
    let result = match try_lock(&lock) {
        Err(e) => Err(Fail::Error(e)),
        Ok(None) if action == "scene" => Err(Fail::Error(format!("{name} 已有 Clash 场景任务在运行"))),
        Ok(None) => Err(Fail::Error(format!("{name} 已有 Clash 应用或回退任务在运行"))),
        Ok(Some(_guard)) => match action {
            "scene" => scene(&config, &name).map(|t| (t, 0)),
            "apply" => apply(&fleet, &config, &name, !m.flag("skip_isolated")).map(|r| (r.message(), if r.ok { 0 } else { 1 })),
            _ => rollback(&config, &name, version).map(|t| (t, 0)),
        },
    };
    match result {
        Ok((text, code)) => {
            crate::config::release_warnings(true);
            println!("{text}");
            code
        }
        Err(e) => {
            crate::config::release_warnings(true);
            eprintln!("hb: {}", e.text());
            1
        }
    }
}

// ---- 守护进程的定时任务 ----

/// 定时任务的失败：不退避的错误（守护进程记“Clash 定时任务失败”），
/// 以及 YAML 读出本程序值模型之外的结果（不写状态，只记日志）。
pub(crate) enum TickFail {
    Crash(String),
}

/// 换算成浮点数：数字或数字文本，缺省时用 default；其余报错。
fn tick_float(value: Option<&Value>, default: f64) -> Result<f64, TickFail> {
    match value {
        None => Ok(default),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(Value::String(s)) => crate::devcall::strip(s).parse::<f64>().map_err(|_| TickFail::Crash(format!("could not convert string to float: {}", pyos::py_repr(&json!(s))))),
        Some(other) => Err(TickFail::Crash(format!("float() argument must be a string or a real number, not '{}'", type_name(other)))),
    }
}

/// 换算成整数：整数、布尔或整数文本；其余报错。
fn tick_int(value: Option<&Value>) -> Result<i64, TickFail> {
    match value {
        None => Ok(0),
        Some(Value::Number(n)) if n.is_i64() => Ok(n.as_i64().unwrap_or(0)),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0).trunc() as i64),
        Some(Value::Bool(b)) => Ok(*b as i64),
        Some(Value::String(s)) => crate::devcall::strip(s)
            .parse::<i64>()
            .map_err(|_| TickFail::Crash(format!("invalid literal for int() with base 10: {}", pyos::py_repr(&json!(s))))),
        Some(other) => Err(TickFail::Crash(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", type_name(other)))),
    }
}

/// 周期检查当前设备的场景；失败时按 1、5、15、30 分钟退避。
pub(crate) fn auto_tick(config: &clash::ClashSettings, me: &str) -> Result<String, TickFail> {
    let Some(device) = config.device(me) else { return Ok(String::new()) };
    if !config.enabled || !device.auto || device.selector.is_empty() {
        return Ok(String::new());
    }
    let state_path = clash::clash_state(&format!("scenes/{me}.json"));
    let state = clash::load_json(&state_path);
    let now = pyos::now();
    if tick_float(state.get("next_attempt"), 0.0)? > now {
        return Ok(String::new());
    }
    let lock = clash::clash_state(&format!("scenes/{me}.lock"));
    let result = match try_lock(&lock) {
        Err(e) => Err(Fail::Error(e)),
        Ok(None) => Err(Fail::Error(format!("{me} 已有 Clash 场景任务在运行"))),
        Ok(Some(_guard)) => scene(config, me),
    };
    match result {
        Ok(message) => {
            let mut previous = clash::load_json(&state_path);
            if previous.is_empty() {
                previous = state;
            }
            previous.insert("failures".into(), json!(0));
            previous.insert("next_attempt".into(), json!(0));
            previous.insert("last_error".into(), json!(""));
            previous.insert("time".into(), json!(now));
            write_json(&state_path, &Value::Object(previous)).map_err(TickFail::Crash)?;
            Ok(message)
        }
        // 切换失败：记下原因并退避，连续失败时间隔逐次加长。
        Err(e) => {
            let exc = e.text();
            let failures = tick_int(state.get("failures"))? + 1;
            const DELAYS: [f64; 4] = [60.0, 300.0, 900.0, 1800.0];
            let next = now + DELAYS[((failures - 1).max(0) as usize).min(3)];
            let mut row = state.clone();
            row.insert("failures".into(), json!(failures));
            row.insert("next_attempt".into(), json!(next));
            row.insert("last_error".into(), json!(exc));
            row.insert("time".into(), json!(now));
            write_json(&state_path, &Value::Object(row)).map_err(TickFail::Crash)?;
            audit(me, "scene_failed", vec![("error", json!(exc)), ("failures", json!(failures))]);
            Ok(format!("场景自动切换失败：{exc}"))
        }
    }
}

/// 规则被客户端重新生成覆盖时，在当前配置上补回已应用过的覆盖层。
fn guard(fleet: &crate::config::Fleet, config: &clash::ClashSettings, name: &str) -> Result<String, TickFail> {
    let fail = |e: String| Err(TickFail::Crash(e));
    let Some(device) = config.device(name) else { return Ok(String::new()) };
    if !device.guard || !config.enabled {
        return Ok(String::new());
    }
    if device.mode != "managed" || device.adapter != "clash-verge" || crate::config::load_node().name != name {
        return Ok(String::new());
    }
    let state = clash::device_state_pub(name);
    let managed = crate::clash_ops::managed_rules(config);
    if !state.get("version").is_some_and(crate::config::truthy)
        || state.get("rolled_back_at").is_some_and(crate::config::truthy)
        || state.get("rules") != Some(&json!(managed))
    {
        return Ok(String::new());
    }
    // 控制器访问失败时退避（以 \u{1} 开头标记）；回复不是对象时不退避。
    let reply = controller(device, "GET", "/rules", None).map_err(|e| TickFail::Crash(format!("\u{1}{e}")))?;
    let loaded = match get_str(&reply, "rules") {
        Err(e) => return fail(e),
        Ok(None) => vec![],
        Ok(Some(Value::Array(a))) => a,
        Ok(Some(Value::Object(m))) => m.keys().map(|k| json!(k)).collect(),
        Ok(Some(Value::String(t))) => t.chars().map(|c| json!(c.to_string())).collect(),
        Ok(Some(other)) => return fail(format!("'{}' object is not iterable", type_name(&other))),
    };
    let present: Vec<(String, String, String)> = loaded.iter().filter_map(Value::as_object).map(loaded_rule_key).collect();
    let missing: Vec<String> = managed.iter().filter(|r| !present.contains(&text_rule_key(r))).cloned().collect();
    if missing.is_empty() {
        return Ok(String::new());
    }
    // 修复：以当前配置为底，保留客户端刚刷新的节点，不回退到旧的加密快照。
    let backoff = |e: String| TickFail::Crash(format!("\u{1}{e}"));
    let paths = clash::adapter_paths(device);
    let pick = |key: &str| paths.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let runtime = pick("runtime_file");
    let source = if runtime.is_empty() { pick("config_file") } else { runtime.clone() };
    let privileged = device.service_mode && source == runtime;
    let text = if privileged {
        clash::read_text(&source, true).map_err(|_| backoff(format!("无法读取需要提权的配置：{source}")))?
    } else {
        match fs::read(&source) {
            // 内容不是 UTF-8 时退避。
            Ok(bytes) => clash::universal_newlines(String::from_utf8(bytes).map_err(|e| backoff(crate::yaml_load::utf8_error_text(e.as_bytes())))?),
            Err(e) => return Err(backoff(crate::util::os_error(&e, Some(Path::new(&source))))),
        }
    };
    // YAML 无效时原样记为失败说明并退避；读出值模型之外的结果时
    // 不改动任何状态，只记日志。
    let base = match crate::yaml_load::load(&text) {
        Ok(v) => v,
        Err(crate::yaml_load::Error::Yaml(e)) => return Err(backoff(e)),
        Err(crate::yaml_load::Error::Unsupported(e)) => return Err(TickFail::Crash(format!("受管规则修复未执行：{e}"))),
    };
    if !base.is_object() {
        return Err(backoff("当前 Clash 配置不是完整配置表".into()));
    }
    let lift = |r: Fail| backoff(r.text());
    let candidate = crate::clash_ops::render(&base, config).map_err(lift)?;
    let mut report = crate::clash_ops::static_verify(&candidate, config).map_err(lift)?;
    let data = clash::tailscale_status();
    let mut resources = Report::new();
    for (net, row) in clash::network_status(config, &data) {
        let detail = row.get("detail").map(pyos::py_str).unwrap_or_default();
        resources.add(row.get("online").is_some_and(crate::config::truthy), &format!("{net}：{detail}"));
    }
    let isolated = isolated_verify(device, &candidate).map_err(lift)?;
    let (resources_ok, isolated_ok) = (resources.ok, isolated.ok);
    report.lines.extend(resources.lines);
    report.lines.extend(isolated.lines);
    if !(report.ok && resources_ok && isolated_ok) {
        return Err(backoff(report.message()));
    }
    let backup = install(name, device, config, fleet, &candidate, &mut report).map_err(lift)?;
    let mut row = state.clone();
    row.insert("digest".into(), json!(clash::digest(&candidate)));
    row.insert("backup".into(), json!(backup));
    row.insert("repaired_at".into(), json!(pyos::now()));
    write_json(&clash::clash_state(&format!("devices/{name}.json")), &Value::Object(row)).map_err(backoff)?;
    audit(name, "guard_repair", vec![("missing", json!(missing)), ("backup", json!(backup))]);
    Ok(format!("已补回 {} 条受管规则", missing.len()))
}

/// 周期检查受管规则；失败时按 5、15、30 分钟退避。
pub(crate) fn guard_tick(fleet: &crate::config::Fleet, config: &clash::ClashSettings, me: &str) -> Result<String, TickFail> {
    let Some(device) = config.device(me) else { return Ok(String::new()) };
    if !config.enabled || !device.guard {
        return Ok(String::new());
    }
    let state_path = clash::clash_state(&format!("guard/{me}.json"));
    let state = clash::load_json(&state_path);
    let now = pyos::now();
    if tick_float(state.get("next_attempt"), 0.0)? > now {
        return Ok(String::new());
    }
    let lock = clash::clash_state(&format!("devices/{me}.lock"));
    let result = match try_lock(&lock) {
        Err(e) => Err(TickFail::Crash(format!("\u{1}{e}"))),
        Ok(None) => return Ok(String::new()),
        Ok(Some(_held)) => guard(fleet, config, me),
    };
    let message = match result {
        Ok(m) => m,
        Err(TickFail::Crash(e)) if e.starts_with('\u{1}') => {
            let exc = &e['\u{1}'.len_utf8()..];
            let failures = tick_int(state.get("failures"))? + 1;
            const DELAYS: [f64; 3] = [300.0, 900.0, 1800.0];
            let delay = DELAYS[((failures - 1).max(0) as usize).min(2)];
            let row = json!({"failures": failures, "next_attempt": now + delay, "last_error": exc, "time": now});
            write_json(&state_path, &row).map_err(TickFail::Crash)?;
            audit(me, "guard_failed", vec![("error", json!(exc)), ("failures", json!(failures))]);
            return Ok(format!("受管规则修复失败：{exc}"));
        }
        Err(other) => return Err(other),
    };
    if state.get("failures").is_some_and(crate::config::truthy) {
        write_json(&state_path, &json!({"failures": 0, "next_attempt": 0, "last_error": "", "time": now})).map_err(TickFail::Crash)?;
    }
    Ok(message)
}

// ---- 角色变更 ----

/// 应用或回滚指定设备（带设备锁）：返回（是否成功，报告文字）；Err 是失败说明。
pub(crate) fn role_change(install: bool, name: &str) -> Result<(bool, String), String> {
    let fleet = crate::config::load_fleet()?;
    let Some(config) = fleet.clash.clone() else { return Err("fleet.toml 的 [clash] 无效，请先修正".into()) };
    // 只读设备由合成订阅更新，角色变更不碰旧覆盖层的 apply 和 rollback。
    if config.device(name).is_some_and(|d| d.mode == "read_only") {
        return Ok((true, if install { "只读 Clash 设备由合成订阅更新，不应用旧覆盖层 profile" } else { "只读 Clash 设备没有应用过旧覆盖层 profile，无需回退" }.into()));
    }
    let lock = clash::clash_state(&format!("devices/{name}.lock"));
    let result = match try_lock(&lock)? {
        None => return Err(format!("{name} 已有 Clash 应用或回退任务在运行")),
        Some(_guard) if install => apply(&fleet, &config, name, true).map(|r| (r.ok, r.message())),
        Some(_guard) => rollback(&config, name, 1).map(|t| (true, t)),
    };
    #[allow(unreachable_patterns)]
    match result {
        Ok(v) => Ok(v),
        Err(Fail::Error(e)) => Err(e),
        Err(_) => Err("Clash 配置的写法超出本程序支持的范围，未做改动".into()),
    }
}
