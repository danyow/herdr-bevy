//! 约定：hb role change 的处理器（Clash、测速授权、Chromium、Tailnet 网关、
//! DERP、EasyTier、桌面授权、取消控制端、Tailscale 退出）；
//! 回执日志结构异常等直接报错的路径另有一组用例，只测本次构建的 hb。
//!
//! 世界与用例在 cases/zero_role.json：
//! 舰队写操作的记账世界（hc 以 remote/<机器> 为 HOME 在本机执行），另加几台走 command 线路的设备：线路命令是假的 fake-node，
//! 它把收到的命令行与标准输入记到 calls/，部署包（base64 的 tar.gz）解开后只记条目名称、类型、是否可执行与内容摘要
//! （tar 的属主、时间与 gzip 字节随运行环境变化，不比较），不执行包里的安装脚本；其余脚本以 remote/<设备> 为 HOME 在沙盒里执行，
//! docker、systemctl、go、curl、ip 都是记账的桩。期望值在 golden/snapshots/zero_role.json。

use std::path::Path;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, hf_bin, testing_rust};
use crate::role_rest::{load, misc_files, misc_run, prepare, strings};
use crate::ssh::{Records, diff, exec, remove_tree, run_scenarios, which, write_mode};

/// 部署包摘要：逐条输出“名称 类型 属主可执行 内容 sha256 前 16 位”，
/// 类型写 dir/file，可执行写 True/False，目录与非普通文件按空内容计。
const BUNDLE: &str = r#"#!/bin/sh
set -e
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
base64 -d < "$1" > "$t/b.tgz"
mkdir "$t/x"
tar -xzf "$t/b.tgz" -C "$t/x"
sha() { { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-16; }
empty=$(printf '' | sha)
tar -tzf "$t/b.tgz" | while read -r name; do
  name=${name%/}
  if [ -d "$t/x/$name" ]; then kind=dir; else kind=file; fi
  if [ -x "$t/x/$name" ]; then exe=True; else exe=False; fi
  if [ $kind = file ]; then sum=$(sha < "$t/x/$name"); else sum=$empty; fi
  printf '%s %s %s %s\n' "$name" "$kind" "$exe" "$sum"
done
"#;

fn ts_scrub(text: &str) -> String {
    static TS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    // 部署时用的 UID 与 GID 取自运行测试的账号，快照用固定值。
    let user = format!("--user {}:{} ", unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let text = &text.replace(&user, "--user 1000:1000 ");
    TS.get_or_init(|| Regex::new(r#""(at|set_at|checked|updated)": [0-9]+(\.[0-9]+)?"#).unwrap())
        .replace_all(text, "\"$1\": <TS>")
        .into_owned()
}

/// 导出的世界 + bundle.sh + 用例准备。
fn setup(b: &Sandbox, world: &Value, case: &Value) {
    write_mode(&b.root.join("bundle.sh"), BUNDLE, 0o644);
    prepare(b, world, case);
}

/// HB_PY 指向不存在的文件：若有代码去调用它，会以退出码 127 失败。只对本次构建的 hb 设置。
fn hf_py_env() -> Vec<(&'static str, &'static str)> {
    if testing_rust() { vec![("HB_PY", "/nonexistent/hb-py")] } else { vec![] }
}

fn cases() -> Vec<(String, Value)> {
    let data = load("zero_role");
    let mut records = Records::new("处理器");
    // 只比较本机与 remote/vx/.ssh、remote/pc1/.ssh 下的文件；bundle.sh 与 release.zip 是输入。
    let kept = |rel: &str| {
        !(rel.starts_with("remote/") || rel.starts_with("bundle.sh") || rel.starts_with("release.zip"))
            || rel.starts_with("remote/vx/.ssh")
            || rel.starts_with("remote/pc1/.ssh")
    };
    for case in data["cases"].as_array().unwrap() {
        let b = Sandbox::new();
        setup(&b, &data["world"], case);
        let argv = strings(&case["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let files = |b: &Sandbox| misc_files(b, &argv).into_iter().filter(|(rel, _)| kept(rel)).map(|(r, t)| (r, ts_scrub(&t))).collect();
        let before = files(&b);
        let (code, out, err) = misc_run(&b, &argv, &hf_py_env(), None);
        let after = files(&b);
        records.push(case["title"].as_str().unwrap(), json!([code, ts_scrub(&out), err, diff(&before, &after)]));
        // “写入失败回滚”把 remote/pc1/.ssh 设为只读，删除沙盒前先放开。
        remove_tree(&b.root);
    }
    records.0
}

/// 回执日志结构异常等情形：在任何副作用之前报错退出 1。
#[test]
fn zero_role_rust_only() {
    if !testing_rust() {
        return;
    }
    let world = load("zero_role")["world"].clone();
    let data = load("zero_role_rust_only");
    let mut failures = vec![];
    for case in data["cases"].as_array().unwrap() {
        let title = case["title"].as_str().unwrap();
        let b = Sandbox::new();
        setup(&b, &world, case);
        let keep = |b: &Sandbox| {
            let mut f = misc_files(b, &[]);
            f.retain(|k, _| k != "hc.log" && !k.starts_with("calls/"));
            f
        };
        let before = keep(&b);
        let argv = strings(&case["argv"]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let r = exec(&b, &hf_bin(), &argv, None, &[("HB_PY", "/nonexistent/hb-py")], Duration::from_secs(120));
        let expected = (1, String::new(), case["stderr"].as_str().unwrap().to_string());
        if (r.code, r.stdout.clone(), r.stderr.clone()) != expected {
            failures.push(format!("{title}：输出不符\n期望 {expected:?}\n实际 {:?}", (r.code, &r.stdout, &r.stderr)));
        }
        if keep(&b) != before {
            failures.push(format!("{title}：改动了文件"));
        }
        if Path::new(&b.state.join("forward.jsonl")).exists() {
            failures.push(format!("{title}：转交给了其他程序"));
        }
        remove_tree(&b.root);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn zero_role() {
    assert!(which("git"), "需要 git");
    run_scenarios("zero_role", &[("处理器", cases)]);
}
