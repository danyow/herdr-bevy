//! `hb latency-auth source-keys|source-remove|apply`：延迟探测的专用密钥与 authorized_keys 受管区块。
//! 区块内容的格式固定，控制端会回读比对行数。

use std::ffi::OsString;
use std::fs;
use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::{paths, pyjson, util};

pub const AUTH_SCHEMA: i64 = 1;
const BEGIN: &str = "# >>> herdr-fleet 延迟探测授权（由 hf 管理）>>>";
const END: &str = "# <<< herdr-fleet 延迟探测授权 <<<";
// 受限目标入口用 POSIX sh 实现（与 latency-target 同协议）。
const TARGET_SCRIPT: &str = concat!(
    r#"[ -z "$SSH_ORIGINAL_COMMAND" ] || exit 2; n=0; "#,
    r#"while [ "$n" -lt 10000 ] && IFS= read -r l; do n=$((n+1)); case "$l" in "#,
    r#"__hf_latency_exit__) exit 0;; "#,
    r#"__hf_latency_bandwidth__) dd if=/dev/zero bs=65536 count=4 2>/dev/null; "#,
    r#"printf "\n__hf_latency_bandwidth_done__\n";; "#,
    r#"*) printf "%s\n" "$l";; "#,
    r#"esac; done"#,
);
const JUMP_BASE: &str = "restrict,command=\"false\",port-forwarding,no-agent-forwarding,no-pty,no-user-rc,no-X11-forwarding";

fn target_options() -> String {
    let command = format!("sh -c '{TARGET_SCRIPT}'").replace('"', "\\\"");
    format!("restrict,command=\"{command}\",no-agent-forwarding,no-port-forwarding,no-pty,no-user-rc,no-X11-forwarding")
}

pub(crate) enum Failure {
    /// 执行失败：输出 `hb: …`，退出 1。
    Runtime(String),
    /// 参数或取值无效：输出一行说明，退出 1。
    Value(String),
}

impl Failure {
    /// 说明文字。
    pub(crate) fn message(self) -> String {
        match self {
            Failure::Runtime(m) | Failure::Value(m) => m,
        }
    }
}

fn runtime(message: impl Into<String>) -> Failure {
    Failure::Runtime(message.into())
}

fn value(message: impl Into<String>) -> Failure {
    Failure::Value(message.into())
}

/// 校验并规范化 OpenSSH 公钥。
pub fn public_key(text: &str, ed25519: bool) -> Result<String, String> {
    let trimmed = text.trim();
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if trimmed.contains('\n') || trimmed.contains('\r') || fields.len() < 2 {
        return Err("需要一行 OpenSSH 公钥".into());
    }
    let (kind, encoded) = (fields[0], fields[1]);
    let allowed = ["ssh-ed25519", "ssh-rsa", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521"];
    if (ed25519 && kind != "ssh-ed25519") || !allowed.contains(&kind) {
        return Err("不支持的 SSH 公钥类型".into());
    }
    let padded = format!("{encoded}{}", "=".repeat((4 - encoded.len() % 4) % 4));
    let blob = STANDARD.decode(padded.as_bytes()).map_err(|_| "SSH 公钥编码无效".to_string())?;
    let length = blob.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize).unwrap_or(0);
    let name = blob.get(4..4 + length).unwrap_or(&[]);
    let payload = blob.get(4 + length..).unwrap_or(&[]);
    if name != kind.as_bytes() || payload.is_empty() {
        return Err("SSH 公钥类型与内容不符".into());
    }
    if kind == "ssh-ed25519" && (payload.len() != 36 || payload[..4] != [0, 0, 0, 32]) {
        return Err("Ed25519 公钥长度无效".into());
    }
    Ok(format!("{kind} {}", STANDARD.encode(&blob)))
}

pub fn key_dir() -> PathBuf {
    paths::home().join(".ssh").join("hf-latency")
}

fn chmod(path: &Path, mode: u32) -> std::io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

pub(crate) fn ensure_keypair(name: &str) -> Result<String, Failure> {
    let directory = key_dir();
    fs::create_dir_all(&directory).map_err(|e| runtime(e.to_string()))?;
    chmod(&directory, 0o700).map_err(|e| runtime(e.to_string()))?;
    let private = directory.join(name);
    let public = directory.join(format!("{name}.pub"));
    let to_value = |text: String| public_key(&text, true).map_err(value);
    if let Ok(meta) = fs::symlink_metadata(&private) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(runtime(format!("{} 不是普通私钥文件", private.display())));
        }
        chmod(&private, 0o600).map_err(|e| runtime(e.to_string()))?;
        if !public.exists() {
            let output = Command::new("ssh-keygen").args(["-y", "-f"]).arg(&private).stdin(Stdio::null()).output();
            match output {
                Ok(o) if o.status.success() => {
                    let text = String::from_utf8_lossy(&o.stdout).trim().to_string() + "\n";
                    util::atomic_write(&public, text.as_bytes(), 0o644).map_err(|e| runtime(e.to_string()))?;
                }
                _ => return Err(runtime(format!("无法读取已有探测私钥 {}", private.display()))),
            }
        }
        chmod(&public, 0o644).map_err(|e| runtime(e.to_string()))?;
        return to_value(fs::read_to_string(&public).map_err(|e| runtime(e.to_string()))?);
    }
    if public.exists() {
        return Err(runtime(format!("{} 存在但私钥缺失，请先 revoke 后重新 generate", public.display())));
    }
    let output = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", &format!("herdr-bevy latency {name}"), "-f"])
        .arg(&private)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| runtime(format!("生成探测密钥失败：{e}")))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(runtime(format!("生成探测密钥失败：{}", if detail.is_empty() { "ssh-keygen 执行失败".into() } else { detail })));
    }
    chmod(&private, 0o600).map_err(|e| runtime(e.to_string()))?;
    chmod(&public, 0o644).map_err(|e| runtime(e.to_string()))?;
    to_value(fs::read_to_string(&public).map_err(|e| runtime(e.to_string()))?)
}

pub(crate) fn remove_source_keys() -> Result<bool, Failure> {
    let directory = key_dir();
    let Ok(meta) = fs::symlink_metadata(&directory) else { return Ok(false) };
    if meta.file_type().is_symlink() {
        return Err(runtime(format!("{} 是符号链接，拒绝删除", directory.display())));
    }
    fs::remove_dir_all(&directory).map_err(|e| runtime(e.to_string()))?;
    Ok(true)
}

fn valid_source(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn validate_permits(values: &Value) -> Result<Vec<String>, Failure> {
    let list = values.as_array().ok_or_else(|| value("jump_keys.permits 应为目标地址列表"))?;
    let mut permits: Vec<String> = Vec::new();
    for item in list {
        let text = item.as_str().filter(|t| t.contains(':')).ok_or_else(|| value("permitopen 必须是 host:port"))?;
        let (host, port) = text.rsplit_once(':').unwrap();
        let host = host.strip_prefix('[').unwrap_or(host);
        let host = host.strip_suffix(']').unwrap_or(host);
        let host_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "_.:%-".contains(c));
        let port_ok = !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) && port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p));
        if !host_ok || !port_ok {
            return Err(value("permitopen 必须是有效的 host:port"));
        }
        let port: u32 = port.parse().unwrap();
        let normalized = if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        if !permits.contains(&normalized) {
            permits.push(normalized);
        }
    }
    Ok(permits)
}

fn keys(row: &Value, fields: &[&str]) -> bool {
    row.as_object().is_some_and(|o| o.len() == fields.len() && fields.iter().all(|f| o.contains_key(*f)))
}

/// 从公开密钥请求生成确定性、去重的授权区块（block_for）。
pub(crate) fn block_for(request: &Value) -> Result<String, Failure> {
    if request.get("schema").and_then(Value::as_i64) != Some(AUTH_SCHEMA) {
        return Err(value("不支持的延迟授权协议"));
    }
    let empty = Value::Array(vec![]);
    let targets = request.get("target_keys").unwrap_or(&empty);
    let jumps = request.get("jump_keys").unwrap_or(&empty);
    let (Some(targets), Some(jumps)) = (targets.as_array(), jumps.as_array()) else {
        return Err(value("target_keys 与 jump_keys 应为列表"));
    };
    let mut lines = Vec::new();
    let mut seen: Vec<(String, String, Vec<String>)> = Vec::new();
    let options = target_options();
    for row in targets {
        if !keys(row, &["source", "key"]) {
            return Err(value("target_keys 条目格式错误"));
        }
        let key = public_key(row["key"].as_str().ok_or_else(|| value("探测公钥应为字符串"))?, true).map_err(value)?;
        let source = row["source"].as_str().filter(|s| valid_source(s)).ok_or_else(|| value("探测公钥来源名无效"))?;
        let marker = (source.to_string(), key.clone(), vec![]);
        if !seen.contains(&marker) {
            lines.push(format!("{options} {key} hf-latency-target:{source}"));
            seen.push(marker);
        }
    }
    for row in jumps {
        if !keys(row, &["source", "key", "permits"]) {
            return Err(value("jump_keys 条目格式错误"));
        }
        let key = public_key(row["key"].as_str().ok_or_else(|| value("探测公钥应为字符串"))?, true).map_err(value)?;
        let source = row["source"].as_str().filter(|s| valid_source(s)).ok_or_else(|| value("跳板公钥来源名无效"))?;
        let permits = validate_permits(&row["permits"])?;
        let marker = (source.to_string(), key.clone(), permits.clone());
        if !permits.is_empty() && !seen.contains(&marker) {
            let mut parts = vec![JUMP_BASE.to_string()];
            parts.extend(permits.iter().map(|p| format!("permitopen=\"{p}\"")));
            lines.push(format!("{} {key} hf-latency-jump:{source}", parts.join(",")));
            seen.push(marker);
        }
    }
    if lines.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("{BEGIN}\n{}\n{END}\n", lines.join("\n")))
}

/// 读取唯一的受管区块，返回（区块之前的内容，区块本身）。
fn split_managed(text: &str) -> Result<(String, String), Failure> {
    let (mut before, mut block) = (String::new(), String::new());
    let mut state = 0; // 0 区块前，1 区块中，2 区块后
    let mut seen = false;
    for line in text.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n']);
        if marker == BEGIN {
            if seen || state == 1 {
                return Err(runtime("延迟授权区块重复或嵌套"));
            }
            seen = true;
            state = 1;
        }
        match state {
            0 => before.push_str(line),
            1 => block.push_str(line),
            _ => {}
        }
        if marker == END {
            if state != 1 {
                return Err(runtime("延迟授权区块缺少开始标记"));
            }
            state = 2;
        }
    }
    if state == 1 {
        return Err(runtime("延迟授权区块缺少结束标记"));
    }
    Ok((before, block))
}

fn replace_block(text: &str, block: &str) -> Result<String, Failure> {
    let (mut before, current) = split_managed(text)?;
    if current == block {
        return Ok(text.to_string());
    }
    let suffix = &text[before.len() + current.len()..];
    if !block.is_empty() && !before.is_empty() && !before.ends_with('\n') {
        before.push('\n');
    }
    Ok(before + block + suffix)
}

pub(crate) fn reconcile(request: &Value) -> Result<(PathBuf, usize), Failure> {
    let block = block_for(request)?;
    let ssh = paths::home().join(".ssh");
    let path = ssh.join("authorized_keys");
    fs::create_dir_all(&ssh).map_err(|e| runtime(e.to_string()))?;
    chmod(&ssh, 0o700).map_err(|e| runtime(e.to_string()))?;
    let guard = ssh.join(".authorized_keys.hf-latency.lock");
    let _lock = util::lock_exclusive(&guard, true).map_err(|e| runtime(e.to_string()))?;
    let current = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(runtime(e.to_string())),
    };
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(runtime(format!("{} 必须是普通授权文件", path.display())));
        }
    }
    let updated = replace_block(&current, &block)?;
    if updated != current {
        let mode = fs::metadata(&path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
        util::atomic_write(&path, updated.as_bytes(), mode).map_err(|e| runtime(e.to_string()))?;
    }
    // 报错带上文件名，例如区块为空且文件不存在时 chmod 失败。
    chmod(&path, 0o600).map_err(|e| runtime(util::os_error(&e, Some(&path))))?;
    let observed = fs::read_to_string(&path).map_err(|e| runtime(util::os_error(&e, Some(&path))))?;
    let (_, managed) = split_managed(&observed)?;
    if managed != block {
        return Err(runtime("延迟授权写入后的回读内容不一致"));
    }
    let lines = if block.is_empty() { 0 } else { block.lines().count() };
    Ok((path, lines))
}

fn parser() -> Parser {
    Parser {
        prog: "hb latency-auth",
        description: "",
        args: vec![Arg::subcommand("auth_action", &["source-keys", "source-remove", "apply"])],
    }
}

pub fn main(args: &[OsString]) -> i32 {
    let matches = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let result = match matches.value("auth_action").unwrap_or("") {
        "source-keys" => ensure_keypair("target").and_then(|t| {
            let j = ensure_keypair("jump")?;
            Ok(json!({"target_key": t, "jump_key": j}))
        }),
        "source-remove" => remove_source_keys().map(|r| json!({"removed": r})),
        _ => {
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            serde_json::from_str::<Value>(&line)
                .map_err(|e| value(format!("请求不是 JSON：{e}")))
                .and_then(|request| reconcile(&request))
                .map(|(path, lines)| json!({"path": path.to_string_lossy(), "lines": lines}))
        }
    };
    match result {
        Ok(output) => {
            println!("{}", pyjson::dumps(&output));
            0
        }
        Err(Failure::Runtime(message)) => {
            eprintln!("hb: {message}");
            1
        }
        Err(Failure::Value(message)) => {
            eprintln!("hb latency-auth: {message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";

    #[test]
    fn keys_and_blocks() {
        assert_eq!(public_key(&format!("{KEY} comment"), true).unwrap(), KEY);
        assert!(public_key("ssh-rsa AAAA", true).is_err());
        let request = json!({"schema": 1, "target_keys": [{"source": "a", "key": KEY}, {"source": "a", "key": KEY}],
                             "jump_keys": [{"source": "a", "key": KEY, "permits": ["h:22", "h:22", "::1:80"]}]});
        let block = match block_for(&request) { Ok(b) => b, Err(_) => panic!() };
        assert_eq!(block.lines().count(), 4);
        assert!(block.contains("permitopen=\"h:22\",permitopen=\"[::1]:80\""));
        assert!(matches!(block_for(&json!({"schema": 2})), Err(Failure::Value(_))));
        assert_eq!(match block_for(&json!({"schema": 1})) { Ok(b) => b, Err(_) => panic!() }, "");
    }

    #[test]
    fn replace_keeps_surroundings() {
        let block = format!("{BEGIN}\nx\n{END}\n");
        let out = match replace_block("a\nb", &block) { Ok(t) => t, Err(_) => panic!() };
        assert_eq!(out, format!("a\nb\n{block}"));
        let again = match replace_block(&format!("a\n{block}tail\n"), "") { Ok(t) => t, Err(_) => panic!() };
        assert_eq!(again, "a\ntail\n");
    }
}
