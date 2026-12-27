//! 约定：公开文档里的命令、配置片段和链接都是对的。
//!
//! - 代码块里的每条 `hb …` 命令都能解析。只解析不执行：在末尾追加一个不存在的选项，参数解析器因此必然以用法错误
//!   结束（退出码 2），而且恰好只报这一个选项时，说明其余部分都认得。
//! - 正文里反引号写的 `hb …`，子命令路径和选项都在命令树里。
//! - TOML 片段并入 `examples/fleet/` 后能读取，没有未知字段。
//! - 文档之间的链接和锚点没有断开，也不指向仓库之外。
//!
//! 占位符写作 `<节点>`，替换规则见 [`PLACEHOLDERS`]；用了新的占位符要在那里补上。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::harness::{Sandbox, SubTests, cli_spec};

const BOGUS: &str = "--hf-docs-no-such-option";

/// 命令和配置片段里的占位符换成示例舰队里的实际取值。
const PLACEHOLDERS: &[(&str, &str)] = &[
    ("节点", "mac-arm"), ("节点名", "mac-arm"), ("设备", "ctl-linux"), ("机器", "ctl-linux"), ("名", "mac-arm"), ("名字", "mac-arm"),
    ("服务", "ctl-linux/chromium"), ("角色", "github-cli"), ("版本", "0.3.0"), ("会话", "mac-arm/dev"), ("资源", "container:old-app"),
    ("子页签", "machines"), ("票据", "REQ-12"), ("扩展", "hello"), ("任务", "beat"), ("agent", "claude"), ("子命令", "hello"), ("64 位十六进制", "0000000000000000000000000000000000000000000000000000000000000000"),
];

/// 参数原样交给别的程序、或在参数解析之前分流的入口：追加的选项会被当作透传内容，不能这样检查。
/// 只核对首个参数的形式。
const PASSTHROUGH: &[&str] = &["claude", "codex", "gemini", "grok", "launch", "via", "connect", "spawn", "keep", "internal", "daemon", "upgrade", "skill"];

/// 配置里由用户起名的位置，`*` 匹配一级。其余的键都必须是程序认识的名字。
const NAMED: &[&str] = &[
    "nodes.*", "ssh_hosts.*", "nodes.*.services.*", "ssh_hosts.*.services.*", "nodes.*.jump.targets.*", "ssh_hosts.*.jump.targets.*",
    "nodes.*.workspace.remote_paths.*", "agents.*", "nodes.*.agents.*", "node_aliases.*", "session_aliases.*", "container_hosts.*",
    "sessions.*", "naming.aliases.*", "role_params.*", "ext.*", "work.projects.*", "residue.inventory.*",
    "clash.devices.*", "clash.networks.*", "clash.subscriptions.*", "clash.probes.*", "clash_compose.devices.*", "clash_compose.networks.*",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读不了 {}：{e}", path.display()))
}

/// 公开文档：根目录的说明、docs/ 与 deploy/ 下的 Markdown，返回相对仓库根的路径。
fn documents() -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|x| x == "md") {
                out.push(path);
            }
        }
    }
    let base = root();
    let mut found = vec![];
    for dir in ["docs", "deploy"] {
        walk(&base.join(dir), &mut found);
    }
    let mut out: Vec<String> = found.iter().map(|p| p.strip_prefix(&base).unwrap().display().to_string()).collect();
    out.extend(["README.md", "CONTRIBUTING.md", "SECURITY.md", "THIRD-PARTY-NOTICES.md"].map(String::from));
    out.sort();
    assert!(out.len() > 15, "只找到 {} 份文档", out.len());
    out
}

struct Block {
    line: usize,
    lang: String,
    text: String,
}

/// 代码块，与去掉代码块后的正文（行数不变）。
fn split(text: &str) -> (Vec<Block>, String) {
    let (mut blocks, mut prose, mut open) = (vec![], String::new(), None::<(Block, usize)>);
    for (i, line) in text.lines().enumerate() {
        let body = line.trim_start();
        let indent = line.len() - body.len();
        match &mut open {
            Some(_) if body.starts_with("```") => blocks.push(open.take().unwrap().0),
            Some((block, cut)) => {
                block.text.push_str(line.get((*cut).min(indent)..).unwrap_or(""));
                block.text.push('\n');
            }
            None if body.starts_with("```") => {
                open = Some((Block { line: i + 2, lang: body[3..].trim().to_string(), text: String::new() }, indent));
            }
            None => prose.push_str(line),
        }
        prose.push('\n');
    }
    assert!(open.is_none(), "代码块没有结束");
    (blocks, prose)
}

/// 把 `<占位符>` 换成实际取值。
fn fill(text: &str) -> String {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([^<>\n]*[^\x00-\x7f<>\n][^<>\n]*)>").unwrap());
    PATTERN
        .replace_all(text, |c: &regex::Captures| {
            let name = &c[1];
            let found = PLACEHOLDERS.iter().find(|(k, _)| *k == name);
            found.unwrap_or_else(|| panic!("占位符 <{name}> 没有替换规则，在 PLACEHOLDERS 里补上")).1.to_string()
        })
        .into_owned()
}

/// 按 shell 的规则切成一条条命令：处理引号、注释、续行、管道和重定向，不展开变量。
fn commands(script: &str) -> Vec<Vec<String>> {
    let (mut all, mut argv, mut word) = (vec![], vec![], None::<String>);
    let mut chars = script.chars().peekable();
    macro_rules! end_word {
        () => {
            argv.extend(word.take())
        };
    }
    macro_rules! end_command {
        () => {
            end_word!();
            if !argv.is_empty() {
                all.push(std::mem::take(&mut argv));
            }
        };
    }
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'\n') => {
                chars.next();
            }
            '\\' => word.get_or_insert_default().extend(chars.next()),
            '\'' | '"' => {
                let w = word.get_or_insert_default();
                for q in chars.by_ref() {
                    if q == c {
                        break;
                    }
                    w.push(q);
                }
            }
            '#' if word.is_none() => {
                while chars.peek().is_some_and(|n| *n != '\n') {
                    chars.next();
                }
            }
            '\n' | ';' | '|' | '&' | '(' | ')' => {
                end_command!();
            }
            '<' | '>' => {
                // 重定向后面的文件名不是参数。
                end_word!();
                while chars.next_if(|n| matches!(n, ' ' | '<' | '>')).is_some() {}
                while chars.next_if(|n| !n.is_whitespace()).is_some() {}
            }
            c if c.is_whitespace() => end_word!(),
            c => word.get_or_insert_default().push(c),
        }
    }
    end_command!();
    all
}

/// 命令去掉 `sudo`、`env` 和前置的环境变量后，如果是 hb 就返回它的参数。
fn hf_args(argv: &[String]) -> Option<Vec<String>> {
    let assign = |w: &String| w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));
    let at = argv.iter().position(|w| !(assign(w) || w == "sudo" || w == "env"))?;
    let name = &argv[at];
    (name == "hb" || name.ends_with("/hb")).then(|| argv[at + 1..].to_vec())
}

fn tree() -> &'static Value {
    static TREE: LazyLock<Value> = LazyLock::new(|| cli_spec()["tree"].clone());
    &TREE
}

/// 示例舰队登记的扩展命令：由扩展自己解析。
fn extension_commands() -> BTreeSet<String> {
    let fleet: toml::Table = read("examples/fleet/fleet.toml").parse().unwrap();
    let ext = fleet["ext"].as_table().unwrap();
    ext.values().flat_map(|e| e["commands"].as_array().unwrap()).map(|c| c.as_str().unwrap().to_string()).collect()
}

/// 沿命令树核对子命令与选项，返回第一个不认识的词。
fn unknown_word(args: &[String]) -> Option<String> {
    // 顶层的 --skill 在参数解析之前处理，不在命令树里。
    if args == ["--skill"] {
        return None;
    }
    let mut node = tree();
    let mut deeper = true;
    for word in args {
        if let Some(flag) = word.strip_prefix('-').map(|_| word.split('=').next().unwrap()) {
            let known = node["options"].as_array().unwrap().iter().any(|o| o["flags"].as_array().unwrap().iter().any(|f| f == flag));
            if !known {
                return Some(word.clone());
            }
            continue;
        }
        let children = node["subcommands"].as_object().unwrap();
        if deeper && !children.is_empty() {
            match children.get(word) {
                Some(child) => node = child,
                None => return Some(word.clone()),
            }
        } else {
            deeper = false;
        }
    }
    None
}

fn example_sandbox() -> Sandbox {
    let b = Sandbox::with("", "ctl-linux");
    b.write("config/fleet/fleet.toml", &read("examples/fleet/fleet.toml"));
    b.write("config/fleet/roles.d/media.toml", &read("examples/fleet/roles.d/media.toml"));
    b
}

fn check_command(b: &Sandbox, extensions: &BTreeSet<String>, args: &[String]) {
    let first = args.first().map(String::as_str).unwrap_or("");
    if extensions.contains(first) {
        return;
    }
    if PASSTHROUGH.contains(&first) {
        let named = tree()["subcommands"].as_object().unwrap().contains_key(first) || matches!(first, "launch" | "via" | "connect" | "internal" | "daemon" | "upgrade");
        assert!(named, "没有命令 hb {first}");
        // 这些命令自己的选项写在透传内容之前，能在命令树里查到的就查；agent 的参数不查。
        if matches!(first, "spawn" | "keep" | "skill") {
            let own: Vec<String> = args.iter().take_while(|a| *a != "--").cloned().collect();
            assert_eq!(unknown_word(&own), None, "hb {} 有不认识的部分", args.join(" "));
        }
        if first == "upgrade" {
            for a in &args[1..] {
                let ok = ["--rollback", "--no-restart", "--force"].contains(&a.as_str()) || a.trim_start_matches('v').split('.').all(|n| n.parse::<u32>().is_ok());
                assert!(ok, "hb upgrade 不认识 {a}");
            }
        }
        return;
    }
    // 帮助和版本在解析到末尾之前就结束。
    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h" | "--version")) {
        assert_eq!(unknown_word(args), None);
        return;
    }
    let mut argv: Vec<&str> = args.iter().map(String::as_str).collect();
    argv.push(BOGUS);
    let out = b.hf(&argv);
    let last = out.stderr.lines().last().unwrap_or("");
    assert!(
        out.code == 2 && last.ends_with(&format!("error: unrecognized arguments: {BOGUS}")),
        "hb {} 不能解析（退出码 {}）：{}{}",
        args.join(" "),
        out.code,
        out.stdout,
        out.stderr
    );
}

#[test]
fn commands_in_code_blocks_parse() {
    let (b, extensions) = (example_sandbox(), extension_commands());
    let mut t = SubTests::default();
    let mut seen = 0;
    for doc in documents() {
        for block in split(&read(&doc)).0 {
            if !matches!(block.lang.as_str(), "bash" | "sh" | "console") {
                // 没写语言的代码块里混进命令时会漏查，要求写明语言。
                t.run(&format!("{doc}:{}", block.line), || {
                    assert!(!block.lang.is_empty(), "代码块要写明语言（bash、toml、text 等）");
                });
                continue;
            }
            t.run(&format!("{doc}:{}", block.line), || {
                for args in commands(&fill(&block.text)).iter().filter_map(|c| hf_args(c)) {
                    seen += 1;
                    check_command(&b, &extensions, &args);
                }
            });
        }
    }
    t.finish();
    assert!(seen > 150, "只检查了 {seen} 条命令，提取可能失效");
}

/// 反引号里的命令常省略参数，只核对子命令和选项。
#[test]
fn commands_in_prose_exist() {
    static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`hb ([a-z-][^`\n]*)`").unwrap());
    let extensions = extension_commands();
    let mut t = SubTests::default();
    let mut seen = 0;
    for doc in documents() {
        let prose = split(&read(&doc)).1;
        for (i, line) in prose.lines().enumerate() {
            for c in CODE.captures_iter(line) {
                t.run(&format!("{doc}:{} hb {}", i + 1, &c[1]), || {
                    seen += 1;
                    let args = commands(&fill(&c[1].replace("\\|", " ").replace('…', ""))).into_iter().next().unwrap_or_default();
                    let first = args[0].as_str();
                    let raw = PASSTHROUGH.contains(&first) && !matches!(first, "spawn" | "keep" | "skill");
                    if !raw && !extensions.contains(first) {
                        assert_eq!(unknown_word(&args), None, "有不认识的部分");
                    }
                });
            }
        }
    }
    t.finish();
    assert!(seen > 60, "只检查了 {seen} 处，提取可能失效");
}

// ---- 配置片段 ----

fn merge(base: &mut toml::Table, over: toml::Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// 源码里出现过的字符串字面量，用来核对各功能自己读取、没有统一校验的键。
fn literals() -> &'static BTreeSet<String> {
    static ALL: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
        fn walk(dir: &Path, word: &Regex, out: &mut BTreeSet<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, word, out);
                } else if path.to_string_lossy().ends_with(".rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    out.extend(word.captures_iter(&text).map(|c| c[1].to_string()));
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&root().join("crates/hf/src"), &Regex::new(r#""([A-Za-z0-9_-]+)""#).unwrap(), &mut out);
        out
    });
    &ALL
}

fn unknown_keys(table: &toml::Table, path: &mut Vec<String>, out: &mut Vec<String>) {
    for (k, v) in table {
        path.push(k.clone());
        let named = NAMED.iter().any(|p| {
            let parts: Vec<&str> = p.split('.').collect();
            parts.len() == path.len() && parts.iter().zip(path.iter()).all(|(a, b)| *a == "*" || a == b)
        });
        if !named && !literals().contains(k) {
            out.push(path.join("."));
        }
        match v {
            toml::Value::Table(t) => unknown_keys(t, path, out),
            toml::Value::Array(a) => a.iter().filter_map(toml::Value::as_table).for_each(|t| unknown_keys(t, path, out)),
            _ => {}
        }
        path.pop();
    }
}

/// 读取配置的命令；`clash` 两条各自严格校验自己的段落。
fn assert_readable(b: &Sandbox) {
    for argv in [&["config", "show"][..], &["role", "ls"], &["role", "check", "--static"], &["clash", "status"], &["clash", "compose", "ctl-linux"], &["traffic", "show"]] {
        let out = b.hf(argv);
        let text = format!("{}{}", out.stdout, out.stderr);
        for bad in ["hb：忽略", "未知字段", "未知角色", "未注册的字段", "应为", "重名", "TOML"] {
            assert!(!text.contains(bad), "hb {}：{text}", argv.join(" "));
        }
    }
}

fn check_snippet(text: &str) {
    let snippet: toml::Table = text.parse().unwrap_or_else(|e| panic!("不是有效的 TOML：{e}"));
    let b = example_sandbox();
    if snippet.contains_key("targets") {
        let file = b.write("relay/jump-relay.toml", text);
        let out = b.hf(&["jump-relay", "--check", "--config", file.to_str().unwrap()]);
        assert_eq!(out.code, 0, "跳板授权配置：{}{}", out.stdout, out.stderr);
        return;
    }
    if snippet.keys().any(|k| matches!(k.as_str(), "roles" | "components" | "profiles" | "shared")) {
        // 与示例同名的角色换成片段里的写法，其余保留。
        let example: toml::Table = read("examples/fleet/roles.d/media.toml").parse().unwrap();
        let same = |t: &toml::Table| t.get("roles").and_then(|r| r.get("media")).is_some();
        assert!(same(&example));
        b.write(if same(&snippet) { "config/fleet/roles.d/media.toml" } else { "config/fleet/roles.d/snippet.toml" }, text);
        assert_readable(&b);
        let out = b.hf(&["role", "ls"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        for name in snippet.get("roles").and_then(toml::Value::as_table).into_iter().flat_map(|t| t.keys()) {
            assert!(out.stdout.contains(name.as_str()), "角色 {name} 没有生效：{}", out.stdout);
        }
        return;
    }
    let mut unknown = vec![];
    unknown_keys(&snippet, &mut vec![], &mut unknown);
    assert!(unknown.is_empty(), "程序不认识的键：{}", unknown.join("、"));
    let mut fleet: toml::Table = read("examples/fleet/fleet.toml").parse().unwrap();
    merge(&mut fleet, snippet);
    b.write("config/fleet/fleet.toml", &toml::to_string(&fleet).unwrap());
    assert_readable(&b);
}

#[test]
fn toml_snippets_are_known() {
    let mut t = SubTests::default();
    t.run("examples/fleet", || check_snippet(&read("examples/fleet/fleet.toml")));
    let mut seen = 0;
    for doc in documents() {
        for block in split(&read(&doc)).0.iter().filter(|b| b.lang == "toml") {
            seen += 1;
            t.run(&format!("{doc}:{}", block.line), || check_snippet(&fill(&block.text)));
        }
    }
    t.finish();
    assert!(seen > 30, "只检查了 {seen} 个片段，提取可能失效");
}

// ---- 链接 ----

/// GitHub 为标题生成的锚点；重复的标题依次加 -1、-2。
fn anchors(prose: &str) -> BTreeSet<String> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
    let mut count = BTreeMap::<String, usize>::new();
    let mut out = BTreeSet::new();
    for line in prose.lines().filter(|l| l.starts_with('#')) {
        let title = LINK.replace_all(line.trim_start_matches('#').trim(), "$1").to_lowercase();
        let slug: String = title.chars().filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' ')).map(|c| if c == ' ' { '-' } else { c }).collect();
        let n = count.entry(slug.clone()).or_default();
        out.insert(if *n == 0 { slug } else { format!("{slug}-{n}") });
        *n += 1;
    }
    out
}

#[test]
fn links_resolve() {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\]\(([^)\s]+)\)").unwrap());
    static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`\n]*`").unwrap());
    let base = root();
    let mut t = SubTests::default();
    let mut seen = 0;
    for doc in documents() {
        let text = read(&doc);
        let prose = split(&text).1;
        for (i, line) in prose.lines().enumerate() {
            let line = CODE.replace_all(line, "``");
            for c in LINK.captures_iter(&line).filter(|c| !c[1].contains("://")) {
                seen += 1;
                t.run(&format!("{doc}:{} {}", i + 1, &c[1]), || {
                    let (file, anchor) = c[1].split_once('#').map_or((&c[1], ""), |(f, a)| (f, a));
                    let target = if file.is_empty() { base.join(&doc) } else { base.join(&doc).parent().unwrap().join(file) };
                    let target = target.canonicalize().unwrap_or_else(|_| panic!("文件不存在"));
                    assert!(target.starts_with(&base), "指向仓库之外");
                    if !anchor.is_empty() {
                        let there = anchors(&split(&std::fs::read_to_string(&target).unwrap()).1);
                        assert!(there.contains(anchor), "没有这个章节");
                    }
                });
            }
        }
    }
    t.finish();
    assert!(seen > 60, "只检查了 {seen} 个链接，提取可能失效");
}
