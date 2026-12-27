//! 约定：全部子命令、参数和用法错误的退出码。
//!
//! 命令树取自 harness::cli_spec()（crates/hf/assets/cli.json，冻结的命令树）。对每个命令节点检查：
//! - `<路径> --help` 退出码 0，帮助文字里出现该节点的每个可见选项、每个可选值和列出的子命令；
//! - 带未知选项时退出码 2（用法错误），不执行任何动作；
//! - 子命令或位置参数必填时，缺省调用退出码 2。
//!
//! 另有 main() 在参数解析之前透传的入口（launch、via、--skill）的用法检查。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;

use serde_json::Value;

use crate::harness::{Output, Sandbox, SubTests, cli_spec};

const BOGUS: &str = "--hf-contract-no-such-option";
/// 路径里 `<名称>` 形式的前置位置参数用夹具中的设备名代入。
const PLACEHOLDER: &str = "vps-a";
/// claude / codex 的参数原样透传给 agent，--help 也属于透传，不做树检查。
const PASSTHROUGH: &[&str] = &["claude", "codex", "gemini", "grok"];

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Help,
    Bogus,
    Bare,
}

fn path_of(node: &Value) -> Vec<String> {
    node["path"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect()
}

fn collect(node: &Value, out: &mut Vec<Value>) {
    out.push(node.clone());
    for child in node["subcommands"].as_object().unwrap().values() {
        collect(child, out);
    }
}

/// 参与检查的全部节点（深度优先，去掉透传命令）。
fn all_nodes() -> Vec<Value> {
    let mut nodes = vec![];
    collect(&cli_spec()["tree"], &mut nodes);
    nodes.retain(|n| path_of(n).first().is_none_or(|p| !PASSTHROUGH.contains(&p.as_str())));
    nodes
}

fn needs_args(node: &Value) -> bool {
    if node["subcommand_required"].as_bool().unwrap_or(false) {
        return true;
    }
    node["positionals"].as_array().unwrap().iter().any(|p| p["nargs"].is_null() && !p["hidden"].as_bool().unwrap_or(false))
}

fn title(path: &[String]) -> String {
    if path.is_empty() { "(根)".into() } else { path.join(" ") }
}

/// 全部调用只跑一次（8 个线程并行，共用一个沙盒），三个测试共享结果。
fn results() -> &'static (Vec<Value>, HashMap<(Vec<String>, Kind), Output>) {
    static RESULTS: OnceLock<(Vec<Value>, HashMap<(Vec<String>, Kind), Output>)> = OnceLock::new();
    RESULTS.get_or_init(|| {
        let nodes = all_nodes();
        let mut jobs = vec![];
        for n in &nodes {
            for kind in [Kind::Help, Kind::Bogus, Kind::Bare] {
                if kind != Kind::Bare || needs_args(n) {
                    jobs.push((path_of(n), kind));
                }
            }
        }
        let b = Sandbox::new();
        let queue = Mutex::new(jobs.into_iter());
        let done = Mutex::new(HashMap::new());
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    loop {
                        let Some((path, kind)) = queue.lock().unwrap().next() else { break };
                        let mut argv: Vec<&str> = path.iter().map(|p| if p.starts_with('<') { PLACEHOLDER } else { p.as_str() }).collect();
                        match kind {
                            Kind::Help => argv.push("--help"),
                            Kind::Bogus => argv.push(BOGUS),
                            Kind::Bare => {}
                        }
                        let out = b.hf(&argv);
                        done.lock().unwrap().insert((path, kind), out);
                    }
                });
            }
        });
        (nodes, done.into_inner().unwrap())
    })
}

fn tail(text: &str, n: usize) -> &str {
    let mut start = text.len().saturating_sub(n);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[test]
fn help_lists_everything() {
    let (nodes, results) = results();
    let mut t = SubTests::default();
    for node in nodes {
        let path = path_of(node);
        t.run(&title(&path), || {
            let r = &results[&(path.clone(), Kind::Help)];
            assert_eq!(r.code, 0, "{}", tail(&r.stderr, 500));
            let text = &r.stdout;
            for option in node["options"].as_array().unwrap() {
                if option["hidden"].as_bool().unwrap_or(false) {
                    continue;
                }
                let flags = option["flags"].as_array().unwrap();
                for flag in flags {
                    let flag = flag.as_str().unwrap();
                    assert!(text.contains(flag), "帮助里缺少选项 {flag}");
                }
                for choice in option["choices"].as_array().into_iter().flatten() {
                    let choice = choice.as_str().unwrap();
                    assert!(text.contains(choice), "帮助里缺少 {} 的可选值 {choice}", flags.last().unwrap());
                }
            }
            for positional in node["positionals"].as_array().unwrap() {
                if positional["hidden"].as_bool().unwrap_or(false) {
                    continue;
                }
                for choice in positional["choices"].as_array().into_iter().flatten() {
                    let choice = choice.as_str().unwrap();
                    assert!(text.contains(choice), "帮助里缺少位置参数可选值 {choice}");
                }
            }
            for (name, child) in node["subcommands"].as_object().unwrap() {
                if child["listed"].as_bool().unwrap_or(false) && !PASSTHROUGH.contains(&name.as_str()) {
                    assert!(text.contains(name.as_str()), "帮助里缺少子命令 {name}");
                }
            }
        });
    }
    t.finish();
}

#[test]
fn unknown_option_is_usage_error() {
    let (nodes, results) = results();
    let mut t = SubTests::default();
    for node in nodes {
        let path = path_of(node);
        t.run(&title(&path), || {
            let r = &results[&(path.clone(), Kind::Bogus)];
            assert_eq!(r.code, 2, "{}{}", tail(&r.stdout, 300), tail(&r.stderr, 300));
        });
    }
    t.finish();
}

#[test]
fn missing_required_is_usage_error() {
    let (_, results) = results();
    let mut t = SubTests::default();
    let mut bare: Vec<_> = results.iter().filter(|((_, kind), _)| *kind == Kind::Bare).collect();
    bare.sort_by(|a, b| a.0.0.cmp(&b.0.0));
    assert!(!bare.is_empty());
    for ((path, _), r) in bare {
        t.run(&path.join(" "), || {
            assert_eq!(r.code, 2, "{}{}", tail(&r.stdout, 300), tail(&r.stderr, 300));
        });
    }
    t.finish();
}

// ---- main() 在参数解析之前透传的入口：参数不足时给出用法并以 2 退出 ----

#[test]
fn raw_usage_errors() {
    let cases: &[&[&str]] = &[&["launch"], &["via"], &["via", "only-node"], &["launch", "--relay-site"]];
    let b = Sandbox::new();
    let mut t = SubTests::default();
    for argv in cases {
        t.run(&format!("{argv:?}"), || {
            let r = b.hf(argv);
            assert_eq!(r.code, 2, "{}", r.stderr);
            assert!(r.stderr.contains("hb"), "{}", r.stderr);
        });
    }
    t.finish();
}

#[test]
fn raw_via_unknown_node() {
    let b = Sandbox::new();
    let r = b.hf(&["via", "no-such-node", "true"]);
    assert_eq!(r.code, 2);
    assert!(r.stderr.contains("no-such-node"), "{}", r.stderr);
}

#[test]
fn raw_skill_text() {
    let b = Sandbox::new();
    let r = b.hf(&["--skill"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.starts_with("# hb 手册"), "{}", &r.stdout.chars().take(200).collect::<String>());
}
