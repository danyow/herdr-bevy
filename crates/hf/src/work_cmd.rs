//! `hb work`：工作树与会话的命令行入口。
//!
//! 参数在这里手写解析：子命令、长选项缩写、`--` 之后的位置参数、
//! 负数作为取值、位置参数只取第一段连续的参数；用法与帮助文本按 80 列排好写死。

use std::ffi::OsString;
use std::io::Write;

use serde_json::{Value, json};

use crate::config::truthy;
use crate::pyos::{self, py_str};
use crate::work::{self, Settings};
use crate::work_report::{self as report, num};
use crate::work_scan as scan;
use crate::{args, pyjson, work_cleanup as cleanup};

const HELP_ROOT: &str = "usage: hb work [-h]\n               {trees,show,sessions,reclaim,cleanup-preview,cleanup-apply,scan}\n               ...\n\npositional arguments:\n  {trees,show,sessions,reclaim,cleanup-preview,cleanup-apply,scan}\n    trees               附属工作树：合并、改动、未推送、磁盘、内存、最近活跃与建议\n    show                单个工作树的完整证据\n    sessions            登记的会话及其需求、MR 与工作树\n    reclaim             一键回收：删除全部可回收的附属工作树目录，分支保留\n    cleanup-preview     为工作树生成删除预览票据（不删除）\n    cleanup-apply       凭预览票据删除工作树（执行前重新复核）\n    scan                立即采集一次\n\noptions:\n  -h, --help            show this help message and exit\n";
const USAGE_ROOT: &str = "usage: hb work [-h]\n               {trees,show,sessions,reclaim,cleanup-preview,cleanup-apply,scan}\n               ...";
const HELP_TREES: &str = "usage: hb work trees [-h] [-a] [--unmerged] [--idle 天] [--repo REPO]\n                     [--sort {active,created,mem,name,size}] [--live] [--json]\n\noptions:\n  -h, --help            show this help message and exit\n  -a, --all             连同主工作树\n  --unmerged            只看未合入或有未提交改动的\n  --idle 天              只看闲置不少于这么多天的\n  --repo REPO           只看名称含此片段的仓库\n  --sort {active,created,mem,name,size}\n  --live                先立即采集一次\n  --json\n";
const USAGE_TREES: &str = "usage: hb work trees [-h] [-a] [--unmerged] [--idle 天] [--repo REPO]\n                     [--sort {active,created,mem,name,size}] [--live] [--json]";
const HELP_SHOW: &str = "usage: hb work show [-h] [--json] name\n\npositional arguments:\n  name        路径或名称片段\n\noptions:\n  -h, --help  show this help message and exit\n  --json\n";
const USAGE_SHOW: &str = "usage: hb work show [-h] [--json] name";
const HELP_SESSIONS: &str = "usage: hb work sessions [-h] [--json] [--all]\n\noptions:\n  -h, --help  show this help message and exit\n  --json\n  --all       包括 30 天前的历史会话\n";
const USAGE_SESSIONS: &str = "usage: hb work sessions [-h] [--json] [--all]";
const HELP_RECLAIM: &str = "usage: hb work reclaim [-h] [-y] [--dry-run] [--exclude 片段] [--no-fetch]\n                       [--keep-containers] [--orphan-containers]\n\noptions:\n  -h, --help           show this help message and exit\n  -y, --yes            不询问，直接删除无阻塞的工作树\n  --dry-run            只列出，不删除\n  --exclude 片段         路径含此片段的保留（可重复）\n  --no-fetch           远端目标前进时也不刷新目标分支\n  --keep-containers    只删工作树，不删任何测试容器\n  --orphan-containers  同时删除找不到对应工作树的测试容器\n";
const USAGE_RECLAIM: &str = "usage: hb work reclaim [-h] [-y] [--dry-run] [--exclude 片段] [--no-fetch]\n                       [--keep-containers] [--orphan-containers]";
const HELP_CLEANUP_PREVIEW: &str = "usage: hb work cleanup-preview [-h] [--reclaimable] [--fetch] [路径 ...]\n\npositional arguments:\n  路径\n\noptions:\n  -h, --help     show this help message and exit\n  --reclaimable  为全部建议可回收的工作树出票\n  --fetch        远端目标前进时只刷新目标远端跟踪分支后复核\n";
const USAGE_CLEANUP_PREVIEW: &str = "usage: hb work cleanup-preview [-h] [--reclaimable] [--fetch] [路径 ...]";
const HELP_CLEANUP_APPLY: &str = "usage: hb work cleanup-apply [-h] [--fetch] 票据 [票据 ...]\n\npositional arguments:\n  票据\n\noptions:\n  -h, --help  show this help message and exit\n  --fetch\n";
const USAGE_CLEANUP_APPLY: &str = "usage: hb work cleanup-apply [-h] [--fetch] 票据 [票据 ...]";
const HELP_SCAN: &str = "usage: hb work scan [-h] [--disk] [--json]\n\noptions:\n  -h, --help  show this help message and exit\n  --disk      同时统计全部磁盘\n  --json\n";
const USAGE_SCAN: &str = "usage: hb work scan [-h] [--disk] [--json]";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Flag,
    Value,
    Float,
    Append,
}

struct Opt {
    flags: &'static [&'static str],
    dest: &'static str,
    kind: Kind,
    choices: &'static [&'static str],
}

#[derive(Clone, Copy, PartialEq)]
enum Nargs {
    None,
    One,
    Star,
    Plus,
}

struct Spec {
    prog: &'static str,
    usage: &'static str,
    help: &'static str,
    opts: Vec<Opt>,
    positional: (&'static str, Nargs),
}

#[derive(Default)]
struct Parsed {
    flags: Vec<&'static str>,
    values: Vec<(&'static str, String)>,
    floats: Vec<(&'static str, f64)>,
    lists: Vec<(&'static str, Vec<String>)>,
    positional: Vec<String>,
}

impl Parsed {
    fn flag(&self, dest: &str) -> bool {
        self.flags.contains(&dest)
    }
    fn value(&self, dest: &str) -> Option<&str> {
        self.values.iter().rev().find(|(d, _)| *d == dest).map(|(_, v)| v.as_str())
    }
    fn float(&self, dest: &str) -> Option<f64> {
        self.floats.iter().rev().find(|(d, _)| *d == dest).map(|(_, v)| *v)
    }
    fn list(&self, dest: &str) -> Vec<String> {
        self.lists.iter().find(|(d, _)| *d == dest).map(|(_, v)| v.clone()).unwrap_or_default()
    }
}

const fn opt(flags: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
    Opt { flags, dest, kind, choices: &[] }
}

fn spec(action: &str) -> Spec {
    let (prog, usage, help, opts, positional) = match action {
        "trees" => (
            "hb work trees",
            USAGE_TREES,
            HELP_TREES,
            vec![
                opt(&["-a", "--all"], "all", Kind::Flag),
                opt(&["--unmerged"], "unmerged", Kind::Flag),
                opt(&["--idle"], "idle", Kind::Float),
                opt(&["--repo"], "repo", Kind::Value),
                Opt { flags: &["--sort"], dest: "sort", kind: Kind::Value, choices: &report::SORTS },
                opt(&["--live"], "live", Kind::Flag),
                opt(&["--json"], "json", Kind::Flag),
            ],
            ("", Nargs::None),
        ),
        "show" => ("hb work show", USAGE_SHOW, HELP_SHOW, vec![opt(&["--json"], "json", Kind::Flag)], ("name", Nargs::One)),
        "sessions" => (
            "hb work sessions",
            USAGE_SESSIONS,
            HELP_SESSIONS,
            vec![opt(&["--json"], "json", Kind::Flag), opt(&["--all"], "all", Kind::Flag)],
            ("", Nargs::None),
        ),
        "reclaim" => (
            "hb work reclaim",
            USAGE_RECLAIM,
            HELP_RECLAIM,
            vec![
                opt(&["-y", "--yes"], "yes", Kind::Flag),
                opt(&["--dry-run"], "dry_run", Kind::Flag),
                opt(&["--exclude"], "exclude", Kind::Append),
                opt(&["--no-fetch"], "no_fetch", Kind::Flag),
                opt(&["--keep-containers"], "keep_containers", Kind::Flag),
                opt(&["--orphan-containers"], "orphan_containers", Kind::Flag),
            ],
            ("", Nargs::None),
        ),
        "cleanup-preview" => (
            "hb work cleanup-preview",
            USAGE_CLEANUP_PREVIEW,
            HELP_CLEANUP_PREVIEW,
            vec![opt(&["--reclaimable"], "reclaimable", Kind::Flag), opt(&["--fetch"], "fetch", Kind::Flag)],
            ("路径", Nargs::Star),
        ),
        "cleanup-apply" => (
            "hb work cleanup-apply",
            USAGE_CLEANUP_APPLY,
            HELP_CLEANUP_APPLY,
            vec![opt(&["--fetch"], "fetch", Kind::Flag)],
            ("票据", Nargs::Plus),
        ),
        _ => (
            "hb work scan",
            USAGE_SCAN,
            HELP_SCAN,
            vec![opt(&["--disk"], "disk", Kind::Flag), opt(&["--json"], "json", Kind::Flag)],
            ("", Nargs::None),
        ),
    };
    Spec { prog, usage, help, opts, positional }
}

/// 形如负数的参数当作取值而不是选项。
fn negative_number(word: &str) -> bool {
    let rest = &word[1..];
    !rest.is_empty()
        && (rest.chars().all(|c| c.is_ascii_digit())
            || rest.split_once('.').is_some_and(|(a, b)| a.chars().all(|c| c.is_ascii_digit()) && !b.is_empty() && b.chars().all(|c| c.is_ascii_digit())))
}

fn option_like(word: &str) -> bool {
    word.starts_with('-') && word != "-" && !negative_number(word)
}

/// 用法错误：打印用法与 `<prog>: error: …`，退出 2。
fn fail(usage: &str, prog: &str, message: &str) -> i32 {
    eprintln!("{usage}\n{prog}: error: {message}");
    2
}

fn unrecognized(unknown: &[String]) -> i32 {
    eprintln!("{}\nhb: error: unrecognized arguments: {}", args::ROOT_USAGE, unknown.join(" "));
    2
}

/// 长选项：精确匹配，否则唯一前缀匹配。
enum Lookup<'a> {
    Help,
    Found(&'a Opt),
    Ambiguous(Vec<&'static str>),
    Missing,
}

fn lookup<'a>(opts: &'a [Opt], name: &str) -> Lookup<'a> {
    if name == "-h" || name == "--help" {
        return Lookup::Help;
    }
    if let Some(o) = opts.iter().find(|o| o.flags.contains(&name)) {
        return Lookup::Found(o);
    }
    if !name.starts_with("--") {
        return Lookup::Missing;
    }
    let mut hits: Vec<(&'static str, Option<&Opt>)> = Vec::new();
    if "--help".starts_with(name) {
        hits.push(("--help", None));
    }
    for o in opts {
        for f in o.flags.iter().filter(|f| f.starts_with("--") && f.starts_with(name)) {
            hits.push((f, Some(o)));
        }
    }
    match hits.len() {
        0 => Lookup::Missing,
        1 => match hits[0].1 {
            Some(o) => Lookup::Found(o),
            None => Lookup::Help,
        },
        _ => Lookup::Ambiguous(hits.iter().map(|h| h.0).collect()),
    }
}

fn action_name(o: &Opt) -> String {
    o.flags.join("/")
}

/// 解析子命令参数；Err 为应退出的状态码（帮助或用法错误已打印）。
fn parse(spec: &Spec, argv: &[String], mut unknown: Vec<String>) -> Result<Parsed, i32> {
    let mut p = Parsed::default();
    let (pos_name, nargs) = spec.positional;
    // 0：还没有位置参数；1：正在第一段连续的位置参数中；2：第一段已结束。
    let mut run = 0;
    let mut i = 0;
    let add_positional = |p: &mut Parsed, word: &str, run: &mut i32, unknown: &mut Vec<String>| {
        if *run == 0 {
            *run = 1;
        }
        let room = match nargs {
            Nargs::None => false,
            Nargs::One => *run == 1 && p.positional.is_empty(),
            Nargs::Star | Nargs::Plus => *run == 1,
        };
        if room {
            p.positional.push(word.to_string());
        } else {
            unknown.push(word.to_string());
        }
    };
    while i < argv.len() {
        let word = &argv[i];
        i += 1;
        if word == "--" {
            let rest = &argv[i..];
            let open = match nargs {
                Nargs::None => false,
                Nargs::One => run == 0 || (run == 1 && p.positional.is_empty()),
                _ => run != 2,
            };
            if !open || rest.is_empty() {
                unknown.push(word.clone());
                unknown.extend(rest.iter().cloned());
            } else {
                for w in rest {
                    add_positional(&mut p, w, &mut run, &mut unknown);
                }
            }
            break;
        }
        if !option_like(word) {
            add_positional(&mut p, word, &mut run, &mut unknown);
            continue;
        }
        if run == 1 {
            run = 2;
        }
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (word.clone(), None),
        };
        // 单横线的组合写法：-aa、-ya 等。
        if !name.starts_with("--") && name.chars().count() > 2 {
            let short = format!("-{}", &name[1..2]);
            match lookup(&spec.opts, &short) {
                Lookup::Help => {
                    print!("{}", spec.help);
                    return Err(0);
                }
                Lookup::Found(o) if o.kind == Kind::Flag => {
                    let mut rest = name[2..].to_string();
                    p.flags.push(o.dest);
                    while !rest.is_empty() {
                        let next = format!("-{}", &rest[..1]);
                        match lookup(&spec.opts, &next) {
                            Lookup::Help => {
                                print!("{}", spec.help);
                                return Err(0);
                            }
                            Lookup::Found(o2) if o2.kind == Kind::Flag => {
                                p.flags.push(o2.dest);
                                rest = rest[1..].to_string();
                            }
                            _ => return Err(fail(spec.usage, spec.prog, &format!("argument {}: ignored explicit argument '{rest}'", action_name(o)))),
                        }
                    }
                    continue;
                }
                _ => {
                    unknown.push(word.clone());
                    continue;
                }
            }
        }
        let o = match lookup(&spec.opts, &name) {
            Lookup::Help => {
                print!("{}", spec.help);
                return Err(0);
            }
            Lookup::Found(o) => o,
            Lookup::Ambiguous(names) => {
                let shown = word.split_once('=').map(|(n, _)| n).unwrap_or(word);
                return Err(fail(spec.usage, spec.prog, &format!("ambiguous option: {shown} could match {}", names.join(", "))));
            }
            Lookup::Missing => {
                unknown.push(word.clone());
                continue;
            }
        };
        if o.kind == Kind::Flag {
            if let Some(v) = inline {
                return Err(fail(spec.usage, spec.prog, &format!("argument {}: ignored explicit argument '{v}'", action_name(o))));
            }
            p.flags.push(o.dest);
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None if i < argv.len() && !option_like(&argv[i]) => {
                i += 1;
                argv[i - 1].clone()
            }
            None => return Err(fail(spec.usage, spec.prog, &format!("argument {}: expected one argument", action_name(o)))),
        };
        if !o.choices.is_empty() && !o.choices.contains(&value.as_str()) {
            let choices = o.choices.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
            return Err(fail(spec.usage, spec.prog, &format!("argument {}: invalid choice: '{value}' (choose from {choices})", action_name(o))));
        }
        match o.kind {
            Kind::Float => match parse_float(&value) {
                Some(f) => p.floats.push((o.dest, f)),
                None => {
                    let shown = pyos::py_repr(&json!(value));
                    return Err(fail(spec.usage, spec.prog, &format!("argument {}: invalid float value: {shown}", action_name(o))));
                }
            },
            Kind::Append => match p.lists.iter_mut().find(|(d, _)| *d == o.dest) {
                Some(l) => l.1.push(value),
                None => p.lists.push((o.dest, vec![value])),
            },
            _ => p.values.push((o.dest, value)),
        }
    }
    if matches!(nargs, Nargs::One | Nargs::Plus) && p.positional.is_empty() {
        return Err(fail(spec.usage, spec.prog, &format!("the following arguments are required: {pos_name}")));
    }
    if !unknown.is_empty() {
        return Err(unrecognized(&unknown));
    }
    Ok(p)
}

/// 解析浮点数。
fn parse_float(text: &str) -> Option<f64> {
    let t = text.trim().replace('_', "");
    if text.trim().starts_with('_') || text.trim().ends_with('_') || text.contains("__") {
        return None;
    }
    let lower = t.to_lowercase();
    let body = lower.trim_start_matches(['+', '-']);
    if matches!(body, "inf" | "infinity" | "nan") {
        return t.parse::<f64>().ok().or(Some(if lower.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }));
    }
    if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '+' | '-')) {
        return None;
    }
    t.parse::<f64>().ok()
}

fn output(data: &Value) {
    println!("{}", pyjson::dumps_indent(data, 2));
}

pub fn main(argv: &[OsString]) -> i32 {
    let argv: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    const ACTIONS: [&str; 7] = ["trees", "show", "sessions", "reclaim", "cleanup-preview", "cleanup-apply", "scan"];
    let mut unknown = Vec::new();
    let mut i = 0;
    let action = loop {
        let Some(word) = argv.get(i) else {
            return fail(USAGE_ROOT, "hb work", "the following arguments are required: action");
        };
        i += 1;
        if word == "-h" || (word.starts_with("--") && word.len() > 2 && "--help".starts_with(word.as_str())) {
            print!("{HELP_ROOT}");
            return 0;
        }
        if option_like(word) || word == "--" {
            if word == "--" {
                continue;
            }
            unknown.push(word.clone());
            continue;
        }
        if !ACTIONS.contains(&word.as_str()) {
            let choices = ACTIONS.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
            return fail(USAGE_ROOT, "hb work", &format!("argument action: invalid choice: '{word}' (choose from {choices})"));
        }
        break word.clone();
    };
    let spec = spec(&action);
    let p = match parse(&spec, &argv[i..], unknown) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let _ = std::io::stdout().flush();
    match action.as_str() {
        "scan" => scan_cmd(&p),
        "trees" => trees(&p),
        "show" => show(&p),
        "sessions" => sessions(&p, &Settings::load()),
        "reclaim" => reclaim(&p, &Settings::load()),
        "cleanup-preview" => {
            let settings = Settings::load();
            if p.positional.is_empty() && !p.flag("reclaimable") {
                eprintln!("请给出工作树路径，或加 --reclaimable");
                return 2;
            }
            let mut paths = p.positional.clone();
            if p.flag("reclaimable") {
                paths.extend(cleanup::reclaimable_paths());
            }
            let tickets: Vec<Value> = cleanup::preview_many(&paths, p.flag("fetch"), &settings).into_iter().map(Value::Object).collect();
            output(&if tickets.len() == 1 { tickets[0].clone() } else { Value::Array(tickets) });
            0
        }
        _ => {
            let settings = Settings::load();
            let mut results = Vec::new();
            let mut failed = false;
            for token in &p.positional {
                match cleanup::apply(token, p.flag("fetch"), None, &settings) {
                    Ok(r) => results.push(r),
                    Err(e) => {
                        results.push(json!({"token": token, "error": e}));
                        failed = true;
                    }
                }
            }
            output(&if results.len() == 1 { results[0].clone() } else { Value::Array(results) });
            i32::from(failed)
        }
    }
}

fn scan_cmd(p: &Parsed) -> i32 {
    let settings = Settings::load();
    let result = match scan::collect(&settings, p.flag("disk")) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("hb work scan: {e}");
            return 1;
        }
    };
    if p.flag("json") {
        output(&json!({"repos": result.repos, "trees": result.trees, "errors": result.errors}));
    } else {
        println!("已检查 {} 个仓库、{} 个工作树", result.repos, result.trees);
        for e in &result.errors {
            println!("  {e}");
        }
    }
    0
}

fn records(table: &str) -> Vec<Value> {
    work::connect().map(|c| scan::records(&c, table)).unwrap_or_default()
}

fn flag(t: &Value, k: &str) -> bool {
    t.get(k).is_some_and(truthy)
}

fn trees(p: &Parsed) -> i32 {
    if p.flag("live") {
        if let Err(e) = scan::collect(&Settings::load(), false) {
            eprintln!("hb work trees: {e}");
            return 1;
        }
    }
    let now = pyos::now();
    let mut items: Vec<Value> =
        records("trees").into_iter().filter(|t| p.flag("all") || (!flag(t, "main") && t.get("registered").is_none_or(truthy))).collect();
    if let Some(repo) = p.value("repo") {
        let needle = repo.to_lowercase();
        items.retain(|t| {
            let alias = t.get("alias").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            format!("{alias} {}", pyos::path_name(&t.get("repo").map(py_str).unwrap_or_default())).to_lowercase().contains(&needle)
        });
    }
    if p.flag("unmerged") {
        items.retain(|t| t.get("merge_state").and_then(Value::as_str) == Some("unmerged") || flag(t, "files"));
    }
    if let Some(idle) = p.float("idle") {
        items.retain(|t| {
            t.get("last_active_at").filter(|v| truthy(v)).and_then(|v| num(Some(v))).is_some_and(|at| now - at >= idle * 86400.0)
        });
    }
    let sort = p.value("sort").unwrap_or("active");
    let key = |t: &Value| -> f64 {
        let n = |k: &str| report::num_or0(t.get(k).filter(|v| truthy(v)));
        match sort {
            "size" => -n("disk_bytes"),
            "mem" => -(report::memory(t) as f64),
            "created" => n("created_at"),
            _ => -n("last_active_at"),
        }
    };
    if sort == "name" {
        items.sort_by(|a, b| report::path_of(a).cmp(&report::path_of(b)));
    } else {
        items.sort_by(|a, b| key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal));
    }
    let orphans = work::connect().ok().and_then(|c| scan::cached(&c, "orphans")).unwrap_or(json!([]));
    if p.flag("json") {
        output(&json!({"observed_at": now, "worktrees": items, "orphans": orphans}));
        return 0;
    }
    if items.is_empty() {
        println!(
            "没有附属工作树{}。首次使用可运行 hb work scan 立即采集。",
            if p.flag("all") { "" } else { "；加 -a 连同主工作树一起显示" }
        );
        return 0;
    }
    println!("{}", report::table(&items, now));
    println!();
    println!("{}", report::summary(&items));
    let observed = items.iter().map(|t| report::num_or0(t.get("observed_at").filter(|v| truthy(v)))).fold(f64::NEG_INFINITY, f64::max);
    let observed_value = items
        .iter()
        .map(|t| t.get("observed_at").filter(|v| truthy(v)).cloned().unwrap_or(json!(0)))
        .fold(None, |m: Option<Value>, v| match m {
            Some(m) if num(Some(&v)).unwrap_or(0.0) <= num(Some(&m)).unwrap_or(0.0) => Some(m),
            _ => Some(v),
        })
        .unwrap_or(json!(0));
    if now - observed > 120.0 {
        println!("提示：记录更新于{}，hb 守护进程可能未运行；加 --live 立即采集。", report::ago(Some(&observed_value), now));
    }
    let mut stale: Vec<String> = items
        .iter()
        .filter(|t| {
            !flag(t, "missing")
                && flag(t, "target")
                && t.get("last_fetch").filter(|v| truthy(v)).and_then(|v| num(Some(v))).is_none_or(|f| now - f > 6.0 * 3600.0)
        })
        .map(|t| pyos::path_name(&t.get("repo").map(py_str).unwrap_or_default()))
        .collect();
    stale.sort();
    stale.dedup();
    if !stale.is_empty() {
        println!("提示：{} 的远端引用超过 6 小时未更新，合并判断可能偏旧。", stale.join("、"));
    }
    let orphans = orphans.as_array().cloned().unwrap_or_default();
    if !orphans.is_empty() && !(p.flag("unmerged") || p.float("idle").is_some() || p.value("repo").is_some()) {
        println!("\n孤立目录：");
        let base = report::base_of(&items);
        for o in &orphans {
            println!("  {}  {}", report::name_of(&o.get("path").map(py_str).unwrap_or_default(), &base), o.get("reason").map(py_str).unwrap_or_default());
        }
    }
    0
}

fn show(p: &Parsed) -> i32 {
    let name = p.positional[0].clone();
    let items = records("trees");
    let base = report::base_of(&items);
    let hits: Vec<Value> = items
        .into_iter()
        .filter(|t| {
            let path = report::path_of(t);
            path.contains(&name) || report::name_of(&path, &base).contains(&name)
        })
        .collect();
    if hits.is_empty() {
        eprintln!("没有匹配 {name} 的工作树；可先运行 hb work scan");
        return 1;
    }
    if p.flag("json") {
        output(&Value::Array(hits));
        return 0;
    }
    let known = records("sessions");
    let now = pyos::now();
    let blocks: Vec<String> =
        hits.iter().map(|t| format!("== {}\n{}", report::name_of(&report::path_of(t), &base), report::detail(t, &known, now))).collect();
    println!("{}", blocks.join("\n\n"));
    0
}

fn sessions(p: &Parsed, settings: &Settings) -> i32 {
    let now = pyos::now();
    let last_seen = |s: &Value| report::num_or0(s.get("last_seen").filter(|v| truthy(v)));
    let mut items: Vec<Value> = records("sessions");
    if !p.flag("all") {
        items.retain(|s| flag(s, "active") || now - last_seen(s) < 30.0 * 86400.0);
    }
    items.sort_by(|a, b| {
        (!flag(a, "active"), -last_seen(a)).partial_cmp(&(!flag(b, "active"), -last_seen(b))).unwrap_or(std::cmp::Ordering::Equal)
    });
    if p.flag("json") {
        output(&Value::Array(items));
        return 0;
    }
    if items.is_empty() {
        println!("还没有登记的会话。");
        return 0;
    }
    for s in &items {
        let mark = if flag(s, "active") { "●" } else { "○" };
        let place = match s.get("primary").filter(|v| truthy(v)) {
            Some(v) => py_str(v),
            None => {
                let list = s.get("worktrees").filter(|v| truthy(v)).and_then(Value::as_array).cloned();
                match list {
                    Some(l) => l.last().map(py_str).unwrap_or_default(),
                    None => s.get("cwd").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "-".into()),
                }
            }
        };
        let agent = match s.get("agent") {
            None => "?".to_string(),
            Some(v) => py_str(v),
        };
        println!("{mark} {}  [{agent}] {}  {place}", settings.title(s), report::ago(s.get("last_seen"), now));
    }
    0
}

/// 列出可删与跳过的工作树，确认一次后逐个删除并报告释放的空间。
fn reclaim(p: &Parsed, settings: &Settings) -> i32 {
    let color = unsafe { libc::isatty(1) } == 1;
    let paint = |text: &str, code: &str| if color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() };
    println!("正在逐个复核可回收的工作树…");
    let _ = std::io::stdout().flush();
    let fetch = !p.flag("no_fetch");
    let (mut plan, _) = cleanup::reclaim_plan(fetch, settings);
    let stored = records("trees");
    let base_items: Vec<Value> = if stored.is_empty() { plan.ready.iter().map(|t| t["tree"].clone()).collect() } else { stored };
    let base = report::base_of(&base_items);
    let name = |t: &Value| report::name_of(&report::path_of(t), &base);
    let exclude = p.list("exclude");
    let tree_path = |t: &serde_json::Map<String, Value>| t.get("tree").map(report::path_of).unwrap_or_default();
    let (kept, ready): (Vec<_>, Vec<_>) = plan.ready.drain(..).partition(|t| exclude.iter().any(|x| tree_path(t).contains(x.as_str())));
    plan.ready = ready;
    let disk = |t: &serde_json::Map<String, Value>| t["tree"].get("disk_bytes").filter(|v| truthy(v)).cloned().unwrap_or(json!(0));
    let bytes = report::sum_values(plan.ready.iter().map(disk));
    let kept_paths: Vec<String> = kept.iter().map(tree_path).collect();
    let in_list = |c: &Value, k: &str| c[k].as_array().cloned().unwrap_or_default().iter().map(py_str).collect::<Vec<_>>();
    let prefixes: Vec<String> = if p.flag("keep_containers") {
        vec![]
    } else {
        plan.containers
            .iter()
            .filter(|c| (p.flag("orphan_containers") || !flag(c, "orphan")) && !in_list(c, "paths").iter().any(|x| kept_paths.contains(x)))
            .map(|c| py_str(&c["prefix"]))
            .collect()
    };
    let chosen: Vec<&Value> = plan.containers.iter().filter(|c| prefixes.contains(&py_str(&c["prefix"]))).collect();
    if plan.ready.is_empty() && plan.skipped.is_empty() && kept.is_empty() && plan.containers.is_empty() {
        println!(
            "没有建议可回收的工作树。可回收的条件：附属工作树已合入目标分支、没有改动、闲置超过 {} 小时；没有附属工作树的仓库不参与回收。",
            py_str(&settings.get_value("reclaim_hours"))
        );
        return 0;
    }
    println!("\n可回收 {} 个，合计 {}：", plan.ready.len(), report::size(Some(&bytes)));
    for t in &plan.ready {
        let tree = &t["tree"];
        println!(
            "  {} {} {}  {}",
            paint("✓", "32"),
            report::pad(&report::clip(&name(tree), 56), 56),
            report::rjust(&report::size(tree.get("disk_bytes")), 7),
            paint(&tree.get("branch").map(py_str).unwrap_or_default(), "2")
        );
    }
    if !plan.containers.is_empty() {
        let memory: i64 = chosen.iter().map(|c| c["memory"].as_i64().unwrap_or(0)).sum();
        println!("\n测试容器 {} 组，将删除 {} 组、释放约 {} 内存：", plan.containers.len(), chosen.len(), report::size_int(memory));
        for c in &plan.containers {
            let prefix = py_str(&c["prefix"]);
            let picked = prefixes.contains(&prefix);
            let mark = if picked { paint("✓", "32") } else { paint("○", "33") };
            let note = if flag(c, "orphan") && !picked { "孤立，默认保留（--orphan-containers 一并删除）".to_string() } else { py_str(&c["req"]) };
            println!(
                "  {mark} {} {} 个 {}  {}",
                report::pad(&format!("{prefix}-*"), 20),
                report::rjust(&in_list(c, "names").len().to_string(), 2),
                report::rjust(&report::size(c.get("memory")), 7),
                paint(&note, "2")
            );
        }
    }
    if !kept.is_empty() {
        println!("\n按 --exclude 保留 {} 个：", kept.len());
        for t in &kept {
            println!("  {} {}", paint("○", "33"), name(&t["tree"]));
        }
    }
    if !plan.skipped.is_empty() {
        println!("\n跳过 {} 个：", plan.skipped.len());
        for t in &plan.skipped {
            println!("  {} {}", paint("✗", "31"), name(&t["tree"]));
            for reason in t.get("reasons").and_then(Value::as_array).into_iter().flatten() {
                println!("{}", paint(&format!("      {}", py_str(reason)), "2"));
            }
        }
    }
    if (plan.ready.is_empty() && chosen.is_empty()) || p.flag("dry_run") {
        return 0;
    }
    if !p.flag("yes") {
        print!(
            "\n确认删除 {} 个工作树目录（约 {}，分支保留）与 {} 组测试容器？[y/N] ",
            plan.ready.len(),
            report::size(Some(&bytes)),
            chosen.len()
        );
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        match std::io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => {
                eprintln!("hb work reclaim: EOF when reading a line");
                return 1;
            }
            Ok(_) => {}
        }
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("已取消，未删除任何目录。");
            return 0;
        }
    }
    let mut progress = |tree: &Value, error: Option<&str>| {
        let mark = if error.is_some() { paint("✗", "31") } else { paint("✓", "32") };
        let tail = error.map(|e| paint(&format!("  {e}"), "2")).unwrap_or_default();
        println!("  {mark} {}{tail}", name(tree));
        let _ = std::io::stdout().flush();
    };
    let result = cleanup::reclaim_apply(&plan, &mut progress, fetch, &prefixes, settings);
    let mut line = format!("\n已删除 {} 个工作树目录，释放约 {}；分支均保留。", result.removed.len(), report::size(Some(&result.bytes)));
    if !result.containers.is_empty() {
        line += &format!(" 删除 {} 组测试容器，释放约 {} 内存。", result.containers.len(), report::size_int(result.memory));
    }
    if !result.failed.is_empty() {
        line += &format!(" {} 项未完成。", result.failed.len());
    }
    println!("{line}");
    i32::from(!result.failed.is_empty())
}
