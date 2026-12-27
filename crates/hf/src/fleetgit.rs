//! 舰队配置仓库的 git 操作。

#![allow(dead_code)]

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use serde_json::json;

use crate::{config, hc, paths, pyjson, util};

pub fn fleet_dir() -> PathBuf {
    paths::config_dir().join("fleet")
}

pub struct Git {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// git -C <配置仓库> …；check 时非零退出报错。
pub fn git(args: &[&str], check: bool, timeout: u64) -> Result<Git, String> {
    let mut argv = vec!["git".to_string(), "-C".into(), fleet_dir().to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let output: Output = hc::run(&argv, Duration::from_secs(timeout), None).ok_or_else(|| format!("git {} 超时或未安装 git", args[0]))?;
    let result = Git {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    if check && result.code != 0 {
        let detail = if result.stderr.is_empty() { result.stdout.trim() } else { result.stderr.trim() };
        return Err(format!("git {}: {detail}", args.join(" ")));
    }
    Ok(result)
}

pub fn is_repo() -> bool {
    fleet_dir().join(".git").exists()
}

pub fn has_remote() -> bool {
    is_repo() && git(&["remote"], false, 60).is_ok_and(|g| !g.stdout.trim().is_empty())
}

pub fn head() -> String {
    git(&["rev-parse", "HEAD"], false, 60).map(|g| g.stdout.trim().to_string()).unwrap_or_default()
}

pub fn branch_ref() -> String {
    git(&["symbolic-ref", "-q", "HEAD"], false, 60).map(|g| g.stdout.trim().to_string()).unwrap_or_default()
}

pub fn config_lock() -> Result<util::Lock, String> {
    util::lock_exclusive(&paths::config_dir().join("fleet.lock"), false).map_err(|e| util::os_error(&e, None))
}

fn pull_status_file() -> PathBuf {
    paths::state_dir().join("config-pull.json")
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn record_pull_status(expected: &str, error: &str) {
    let data = json!({"expected": expected, "error": error, "at": now(), "head": if is_repo() { head() } else { String::new() }});
    let _ = util::atomic_write(&pull_status_file(), pyjson::dumps(&data).as_bytes(), 0o600);
}

/// 舰队配置的来源：[fleet].config_source → 环境变量 HB_CONFIG_SOURCE → 本机配置仓库的 origin；都没有时为空。
pub fn config_source(fleet: &config::Fleet) -> String {
    let source = fleet.config_source();
    if source.is_empty() { default_source() } else { source }
}

fn default_source() -> String {
    std::env::var("HB_CONFIG_SOURCE").ok().filter(|v| !v.is_empty()).unwrap_or_else(origin_url)
}

fn origin_url() -> String {
    if !is_repo() {
        return String::new();
    }
    git(&["config", "--get", "remote.origin.url"], false, 60).map(|r| r.stdout.trim().to_string()).unwrap_or_default()
}

fn source_url() -> Result<String, String> {
    let source = match crate::paths::fleet_file().exists().then(config::load_fleet) {
        Some(Ok(fleet)) => config_source(&fleet),
        _ => default_source(),
    };
    if source.is_empty() {
        return Err("没有设置舰队配置的来源：执行 hb config remote <Git 地址>，或用 hb join --repo <Git 地址> 接入已有的舰队".into());
    }
    Ok(source)
}

fn bind_config_remote() -> Result<(), String> {
    if !is_repo() {
        return Err("本机还没有舰队配置仓库，请先用 hb config receive 完成首次接入".into());
    }
    let source = source_url()?;
    let reference = branch_ref();
    if !reference.is_empty() && reference != "refs/heads/main" {
        return Err(format!("配置只在 main 分支接收，本机当前为 {}", reference.trim_start_matches("refs/heads/")));
    }
    let _lock = config_lock()?;
    let origin = git(&["remote", "get-url", "origin"], false, 60)?.stdout.trim().to_string();
    if origin.is_empty() {
        git(&["remote", "add", "origin", &source], true, 60)?;
    } else if origin != source {
        git(&["remote", "set-url", "origin", &source], true, 60)?;
    }
    git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"], true, 60)?;
    git(&["config", "branch.main.remote", "origin"], true, 60)?;
    git(&["config", "branch.main.merge", "refs/heads/main"], true, 60)?;
    Ok(())
}

pub fn commit_hash(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// 拉取 origin/main 并只用快进合并；返回实际远端提交。
pub fn fetch_main(expected: &str) -> Result<String, String> {
    if !expected.is_empty() && !commit_hash(expected) {
        return Err("预期版本应为完整的 40 位或 64 位小写 Git 提交哈希".into());
    }
    bind_config_remote()?;
    let incoming = format!("refs/hf/pull/{:032x}", (crate::work::now_nanos() as u128) << 32 | std::process::id() as u128);
    let result = (|| -> Result<String, String> {
        let fetched = git(&["fetch", "-q", "--no-tags", "--no-write-fetch-head", "origin", &format!("+refs/heads/main:{incoming}")], false, 60)?;
        if fetched.code != 0 {
            let detail = if fetched.stderr.is_empty() { fetched.stdout.trim() } else { fetched.stderr.trim() };
            return Err(format!("拉取失败：{detail}"));
        }
        let actual = git(&["rev-parse", "--verify", &incoming], true, 60)?.stdout.trim().to_string();
        if !expected.is_empty() && actual != expected {
            return Err(format!("远端 main 已是 {}，预期版本 {} 已被取代", &actual[..8.min(actual.len())], &expected[..8]));
        }
        let _lock = config_lock()?;
        if branch_ref() != "refs/heads/main" {
            return Err("本机配置仓库不在 main 分支，无法快进应用".into());
        }
        let current = head();
        if current != actual {
            if git(&["merge-base", "--is-ancestor", &current, &actual], false, 60)?.code != 0 {
                return Err(format!("拒绝分叉：本机 {} 不是目标 {} 的祖先", &current[..8.min(current.len())], &actual[..8]));
            }
            let merged = git(&["merge", "--ff-only", "-q", &incoming], false, 60)?;
            if merged.code != 0 {
                let detail = if merged.stderr.is_empty() { merged.stdout.trim() } else { merged.stderr.trim() };
                return Err(format!("快进合并失败：{detail}"));
            }
        }
        let applied = head();
        if applied != actual {
            return Err(format!("HEAD 校验失败：本机 {}，远端 {actual}", if applied.is_empty() { "缺失" } else { &applied }));
        }
        git(&["update-ref", "refs/remotes/origin/main", &actual], true, 60)?;
        Ok(actual)
    })();
    let _ = git(&["update-ref", "-d", &incoming], false, 60);
    result
}

/// 后台维护路径：拉取 origin/main（pull）。
pub fn pull() -> String {
    if !is_repo() {
        return "无配置仓库，跳过拉取".into();
    }
    if !has_remote() {
        return "无 remote，跳过拉取".into();
    }
    match fetch_main("") {
        Ok(version) => {
            record_pull_status("", "");
            format!("已拉取 {}", &version[..8.min(version.len())])
        }
        Err(e) => {
            record_pull_status("", &e);
            format!("拉取失败：{e}")
        }
    }
}

fn git_config(key: &str) -> String {
    git(&["config", "--get", key], false, 60).map(|g| g.stdout.trim().to_string()).unwrap_or_default()
}

fn tracking(reference: &str) -> (String, String) {
    let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    (git_config(&format!("branch.{branch}.remote")), git_config(&format!("branch.{branch}.merge")))
}

fn push_refs(stdout: &str) -> Vec<(String, String, String)> {
    let mut updates = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.splitn(3, '\t').collect();
        if fields.len() == 3 && fields[1].contains(':') {
            let (source, dest) = fields[1].split_once(':').unwrap();
            updates.push((fields[0].to_string(), source.to_string(), dest.to_string()));
        }
    }
    updates
}

/// 推送快照中的提交，并判断它是否已经抵达本机的跟踪分支。
pub fn push_version(version: &str, reference: &str) -> Result<(String, bool), String> {
    let remotes: Vec<String> = git(&["remote"], true, 60)?.stdout.lines().map(str::to_string).collect();
    if remotes.is_empty() {
        return Ok(("无 remote，跳过推送".into(), false));
    }
    let (tracking_remote, upstream) = tracking(reference);
    let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    let default_remote = if remotes.len() == 1 { remotes[0].clone() } else { "origin".to_string() };
    let or = |a: String, b: String| if a.is_empty() { b } else { a };
    let remote = or(
        or(git_config(&format!("branch.{branch}.pushRemote")), git_config("remote.pushDefault")),
        or(tracking_remote.clone(), default_remote.clone()),
    );
    let mode = or(git_config("push.default"), "simple".into());
    let custom = !git_config(&format!("remote.{remote}.push")).is_empty() || git_config(&format!("remote.{remote}.mirror")) == "true";
    let destinations: Vec<String> = if !custom && matches!(mode.as_str(), "current" | "simple" | "upstream" | "tracking") {
        if matches!(mode.as_str(), "upstream" | "tracking") && (remote != tracking_remote || upstream.is_empty()) {
            return Err("当前分支没有可推送的上游".into());
        }
        if mode == "simple" && remote == or(tracking_remote.clone(), default_remote.clone()) && upstream != reference {
            if !upstream.is_empty() || git_config("push.autoSetupRemote") != "true" {
                return Err("当前分支未跟踪同名上游，无法按 simple 策略推送".into());
            }
        }
        vec![if matches!(mode.as_str(), "upstream" | "tracking") { upstream.clone() } else { reference.to_string() }]
    } else {
        // 让 Git 解析自定义映射，只采用其中本配置分支的目的引用。
        if branch_ref() != reference {
            return Err("本机分支已改变，无法确定配置快照的推送目标".into());
        }
        let preview = git(&["push", "--dry-run", "--porcelain", "--", &remote], true, 30)?;
        let found: Vec<String> = push_refs(&preview.stdout)
            .into_iter()
            .filter(|(flag, source, _)| flag != "-" && (source == reference || source == "HEAD"))
            .map(|(_, _, dest)| dest)
            .collect();
        if found.is_empty() {
            return Err("推送策略没有为当前配置分支指定目的引用".into());
        }
        found
    };
    let specs: Vec<String> = destinations.iter().map(|dest| format!("{version}:{dest}")).collect();
    let mut args: Vec<&str> = vec!["push", "--porcelain", "--", &remote];
    args.extend(specs.iter().map(String::as_str));
    let result = git(&args, true, 30)?;
    let fetch_url = git(&["remote", "get-url", "--", &remote], false, 60)?.stdout.trim().to_string();
    let push_urls: Vec<String> =
        git(&["remote", "get-url", "--push", "--all", "--", &remote], false, 60)?.stdout.lines().map(str::to_string).collect();
    let confirmed = !custom
        && !fetch_url.is_empty()
        && push_urls == [fetch_url.clone()]
        && remote == tracking_remote
        && destinations == [upstream.clone()]
        && push_refs(&result.stdout).iter().any(|(flag, _, dest)| matches!(flag.as_str(), " " | "*" | "=") && *dest == upstream);
    Ok(("已推送".into(), confirmed))
}
