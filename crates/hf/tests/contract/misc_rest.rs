//! 约定：不便归入其他文件的零散路径。
//!
//! - tomlkit 改写 fleet.toml 的 `hb fleet rename --apply`：在沙盒配置仓库（固定提交时间、没有 origin）里比较
//!   stdout、stderr、退出码、沙盒文件与提交记录；乱序表等写法也在其中。
//!
//! 用例在 cases/misc_rest.json，期望值在 golden/snapshots/misc_rest.json。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, data_dir};

/// 固定提交时间，提交哈希才稳定。
const GIT_ENV: &[(&str, &str)] = &[("GIT_AUTHOR_DATE", "2001-02-03T04:05:06Z"), ("GIT_COMMITTER_DATE", "2001-02-03T04:05:06Z")];

fn cases() -> &'static Value {
    static CASES: OnceLock<Value> = OnceLock::new();
    CASES.get_or_init(|| serde_json::from_str(&fs::read_to_string(data_dir().join("cases/misc_rest.json")).unwrap()).unwrap())
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// 状态文件里的时间抹掉。
fn times(text: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r#""(pulled|at|updated_at|queued_at)": [0-9.e+]+"#).replace_all(text, "\"$1\": <T>").into_owned()
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new("git").arg("-C").arg(dir).args(args).envs(GIT_ENV.iter().copied()).output().unwrap();
    assert!(out.status.success(), "git {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    out
}

/// 配置目录 fleet/ 初始化为仓库并提交一次。
fn init_repo(b: &Sandbox) {
    let dir = b.config.join("fleet");
    for args in
        [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@x", "commit", "-q", "-m", "init"]]
    {
        git(&dir, args);
    }
}

fn git_log(b: &Sandbox) -> String {
    let out = Command::new("git").arg("-C").arg(b.config.join("fleet")).args(["log", "--format=%s|%an|%ae", "--stat"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 写入预置文件（`bin/` 下的设为可执行）；`wb` 时内容里的 `{root}` 换成沙盒根，`#!` 开头的文件也设为可执行。
fn prepare(b: &Sandbox, files: &Value, wb: bool) {
    for (rel, content) in files.as_object().unwrap() {
        let mut text = content.as_str().unwrap().to_string();
        if wb {
            text = text.replace("{root}", &b.root_str());
        }
        let path = b.write(rel, &text);
        if wb && text.starts_with("#!") {
            crate::harness::write_exec(&path, &text);
        }
    }
}

/// 运行被测程序（空标准输入，附加固定提交时间），返回归一化后的 (退出码, stdout, stderr)。
fn run(b: &Sandbox, argv: &[String], env: &[(String, String)]) -> (i32, String, String) {
    let mut all: Vec<(&str, &str)> = GIT_ENV.to_vec();
    all.extend(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = b.run(&argv, Some(""), &all);
    (out.code, b.normalize(&out.stdout), argparse_neutral(&b.normalize(&out.stderr)))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

fn env_of(v: &Value, b: &Sandbox) -> Vec<(String, String)> {
    v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().replace("{root}", &b.root_str()))).collect()
}

/// 沙盒 config、state、home 下的文件（不含 .git、forward*）与 hc.log；随机生成的部署密钥只比较是否存在，时间抹掉。
fn sandbox_files(b: &Sandbox) -> Value {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for dir in ["config", "state", "home"] {
        for (rel, text) in b.files(dir, true) {
            if !rel.rsplit('/').next().unwrap().starts_with("forward") {
                files.insert(rel, text);
            }
        }
    }
    if let Some(text) = b.read("hc.log") {
        files.insert("hc.log".into(), b.normalize(&text));
    }
    let rows: Vec<Value> = files
        .into_iter()
        .map(|(rel, text)| {
            let text =
                if rel.contains("/.ssh/hf-") && rel.rsplit('/').next().unwrap().contains("deploy") { "<KEY>".into() } else { times(&text) };
            json!([rel, text])
        })
        .collect();
    Value::Array(rows)
}

// ---- hb fleet rename --apply（tomlkit 改写）----

fn tomlkit_write(snap: &mut Snapshots) {
    let list = cases()["tomlkit"].as_array().unwrap();
    assert_eq!(list.len(), 14);
    for case in list {
        let b = Sandbox::new();
        prepare(&b, &case["files"], false);
        init_repo(&b);
        let (code, stdout, stderr) = run(&b, &strings(&case["argv"]), &env_of(&case["env"], &b));
        snap.check(case["title"].as_str().unwrap(), json!([code, stdout, stderr, sandbox_files(&b), git_log(&b)]));
    }
}

/// 固定的改写用例，逐项比较输出与文件。
#[test]
fn misc_rest() {
    let mut snap = Snapshots::open("misc_rest");
    tomlkit_write(&mut snap);
    snap.finish();
}
