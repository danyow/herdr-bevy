//! hb 版本检查：读取公开发布仓库（HB_RELEASE_BASE 可覆盖）的 `latest/download/VERSION`，
//! 结果缓存到 `<状态目录>/release.json`，成功后 6 小时、失败后 30 分钟内不再访问远端。看板总览每 10 分钟调用一次。

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Fleet;

const OK_TTL: f64 = 6.0 * 3600.0;
const ERROR_TTL: f64 = 30.0 * 60.0;
const TIMEOUT: u64 = 20;

/// 发布仓库里最新版本的 VERSION 地址。
fn version_url() -> String {
    format!("{}/latest/download/VERSION", crate::upgrade::release_base())
}

/// VERSION 文件内容 → 版本号（去掉空白与前缀 v）；格式不对时为空。
pub fn parse_version(text: &str) -> String {
    let v = text.trim().trim_start_matches('v');
    let ok = !v.is_empty() && v.split('.').count() >= 2 && v.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if ok { v.to_string() } else { String::new() }
}

/// 在新会话里用 curl 读取 VERSION（没有控制终端，不会弹出任何提示）。
fn fetch_latest(url: &str) -> Result<String, String> {
    let mut command = Command::new("curl");
    command.args(["-fsSL", "--connect-timeout", "15", "--max-time", "18", "--", url]);
    // SAFETY: setsid 在 fork 之后、exec 之前调用，是异步信号安全的。
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            // 调用方（看板、守护进程）退出时让 curl 也退出，不残留。
            #[cfg(target_os = "linux")]
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let Some(out) = crate::hc::run_command(command, Duration::from_secs(TIMEOUT), None) else {
        return Err(format!("读取发布版本超时（{TIMEOUT}s）"));
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let reason = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
        let code = out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "-1".into());
        return Err(if reason.is_empty() { format!("curl 退出码 {code}") } else { reason });
    }
    let latest = parse_version(&String::from_utf8_lossy(&out.stdout));
    if latest.is_empty() {
        return Err("发布仓库返回的版本号格式不对".into());
    }
    Ok(latest)
}

fn cache_path() -> std::path::PathBuf {
    crate::paths::state_dir().join("release.json")
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(v) if crate::config::truthy(v) => crate::pyos::py_str(v),
        _ => String::new(),
    }
}

/// 返回 (最新版本, 错误)；缓存未过期时不访问远端。
pub fn status(_fleet: &Fleet, now: f64) -> (String, String) {
    let url = version_url();
    let cache = std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let same = cache.get("source") == Some(&Value::String(url.clone()));
    if same {
        let checked = match cache.get("checked_at") {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) if !s.is_empty() => s.trim().parse().unwrap_or(0.0),
            Some(Value::Bool(b)) => *b as i64 as f64,
            _ => 0.0,
        };
        let age = now - checked;
        let ttl = if cache.get("error").is_some_and(crate::config::truthy) { ERROR_TTL } else { OK_TTL };
        if (0.0..ttl).contains(&age) {
            return (text(cache.get("latest")), text(cache.get("error")));
        }
    }
    let (latest, error) = match fetch_latest(&url) {
        Ok(latest) => (latest, String::new()),
        // 失败时保留上次读到的版本，避免网络抖动让提示忽隐忽现。
        Err(e) => (if same { text(cache.get("latest")) } else { String::new() }, if e.is_empty() { "读取失败".into() } else { e }),
    };
    let data = json!({"source": url, "latest": latest, "error": error, "checked_at": now});
    // 写不了缓存只是下次再查一次。
    let _ = crate::util::atomic_write(&cache_path(), crate::pyjson::dumps(&data).as_bytes(), 0o600);
    (latest, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_file() {
        assert_eq!(parse_version("0.2.33\n"), "0.2.33");
        assert_eq!(parse_version("v0.2.33"), "0.2.33");
        assert_eq!(parse_version("<html>"), "");
        assert_eq!(parse_version(""), "");
    }
}
