//! 约定：fleet.toml 有乱序表（同一张表被其他表隔开）、CRLF 换行、文件末尾无换行时，经 tomlkit.rs 改写的命令
//! 输出与文件不变。
//!
//! 排版规则另由 cargo test 的差分语料（crates/hf/testdata/tomlkit_corpus*.json）守住；这里在沙盒配置仓库里跑实际命令，
//! 比较 stdout、stderr、退出码、沙盒文件与提交记录（期望值在 golden/snapshots/zero_tomlkit.json），
//! 并确认没有写 forward.jsonl。用例在 cases/zero_tomlkit.json。
//!
//! 本机真实的 ~/.config/hb/fleet/fleet.toml 的副本上的写操作：内容不进仓库，无法固化成快照，
//! 只在设置 HB_REF（用作对照的另一个 hb 可执行文件）且本机有该文件时，当场比较两者的输出；否则跳过。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, as_bin, hf_bin, latency_neutral, run_command};

fn cases() -> Value {
    let path = crate::harness::data_dir().join("cases/zero_tomlkit.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn git_env(data: &Value) -> Vec<(String, String)> {
    data["git_env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

fn prepare(b: &Sandbox, files: &BTreeMap<String, String>) {
    for (rel, content) in files {
        b.write(rel, content);
    }
}

fn init_repo(b: &Sandbox, genv: &[(String, String)]) {
    let fleet = b.config.join("fleet");
    for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "init"]] {
        let status = b.command("git", &[], &[])
            .arg("-C")
            .arg(&fleet)
            .args(["-c", "user.name=t", "-c", "user.email=t@x"])
            .args(args)
            .envs(genv.iter().map(|(k, v)| (k, v)))
            .output()
            .unwrap();
        assert!(status.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&status.stderr));
    }
}

fn git_log(b: &Sandbox) -> String {
    let out = Command::new("git").arg("-C").arg(b.config.join("fleet")).args(["log", "--format=%s|%an|%ae", "--stat"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// config、state、home 下的文件（不含 .git 与 forward*）及 hc.log；部署密钥只比较是否存在，状态文件里的时间抹掉。
fn sandbox_files(b: &Sandbox, binary: &str) -> Vec<Value> {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    let times = TIMES.get_or_init(|| Regex::new(r#""(pulled|at|updated_at|queued_at)": [0-9.e+]+"#).unwrap());
    let mut paths: Vec<PathBuf> = vec![];
    for dir in [&b.config, &b.state, &b.home] {
        walk(dir, &mut paths);
    }
    let mut out = BTreeMap::new();
    for p in paths {
        let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
        if rel.split('/').any(|part| part == ".git") || p.file_name().unwrap().to_string_lossy().starts_with("forward") {
            continue;
        }
        out.insert(rel, p);
    }
    let hc = b.root.join("hc.log");
    if hc.is_file() {
        out.insert("hc.log".into(), hc);
    }
    out.into_iter()
        .map(|(rel, p)| {
            let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
            let text = if rel.contains("/.ssh/hf-") && rel.contains("deploy") {
                "<KEY>".to_string()
            } else {
                times.replace_all(&b.normalize(&as_bin(binary, &text)), "\"$1\": <T>").into_owned()
            };
            json!([rel, text])
        })
        .collect()
}

/// 不进入指向目录的符号链接，只收普通文件（含指向文件的链接）。
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// 在新沙盒里建配置仓库并运行一次：(记录, 是否写了 forward.jsonl)。
fn outputs(binary: &str, files: &BTreeMap<String, String>, argv: &[String], genv: &[(String, String)]) -> (Value, bool) {
    let b = Sandbox::new();
    prepare(&b, files);
    init_repo(&b, genv);
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env: Vec<(&str, &str)> = genv.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut c = b.command(binary, &args, &env);
    let out = run_command(&mut c, Some(""), Duration::from_secs(60));
    let (mut stdout, mut stderr) = (b.normalize(&as_bin(binary, &out.stdout)), b.normalize(&as_bin(binary, &out.stderr)));
    if argv.first().map(String::as_str) == Some("latency") {
        (stdout, stderr) = (latency_neutral(&stdout), latency_neutral(&stderr));
    }
    let record = json!([out.code, stdout, argparse_neutral(&stderr), sandbox_files(&b, binary), git_log(&b)]);
    (record, b.state.join("forward.jsonl").exists())
}

fn string_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

#[test]
fn zero_tomlkit_split_tables() {
    let data = cases();
    let genv = git_env(&data);
    let keys = string_map(&data["keys"]);
    let mut snap = Snapshots::open("zero_tomlkit");
    for (variant, text) in data["variants"].as_object().unwrap() {
        for cmd in data["commands"].as_array().unwrap() {
            let title = format!("{variant} {}", cmd[0].as_str().unwrap());
            let argv: Vec<String> = cmd[1].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
            let mut files = keys.clone();
            files.insert("config/fleet/fleet.toml".into(), text.as_str().unwrap().to_string());
            let (record, forwarded) = outputs(&hf_bin(), &files, &argv, &genv);
            assert!(!forwarded, "{title}：不应转交给其他程序");
            snap.check(&title, record);
        }
    }
    snap.finish();
}
