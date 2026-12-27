//! 按需查询 MR/PR 的平台状态，与 Git 祖先证据分开保存。
//!
//! 令牌不写入项目与导出数据：GitHub 用已登录的 gh；GitLab 依次读 GITLAB_TOKEN（只用于 GITLAB_HOST，默认 gitlab.com）、hb 机密 gitlab-token:<主机>、
//! 旧工作台令牌文件（仅本人可读）、Git 凭据助手（不交互）；CNB 读 CNB_TOKEN 或 hb 机密 cnb-token。

use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::pyhttp::{self, Error, Request};

fn secret(name: &str) -> Option<String> {
    let data = crate::secret::load_secrets().ok()?;
    data.get(name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn gitlab_env_host(value: Option<String>) -> String {
    let value = value.unwrap_or_else(|| "gitlab.com".into());
    value.rsplit("://").next().unwrap_or("").trim_end_matches('/').to_string()
}

fn gitlab_token(host: &str) -> Option<String> {
    // 链接来自 agent 的工具输出，主机可能是任何人的：先确认是普通主机名。
    if !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c)) {
        return None;
    }
    // 环境变量没有写明属于哪台主机，只发给 GITLAB_HOST（默认 gitlab.com）。
    if let Some(t) = env("GITLAB_TOKEN").filter(|_| host.eq_ignore_ascii_case(&gitlab_env_host(env("GITLAB_HOST")))) {
        return Some(t);
    }
    if let Some(t) = secret(&format!("gitlab-token:{host}")) {
        return Some(t);
    }
    let argv: Vec<String> = ["git", "-c", "credential.interactive=false", "credential", "fill"].map(str::to_string).to_vec();
    let extra = [("GIT_TERMINAL_PROMPT", "0".to_string()), ("GIT_ASKPASS", "true".to_string()), ("SSH_ASKPASS", "true".to_string())];
    let out = crate::hc::run_env(&argv, Duration::from_secs(10), Some(&format!("protocol=https\nhost={host}\n\n")), "", &extra)?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| *k == "password").map(|(_, v)| v.to_string()).last()
}

fn sha(data: &Value, key: &str, field: &str) -> Value {
    data.get(key).filter(|v| crate::config::truthy(v)).and_then(|v| v.get(field)).cloned().unwrap_or(Value::Null)
}

fn get(data: &Value, key: &str) -> Value {
    data.get(key).cloned().unwrap_or(Value::Null)
}

fn unknown(reason: &str, now: f64) -> Value {
    json!({"state": "unknown", "reason": reason, "checked_at": now})
}

fn fetch_json(url: &str, headers: &[(&str, &str)]) -> Result<Value, Error> {
    let mut response = pyhttp::urlopen(&Request::get(url, headers, 15.0))?;
    let body = response.read_all()?;
    serde_json::from_slice(&body).map_err(|_| Error::Unsupported)
}

/// 查询一个 MR/PR 链接；Err 由 refresh 记为查询失败。
fn lookup(url: &str) -> Result<Value, String> {
    let now = crate::pyos::now();
    let github = Regex::new(r"^https://github\.com/([^/]+/[^/]+)/pull/(\d+)$").unwrap();
    let cnb = Regex::new(r"^https://cnb\.cool/(.+)/-/pulls/(\d+)$").unwrap();
    let gitlab = Regex::new(r"^https://([^/]+)/(.+?)/-/merge_requests/(\d+)$").unwrap();
    if let Some(c) = github.captures(url) {
        let argv = vec!["gh".to_string(), "api".into(), format!("repos/{}/pulls/{}", &c[1], &c[2])];
        let out = crate::hc::run(&argv, Duration::from_secs(30), None).ok_or("gh 不可用")?;
        if !out.status.success() {
            return Err("gh 查询失败".into());
        }
        let data: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        let state = data.get("state").cloned().ok_or("缺少 state")?;
        return Ok(json!({"state": state, "merged": data.get("merged").is_some_and(crate::config::truthy), "head": sha(&data, "head", "sha"),
                         "base": sha(&data, "base", "ref"), "merged_at": get(&data, "merged_at"), "checked_at": now}));
    }
    if let Some(c) = cnb.captures(url) {
        let Some(token) = env("CNB_TOKEN").or_else(|| secret("cnb-token")) else {
            return Ok(unknown("未配置 CNB_TOKEN 或 hb 机密 cnb-token", now));
        };
        let auth = format!("Bearer {token}");
        let data = match fetch_json(&format!("https://api.cnb.cool/{}/-/pulls/{}", &c[1], &c[2]), &[("Authorization", &auth), ("Accept", "application/vnd.cnb.api+json")]) {
            Ok(d) => d,
            Err(_) => return Ok(unknown("CNB 查询失败，请检查权限或网络", now)),
        };
        return Ok(json!({"state": data.get("state").cloned().unwrap_or(json!("unknown")), "merged": get(&data, "merged"),
                         "head": sha(&data, "head", "sha"), "base": sha(&data, "base", "ref"), "merged_at": get(&data, "merged_at"), "checked_at": now}));
    }
    if let Some(c) = gitlab.captures(url) {
        let host = &c[1];
        let Some(token) = gitlab_token(host) else {
            return Ok(unknown(&format!("没有 {host} 的令牌：执行 hb secret set gitlab-token:{host}，或设置 GITLAB_TOKEN 并把 GITLAB_HOST 设为该主机"), now));
        };
        let project: String = c[2].bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let api = format!("https://{host}/api/v4/projects/{project}/merge_requests/{}", &c[3]);
        let mut data: Option<Value> = None;
        let mut reason = String::new();
        // 个人令牌用 PRIVATE-TOKEN；OAuth 令牌返回 401 时改用 Bearer 重试。
        let bearer = format!("Bearer {token}");
        for header in [("PRIVATE-TOKEN", token.as_str()), ("Authorization", bearer.as_str())] {
            match fetch_json(&api, &[header]) {
                Ok(d) => {
                    data = Some(d);
                    break;
                }
                Err(Error::Http(r)) => {
                    reason = match r.status {
                        401 => "GitLab 令牌无效或已过期".into(),
                        403 => "GitLab 令牌权限不足，需要 read_api 范围".into(),
                        404 => "GitLab 中找不到该合并请求或无权访问".into(),
                        code => format!("GitLab 返回 HTTP {code}"),
                    };
                    if r.status != 401 {
                        break;
                    }
                }
                Err(_) => {
                    reason = "GitLab 查询失败，请检查网络".into();
                    break;
                }
            }
        }
        let Some(data) = data else { return Ok(json!({"state": "unknown", "reason": reason, "checked_at": now})) };
        return Ok(json!({"state": data.get("state").cloned().unwrap_or(json!("unknown")), "merged": data.get("state") == Some(&json!("merged")),
                         "head": get(&data, "sha"), "base": get(&data, "target_branch"), "merged_at": get(&data, "merged_at"), "checked_at": now}));
    }
    Ok(unknown("此平台尚无查询适配器", now))
}

/// providers.refresh：先查询再合并结果（网络等待期间不锁住钩子写入），返回更新后的会话记录。
pub fn refresh(sid: &str) -> Result<Value, String> {
    let c = crate::work::connect().map_err(|e| e.to_string())?;
    let read = |c: &rusqlite::Connection| -> Result<Option<Value>, String> {
        let row: Option<String> = c
            .query_row("SELECT data FROM sessions WHERE id=?", [sid], |r| r.get(0))
            .map(Some)
            .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
            .map_err(|e| e.to_string())?;
        row.map(|t| serde_json::from_str(&t).map_err(|e| e.to_string())).transpose()
    };
    let Some(session) = read(&c)? else { return Err("会话不存在".into()) };
    let mut results: Map<String, Value> = Map::new();
    for mr in session.get("mrs").and_then(Value::as_array).into_iter().flatten() {
        let url = mr.get("url").map(crate::pyos::py_str).unwrap_or_default();
        let result = lookup(&url).unwrap_or_else(|_| unknown("查询失败，请检查平台工具与权限", crate::pyos::now()));
        results.insert(url, result);
    }
    c.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
    let done = (|| -> Result<Value, String> {
        let mut current = read(&c)?.ok_or("会话不存在")?;
        if let Some(mrs) = current.get_mut("mrs").and_then(Value::as_array_mut) {
            for mr in mrs {
                let url = mr.get("url").map(crate::pyos::py_str).unwrap_or_default();
                if let (Some(found), Some(obj)) = (results.get(&url), mr.as_object_mut()) {
                    obj.insert("platform".into(), found.clone());
                }
            }
        }
        crate::work_scan::put(&c, "sessions", sid, &current).map_err(|e| e.to_string())?;
        Ok(current)
    })();
    match done {
        Ok(v) => {
            c.execute_batch("COMMIT").map_err(|e| e.to_string())?;
            Ok(v)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_token_host() {
        assert_eq!(gitlab_env_host(None), "gitlab.com");
        assert_eq!(gitlab_env_host(Some("https://git.example.com/".into())), "git.example.com");
        assert_eq!(gitlab_env_host(Some("git.example.com:8443".into())), "git.example.com:8443");
    }
}
