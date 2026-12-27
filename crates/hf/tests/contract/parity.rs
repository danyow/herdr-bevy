//! 约定：常用命令的输出与文件格式。
//!
//! 用例在 cases/parity.json：标题、参数、标准输入、环境变量、预置文件（相对沙盒根，
//! `bin/` 下的设为可执行；参数与环境里的 `{root}` 换成沙盒根，`{version}` 在参数、环境和文件里都换成被测程序的版本号）。只收录输出确定、不依赖网络的场景。
//! 比较 stdout、stderr、退出码，以及沙盒 home、config（不含 .git）、state/routes.json、state/latency*.json 的内容；
//! 期望值在 golden/snapshots/parity.json。

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, git_neutral, latency_file, latency_neutral};

/// 表驱动用例：{"title", "argv", "stdin", "env", "files"}。
pub fn load_cases(name: &str) -> Vec<Value> {
    let path = crate::harness::data_dir().join("cases").join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// 按用例准备沙盒并运行一次，返回 (退出码, stdout, stderr)，输出已归一化。
pub fn run_case(b: &Sandbox, case: &Value) -> (i32, String, String) {
    for (rel, content) in case["files"].as_object().unwrap() {
        // 预置文件里只展开 {version}（例如“插件清单是当前版本”），{root} 照原样写入。
        b.write(rel, &content.as_str().unwrap().replace("{version}", &crate::harness::hf_version()));
    }
    let argv: Vec<String> = case["argv"].as_array().unwrap().iter().map(|a| b.expand(a.as_str().unwrap())).collect();
    let env: Vec<(String, String)> =
        case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), b.expand(v.as_str().unwrap()))).collect();
    let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let stale = (case["title"] == "role 草案在线核对").then(|| b.stale_agent_fixtures());
    if let Some(dir) = &stale {
        // 固定为已登录，不去问宿主的 Tailscale。
        std::os::unix::fs::symlink("/usr/bin/true", dir.join("tailscale")).unwrap();
    }
    let out = if stale.is_some() {
        b.run_without_host_npm(&argv_ref, Some(case["stdin"].as_str().unwrap_or("")), &env_ref)
    } else {
        b.run(&argv_ref, Some(case["stdin"].as_str().unwrap_or("")), &env_ref)
    };
    if let Some(dir) = stale {
        for name in ["claude", "codex", "tailscale"] { std::fs::remove_file(dir.join(name)).unwrap(); }
    }
    let (mut stdout, mut stderr) = (b.normalize(&out.stdout), b.normalize(&out.stderr));
    // 下载地址里的平台随运行测试的机器变化。
    let age = Regex::new(r"(age-v[0-9.]+)-(linux|darwin)-(amd64|arm64)\.tar").unwrap();
    stderr = age.replace_all(&stderr, "$1-linux-amd64.tar").into_owned();
    if argv.first().map(String::as_str) == Some("latency") {
        (stdout, stderr) = (latency_neutral(&stdout), latency_neutral(&stderr));
    }
    (out.code, git_neutral(&stdout), git_neutral(&argparse_neutral(&stderr)))
}

#[test]
fn parity() {
    let mut snap = Snapshots::open("parity");
    for case in load_cases("parity") {
        if case["title"] == "role 草案在线核对" && !crate::harness::host_npm().is_empty() && crate::daemon_fakes::bwrap().is_none() {
            eprintln!("跳过 role 草案在线核对：宿主装有 npm，又没有可用的 bwrap 把它遮住");
            snap.skip("role 草案在线核对");
            continue;
        }
        let b = Sandbox::new();
        let (code, stdout, stderr) = run_case(&b, &case);
        let mut files = b.files("home", false);
        files.extend(b.files("config", true));
        for (rel, text) in b.files("state", false) {
            let name = rel.rsplit('/').next().unwrap();
            if rel == "state/routes.json" || (name.starts_with("latency") && name.ends_with(".json") && !rel[6..].contains('/')) {
                files.insert(rel, text);
            }
        }
        let files: Vec<Value> = files
            .into_iter()
            .map(|(rel, text)| (rel, git_neutral(&text)))
            .map(|(rel, text)| {
                let name = rel.rsplit('/').next().unwrap().to_string();
                json!([rel, if name.starts_with("latency") { latency_file(&text) } else { text }])
            })
            .collect();
        snap.check(case["title"].as_str().unwrap(), json!([code, stdout, stderr, files]));
    }
    snap.finish();
}
