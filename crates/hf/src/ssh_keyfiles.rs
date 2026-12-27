//! 更新和核对 authorized_keys 中的 HB 授权区块。

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{paths, util};

pub const BEGIN: &str = "# >>> herdr-fleet SSH 授权（由 hf 管理）>>>";
pub const END: &str = "# <<< herdr-fleet SSH 授权 <<<";
const LEGACY_BEGIN: &str = "# >>> herdr-fleet 控制端公钥（由 hf 管理，请勿手改）>>>";
const LEGACY_END: &str = "# <<< herdr-fleet <<<";

fn permit(host: &str, port: i64) -> String {
    if host.contains(':') { format!("permitopen=\"[{host}]:{port}\"") } else { format!("permitopen=\"{host}:{port}\"") }
}

pub fn block_for(entries: &[(String, String)], forwards: &[(String, String, Vec<(String, i64)>)]) -> String {
    if entries.is_empty() && forwards.is_empty() {
        return String::new();
    }
    let mut out = format!("{BEGIN}\n");
    for (name, key) in entries {
        out += &format!("no-agent-forwarding {key} hf:{name}\n");
    }
    for (name, key, endpoints) in forwards {
        let permits = endpoints.iter().map(|(h, p)| permit(h, *p)).collect::<Vec<_>>().join(",");
        out += &format!("restrict,port-forwarding,command=\"false\",{permits} {key} hf-forward:{name}\n");
    }
    out + END + "\n"
}

/// 按密钥内容识别条目（忽略注释、名称和选项）。
fn fingerprints(text: &str) -> std::collections::BTreeSet<String> {
    let re = regex::Regex::new(r"(?:^|\s)(?:ssh-[a-z0-9-]+|ecdsa-[a-z0-9-]+)\s+([a-zA-Z0-9+/=]+)(?:\s|$)").unwrap();
    let mut found = std::collections::BTreeSet::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        // 逐个起点查找，避免相邻匹配互相吞掉分隔空白。
        let mut start = 0;
        while let Some(c) = re.captures_at(line, start) {
            let m = c.get(1).unwrap();
            let value = m.as_str();
            let padded = format!("{value}{}", "=".repeat((4 - value.len() % 4) % 4));
            if let Ok(blob) = STANDARD.decode(padded.as_bytes()) {
                found.insert(format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob))));
            }
            start = m.end();
        }
    }
    found
}

/// 拆成（手工内容，新区块，旧控制端区块），只识别完整标记行。
fn split(text: &str) -> Result<(String, String, String), String> {
    let mut parts = [String::new(), String::new(), String::new()];
    let mut block = 0;
    for line in text.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n']);
        if marker == BEGIN || marker == LEGACY_BEGIN {
            if block != 0 {
                return Err("授权文件中的 HB 区块嵌套".into());
            }
            block = if marker == BEGIN { 1 } else { 2 };
        }
        parts[block].push_str(line);
        if marker == END || marker == LEGACY_END {
            if block != if marker == END { 1 } else { 2 } {
                return Err("授权文件中的 HB 区块缺少起始标记".into());
            }
            block = 0;
        }
    }
    if block != 0 {
        return Err("授权文件中的 HB 区块缺少终止标记".into());
    }
    let [a, b, c] = parts;
    Ok((a, b, c))
}

/// 清除指定区块（^BEGIN\r?\n.*?^END(\r?\n|$)，多行模式）。
fn strip(text: &str, legacy: bool) -> Result<String, String> {
    split(text)?;
    let (begin, end) = if legacy { (LEGACY_BEGIN, LEGACY_END) } else { (BEGIN, END) };
    let pattern = format!(r"(?ms)^{}\r?\n.*?^{}(?:\r?\n|$)", regex::escape(begin), regex::escape(end));
    Ok(regex::Regex::new(&pattern).unwrap().replace_all(text, "").into_owned())
}

fn read_text(path: &Path) -> Result<String, String> {
    match fs::read(path) {
        // 含非 UTF-8 字节时宁可拒绝，也不能在写回时改动这些字节。
        Ok(b) => String::from_utf8(b).map_err(|_| format!("{} 含有非 UTF-8 内容，未修改", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(util::os_error(&e, Some(path))),
    }
}

fn atomic(path: &Path, text: &str) -> Result<(), String> {
    let dir = path.parent().unwrap();
    let tmp = dir.join(format!("tmp{}{}", std::process::id(), crate::work::now_nanos()));
    let result = (|| {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| util::os_error(&e, Some(path)))
}

/// 与 hb 授权投递共用锁文件，原子改写受管区块之外的内容。
pub fn edit_authorized(change: &dyn Fn(&str) -> String) -> Result<(), String> {
    let path = crate::paths::home().join(".ssh").join("authorized_keys");
    let dir = path.parent().unwrap();
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| util::os_error(&e, Some(dir)))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let guard = dir.join(".authorized_keys.hf-lock");
    check_file(&path, false)?;
    check_file(&guard, false)?;
    let _lock = util::lock_exclusive(&guard, true).map_err(|e| util::os_error(&e, Some(&guard)))?;
    check_file(&path, false)?;
    let current = read_text(&path)?;
    let updated = change(&current);
    if updated != current {
        atomic(&path, &updated)?;
    }
    Ok(())
}

fn overwrite_mount(path: &Path, before: &str, after: &str) -> Result<(), String> {
    let mut f = fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| util::os_error(&e, Some(path)))?;
    let mut current = Vec::new();
    f.read_to_end(&mut current).map_err(|e| util::os_error(&e, Some(path)))?;
    if current != before.as_bytes() {
        return Err("挂载授权文件被其他进程修改，请重试".into());
    }
    let write = |f: &mut fs::File, data: &[u8]| -> std::io::Result<()> {
        f.seek(SeekFrom::Start(0))?;
        f.write_all(data)?;
        f.set_len(data.len() as u64)?;
        f.sync_all()
    };
    if let Err(e) = write(&mut f, after.as_bytes()) {
        let _ = write(&mut f, before.as_bytes());
        return Err(util::os_error(&e, Some(path)));
    }
    Ok(())
}

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn account_name() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
    }
}

fn check_file(path: &Path, mount: bool) -> Result<(), String> {
    let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if is_link(path) || path.parent().is_some_and(is_link) {
        return Err(format!("{} 使用符号链接，请核对实际授权文件", path.display()));
    }
    match fs::metadata(path) {
        Ok(info) => {
            if !info.is_file() || info.nlink() != 1 {
                return Err(format!("{} 需要是独立的普通文件", path.display()));
            }
            if !mount && info.uid() != euid() {
                return Err(format!("{} 的所有者与受管账户不符", path.display()));
            }
        }
        Err(_) if mount => return Err(format!("找不到容器挂载文件 {}", path.display())),
        Err(_) => {}
    }
    Ok(())
}

/// 用当前管理连接的地址求值 sshd 的 Match 配置，并记录额外公钥入口（sshd_files）。
fn sshd_files(account: &str, home: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let defaults = vec![home.join(".ssh/authorized_keys"), home.join(".ssh/authorized_keys2")];
    let binary = crate::hc::which("sshd").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "/usr/sbin/sshd".into());
    let connection: Vec<String> = std::env::var("SSH_CONNECTION").unwrap_or_default().split_whitespace().map(str::to_string).collect();
    let (addr, local, port) = if connection.len() == 4 { (connection[0].clone(), connection[2].clone(), connection[3].clone()) } else { ("127.0.0.1".into(), "127.0.0.1".into(), "22".into()) };
    let context = format!("user={account},host={addr},addr={addr},laddr={local},lport={port}");
    let run = |extra: &[&str]| Command::new(&binary).args(["-T", "-C", &context]).args(extra).stdin(Stdio::null()).output();
    let mut output = match run(&[]) {
        Ok(o) => o,
        Err(_) => return (defaults, vec!["无法核对 sshd 的有效授权文件".into()]),
    };
    if !output.status.success() && String::from_utf8_lossy(&output.stderr).to_lowercase().contains("hostkeys") {
        // 普通账户无法读取系统主机私钥，临时公钥只用于本机打印配置。
        let dir = std::env::temp_dir().join(format!("hf-sshd-{}-{}", std::process::id(), crate::work::now_nanos()));
        if fs::create_dir(&dir).is_ok() {
            let key = dir.join("host");
            let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).stdin(Stdio::null()).output().is_ok_and(|o| o.status.success());
            if made {
                if let Ok(o) = run(&["-h", &key.to_string_lossy()]) {
                    output = o;
                }
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }
    if !output.status.success() {
        return (defaults, vec!["无法核对 sshd 的有效授权文件".into()]);
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let fields: std::collections::HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once(' ')).collect();
    let uid = euid().to_string();
    let paths: Vec<PathBuf> = fields
        .get("authorizedkeysfile")
        .unwrap_or(&"")
        .split_whitespace()
        .filter(|v| *v != "none")
        .map(|v| {
            let expanded = v.replace("%%", "\0").replace("%h", &home.to_string_lossy()).replace("%u", account).replace("%U", &uid).replace('\0', "%");
            home.join(expanded)
        })
        .collect();
    let mut issues = Vec::new();
    if fields.get("pubkeyauthentication").copied() != Some("yes") {
        issues.push("sshd 当前配置未启用普通公钥认证".into());
    }
    if fields.get("authorizedkeyscommand").copied().unwrap_or("none") != "none" {
        issues.push("需要核对 AuthorizedKeysCommand 的公钥".into());
    }
    if fields.get("trustedusercakeys").copied().unwrap_or("none") != "none" {
        issues.push("需要核对 SSH 用户证书授权".into());
    }
    (paths, issues)
}

fn inspect_container(mount: &Value, account: &str) -> Result<String, String> {
    let container = mount["container"].as_str().unwrap_or("");
    let out = Command::new("docker")
        .args(["inspect", "--type", "container", "--format", "{{json .Mounts}}", container])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| util::os_error(&e, None))?;
    if !out.status.success() {
        return Err(format!("无法核对容器 {container} 的实际挂载"));
    }
    let mounts: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let ok = mounts.as_array().into_iter().flatten().any(|row| {
        row["Type"] == "bind" && row["Source"] == mount["path"] && row["Destination"] == mount["inside"] && row["RW"] == Value::Bool(false)
    });
    if !ok {
        return Err(format!("{container} 的授权文件实际挂载与登记不符"));
    }
    let out = Command::new("docker")
        .args(["exec", "-u", account, container, "cat", mount["inside"].as_str().unwrap_or("")])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| util::os_error(&e, None))?;
    if !out.status.success() {
        return Err(format!("容器 {container} 无法以 {account} 读取 SSH 授权文件"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 接收端保存版本与摘要，防止延迟的旧请求把授权重新写回来。
fn revision(path: &Path, revision: i64, digest: &str, write: bool) -> Result<(), String> {
    let current = read_text(path)?;
    if !current.is_empty() {
        let saved: Value = serde_json::from_str(&current).map_err(|e| e.to_string())?;
        let saved_revision = saved["revision"].as_i64().unwrap_or(0);
        if saved_revision > revision || (saved_revision == revision && saved["digest"].as_str() != Some(digest)) {
            return Err(format!("授权文件已接受更新的策略版本 {saved_revision}"));
        }
    }
    if write {
        check_file(path, false)?;
        atomic(path, &crate::pyjson::dumps(&json!({"revision": revision, "digest": digest})))?;
    }
    Ok(())
}

/// 写入后从实际账号读取目标及其他授权文件，返回版本和受管区块摘要（reconcile）。
pub fn reconcile(request: &Value) -> Result<Value, String> {
    let mode = request["mode"].as_str().unwrap_or("");
    let account = request["account"].as_str().unwrap_or("");
    let mount = request.get("mount").filter(|m| !m.is_null());
    let expected = request["block"].as_str().unwrap_or("");
    let active = request["active"] == Value::Bool(true);
    let (path, paths, mut issues, observed) = if let Some(m) = mount {
        let observed = inspect_container(m, account)?;
        (PathBuf::from(m["path"].as_str().unwrap_or("")), vec![], vec![], Some(observed))
    } else {
        if account_name() != account {
            return Err(format!("当前身份与受管账户 {account} 不符"));
        }
        let home = paths::home();
        let path = home.join(".ssh/authorized_keys");
        let (paths, mut issues) = sshd_files(account, &home);
        if !paths.contains(&path) {
            issues.push("sshd 当前配置没有读取 ~/.ssh/authorized_keys".into());
        }
        (path, paths, issues, None)
    };
    check_file(&path, mount.is_some())?;
    let current = read_text(&path)?;
    if observed.as_ref().is_some_and(|o| *o != current) {
        return Err("容器看到的授权文件与宿主机不一致，请核对 bind mount".into());
    }
    if mode == "check" {
        split(&current)?;
        return Ok(json!({"issues": issues, "revision": request["revision"]}));
    }
    let dir = path.parent().unwrap();
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| util::os_error(&e, Some(dir)))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let guard = dir.join(format!(".{name}.hf-lock"));
    let fence = dir.join(format!(".{name}.hf-revision"));
    check_file(&guard, false)?;
    let _lock = util::lock_exclusive(&guard, true).map_err(|e| util::os_error(&e, Some(&guard)))?;
    check_file(&path, mount.is_some())?;
    check_file(&fence, false)?;
    revision(&fence, request["revision"].as_i64().unwrap_or(0), request["digest"].as_str().unwrap_or(""), mode == "apply")?;
    let current = read_text(&path)?;
    let (_, old, legacy) = split(&current)?;
    if mode == "apply" {
        let mut clean = strip(&current, false)?;
        if active {
            clean = strip(&clean, true)?;
        }
        let gap = if !clean.is_empty() && !expected.is_empty() && !clean.ends_with('\n') { "\n" } else { "" };
        let content = format!("{clean}{gap}{expected}");
        if content != current {
            if mount.is_some() { overwrite_mount(&path, &current, &content)? } else { atomic(&path, &content)? }
        }
    }
    let actual = match mount {
        Some(m) => inspect_container(m, account)?,
        None => read_text(&path)?,
    };
    let (manual, managed, remaining) = split(&actual)?;
    if managed != expected || (active && !remaining.is_empty()) {
        return Err("实际授权文件与当前策略不符".into());
    }
    let mut all_keys: std::collections::BTreeSet<String> = request["fingerprints"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
    all_keys.extend(fingerprints(&old));
    if active {
        all_keys.extend(fingerprints(&legacy));
    }
    let mut duplicates: std::collections::BTreeSet<String> = all_keys.intersection(&fingerprints(&manual)).cloned().collect();
    for other in &paths {
        if *other == path {
            continue;
        }
        match fs::read(other) {
            Ok(b) => duplicates.extend(all_keys.intersection(&fingerprints(&String::from_utf8_lossy(&b))).cloned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => issues.push(format!("无权核对另一个授权文件 {}", other.display())),
        }
    }
    if !duplicates.is_empty() {
        issues.push(format!("受管公钥还在其他授权入口：{}", duplicates.into_iter().collect::<Vec<_>>().join("、")));
    }
    let block: String = Sha256::digest(managed.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    Ok(json!({"issues": issues, "revision": request["revision"], "block": block}))
}

/// `hb internal ssh-keyfiles`：标准输入一行 JSON 请求，
/// 标准输出只返回结构化回执；失败时输出 {"error": …} 并退出 1。
pub fn internal_main(_args: &[String]) -> i32 {
    let mut input = String::new();
    let result = std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| util::os_error(&e, None))
        .and_then(|_| serde_json::from_str::<Value>(&input).map_err(|e| crate::pyjson::loads_error(&input, &e)))
        .and_then(|request| receipt(&request));
    match result {
        Ok(v) => {
            println!("{}", crate::pyjson::dumps(&v));
            0
        }
        Err(e) => {
            println!("{}", crate::pyjson::dumps(&json!({"error": e})));
            1
        }
    }
}

/// 请求缺少必需字段时拒绝，回执里写字段名；否则执行 reconcile。
fn receipt(request: &Value) -> Result<Value, String> {
    for key in ["mode", "account", "block", "revision"] {
        if request.get(key).is_none() {
            return Err(format!("'{key}'"));
        }
    }
    if request["mode"] != "check" {
        for key in ["digest", "active", "fingerprints"] {
            if request.get(key).is_none() {
                return Err(format!("'{key}'"));
            }
        }
    }
    reconcile(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_and_split() {
        let text = format!("manual\n{BEGIN}\nx\n{END}\n{LEGACY_BEGIN}\ny\n{LEGACY_END}\ntail");
        let (m, b, l) = split(&text).unwrap();
        assert_eq!((m.as_str(), b.lines().count(), l.lines().count()), ("manual\ntail", 3, 3));
        assert_eq!(strip(&text, false).unwrap(), format!("manual\n{LEGACY_BEGIN}\ny\n{LEGACY_END}\ntail"));
        assert!(split(&format!("{BEGIN}\n")).is_err());
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";
        assert_eq!(fingerprints(&format!("no-agent-forwarding {key} hf:a\n# {key}\n")).len(), 1);
    }
}
