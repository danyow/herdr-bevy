//! 约定：各命令的杂项路径都由本程序执行，不借助外部程序。
//!
//! 每个用例都断言没有写 forward.jsonl、没有调用 HB_PY 指向的桩，期望值在 golden/snapshots/zero_cli*.json，
//! 用例在 cases/zero_cli.json：
//! - 多级子命令（`hb session`、`hb rules`）在命令名之前出现选项时的 argparse 汇总报错；
//! - `hb connect` 的参数与 HB_CONNECT_* 不是 UTF-8 时按 surrogateescape 处理（输出里无效字节记成 `\udcXX`）；
//! - fleet.toml 有乱序表时，会话别名、节点改名的写入；
//! - agent-rules 模板的 `__class__`、Unicode 十进制数字与 `!r` 的可打印性判断；
//! - 只核对本次构建的 hb：模板取用 str 的方法、超大宽度，在任何副作用之前打印一行 `hb: 说明` 并退出 1，文件不变；回车换行的乱序表要么照常改写、要么在写入之前报错。

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::harness::{Sandbox, Snapshots, SubTests, argparse_neutral, hf_bin, run_command_raw, surrogate_text, testing_rust};

fn cases() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        let path = crate::harness::data_dir().join("cases/zero_cli.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    })
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn git_env() -> Vec<(String, String)> {
    cases()["git_env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

/// 参数或环境变量：字符串原样；`{"hex": …}` 是 surrogateescape 编码前的原始字节。
fn os_arg(v: &Value) -> OsString {
    match v {
        Value::String(s) => s.into(),
        _ => OsString::from_vec(
            (0..v["hex"].as_str().unwrap().len() / 2)
                .map(|i| u8::from_str_radix(&v["hex"].as_str().unwrap()[2 * i..2 * i + 2], 16).unwrap())
                .collect(),
        ),
    }
}

fn chmod_x(path: &Path) {
    crate::harness::set_mode(path, 0o755);
}

/// 写入用例文件（`__` 开头的是标记），放好 HB_PY 桩；有 `__git__` 时把配置目录建成仓库。
fn prepare(b: &mut Sandbox, files: &Map<String, Value>) {
    for (rel, content) in files {
        if rel.starts_with("__") {
            continue;
        }
        let content = content.as_str().unwrap();
        let p = b.write(rel, content);
        if rel.contains("/bin/") || content.starts_with("#!") {
            chmod_x(&p);
        }
    }
    let stub = b.write("py-stub", cases()["py_stub"].as_str().unwrap());
    chmod_x(&stub);
    let mark = b.root.join("py-called").display().to_string();
    b.env.insert("HB_PY".into(), stub.display().to_string());
    b.env.insert("HB_PY_MARK".into(), mark);
    if files.contains_key("__git__") {
        let dir = b.config.join("fleet");
        for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "init"]] {
            let out = b.command("git", &[], &[])
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@x"])
                .args(args)
                .envs(git_env())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&out.stderr));
        }
    }
}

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

/// config、state 与 home 下的文件（不含 git 目录与锁），时间与随机标识抹平。
fn snapshot(b: &Sandbox) -> Vec<(String, String)> {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    static IDS: OnceLock<Regex> = OnceLock::new();
    static KEYS: OnceLock<Regex> = OnceLock::new();
    let times = re(&TIMES, r#""(pulled|at|updated_at|queued_at|saved_at|save_seconds|seconds|finished_at)": [0-9.e+-]+"#);
    let ids = re(&IDS, r"\b[0-9a-f]{32}\b");
    // 发布时随机生成的部署密钥每次不同，只比较其余内容。
    let keys = re(&KEYS, r"(?s)-----BEGIN OPENSSH PRIVATE KEY-----.*?-----END OPENSSH PRIVATE KEY-----|ssh-ed25519 AAAA\S+");
    let mut paths = vec![];
    walk(&b.root, &mut paths);
    let mut out = vec![];
    for p in paths {
        let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
        let parts: Vec<&str> = rel.split('/').collect();
        let name = *parts.last().unwrap();
        if parts.contains(&".git") || name.ends_with(".lock") || !["config", "state", "home"].contains(&parts[0]) || name == "forward.jsonl"
        {
            continue;
        }
        let text = b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
        let text = times.replace_all(&text, "\"$1\": <T>");
        let text = ids.replace_all(&text, "<ID>");
        out.push((rel, keys.replace_all(&text, "<KEY>").into_owned()));
    }
    out.sort();
    out
}

fn snapshot_json(files: &[(String, String)]) -> Value {
    json!(files.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>())
}

fn git_log(b: &Sandbox) -> String {
    let fleet = b.config.join("fleet");
    if !fleet.join(".git").exists() {
        return String::new();
    }
    let out = Command::new("git").arg("-C").arg(&fleet).args(["log", "--format=%s|%an|%ae", "--stat"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// traceback 只保留最后一行（错误类型与说明），写成 `hb: …`。
fn traceback_line(err: &str) -> String {
    if !err.contains("Traceback (most recent call last)") {
        return err.to_string();
    }
    format!("hb: {}\n", err.trim_end_matches('\n').lines().last().unwrap_or(""))
}

fn forwarded(b: &Sandbox) -> bool {
    b.state.join("forward.jsonl").exists() || b.root.join("py-called").exists()
}

/// 运行一次，返回记录（退出码、stdout、stderr、沙盒文件、提交记录）；断言没有调用外部程序。
fn run_one(title: &str, argv: &[OsString], files: &Map<String, Value>, env: &[(String, OsString)], stdin: &str) -> Value {
    let mut b = Sandbox::new();
    prepare(&mut b, files);
    let mut c = Command::new(hf_bin());
    c.args(argv).env_clear().envs(&b.env).current_dir(&b.home).envs(git_env()).env("FAKE_ROOT", b.root_str());
    for (k, v) in env {
        let v = match v.to_str() {
            Some(s) => b.expand(s).into(),
            None => v.clone(),
        };
        c.env(k, v);
    }
    let out = run_command_raw(&mut c, Some(stdin.as_bytes()), Duration::from_secs(90));
    assert!(!forwarded(&b), "{title}：不应调用其他程序");
    let stdout = b.normalize(&surrogate_text(&out.stdout));
    let stderr = traceback_line(&argparse_neutral(&b.normalize(&surrogate_text(&out.stderr))));
    json!([out.code, stdout, stderr, snapshot_json(&snapshot(&b)), git_log(&b)])
}

fn str_args(v: &Value) -> Vec<OsString> {
    v.as_array().unwrap().iter().map(os_arg).collect()
}

#[test]
fn zero_cli() {
    let data = cases();
    let mut snap = Snapshots::open("zero_cli");
    let empty = Map::new();
    let columns = [("COLUMNS".to_string(), OsString::from("80"))];
    // ---- 多级子命令前的选项 ----
    for argv in data["arg_cases"].as_array().unwrap() {
        let title = format!("选项 {}", serde_json::to_string(argv).unwrap());
        let record = run_one(&title, &str_args(argv), &empty, &columns, "");
        snap.check(&title, record);
    }
    // ---- hb connect：不是 UTF-8 的参数与环境变量 ----
    for case in data["connect_cases"].as_array().unwrap() {
        let title = format!("connect {}", case["title"].as_str().unwrap());
        let env: Vec<(String, OsString)> = case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), os_arg(v))).collect();
        let record = run_one(&title, &str_args(&case["argv"]), &empty, &env, "");
        snap.check(&title, record);
    }
    // ---- fleet.toml 的乱序表 ----
    for case in data["toml_cases"].as_array().unwrap() {
        let title = format!("乱序表 {}", case["title"].as_str().unwrap());
        let record = run_one(&title, &str_args(&case["argv"]), case["files"].as_object().unwrap(), &[], "");
        snap.check(&title, record);
    }
    // ---- agent-rules 模板 ----
    for case in data["rules_cases"].as_array().unwrap() {
        let title = format!("模板 {}", case["title"].as_str().unwrap());
        // 用例的目录名含未分配的 Unicode 字符，macOS 的文件系统拒绝创建。
        if cfg!(target_os = "macos") {
            snap.skip(&title);
            continue;
        }
        let argv = [OsString::from("rules"), OsString::from("sync")];
        let record = run_one(&title, &argv, case["files"].as_object().unwrap(), &[], "");
        snap.check(&title, record);
    }
    snap.finish();
}

// ---- 不支持的写法要报错 ----

#[test]
fn zero_cli_rust_only_refusals() {
    if !testing_rust() {
        return;
    }
    let mut t = SubTests::default();
    for case in cases()["refusals"].as_array().unwrap() {
        let title = case["title"].as_str().unwrap();
        t.run(title, || {
            let mut b = Sandbox::new();
            let files = case["files"].as_object().unwrap();
            prepare(&mut b, files);
            let config_files = |b: &Sandbox| snapshot(b).into_iter().filter(|(k, _)| k.starts_with("config/")).collect::<Vec<_>>();
            let before = config_files(&b);
            let env: Vec<(&str, &str)> =
                files.iter().filter_map(|(k, v)| k.strip_prefix("__env__").map(|k| (k, v.as_str().unwrap()))).collect();
            let argv: Vec<&str> = case["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
            let out = b.run(&argv, None, &env);
            assert_eq!((out.code, out.stdout.as_str(), b.normalize(&out.stderr).as_str()), (1, "", case["expected"].as_str().unwrap()));
            assert_eq!(config_files(&b), before, "不应改动配置文件");
            assert!(!b.state.join("forward.jsonl").exists(), "不应转交给其他程序");
            assert!(!b.root.join("py-called").exists(), "不应调用其他程序");
        });
    }
    t.finish();
}

/// 回车换行等 tomlkit.rs 可能不支持的写法：要么照常改写（由快照守住），要么在写入之前报错。
#[test]
fn zero_cli_toml_refusal_or_parity() {
    let data = cases();
    let mut files = Map::new();
    files.insert("config/fleet/fleet.toml".into(), json!(data["ooo_fleet"].as_str().unwrap().replace('\n', "\r\n")));
    files.insert("__git__".into(), json!(""));
    let mut snap = Snapshots::open("zero_cli_toml_crlf");
    for argv in [&["session", "rename", "mac/x", "新别名"][..], &["fleet", "rename", "mac-arm", "mac2", "--apply"]] {
        let title = argv.join(" ");
        let args: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let ours = run_one(&title, &args, &files, &[], "");
        if testing_rust() && ours[2].as_str().unwrap().contains("超出本程序支持的改写范围") {
            assert_eq!(ours[0], 1);
            let mut b = Sandbox::new();
            prepare(&mut b, &files);
            assert_eq!(ours[3], snapshot_json(&snapshot(&b)), "报错时不应改动任何文件");
            snap.check(&title, json!("拒绝改写"));
        } else {
            snap.check(&title, ours);
        }
    }
    snap.finish();
}
