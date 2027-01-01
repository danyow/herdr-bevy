//! 看板“工作台”页签：工作树与代理会话两个视图共用一个组件。
//!
//! 全部是可选中的文字表格，页面上直接写出当前可用的按键；拖选只复制，不触发操作。
//! 数据来自本机工作台记录（work.sqlite），读取与操作都在后台线程里执行。

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Map, Value, json};

use super::app::{self, Bg, Cx, Layer, MenuLayer, Page, TextLayer};
use super::ui::{self, Cell, Table, cell, put, styled};
use crate::config::truthy;
use crate::pyos::{self, py_str};
use crate::work::Settings;
use crate::work_cleanup as cleanup;
use crate::work_report as report;
use crate::work_scan as scan;

type Obj = Map<String, Value>;

pub const KEYS_TREES: &str = "↑↓ 选择  Enter 详情  / 搜索  c 预览清理  C 一键回收  o 批量询问  s 排序  r 采集  y 复制行  Y 复制全部  Esc 返回";
pub const KEYS_SESSIONS: &str = "↑↓ 选择  Enter 跳转或恢复  / 搜索  m 查询 MR 状态  o 批量询问  r 采集  y 复制行  Y 复制全部  Esc 返回";
const SORTS: [&str; 5] = ["active", "size", "mem", "created", "name"];
const HISTORY_LIMIT: usize = 40;
const SEARCH_PLACEHOLDER: &str = "搜索：多个词用空格分开，需全部命中；Enter 完成，Esc 清除";
// 任务行取成员里最需要关注的建议。
const ADVICE_ORDER: [&str; 14] =
    ["有未提交!", "未合入且未推送!", "目录缺失", "进行中", "有未提交(已合入)", "待合并/已放弃?", "合并未知", "检查失败", "登记保留", "已锁定", "有忽略项", "已合入", "可回收", "登记已移除"];

fn sort_label(sort: &str) -> &'static str {
    match sort {
        "size" => "磁盘",
        "mem" => "内存",
        "created" => "创建时间",
        "name" => "名称",
        _ => "最近活跃",
    }
}

fn advice_style(advice: &str) -> Style {
    let orange = Color::Indexed(208);
    match advice {
        "可回收" => ui::fg(Color::Green),
        "已合入" => ui::fg(Color::Cyan),
        "进行中" => ui::fg(Color::Yellow),
        "有未提交!" | "未合入且未推送!" => ui::fg(Color::Red).add_modifier(Modifier::BOLD),
        "有未提交(已合入)" | "待合并/已放弃?" => ui::fg(orange),
        "登记保留" | "已锁定" | "有忽略项" => ui::fg(Color::Magenta),
        "目录缺失" | "检查失败" => ui::fg(Color::Red),
        _ => Style::default(),
    }
}

// ---- 小工具 ----

fn flag(v: &Value, k: &str) -> bool {
    v.get(k).is_some_and(truthy)
}

fn registered(t: &Value) -> bool {
    t.get("registered").is_none_or(truthy)
}

/// 取值文本：null 写成 `-`，键不存在时用 default。
fn text_or(v: &Value, k: &str, default: &str) -> String {
    match v.get(k) {
        None | Some(Value::Null) => default.to_string(),
        Some(x) => py_str(x),
    }
}

/// 取文本；缺失或为空值时为空串。
fn truthy_text(v: &Value, k: &str) -> String {
    v.get(k).filter(|x| truthy(x)).map(py_str).unwrap_or_default()
}

fn path_of(t: &Value) -> String {
    report::path_of(t)
}

fn list(v: &Value, k: &str) -> Vec<Value> {
    v.get(k).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn strings(v: &Value, k: &str) -> Vec<String> {
    list(v, k).iter().map(py_str).collect()
}

fn now() -> f64 {
    pyos::now()
}

// ---- 编号显示与搜索 ----

fn number_aliases(settings: &Settings, reqs: &[String], mrs: &[Value]) -> Vec<(String, String)> {
    let mut result = Vec::new();
    let mut seen_req: Vec<&String> = Vec::new();
    for r in reqs {
        if seen_req.contains(&r) {
            continue;
        }
        seen_req.push(r);
        let Some(rule) = settings.rule_of(r) else {
            result.push((format!("需求 {r}"), r.clone()));
            continue;
        };
        let n = r.rsplit('-').next().unwrap_or("").to_string();
        let short = n.trim_start_matches('0');
        let short = if short.is_empty() { "0" } else { short };
        let p = &rule.prefix;
        let mut names = vec![r.clone(), format!("{p}{n}"), format!("{p}-{short}"), format!("{p}{short}")];
        if !rule.short.is_empty() {
            names.push(format!("{}{n}", rule.short));
            names.push(format!("{}{short}", rule.short));
        }
        result.push((format!("需求 {}", settings.req_label(r)), dedup(names).join(" ")));
    }
    let mut seen: Vec<Value> = Vec::new();
    for mr in mrs {
        let url = mr.get("url").cloned().unwrap_or(Value::Null);
        if seen.contains(&url) {
            continue;
        }
        seen.push(url);
        let n = mr.get("number").map(py_str).unwrap_or_default();
        let role = truthy_text(mr, "role");
        let label = Settings::mr_label(mr);
        let terms = vec![
            label.clone(),
            format!("{role}{n}"),
            format!("!{n}"),
            format!("#{n}"),
            format!("MR{n}"),
            format!("MR!{n}"),
            format!("PR{n}"),
            format!("PR#{n}"),
            mr.get("url").map(py_str).unwrap_or_default(),
        ];
        let terms: Vec<String> = dedup(terms).into_iter().filter(|t| !t.is_empty()).collect();
        result.push((format!("MR {label}"), terms.join(" ")));
    }
    result
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in items {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

fn number_terms(settings: &Settings, reqs: &[String], mrs: &[Value]) -> String {
    number_aliases(settings, reqs, mrs).into_iter().map(|(_, a)| a).collect::<Vec<_>>().join(" ")
}

/// 行名后的编号简写：最近两个需求与三个 MR，其余计为“另N项”。
fn number_summary(settings: &Settings, reqs: &[String], mrs: &[Value], skip: &[String]) -> String {
    let reqs: Vec<Value> = reqs.iter().filter(|r| !skip.contains(r)).map(|r| json!(r)).collect();
    let mut parts: Vec<String> = settings.pick(&reqs, 2, None).iter().map(|r| settings.req_label(&py_str(r))).collect();
    parts.extend(settings.pick(mrs, 3, None).iter().map(Settings::mr_label));
    let extra = reqs.len().saturating_sub(2) + mrs.len().saturating_sub(3);
    if extra > 0 {
        parts.push(format!("另{extra}项"));
    }
    parts.join(" · ")
}

/// 多个词须全部出现，不分大小写；需求编号词要求前面不是字母（ABC-016 不命中 XABC-016）。
pub fn matches(settings: &Settings, query: &str, text: &str) -> bool {
    let text = text.to_lowercase();
    let loose: String = text.chars().filter(|c| *c != '-' && *c != '_').collect();
    let prefixes: Vec<String> = settings.requirements.iter().map(|r| regex::escape(&r.prefix.to_lowercase())).collect();
    let rx = (!prefixes.is_empty()).then(|| regex::Regex::new(&format!(r"^(?:{})-?\d*$", prefixes.join("|"))).unwrap());
    for term in query.to_lowercase().split_whitespace() {
        if rx.as_ref().is_some_and(|rx| rx.is_match(term)) {
            let mut found = false;
            let mut at = 0;
            while let Some(i) = text[at..].find(term).map(|i| i + at) {
                if !text[..i].chars().next_back().is_some_and(|c| c.is_ascii_lowercase()) {
                    found = true;
                    break;
                }
                at = i + text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            }
            if !found {
                return false;
            }
        } else {
            let stripped: String = term.chars().filter(|c| *c != '-' && *c != '_').collect();
            if !text.contains(term) && !loose.contains(&stripped) {
                return false;
            }
        }
    }
    true
}

/// 搜索词命中了哪些编号：只看带数字的词；行名里已写明的编号不再列出。
fn number_hits(settings: &Settings, query: &str, numbers: &[(String, String)], label: &str) -> Vec<String> {
    let terms: Vec<&str> = query.split_whitespace().filter(|t| t.chars().any(|c| c.is_ascii_digit())).collect();
    let in_label = settings.reqs_in(label);
    numbers
        .iter()
        .filter(|(name, aliases)| {
            terms.iter().any(|t| matches(settings, t, aliases))
                && !label.contains(name.split_whitespace().last().unwrap_or(""))
                && !in_label.contains(&aliases.split_whitespace().next().unwrap_or("").to_string())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// 工作树关联的需求与 MR：分支和目录名里的编号，以及在其中工作过的会话登记的编号。
fn tree_numbers(t: &Value, sessions: &[Value], settings: &Settings) -> (Vec<String>, Vec<Value>) {
    let path = path_of(t);
    let mut reqs = settings.reqs_in(&format!("{} {path}", text_or(t, "branch", "")));
    let mut mrs: Vec<Value> = Vec::new();
    for s in sessions {
        let in_trees = strings(s, "worktrees").contains(&path);
        let primary = s.get("primary").and_then(Value::as_str) == Some(path.as_str());
        let active = s.get("activity").and_then(Value::as_object).is_some_and(|a| a.contains_key(&path));
        if in_trees || primary || active {
            for r in strings(s, "reqs") {
                if !reqs.contains(&r) {
                    reqs.push(r);
                }
            }
            let known: Vec<Value> = mrs.iter().map(|m| m.get("url").cloned().unwrap_or(Value::Null)).collect();
            for m in list(s, "mrs") {
                if !known.contains(&m.get("url").cloned().unwrap_or(Value::Null)) {
                    mrs.push(m);
                }
            }
        }
    }
    (reqs, mrs)
}

/// 补上 Claude/Codex 自己记录、但 hb 还没登记的历史会话，供搜索和恢复。
fn with_native(mut sessions: Vec<Value>) -> Vec<Value> {
    let mut known: BTreeSet<String> = sessions.iter().map(|s| text_or(s, "id", "")).collect();
    let mut found = scan::claude_sessions();
    found.extend(scan::codex_sessions());
    for n in found {
        let sid = format!("{}:{}", n.agent, n.id);
        if !known.insert(sid.clone()) {
            continue;
        }
        let title = if truthy(&n.title) { n.title.clone() } else { Value::Null };
        let at = if truthy(&n.at) { n.at.clone() } else { json!(0) };
        sessions.push(json!({"id": sid, "agent": n.agent, "cwd": n.cwd, "title": title, "last_seen": at, "active": false,
                             "reqs": [], "mrs": [], "worktrees": [], "native_only": true}));
    }
    sessions
}

/// 任务里的成员名：有别名时“别名 仓库名”，否则仓库名。
fn member_label(t: &Value) -> String {
    let name = pyos::path_name(&text_or(t, "repo", ""));
    let alias = truthy_text(t, "alias");
    if !alias.is_empty() && alias != name { format!("{alias} {name}") } else { name }
}

#[derive(Clone, PartialEq, PartialOrd)]
enum SortKey {
    Num(f64),
    Text(String),
}

fn sort_key(sort: &str, t: &Value) -> SortKey {
    let n = |k: &str| report::num_or0(t.get(k).filter(|v| truthy(v)));
    match sort {
        "size" => SortKey::Num(-n("disk_bytes")),
        "mem" => SortKey::Num(-(report::memory(t) as f64)),
        "created" => SortKey::Num(n("created_at")),
        "name" => SortKey::Text(path_of(t)),
        _ => SortKey::Num(-n("last_active_at")),
    }
}

fn sort_by_key<T>(items: &mut [T], key: impl Fn(&T) -> SortKey) {
    items.sort_by(|a, b| key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal));
}

// ---- 行 ----

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Section,
    Task,
    Tree,
    Container,
    Orphan,
    Session,
}

#[derive(Clone)]
pub struct Row {
    pub id: String,
    pub kind: Kind,
    pub cells: Vec<Cell>,
    pub record: Value,
    pub members: Vec<Value>,
    pub search: String,
}

fn row(id: impl Into<String>, kind: Kind, cells: Vec<Cell>, record: Value, search: String) -> Row {
    Row { id: id.into(), kind, cells, record, members: vec![], search }
}

fn blanks(n: usize) -> Vec<Cell> {
    (0..n).map(|_| cell("")).collect()
}

fn section(id: &str, title: &str, width: usize) -> Row {
    let mut cells = vec![styled(title, ui::bold())];
    cells.extend(blanks(width - 1));
    row(id, Kind::Section, cells, Value::Null, String::new())
}

pub struct Inputs<'a> {
    pub trees: &'a [Value],
    pub sessions: &'a [Value],
    pub containers: &'a [Value],
    pub orphans: &'a [Value],
    pub settings: &'a Settings,
}

pub fn build_tree_rows(d: &Inputs, sort: &str) -> Vec<Row> {
    let now = now();
    let live: Vec<Value> = d.trees.iter().filter(|t| registered(t)).cloned().collect();
    let base = if live.is_empty() { "/".to_string() } else { report::base_of(&live) };
    let keys = report::task_keys(&live);
    let key_of = |p: &str| keys.iter().find(|(k, _)| k == p).map(|(_, v)| v.clone()).unwrap_or_default();
    let linked: Vec<&Value> = live.iter().filter(|t| !flag(t, "main")).collect();
    let settings = d.settings;

    let tree_cells = |t: &Value, label: &str, context: &str| -> Vec<Cell> {
        let (reqs, mrs) = tree_numbers(t, d.sessions, settings);
        let disk = match t.get("disk_bytes") {
            None | Some(Value::Null) => "-".to_string(),
            v => report::size(v),
        };
        let unpushed = if flag(t, "missing") || t.get("branch").and_then(Value::as_str) == Some("detached") {
            "-".to_string()
        } else if !flag(t, "upstream") {
            "无远端".to_string()
        } else {
            t.get("unpushed").map(py_str).unwrap_or_else(|| "-".into())
        };
        let mem = report::memory(t);
        let active = flag(t, "active_now");
        let files = list(t, "files").len();
        let advice = text_or(t, "advice", "-");
        vec![
            styled(format!("{} {label}", if active { "●" } else { "○" }), if active { ui::fg(Color::Yellow) } else { Style::default() }),
            cell(text_or(t, "branch", "-")),
            cell(report::merge_text(t)),
            styled(files.to_string(), if files > 0 { ui::fg(Color::Red).add_modifier(Modifier::BOLD) } else { Style::default() }),
            cell(unpushed),
            cell(disk),
            cell(if mem != 0 { report::size_int(mem) } else { "-".into() }),
            cell(format!(
                "{}·{}",
                report::ago(t.get("last_active_at"), now),
                t.get("last_active_src").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "-".into())
            )),
            styled(advice.clone(), advice_style(&advice)),
            cell(number_summary(settings, &reqs, &mrs, &settings.reqs_in(&format!("{label} {context}")))),
        ]
    };
    let search_of = |t: &Value| -> String {
        let (reqs, mrs) = tree_numbers(t, d.sessions, settings);
        [path_of(t), text_or(t, "branch", ""), truthy_text(t, "alias"), text_or(t, "advice", ""), number_terms(settings, &reqs, &mrs)].join(" ")
    };

    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    for t in &linked {
        let (key, name) = key_of(&path_of(t));
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some(g) => g.1.push((*t).clone()),
            None => groups.push((key.clone(), vec![(*t).clone()])),
        }
        names.insert(key, name);
    }
    let mut by_prefix: Vec<(String, Vec<Value>)> = Vec::new();
    for c in d.containers {
        let prefix = text_or(c, "prefix", "");
        match by_prefix.iter_mut().find(|(p, _)| *p == prefix) {
            Some(g) => g.1.push(c.clone()),
            None => by_prefix.push((prefix, vec![c.clone()])),
        }
    }
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    let group_key = |key: &str, members: &[Value]| -> SortKey {
        if sort == "name" {
            return SortKey::Text(names.get(key).cloned().unwrap_or_default());
        }
        members.iter().map(|t| sort_key(sort, t)).fold(None, |acc: Option<SortKey>, k| match acc {
            Some(a) if a <= k => Some(a),
            _ => Some(k),
        }).unwrap()
    };
    let mut rows: Vec<Row> = Vec::new();
    if !groups.is_empty() {
        rows.push(section("section:linked", "附属工作树", 10));
    }
    let mut keyed: Vec<(SortKey, String, Vec<Value>)> = groups.into_iter().map(|(k, m)| (group_key(&k, &m), k, m)).collect();
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, key, mut members) in keyed {
        sort_by_key(&mut members, |t| sort_key(sort, t));
        let name = names.get(&key).cloned().unwrap_or_default();
        let req = if d.containers.is_empty() { None } else { scan::container_req_of(&name, settings) };
        let boxes: Vec<Value> = by_prefix
            .iter()
            .filter(|(_, cs)| req.as_deref().is_some_and(|r| cs[0].get("req").and_then(Value::as_str) == Some(r)))
            .flat_map(|(_, cs)| cs.iter().cloned())
            .collect();
        for c in &boxes {
            claimed.insert(text_or(c, "prefix", ""));
        }
        if members.len() == 1 && boxes.is_empty() {
            let t = &members[0];
            rows.push(row(path_of(t), Kind::Tree, tree_cells(t, &report::name_of(&path_of(t), &base), ""), t.clone(), search_of(t)));
            continue;
        }
        let rank = |a: &str| ADVICE_ORDER.iter().position(|x| *x == a).unwrap_or(ADVICE_ORDER.len());
        let advices: Vec<String> = members.iter().map(|t| text_or(t, "advice", "")).collect();
        let worst = advices.iter().min_by_key(|a| rank(a)).cloned().unwrap_or_default();
        let active = members.iter().map(|t| report::num_or0(t.get("last_active_at").filter(|v| truthy(v)))).fold(0.0, f64::max);
        let disk: f64 = members.iter().map(|t| report::num_or0(t.get("disk_bytes").filter(|v| truthy(v)))).sum();
        let files: usize = members.iter().map(|t| list(t, "files").len()).sum();
        let active_v = if active > 0.0 { json!(active) } else { Value::Null };
        let mut task = row(
            format!("task:{key}"),
            Kind::Task,
            vec![
                styled(format!("▾ {name}"), ui::bold()),
                cell(members.iter().map(member_label).collect::<Vec<_>>().join("、")),
                cell(""),
                cell(files.to_string()),
                cell(""),
                cell(if disk > 0.0 { report::size(Some(&report::sum_values(members.iter().map(|t| t.get("disk_bytes").filter(|v| truthy(v)).cloned().unwrap_or(json!(0)))))) } else { "-".into() }),
                cell(""),
                cell(report::ago(Some(&active_v), now)),
                styled(worst.clone(), advice_style(&worst)),
                cell(""),
            ],
            Value::Null,
            members.iter().map(search_of).collect::<Vec<_>>().join(" ") + " " + &name,
        );
        task.members = members.clone();
        rows.push(task);
        for (i, t) in members.iter().enumerate() {
            let branch = if i == members.len() - 1 && boxes.is_empty() { "└" } else { "├" };
            rows.push(row(
                path_of(t),
                Kind::Tree,
                tree_cells(t, &format!("  {branch} {}", member_label(t)), &name),
                t.clone(),
                search_of(t) + " " + &name,
            ));
        }
        if !boxes.is_empty() {
            let memory: i64 = boxes.iter().map(|c| c.get("memory").and_then(Value::as_i64).unwrap_or(0)).sum();
            let running = boxes.iter().filter(|c| c.get("state").and_then(Value::as_str) == Some("running")).count();
            let mut cells = vec![styled(format!("  └ 测试容器 {} 个 · 运行 {running} · 内存 {}", boxes.len(), report::size_int(memory)), ui::dim())];
            cells.extend(blanks(9));
            let search = boxes.iter().map(|c| text_or(c, "name", "")).collect::<Vec<_>>().join(" ");
            rows.push(row(format!("containers:{key}"), Kind::Container, cells, json!({"containers": boxes}), search));
        }
    }
    let mut mains: Vec<Value> = live.iter().filter(|t| flag(t, "main")).cloned().collect();
    if !mains.is_empty() {
        rows.push(section("section:main", "主工作树", 10));
        sort_by_key(&mut mains, |t| sort_key(sort, t));
        for t in &mains {
            let name = report::name_of(&path_of(t), &base);
            let alias = truthy_text(t, "alias");
            let label = if alias.is_empty() { name } else { format!("{alias} {name}") };
            rows.push(row(path_of(t), Kind::Tree, tree_cells(t, &label, ""), t.clone(), search_of(t)));
        }
    }
    let mut loose_prefixes: Vec<&(String, Vec<Value>)> = by_prefix.iter().filter(|(p, _)| !claimed.contains(p)).collect();
    loose_prefixes.sort_by(|a, b| a.0.cmp(&b.0));
    if !d.orphans.is_empty() || !loose_prefixes.is_empty() {
        rows.push(section("section:orphans", "孤立目录与容器", 10));
        for o in d.orphans {
            let path = text_or(o, "path", "");
            let reason = text_or(o, "reason", "");
            let mut cells = vec![styled(report::name_of(&path, &base), ui::dim()), styled(reason.clone(), ui::dim())];
            cells.extend(blanks(8));
            rows.push(row(format!("orphan:{path}"), Kind::Orphan, cells, o.clone(), format!("{path} {reason}")));
        }
        for (prefix, cs) in loose_prefixes {
            let memory: i64 = cs.iter().map(|c| c.get("memory").and_then(Value::as_i64).unwrap_or(0)).sum();
            let cells = vec![
                styled(format!("{prefix}-*（{} 个容器）", cs.len()), ui::dim()),
                styled(text_or(&cs[0], "req", ""), ui::dim()),
                cell(""),
                cell(""),
                cell(""),
                cell(""),
                cell(report::size_int(memory)),
                cell(""),
                styled("孤立容器", ui::dim()),
                cell(""),
            ];
            let search = cs.iter().map(|c| text_or(c, "name", "")).collect::<Vec<_>>().join(" ");
            rows.push(row(format!("container:{prefix}"), Kind::Container, cells, json!({"containers": cs}), search));
        }
    }
    rows
}

pub fn build_session_rows(d: &Inputs, searching: bool) -> Vec<Row> {
    let now = now();
    let base = if d.trees.is_empty() { "/".to_string() } else { report::base_of(d.trees) };
    let last_seen = |s: &Value| report::num_or0(s.get("last_seen").filter(|v| truthy(v)));
    let mut ordered: Vec<Value> = d.sessions.to_vec();
    ordered.sort_by(|a, b| {
        (!flag(a, "active"), -last_seen(a)).partial_cmp(&(!flag(b, "active"), -last_seen(b))).unwrap_or(std::cmp::Ordering::Equal)
    });
    let live: Vec<&Value> = ordered.iter().filter(|s| flag(s, "active")).collect();
    let mut history: Vec<&Value> = ordered.iter().filter(|s| !flag(s, "active")).collect();
    if !searching {
        history.truncate(HISTORY_LIMIT);
    }
    let history_title = if searching { "历史会话".to_string() } else { format!("历史会话（最近 {HISTORY_LIMIT} 个，搜索时查全部）") };
    let mut rows = Vec::new();
    for (title, group) in [("活动会话".to_string(), live), (history_title, history)] {
        if group.is_empty() {
            continue;
        }
        rows.push(section(&format!("section:{title}"), &title, 6));
        for s in group {
            let wts = strings(s, "worktrees");
            let r#where = match s.get("primary").filter(|v| truthy(v)) {
                Some(p) => py_str(p),
                None if !wts.is_empty() => wts.last().unwrap().clone(),
                None => truthy_text(s, "cwd"),
            };
            let reqs = strings(s, "reqs");
            let mrs = list(s, "mrs");
            let active = flag(s, "active");
            let title = [truthy_text(s, "locked_title"), truthy_text(s, "title")].into_iter().find(|t| !t.is_empty()).unwrap_or_else(|| {
                let cwd = s.get("cwd").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "?".into());
                pyos::path_name(&cwd)
            });
            let status = s.get("status").and_then(Value::as_str).unwrap_or("").to_string();
            let cells = vec![
                styled(format!("{} {title}", if active { "●" } else { "○" }), if active { ui::fg(Color::Yellow) } else { Style::default() }),
                cell(match s.get("agent") {
                    None => "?".to_string(),
                    Some(Value::Null) => "-".to_string(),
                    Some(a) => py_str(a),
                }),
                cell(status),
                cell(report::ago(s.get("last_seen"), now)),
                cell(if r#where.is_empty() { "-".to_string() } else { report::name_of(&r#where, &base) }),
                cell(number_summary(d.settings, &reqs, &mrs, &[])),
            ];
            let search = [text_or(s, "id", ""), truthy_text(s, "title"), truthy_text(s, "cwd"), r#where.clone(), number_terms(d.settings, &reqs, &mrs)].join(" ");
            rows.push(row(text_or(s, "id", ""), Kind::Session, cells, s.clone(), search));
        }
    }
    rows
}

fn tree_brief(t: &Value, sessions: &[Value], settings: &Settings) -> String {
    let (reqs, mrs) = tree_numbers(t, sessions, settings);
    let mut lines = vec![
        path_of(t),
        format!(
            "分支 {}  目标 {}  {}  {}",
            t.get("branch").map(py_str).unwrap_or_else(|| "None".into()),
            t.get("target").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "无".into()),
            report::merge_text(t),
            text_or(t, "merge_evidence", "")
        ),
    ];
    if !reqs.is_empty() || !mrs.is_empty() {
        let mut parts: Vec<String> = reqs.iter().map(|r| settings.req_label(r)).collect();
        parts.extend(mrs.iter().map(Settings::mr_label));
        lines.push(format!("编号 {}", parts.join("  ")));
    }
    let recent = t.get("activity").and_then(|a| a.get("recent")).and_then(Value::as_array).cloned().unwrap_or_default();
    if !recent.is_empty() {
        let items: Vec<String> = recent
            .iter()
            .take(3)
            .map(|r| {
                let title = r.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| text_or(r, "session", ""));
                format!("{title}（{}）", report::ago(r.get("last"), now()))
            })
            .collect();
        lines.push(format!("最近会话 {}", items.join("；")));
    }
    if flag(t, "error") {
        lines.push(format!("检查错误 {}", text_or(t, "error", "")));
    }
    lines.join("\n")
}

/// providers.state_text
fn state_text(mr: &Value) -> String {
    let p = mr.get("platform").filter(|v| truthy(v));
    let Some(p) = p else { return "未查询".into() };
    if flag(p, "merged") {
        return "已合并".into();
    }
    let state = p.get("state").filter(|v| truthy(v)).map(py_str);
    let label = match state.as_deref() {
        Some("opened") | Some("open") => "开启".to_string(),
        Some("closed") => "已关闭".to_string(),
        Some("merged") => "已合并".to_string(),
        Some("locked") => "已锁定".to_string(),
        Some(other) => other.to_string(),
        None => p.get("state").map(py_str).filter(|_| false).unwrap_or_else(|| "未知".into()),
    };
    let reason = p.get("reason").filter(|v| truthy(v)).map(py_str);
    match reason {
        Some(r) => format!("{label}（{r}）"),
        None => label,
    }
}

fn session_brief(s: &Value, settings: &Settings) -> String {
    let mut lines = vec![format!("{}  {}", text_or(s, "id", ""), settings.title(s))];
    let mut cwd_line = format!("目录 {}", s.get("cwd").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "-".into()));
    if flag(s, "primary") {
        cwd_line += &format!("  主要工作树 {}", text_or(s, "primary", ""));
    }
    lines.push(cwd_line);
    let r#where = if flag(s, "terminal") {
        Some(format!("hc 终端 {}", text_or(s, "terminal", "")))
    } else if flag(s, "pane") {
        Some(format!("Herdr 窗格 {} {}", truthy_text(s, "session"), text_or(s, "pane", "")))
    } else {
        None
    };
    if let Some(w) = r#where {
        lines.push(format!("{}{w}", if flag(s, "active") { "位置 " } else { "上次位置 " }));
    }
    let reqs = strings(s, "reqs");
    if !reqs.is_empty() {
        lines.push(format!("需求 {}", reqs.iter().map(|r| format!("{}({r})", settings.req_label(r))).collect::<Vec<_>>().join("  ")));
    }
    for mr in list(s, "mrs") {
        lines.push(format!("MR {}  {}  {}", Settings::mr_label(&mr), state_text(&mr), text_or(&mr, "url", "")));
    }
    if flag(s, "transcript") {
        lines.push(format!("会话记录 {}", text_or(s, "transcript", "")));
    }
    lines.join("\n")
}

// ---- 数据 ----

struct Data {
    trees: Vec<Value>,
    sessions: Vec<Value>,
    containers: Vec<Value>,
    orphans: Vec<Value>,
    settings: Settings,
    error: String,
}

/// 读取本机采集记录，不扫描 Git。
/// 数据库与配置都没变时，重新扫描 Claude、Codex 会话目录的间隔。
const NATIVE_REFRESH: std::time::Duration = std::time::Duration::from_secs(30);

/// 工作台数据库、WAL 与舰队配置的修改时间和大小：采集写入、合并 WAL 或改配置都会让它变化。
fn data_stamp() -> Vec<(Option<std::time::SystemTime>, u64)> {
    let db = crate::work::db_path();
    let wal = db.with_file_name("work.sqlite-wal");
    [db, wal, crate::paths::fleet_file()]
        .iter()
        .map(|p| std::fs::metadata(p).map(|m| (m.modified().ok(), m.len())).unwrap_or((None, 0)))
        .collect()
}

fn load_data() -> Data {
    let settings = Settings::load();
    match crate::work::connect() {
        Ok(c) => {
            let arr = |v: Option<Value>| v.and_then(|v| v.as_array().cloned()).unwrap_or_default();
            Data {
                trees: scan::records(&c, "trees"),
                sessions: with_native(scan::records(&c, "sessions")),
                containers: arr(scan::cached(&c, "containers")),
                orphans: arr(scan::cached(&c, "orphans")),
                settings,
                error: String::new(),
            }
        }
        Err(e) => Data { trees: vec![], sessions: vec![], containers: vec![], orphans: vec![], settings: Settings::default(), error: e.to_string() },
    }
}

/// 后台操作完成后要做的事。
pub enum Done {
    Collected { repos: usize, trees: usize, errors: Vec<String> },
    /// 跳转或恢复会话、新开询问：通知，弹窗模式下关闭看板。
    Jumped(String),
    Preview(Obj),
    Deleted(String),
    Mr(Value),
}

pub struct St {
    pub mode: &'static str,
    pub sort: &'static str,
    pub query: String,
    /// 搜索框显示中（search_shown）与是否有输入焦点（searching）。
    search_shown: bool,
    searching: bool,
    input: ui::Input,
    pub rows: Vec<Row>,
    pub trees: Vec<Value>,
    pub sessions: Vec<Value>,
    containers: Vec<Value>,
    orphans: Vec<Value>,
    pub settings: Settings,
    error: String,
    pub busy: String,
    loaded: bool,
    pub table: Table,
    detail: ui::TextBox,
    status: String,
    load: Option<Bg<Data>>,
    /// 上次读取的时间，以及当时工作台数据库、WAL 与舰队配置的修改时间和大小。
    stamp: Option<(std::time::Instant, Vec<(Option<std::time::SystemTime>, u64)>)>,
    job: Option<(String, Bg<Result<Done, String>>)>,
    signature: Vec<Vec<String>>,
}

pub type Shared = Rc<RefCell<St>>;

fn tree_columns() -> Vec<ui::Column> {
    ui::columns(&[
        ("名称", 44),
        ("分支", 30),
        ("合并", 14),
        ("改动", 4),
        ("未推送", 6),
        ("磁盘", 8),
        ("内存", 7),
        ("最近活跃", 16),
        ("建议", 16),
        ("编号", 24),
    ])
}

fn session_columns() -> Vec<ui::Column> {
    ui::columns(&[("标题", 48), ("代理", 7), ("状态", 8), ("最近", 9), ("工作树", 44), ("编号", 24)])
}

impl St {
    fn new() -> St {
        let mut table = Table::new(tree_columns());
        table.fixed = 1;
        table.zebra = true;
        St {
            mode: "trees",
            sort: "active",
            query: String::new(),
            search_shown: false,
            searching: false,
            input: ui::Input::default(),
            rows: vec![],
            trees: vec![],
            sessions: vec![],
            containers: vec![],
            orphans: vec![],
            settings: Settings::default(),
            error: String::new(),
            busy: String::new(),
            loaded: false,
            table,
            detail: ui::TextBox::default(),
            status: String::new(),
            load: None,
            stamp: None,
            job: None,
            signature: vec![],
        }
    }

    pub fn reload(&mut self) {
        if self.load.is_none() {
            self.stamp = Some((std::time::Instant::now(), data_stamp()));
            self.load = Some(app::spawn(load_data));
        }
    }

    /// 定时刷新：数据库与配置有变化时立即重读，否则最多每 30 秒重读一次（Claude、Codex 自己的会话文件不在数据库里）。
    /// 避免每次刷新都解析整个工作台数据库和会话目录，产生大量临时分配。
    pub fn reload_if_changed(&mut self) {
        if let Some((at, stamp)) = &self.stamp {
            if self.loaded && at.elapsed() < NATIVE_REFRESH && *stamp == data_stamp() {
                return;
            }
        }
        self.reload();
    }

    fn apply_data(&mut self, d: Data) {
        self.trees = d.trees;
        self.sessions = d.sessions;
        self.containers = d.containers;
        self.orphans = d.orphans;
        self.settings = d.settings;
        self.error = d.error;
        self.loaded = true;
        self.render_rows(true);
    }

    fn set_mode(&mut self, mode: &'static str) {
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        self.table = Table::new(if mode == "trees" { tree_columns() } else { session_columns() });
        self.table.fixed = 1;
        self.table.zebra = true;
        self.signature.clear();
        self.render_rows(false);
    }

    fn inputs(&self) -> Inputs<'_> {
        Inputs { trees: &self.trees, sessions: &self.sessions, containers: &self.containers, orphans: &self.orphans, settings: &self.settings }
    }

    fn visible_rows(&self) -> Vec<Row> {
        let rows = if self.mode == "trees" { build_tree_rows(&self.inputs(), self.sort) } else { build_session_rows(&self.inputs(), !self.query.is_empty()) };
        if self.query.is_empty() {
            return rows;
        }
        let mut keep: BTreeSet<String> =
            rows.iter().filter(|r| r.kind != Kind::Section && matches(&self.settings, &self.query, &r.search)).map(|r| r.id.clone()).collect();
        // 命中任务或其任一成员时整组显示。
        for r in &rows {
            if r.kind == Kind::Task && (keep.contains(&r.id) || r.members.iter().any(|m| keep.contains(&path_of(m)))) {
                keep.insert(r.id.clone());
                keep.extend(r.members.iter().map(path_of));
            }
        }
        rows.into_iter().filter(|r| keep.contains(&r.id)).collect()
    }

    fn numbers(&self, r: &Row) -> (Vec<String>, Vec<Value>) {
        if r.kind == Kind::Session {
            return (strings(&r.record, "reqs"), list(&r.record, "mrs"));
        }
        tree_numbers(&r.record, &self.sessions, &self.settings)
    }

    /// 重绘表格。keep_view 用于定时刷新：内容没变就不重绘，变了也保持光标所在的行。
    pub fn render_rows(&mut self, keep_view: bool) {
        let current = self.current().map(|r| r.id.clone());
        let rows = self.visible_rows();
        let signature: Vec<Vec<String>> =
            rows.iter().map(|r| std::iter::once(r.id.clone()).chain(r.cells.iter().map(|c| c.text.clone())).collect()).collect();
        if keep_view && signature == self.signature && !self.table.rows.is_empty() {
            self.rows = rows;
            self.update_status();
            return;
        }
        self.signature = signature;
        self.rows = rows;
        let mut table_rows = Vec::new();
        for r in &self.rows {
            let mut cells = r.cells.clone();
            if !self.query.is_empty() && matches!(r.kind, Kind::Tree | Kind::Session) {
                let (reqs, mrs) = self.numbers(r);
                let numbers = number_aliases(&self.settings, &reqs, &mrs);
                let hit = number_hits(&self.settings, &self.query, &numbers, &cells[0].text);
                if !hit.is_empty() {
                    cells[0].text = format!("{} ‹{}›", cells[0].text, hit.join(" · "));
                }
            }
            table_rows.push(cells);
        }
        self.table.set_rows(table_rows);
        let index = current
            .and_then(|id| self.rows.iter().position(|r| r.id == id))
            .or_else(|| self.rows.iter().position(|r| r.kind != Kind::Section))
            .unwrap_or(0);
        if !self.rows.is_empty() {
            self.table.move_to(index);
        }
        self.update_status();
        self.update_detail();
    }

    fn update_status(&mut self) {
        let mut text = if !self.error.is_empty() {
            format!("读取失败：{}", self.error)
        } else if !self.loaded {
            "正在读取…".to_string()
        } else if self.mode == "trees" {
            let live: Vec<Value> = self.trees.iter().filter(|t| registered(t)).cloned().collect();
            let linked: Vec<Value> = live.iter().filter(|t| !flag(t, "main")).cloned().collect();
            let repos: BTreeSet<String> = live.iter().map(|t| text_or(t, "repo", "")).collect();
            let observed = live.iter().map(|t| report::num_or0(t.get("observed_at").filter(|v| truthy(v)))).fold(0.0, f64::max);
            let when = if observed > 0.0 { report::ago(Some(&json!(observed)), now()) } else { "（尚未采集，按 r）".into() };
            format!(
                "{} 个仓库，{} 个附属工作树 · {} · 按{}排序 · 采集于{when}",
                repos.len(),
                linked.len(),
                report::summary(&linked),
                sort_label(self.sort)
            )
        } else {
            let live = self.sessions.iter().filter(|s| flag(s, "active")).count();
            format!("活动 {live} 个，历史 {} 个", self.sessions.len() - live)
        };
        if !self.query.is_empty() {
            text += &format!(" · 搜索“{}”命中 {} 行", self.query, self.rows.iter().filter(|r| r.kind != Kind::Section).count());
        }
        if !self.busy.is_empty() {
            text += &format!(" · {}", self.busy);
        }
        self.status = text;
    }

    pub fn current(&self) -> Option<&Row> {
        if self.rows.is_empty() || self.table.rows.is_empty() {
            return None;
        }
        self.rows.get(self.table.cursor.min(self.rows.len() - 1))
    }

    fn update_detail(&mut self) {
        let text = match self.current() {
            Some(r) => match r.kind {
                Kind::Tree => tree_brief(&r.record, &self.sessions, &self.settings),
                Kind::Task => r.members.iter().map(|t| format!("{}  {}  {}", member_label(t), path_of(t), text_or(t, "advice", ""))).collect::<Vec<_>>().join("\n"),
                Kind::Session => session_brief(&r.record, &self.settings),
                Kind::Container => list(&r.record, "containers")
                    .iter()
                    .map(|c| {
                        format!("{}  {}  {}  {}", text_or(c, "name", ""), text_or(c, "state", ""), report::size(c.get("memory")), text_or(c, "image", ""))
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Kind::Orphan => format!("{}\n{}；需要手动确认后删除", text_or(&r.record, "path", ""), text_or(&r.record, "reason", "")),
                Kind::Section => String::new(),
            },
            None if self.mode == "trees" && self.rows.is_empty() && self.loaded => {
                "还没有工作树记录。hb 守护进程会在运行 agent 的设备上自动采集，按 r 立即采集。仓库不用登记：hc 终端、Herdr 窗格和近期会话所在的 git 仓库都会被发现。"
                    .to_string()
            }
            None => String::new(),
        };
        self.detail.set(text);
    }

    /// 在线程里执行操作；完成后回到界面线程通知并重读。
    pub fn background(&mut self, label: &str, cx: &mut Cx, work: impl FnOnce() -> Result<Done, String> + Send + 'static) {
        if !self.busy.is_empty() {
            cx.warn(format!("请等待：{}", self.busy));
            return;
        }
        self.busy = label.to_string();
        self.update_status();
        self.job = Some((label.to_string(), app::spawn(work)));
    }

    fn poll(&mut self, cx: &mut Cx, shared: &Shared) {
        if let Some(d) = self.load.as_ref().and_then(Bg::poll) {
            self.load = None;
            self.apply_data(d);
        }
        let Some(result) = self.job.as_ref().and_then(|(_, bg)| bg.poll()) else { return };
        let (label, _) = self.job.take().unwrap();
        self.busy.clear();
        self.update_status();
        match result {
            Err(e) => cx.note(format!("{label}失败：{e}"), app::Level::Error, 10),
            Ok(Done::Collected { repos, trees, errors }) => {
                let mut note = format!("已检查 {repos} 个仓库、{trees} 个工作树");
                if !errors.is_empty() {
                    note += &format!("；{} 项异常：{}", errors.len(), errors[0]);
                    cx.warn(note);
                } else {
                    cx.notify(note);
                }
            }
            Ok(Done::Jumped(message)) => {
                cx.notify(message);
                // 弹窗里打开看板时，跳走后关闭看板；直接运行的看板保留。
                if app::popup() {
                    cx.exit();
                }
            }
            Ok(Done::Preview(ticket)) => cx.push(cleanup_layer(ticket, shared.clone())),
            Ok(Done::Deleted(path)) => cx.notify(format!("已删除 {path}，分支保留")),
            Ok(Done::Mr(s)) => {
                let text = list(&s, "mrs").iter().map(|m| format!("{} {}", Settings::mr_label(m), state_text(m))).collect::<Vec<_>>().join("；");
                cx.note(text, app::Level::Info, 10);
            }
        }
        self.reload();
    }

    pub fn preview_cleanup(&mut self, path: String, cx: &mut Cx) {
        let settings = self.settings.clone();
        self.background("正在实时复核…", cx, move || {
            let mut tickets = cleanup::preview_many(&[path], false, &settings);
            Ok(Done::Preview(tickets.pop().unwrap_or_default()))
        });
    }

    pub fn open_session(&mut self, s: Value, cx: &mut Cx) {
        if flag(&s, "active") {
            self.background("正在跳转…", cx, move || super::actions::open_session(&s).map(Done::Jumped));
        } else {
            self.background("正在恢复会话…", cx, move || super::actions::resume_session(&s).map(Done::Jumped));
        }
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(r) = self.current() else { return };
        if r.cells.is_empty() {
            return;
        }
        let parts: Vec<String> = r
            .cells
            .iter()
            .map(|c| c.text.trim().trim_start_matches(['●', '○', '▾', '├', '└', ' ']).to_string())
            .filter(|t| !t.is_empty())
            .collect();
        // 先判断去空白后非空再去掉符号，所以只有符号的格子仍保留一个空串位置。
        let raw: Vec<String> = r
            .cells
            .iter()
            .filter(|c| !c.text.trim().is_empty())
            .map(|c| c.text.trim().trim_start_matches(['●', '○', '▾', '├', '└', ' ']).to_string())
            .collect();
        let _ = parts;
        let mut text = raw.join("  ");
        if !self.detail.text.trim().is_empty() {
            text += &format!("\n{}", self.detail.text);
        }
        cx.copy(text);
        cx.notify("已复制当前行");
    }

    fn copy_all(&self, cx: &mut Cx) {
        let lines: Vec<String> = self
            .rows
            .iter()
            .map(|r| r.cells.iter().map(|c| c.text.trim().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  "))
            .collect();
        cx.copy(lines.join("\n"));
        cx.notify("已复制整个列表");
    }
}

// ---- 页面 ----

pub struct WorkPage {
    pub st: Shared,
    search_area: Rect,
    /// 启动参数要求的页内操作（如 reclaim），等第一次读取完成后执行。
    pending: Option<String>,
}

impl WorkPage {
    pub fn new() -> WorkPage {
        WorkPage { st: Rc::new(RefCell::new(St::new())), search_area: Rect::default(), pending: None }
    }

    fn confirm(&mut self, cx: &mut Cx) {
        let (kind, record, members) = {
            let st = self.st.borrow();
            let Some(r) = st.current() else { return };
            (r.kind, r.record.clone(), r.members.clone())
        };
        match kind {
            Kind::Tree => cx.push(TreeDetail::new(record.clone(), vec![record], self.st.clone())),
            Kind::Task => cx.push(TreeDetail::new(members[0].clone(), members, self.st.clone())),
            Kind::Session => self.st.borrow_mut().open_session(record, cx),
            Kind::Container | Kind::Orphan => cx.notify("这一行只供查看；容器随一键回收处理，孤立目录需手动确认后删除"),
            Kind::Section => {}
        }
    }

    fn reclaim(&mut self, cx: &mut Cx) {
        cx.push(Reclaim::new(self.st.clone()));
    }

    fn ask(&mut self, cx: &mut Cx) {
        let (picks, trees) = {
            let st = self.st.borrow();
            (ask_picks(&st.trees, &st.sessions), st.trees.clone())
        };
        if picks.is_empty() {
            cx.warn("附属工作树上还没有操作过或启动过的会话");
            return;
        }
        cx.push(Checklist::ask(picks, &trees, self.st.clone()));
    }

    fn query_mr(&mut self, cx: &mut Cx) {
        let target = {
            let st = self.st.borrow();
            st.current().filter(|r| r.kind == Kind::Session && !list(&r.record, "mrs").is_empty()).map(|r| text_or(&r.record, "id", ""))
        };
        let Some(id) = target else {
            cx.warn("请把光标移到一个有 MR 的会话行");
            return;
        };
        self.st.borrow_mut().background("正在查询 MR 平台状态…", cx, move || {
            crate::work_providers::refresh(&id).map(Done::Mr)
        });
    }

    fn collect(&mut self, cx: &mut Cx) {
        let settings = self.st.borrow().settings.clone();
        self.st.borrow_mut().background("正在采集 Git 与会话状态…", cx, move || {
            scan::collect(&settings, false).map(|r| Done::Collected { repos: r.repos, trees: r.trees, errors: r.errors })
        });
    }

    fn search_key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let mut st = self.st.borrow_mut();
        match k.code {
            KeyCode::Esc => {
                st.searching = false;
                st.search_shown = false;
                st.input.set("");
                st.query.clear();
                st.render_rows(false);
            }
            KeyCode::Enter => {
                if st.query.is_empty() {
                    st.search_shown = false;
                    st.input.set("");
                }
                st.searching = false;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                st.searching = false;
                drop(st);
                return self.key(k, cx);
            }
            _ => {
                if st.input.key(k) == Some(true) {
                    st.query = st.input.value.trim().to_string();
                    st.render_rows(false);
                }
            }
        }
        true
    }
}

impl Layer for WorkPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let mut st = self.st.borrow_mut();
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 6 {
            return;
        }
        let keys = if st.mode == "trees" { KEYS_TREES } else { KEYS_SESSIONS };
        let mut y = inner.y;
        for line in ui::wrap(keys, inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        for line in ui::wrap(&st.status.clone(), inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        if st.search_shown {
            self.search_area = Rect { x: inner.x, y, width: inner.width, height: 3 };
            st.input.draw(buf, self.search_area, SEARCH_PLACEHOLDER);
            y += 3;
        }
        let detail_h = 7u16;
        let table_h = (inner.bottom()).saturating_sub(y).saturating_sub(detail_h);
        st.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        let dy = y + table_h;
        ui::rule(buf, inner.x, dy, inner.width);
        st.detail.draw(buf, Rect { x: inner.x, y: dy + 1, width: inner.width, height: detail_h - 1 }, Style::default());
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.st.borrow().searching {
            return self.search_key(k, cx);
        }
        {
            let mut st = self.st.borrow_mut();
            if st.table.key(k) {
                st.update_detail();
                return true;
            }
        }
        let shift_only = k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT;
        if !shift_only {
            return false;
        }
        let mode = self.st.borrow().mode;
        match k.code {
            KeyCode::Enter => self.confirm(cx),
            KeyCode::Char('/') => {
                let mut st = self.st.borrow_mut();
                st.search_shown = true;
                st.searching = true;
                let q = st.query.clone();
                st.input.set(&q);
            }
            KeyCode::Char('c') => {
                let target = {
                    let st = self.st.borrow();
                    st.current().filter(|r| mode == "trees" && r.kind == Kind::Tree).map(|r| path_of(&r.record))
                };
                match target {
                    Some(path) => self.st.borrow_mut().preview_cleanup(path, cx),
                    None => cx.warn("请先把光标移到一个工作树行"),
                }
            }
            KeyCode::Char('C') => self.reclaim(cx),
            KeyCode::Char('o') => self.ask(cx),
            KeyCode::Char('m') => self.query_mr(cx),
            KeyCode::Char('s') => {
                let mut st = self.st.borrow_mut();
                if st.mode == "trees" {
                    let i = SORTS.iter().position(|s| *s == st.sort).unwrap_or(0);
                    st.sort = SORTS[(i + 1) % SORTS.len()];
                    st.render_rows(false);
                }
            }
            KeyCode::Char('r') => self.collect(cx),
            KeyCode::Char('y') => self.st.borrow().copy_row(cx),
            KeyCode::Char('Y') => self.st.borrow().copy_all(cx),
            KeyCode::Esc => {
                let mut st = self.st.borrow_mut();
                if !st.query.is_empty() {
                    st.query.clear();
                    st.search_shown = false;
                    st.input.set("");
                    st.render_rows(false);
                } else {
                    cx.acts.push(app::Act::PrevTab);
                }
            }
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        let hit = {
            let mut st = self.st.borrow_mut();
            if st.search_shown && y >= self.search_area.y && y < self.search_area.bottom() {
                st.searching = true;
                return;
            }
            st.searching = false;
            match st.table.row_at(x, y) {
                Some(i) => {
                    st.table.move_to(i);
                    st.update_detail();
                    true
                }
                None => false,
            }
        };
        if hit && double {
            self.confirm(cx);
        }
    }

    fn wheel(&mut self, down: bool) {
        let mut st = self.st.borrow_mut();
        st.table.wheel(down);
        st.update_detail();
    }

    fn tick(&mut self, cx: &mut Cx) {
        let shared = self.st.clone();
        self.st.borrow_mut().poll(cx, &shared);
        if self.pending.is_some() && self.st.borrow().loaded {
            if self.pending.take().as_deref() == Some("reclaim") {
                self.reclaim(cx);
            }
        }
    }

    fn typing(&self) -> bool {
        self.st.borrow().searching
    }
}

impl Page for WorkPage {
    fn set_mode(&mut self, mode: &str, _cx: &mut Cx) {
        let mode = if mode == "sessions" { "sessions" } else { "trees" };
        self.st.borrow_mut().set_mode(mode);
    }
    fn focus(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload_if_changed();
    }
    fn then(&mut self, action: &str, _cx: &mut Cx) {
        self.pending = Some(action.to_string());
    }
    fn keys(&self) -> String {
        if self.st.borrow().mode == "trees" { KEYS_TREES.into() } else { KEYS_SESSIONS.into() }
    }
}

// ---- 弹层：工作树详情 ----

/// 附属工作树上操作过或启动过的会话：{session, agent, tree, title, live, last, writes, execs}。
pub fn ask_picks(trees: &[Value], sessions: &[Value]) -> Vec<Value> {
    let known: HashMap<String, &Value> = sessions.iter().map(|s| (text_or(s, "id", ""), s)).collect();
    let mut picks: Vec<(String, Value)> = Vec::new();
    let empty = json!({});
    for t in trees.iter().filter(|t| !flag(t, "main") && registered(t) && !flag(t, "missing")) {
        let path = path_of(t);
        let recent = t.get("activity").and_then(|a| a.get("recent")).and_then(Value::as_array).cloned().unwrap_or_default();
        for r in recent {
            let sid = text_or(&r, "session", "");
            if picks.iter().any(|(k, _)| *k == sid) {
                continue;
            }
            let s = known.get(&sid).copied().unwrap_or(&empty);
            let title = r.get("title").filter(|v| truthy(v)).cloned().or_else(|| s.get("title").cloned()).unwrap_or(Value::Null);
            picks.push((
                sid.clone(),
                json!({"session": sid, "agent": sid.split(':').next().unwrap_or(""), "tree": path, "title": title,
                       "live": flag(s, "active"), "last": r.get("last").cloned().unwrap_or(Value::Null),
                       "writes": r.get("writes").cloned().unwrap_or(Value::Null), "execs": r.get("execs").cloned().unwrap_or(Value::Null)}),
            ));
        }
        let native = t.get("native").and_then(|a| a.get("recent")).and_then(Value::as_array).cloned().unwrap_or_default();
        for n in native {
            let sid = format!("{}:{}", text_or(&n, "agent", ""), text_or(&n, "id", ""));
            if picks.iter().any(|(k, _)| *k == sid) {
                continue;
            }
            let s = known.get(&sid).copied().unwrap_or(&empty);
            let title = n.get("title").filter(|v| truthy(v)).cloned().or_else(|| s.get("title").cloned()).unwrap_or(Value::Null);
            let last = n.get("at").filter(|v| truthy(v)).cloned().unwrap_or(json!(0));
            picks.push((
                sid.clone(),
                json!({"session": sid, "agent": text_or(&n, "agent", ""), "tree": path, "title": title, "live": flag(s, "active"), "last": last}),
            ));
        }
    }
    let mut out: Vec<Value> = picks.into_iter().map(|(_, v)| v).collect();
    out.sort_by(|a, b| {
        let k = |p: &Value| -report::num_or0(p.get("last").filter(|v| truthy(v)));
        k(a).partial_cmp(&k(b)).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// 工作树详情：完整证据；c 预览清理，o 列出在此操作过的会话，J 原始记录，Tab 切换任务成员。
pub struct TreeDetail {
    record: Value,
    members: Vec<Value>,
    raw: bool,
    work: Shared,
    view: TextLayer,
}

const TREE_KEYS: &str = "c 预览清理  o 在此操作过的会话（Enter 恢复，n 换 agent 追问）  J 原始记录  ↑↓ 滚动  Esc 返回";

impl TreeDetail {
    fn new(record: Value, members: Vec<Value>, work: Shared) -> TreeDetail {
        let mut d = TreeDetail { record, members, raw: false, work, view: TextLayer::new("", TREE_KEYS) };
        d.refresh_text();
        d
    }

    fn text(&self) -> String {
        let mut head = String::new();
        if self.members.len() > 1 {
            let names: Vec<String> = self
                .members
                .iter()
                .map(|t| if path_of(t) == path_of(&self.record) { format!("[{}]", member_label(t)) } else { member_label(t) })
                .collect();
            head = format!("任务成员 {} 个，Tab 切换：{}\n\n", self.members.len(), names.join("  "));
        }
        if self.raw {
            return head + &crate::pyjson::dumps_indent(&self.record, 2);
        }
        head + &report::detail(&self.record, &self.work.borrow().sessions, now())
    }

    fn refresh_text(&mut self) {
        let text = self.text();
        self.view.body.set(text);
    }
}

impl Layer for TreeDetail {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.view.draw(buf, area);
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Tab => {
                let i = self.members.iter().position(|t| path_of(t) == path_of(&self.record)).unwrap_or(0);
                self.record = self.members[(i + 1) % self.members.len()].clone();
                self.refresh_text();
            }
            KeyCode::Char('J') => {
                self.raw = !self.raw;
                self.refresh_text();
            }
            KeyCode::Char('c') => {
                cx.pop();
                self.work.borrow_mut().preview_cleanup(path_of(&self.record), cx);
            }
            KeyCode::Char('o') => {
                let picks = ask_picks(std::slice::from_ref(&self.record), &self.work.borrow().sessions);
                if picks.is_empty() {
                    cx.warn("没有在此操作过或启动过的会话");
                } else {
                    cx.push(Checklist::sessions(picks, self.work.clone()));
                }
            }
            _ => return self.view.key(k, cx),
        }
        true
    }
    fn wheel(&mut self, down: bool) {
        self.view.wheel(down);
    }
}

// ---- 弹层：清理预览 ----

/// 单个工作树的删除预览：有阻止原因时只能返回；没有时按 y 删除（执行前再次复核）。
struct Cleanup {
    ticket: Obj,
    work: Shared,
    view: TextLayer,
}

fn cleanup_layer(ticket: Obj, work: Shared) -> Cleanup {
    let t = ticket.get("tree").cloned().unwrap_or(json!({}));
    let reasons: Vec<String> = ticket.get("reasons").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    let mut lines = vec![
        format!("清理预览：{}", path_of(&t)),
        format!("分支 {}（保留）  {}", t.get("branch").map(py_str).unwrap_or_else(|| "None".into()), report::merge_text(&t)),
        String::new(),
    ];
    let keys;
    if !reasons.is_empty() {
        lines.push("不能删除：".into());
        lines.extend(reasons.iter().map(|r| format!("  ✗ {r}")));
        keys = "Esc 返回";
    } else {
        lines.push("可以删除：目录移入回收区后在后台删掉，只注销这一个工作树，分支保留。".into());
        lines.push("确认时会再实时复核一次，状态有变化就不删。".into());
        keys = "y 确认删除  Esc 取消";
    }
    let ignored = ticket.get("unreadable_ignored").and_then(Value::as_array).cloned().unwrap_or_default();
    if !ignored.is_empty() {
        let names = dedup(ignored.iter().map(|p| text_or(p, "name", "")).collect());
        lines.push(String::new());
        lines.push(format!("另有 {} 个进程读不到工作目录，但命令行与此目录无关，已放行：{}", ignored.len(), names.join("、")));
    }
    Cleanup { ticket, work, view: TextLayer::new(lines.join("\n"), keys) }
}

impl Layer for Cleanup {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.view.draw(buf, area);
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if k.code == KeyCode::Char('y') {
            let blocked = self.ticket.get("reasons").is_some_and(truthy) || !self.ticket.get("token").is_some_and(truthy);
            if blocked {
                return true;
            }
            let token = self.ticket.get("token").map(py_str).unwrap_or_default();
            let path = self.ticket.get("tree").map(path_of).unwrap_or_default();
            cx.pop();
            let settings = self.work.borrow().settings.clone();
            self.work.borrow_mut().background("正在删除…", cx, move || {
                cleanup::apply(&token, false, None, &settings).map(|_| Done::Deleted(path))
            });
            return true;
        }
        self.view.key(k, cx)
    }
    fn wheel(&mut self, down: bool) {
        self.view.wheel(down);
    }
}

// ---- 弹层：勾选列表（一键回收、批量询问、在此操作过的会话）----

#[derive(Clone)]
struct PickItem {
    id: String,
    group: bool,
    members: Vec<String>,
    cells: Vec<Cell>,
    detail: String,
}

enum Purpose {
    /// 一键回收：复核结果、删除进度。
    Reclaim(Box<ReclaimState>),
    /// 批量询问：picks 按会话编号。
    Ask(Vec<Value>),
    /// 在此操作过的会话：Enter 恢复，n 换 agent 追问。
    Sessions(Vec<Value>),
}

struct ReclaimState {
    tickets: HashMap<String, Obj>,
    results: HashMap<String, String>,
    boxes: Vec<Value>,
    done: bool,
    running: bool,
    plan: Option<Bg<(Vec<Obj>, Vec<Value>)>>,
    apply: Option<app::Stream<Progress>>,
}

enum Progress {
    Item(String, Option<String>),
    Finished(cleanup::ReclaimResult),
}

pub struct Checklist {
    purpose: Purpose,
    keys: &'static str,
    cols: Vec<ui::Column>,
    items: Vec<PickItem>,
    checked: BTreeSet<String>,
    table: Table,
    detail: ui::TextBox,
    status: String,
    work: Shared,
}

pub type Reclaim = Checklist;

impl Checklist {
    fn base(purpose: Purpose, keys: &'static str, cols: &[(&str, usize)], work: Shared) -> Checklist {
        let mut spec = vec![("", 3)];
        spec.extend_from_slice(cols);
        let mut table = Table::new(ui::columns(&spec));
        table.header = true;
        Checklist {
            purpose,
            keys,
            cols: ui::columns(cols),
            items: vec![],
            checked: BTreeSet::new(),
            table,
            detail: ui::TextBox::default(),
            status: String::new(),
            work,
        }
    }

    /// 一键回收：立即列出建议可回收的工作树（复核中），逐项实时复核后可勾选删除。
    pub fn new(work: Shared) -> Checklist {
        let mut c = Checklist::base(
            Purpose::Reclaim(Box::new(ReclaimState {
                tickets: HashMap::new(),
                results: HashMap::new(),
                boxes: vec![],
                done: false,
                running: false,
                plan: None,
                apply: None,
            })),
            "↑↓ 选择  空格 勾选  a 全选/全不选  Enter 查看原因  y 删除已勾选（执行前逐项再复核）  Esc 返回",
            &[("工作树", 56), ("状态", 12), ("磁盘", 9), ("分支（保留）", 40)],
            work.clone(),
        );
        let (trees, settings) = {
            let st = work.borrow();
            (st.trees.clone(), st.settings.clone())
        };
        let paths = cleanup::reclaimable_paths();
        let base = if trees.is_empty() { "/".to_string() } else { report::base_of(&trees) };
        let live: Vec<Value> = trees.iter().filter(|t| registered(t)).cloned().collect();
        let keys = report::task_keys(&live);
        let mut groups: Vec<(String, Vec<String>)> = Vec::new();
        let mut names: HashMap<String, String> = HashMap::new();
        for p in &paths {
            let (key, name) = keys.iter().find(|(k, _)| k == p).map(|(_, v)| v.clone()).unwrap_or_else(|| (p.clone(), pyos::path_name(p)));
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some(g) => g.1.push(p.clone()),
                None => groups.push((key.clone(), vec![p.clone()])),
            }
            names.insert(key, name);
        }
        for (key, members) in groups {
            if members.len() > 1 {
                c.items.push(PickItem {
                    id: format!("group:{key}"),
                    group: true,
                    members: members.clone(),
                    cells: vec![styled(names[&key].clone(), ui::bold()), cell(""), cell(""), cell("")],
                    detail: key.clone(),
                });
            }
            for p in &members {
                let t = trees.iter().find(|t| path_of(t) == *p).cloned().unwrap_or(json!({}));
                let indent = if members.len() > 1 { "  " } else { "" };
                c.items.push(PickItem {
                    id: p.clone(),
                    group: false,
                    members: vec![],
                    detail: p.clone(),
                    cells: vec![
                        cell(format!("{indent}{}", report::name_of(p, &base))),
                        styled("复核中…", ui::dim()),
                        cell(report::size(t.get("disk_bytes"))),
                        cell(t.get("branch").map(py_str).unwrap_or_default()),
                    ],
                });
            }
        }
        if let Purpose::Reclaim(r) = &mut c.purpose {
            if c.items.is_empty() {
                r.done = true;
            } else {
                r.plan = Some(app::spawn(move || {
                    let (plan, _) = cleanup::reclaim_plan(true, &settings);
                    let mut tickets = plan.ready;
                    tickets.extend(plan.skipped);
                    (tickets, plan.containers)
                }));
            }
        }
        c.render();
        c
    }

    /// 批量询问：按任务分组列出附属工作树上的会话，默认勾选已关闭且长时间没有活跃的。
    fn ask(picks: Vec<Value>, trees: &[Value], work: Shared) -> Checklist {
        let mut c = Checklist::base(
            Purpose::Ask(picks.clone()),
            "↑↓ 选择  空格 勾选（任务行勾选其下全部）  a 全选/全不选  Enter 或 n 选择 agent 并新开会话  Esc 返回",
            &[("会话", 56), ("代理", 7), ("操作", 12), ("最后操作", 10), ("状态", 8)],
            work.clone(),
        );
        let live: Vec<Value> = trees.iter().filter(|t| registered(t)).cloned().collect();
        let keys = report::task_keys(&live);
        let mut groups: Vec<(String, String, Vec<Value>)> = Vec::new();
        for p in &picks {
            let tree = text_or(p, "tree", "");
            let (key, name) = keys.iter().find(|(k, _)| *k == tree).map(|(_, v)| v.clone()).unwrap_or_else(|| (tree.clone(), pyos::path_name(&tree)));
            match groups.iter_mut().find(|(k, _, _)| *k == key) {
                Some(g) => g.2.push(p.clone()),
                None => groups.push((key, name, vec![p.clone()])),
            }
        }
        let hours = work.borrow().settings.get("stale_session_hours");
        let cutoff = now() - hours * 3600.0;
        for p in &picks {
            if !flag(p, "live") && report::num_or0(p.get("last").filter(|v| truthy(v))) < cutoff {
                c.checked.insert(text_or(p, "session", ""));
            }
        }
        for (key, name, members) in groups {
            let advice = dedup(
                members
                    .iter()
                    .filter_map(|p| trees.iter().find(|t| path_of(t) == text_or(p, "tree", "")))
                    .map(|t| text_or(t, "advice", ""))
                    .collect(),
            )
            .join("、");
            c.items.push(PickItem {
                id: format!("group:{key}"),
                group: true,
                members: members.iter().map(|p| text_or(p, "session", "")).collect(),
                cells: vec![styled(name, ui::bold()), cell(""), cell(""), cell(""), styled(advice, ui::dim())],
                detail: key.clone(),
            });
            for p in members {
                let counts = if p.get("writes").is_some_and(|v| !v.is_null()) {
                    format!("写{} 执{}", text_or(&p, "writes", ""), text_or(&p, "execs", ""))
                } else {
                    "在此启动".to_string()
                };
                let title = p.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| text_or(&p, "session", ""));
                c.items.push(PickItem {
                    id: text_or(&p, "session", ""),
                    group: false,
                    members: vec![],
                    cells: vec![
                        cell(format!("  {title}")),
                        cell(text_or(&p, "agent", "")),
                        cell(counts),
                        cell(report::ago(p.get("last"), now())),
                        cell(if flag(&p, "live") { "运行中" } else { "已关闭" }),
                    ],
                    detail: format!("{}\n{}", text_or(&p, "session", ""), text_or(&p, "tree", "")),
                });
            }
        }
        c.render();
        c
    }

    /// 在此操作过或启动过的会话：Enter 恢复或跳转，n 选择 agent 新开会话追问。
    fn sessions(picks: Vec<Value>, work: Shared) -> Checklist {
        let mut c = Checklist::base(
            Purpose::Sessions(picks.clone()),
            "↑↓ 选择  Enter 恢复或跳到该会话  n 选择 agent 新开会话追问  Esc 返回",
            &[("会话", 60), ("代理", 7), ("最后操作", 10), ("状态", 8)],
            work,
        );
        for p in &picks {
            let title = p.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| text_or(p, "session", ""));
            c.items.push(PickItem {
                id: text_or(p, "session", ""),
                group: false,
                members: vec![],
                detail: format!("{}\n{}", text_or(p, "session", ""), text_or(p, "tree", "")),
                cells: vec![
                    cell(title),
                    cell(text_or(p, "agent", "")),
                    cell(report::ago(p.get("last"), now())),
                    cell(if flag(p, "live") { "运行中" } else { "已关闭" }),
                ],
            });
        }
        c.render();
        c
    }

    fn item_ids(&self, it: &PickItem) -> Vec<String> {
        if it.group { it.members.clone() } else { vec![it.id.clone()] }
    }

    fn selectable(&self, id: &str) -> bool {
        match &self.purpose {
            Purpose::Reclaim(r) => {
                if id.starts_with("box:") {
                    return true;
                }
                let ok = r.tickets.get(id).is_some_and(|t| t.get("token").is_some_and(truthy) && !t.get("reasons").is_some_and(truthy));
                ok && !r.results.contains_key(id)
            }
            _ => true,
        }
    }

    fn mark(&self, i: usize) -> String {
        let it = &self.items[i];
        if matches!(self.purpose, Purpose::Sessions(_)) {
            return if i == self.table.cursor { " › ".into() } else { "   ".into() };
        }
        let ids: Vec<String> = self.item_ids(it).into_iter().filter(|x| self.selectable(x)).collect();
        if ids.is_empty() {
            return if !it.group && !self.selectable(&it.id) { "[-]".into() } else { "   ".into() };
        }
        let hit = ids.iter().filter(|x| self.checked.contains(*x)).count();
        if hit == ids.len() {
            "[x]".into()
        } else if hit > 0 {
            "[~]".into()
        } else {
            "[ ]".into()
        }
    }

    fn render(&mut self) {
        let rows: Vec<Vec<Cell>> = (0..self.items.len())
            .map(|i| {
                let mut cells = vec![cell(self.mark(i))];
                cells.extend(self.items[i].cells.clone());
                cells
            })
            .collect();
        self.table.set_rows(rows);
        self.update_status();
        let detail = self.items.get(self.table.cursor).map(|it| it.detail.clone()).unwrap_or_default();
        self.detail.set(detail);
    }

    fn update_status(&mut self) {
        self.status = match &self.purpose {
            Purpose::Ask(_) => format!("已选 {} 个会话", self.checked.len()),
            Purpose::Sessions(_) => String::new(),
            Purpose::Reclaim(r) => {
                let work = self.work.borrow();
                let chosen: Vec<&String> = self.checked.iter().filter(|p| !p.starts_with("box:")).collect();
                let size: f64 = chosen
                    .iter()
                    .map(|p| {
                        let from_ticket = r.tickets.get(*p).and_then(|t| t.get("tree")).and_then(|t| t.get("disk_bytes")).filter(|v| truthy(v));
                        match from_ticket {
                            Some(v) => report::num_or0(Some(v)),
                            None => work.trees.iter().find(|t| path_of(t) == **p).map(|t| report::num_or0(t.get("disk_bytes").filter(|v| truthy(v)))).unwrap_or(0.0),
                        }
                    })
                    .sum();
                if self.items.is_empty() && r.done {
                    let hours = work.settings.get_value("reclaim_hours");
                    format!(
                        "没有可回收的工作树。可回收的条件：附属工作树已合入目标分支、没有改动、闲置超过 {} 小时，目标是远端跟踪分支。没有附属工作树或没有远端的仓库不参与回收。",
                        pyos::py_str(&hours)
                    )
                } else {
                    let pending = self.items.iter().filter(|it| !it.group && !it.id.starts_with("box:") && !r.tickets.contains_key(&it.id)).count();
                    let mut text = format!("已选 {} 个工作树，约 {}", chosen.len(), report::size_num(size, false));
                    let boxes: Vec<&Value> = r.boxes.iter().filter(|c| self.checked.contains(&format!("box:{}", text_or(c, "prefix", "")))).collect();
                    if !boxes.is_empty() {
                        let mem: i64 = boxes.iter().map(|c| c.get("memory").and_then(Value::as_i64).unwrap_or(0)).sum();
                        text += &format!("；{} 组测试容器，约 {} 内存", boxes.len(), report::size_int(mem));
                    }
                    if pending > 0 {
                        text += &format!(" · 复核中 {pending} 项");
                    }
                    if r.running {
                        text += " · 正在删除…";
                    }
                    text
                }
            }
        };
    }

    fn toggle(&mut self) {
        let Some(it) = self.items.get(self.table.cursor).cloned() else { return };
        let ids: Vec<String> = self.item_ids(&it).into_iter().filter(|x| self.selectable(x)).collect();
        if ids.is_empty() {
            return;
        }
        if ids.iter().all(|x| self.checked.contains(x)) {
            for x in &ids {
                self.checked.remove(x);
            }
        } else {
            self.checked.extend(ids);
        }
        self.render();
    }

    fn toggle_all(&mut self) {
        let ids: BTreeSet<String> = self.items.iter().filter(|it| !it.group).map(|it| it.id.clone()).filter(|x| self.selectable(x)).collect();
        self.checked = if ids.is_subset(&self.checked) { BTreeSet::new() } else { ids };
        self.render();
    }

    fn got(&mut self, ticket: Obj) {
        let Purpose::Reclaim(r) = &mut self.purpose else { return };
        let path = ticket.get("tree").map(path_of).unwrap_or_default();
        let ok = ticket.get("token").is_some_and(truthy) && !ticket.get("reasons").is_some_and(truthy);
        let reasons: Vec<String> = ticket.get("reasons").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        r.tickets.insert(path.clone(), ticket);
        if ok {
            self.checked.insert(path.clone());
        }
        for it in self.items.iter_mut().filter(|it| it.id == path) {
            it.cells[1] = styled(if ok { "可删除" } else { "跳过" }, ui::fg(if ok { Color::Green } else { Color::Red }));
            it.detail = format!(
                "{path}{}",
                if ok { "\n可以删除".to_string() } else { format!("\n跳过原因：\n{}", reasons.iter().map(|r| format!("  {r}")).collect::<Vec<_>>().join("\n")) }
            );
        }
    }

    fn planned(&mut self, boxes: Vec<Value>) {
        let Purpose::Reclaim(r) = &mut self.purpose else { return };
        r.done = true;
        r.boxes = boxes.clone();
        for c in boxes {
            let key = format!("box:{}", text_or(&c, "prefix", ""));
            let orphan = flag(&c, "orphan");
            let names: Vec<String> = strings(&c, "names");
            self.items.push(PickItem {
                id: key.clone(),
                group: false,
                members: vec![],
                cells: vec![
                    cell(format!("测试容器 {}-*（{} 个）", text_or(&c, "prefix", ""), names.len())),
                    styled(if orphan { "孤立".to_string() } else { text_or(&c, "req", "") }, if orphan { ui::dim() } else { Style::default() }),
                    cell(report::size(c.get("memory"))),
                    cell("docker rm -f，容器数据一并删除"),
                ],
                detail: names.join("\n"),
            });
            if !orphan {
                self.checked.insert(key);
            }
        }
    }

    fn apply(&mut self, cx: &mut Cx) {
        let Purpose::Reclaim(r) = &self.purpose else { return };
        if r.running || !r.done {
            cx.warn("请等复核完成");
            return;
        }
        let ready: Vec<Obj> = self.checked.iter().filter(|p| r.tickets.contains_key(*p) && self.selectable(p)).map(|p| r.tickets[p].clone()).collect();
        let prefixes: Vec<String> = self.checked.iter().filter_map(|p| p.strip_prefix("box:")).map(str::to_string).collect();
        if ready.is_empty() && prefixes.is_empty() {
            cx.warn("没有勾选可删除的项");
            return;
        }
        let boxes = r.boxes.clone();
        let settings = self.work.borrow().settings.clone();
        let stream = app::stream(move |tx| {
            let plan = cleanup::Plan { ready, skipped: vec![], containers: boxes };
            let progress_tx = tx.clone();
            let mut progress = move |tree: &Value, error: Option<&str>| {
                let _ = progress_tx.send(Progress::Item(path_of(tree), error.map(str::to_string)));
            };
            let result = cleanup::reclaim_apply(&plan, &mut progress, true, &prefixes, &settings);
            let _ = tx.send(Progress::Finished(result));
        });
        if let Purpose::Reclaim(r) = &mut self.purpose {
            r.running = true;
            r.apply = Some(stream);
        }
        self.update_status();
    }

    fn mark_result(&mut self, path: String, error: Option<String>) {
        if let Purpose::Reclaim(r) = &mut self.purpose {
            r.results.insert(path.clone(), error.clone().unwrap_or_default());
        }
        for it in self.items.iter_mut().filter(|it| it.id == path) {
            it.cells[1] = styled(if error.is_some() { "删除失败" } else { "已删除" }, ui::fg(if error.is_some() { Color::Red } else { Color::Green }));
            if let Some(e) = &error {
                it.detail = format!("{path}\n删除失败：{e}");
            }
        }
        self.checked.remove(&path);
        self.render();
    }

    fn finished(&mut self, result: cleanup::ReclaimResult, cx: &mut Cx) {
        if let Purpose::Reclaim(r) = &mut self.purpose {
            r.running = false;
            r.apply = None;
        }
        let mut note = format!("已删除 {} 个工作树，释放约 {}，分支保留", result.removed.len(), report::size(Some(&result.bytes)));
        if !result.containers.is_empty() {
            note += &format!("；删除 {} 组测试容器", result.containers.len());
        }
        if !result.failed.is_empty() {
            note += &format!("；{} 项未完成", result.failed.len());
            cx.note(note, app::Level::Warn, 10);
        } else {
            cx.note(note, app::Level::Info, 10);
        }
        self.update_status();
        self.work.borrow_mut().reload();
    }

    fn choose(&mut self, targets: Vec<Value>, cx: &mut Cx) {
        if targets.is_empty() {
            cx.warn("请先用空格勾选会话");
            return;
        }
        choose_agent(self.work.clone(), targets, cx);
    }
}

impl Layer for Checklist {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        // 光标标记随光标移动（在此操作过的会话）。
        if matches!(self.purpose, Purpose::Sessions(_)) {
            self.render();
        }
        let inner = ui::frame(buf, ui::centered(area, 96, 160, 90, 0));
        let mut y = inner.y;
        for line in ui::wrap(self.keys, inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        for line in ui::wrap(&self.status, inner.width as usize) {
            if !line.is_empty() {
                put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
                y += 1;
            }
        }
        let detail_h = 6u16;
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(detail_h);
        self.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        ui::rule(buf, inner.x, y + table_h, inner.width);
        self.detail.draw(buf, Rect { x: inner.x, y: y + table_h + 1, width: inner.width, height: detail_h - 1 }, Style::default());
        let _ = &self.cols;
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.table.key(k) {
            let detail = self.items.get(self.table.cursor).map(|it| it.detail.clone()).unwrap_or_default();
            self.detail.set(detail);
            return true;
        }
        let reclaim = matches!(self.purpose, Purpose::Reclaim(_));
        let sessions = matches!(self.purpose, Purpose::Sessions(_));
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Char(' ') if !sessions => self.toggle(),
            KeyCode::Char('a') if !sessions => self.toggle_all(),
            KeyCode::Char('y') if reclaim => self.apply(cx),
            KeyCode::Enter if reclaim => {
                if let Some(it) = self.items.get(self.table.cursor) {
                    cx.push(TextLayer::new(it.detail.clone(), "Esc 返回"));
                }
            }
            KeyCode::Enter | KeyCode::Char('n') => match &self.purpose {
                Purpose::Ask(picks) => {
                    let targets: Vec<Value> = picks.iter().filter(|p| self.checked.contains(&text_or(p, "session", ""))).cloned().collect();
                    self.choose(targets, cx);
                }
                Purpose::Sessions(picks) => {
                    let Some(it) = self.items.get(self.table.cursor).cloned() else { return true };
                    if k.code == KeyCode::Char('n') {
                        let targets: Vec<Value> = picks.iter().filter(|p| text_or(p, "session", "") == it.id).cloned().collect();
                        choose_agent(self.work.clone(), targets, cx);
                    } else {
                        let s = {
                            let work = self.work.borrow();
                            work.sessions.iter().find(|s| text_or(s, "id", "") == it.id).cloned()
                        }
                        .unwrap_or_else(|| json!({"id": it.id, "title": it.cells[0].text}));
                        cx.pop();
                        self.work.borrow_mut().open_session(s, cx);
                    }
                }
                Purpose::Reclaim(_) => {}
            },
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.table.row_at(x, y) {
            self.table.move_to(i);
            let detail = self.items.get(i).map(|it| it.detail.clone()).unwrap_or_default();
            self.detail.set(detail);
            if double {
                self.key(&KeyEvent::from(KeyCode::Enter), cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        self.table.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        let Purpose::Reclaim(r) = &mut self.purpose else { return };
        if let Some((tickets, boxes)) = r.plan.as_ref().and_then(Bg::poll) {
            r.plan = None;
            for t in tickets {
                self.got(t);
            }
            self.planned(boxes);
            self.render();
            return;
        }
        let events = r.apply.as_ref().map(app::Stream::drain).unwrap_or_default();
        for ev in events {
            match ev {
                Progress::Item(path, error) => self.mark_result(path, error),
                Progress::Finished(result) => self.finished(result, cx),
            }
        }
    }
}

/// 选 agent（默认选中所选会话里最常用的），然后新开会话并键入引用。
fn choose_agent(work: Shared, targets: Vec<Value>, cx: &mut Cx) {
    let installed = super::actions::installed_agents();
    if installed.is_empty() {
        cx.warn("本机没有可用的 agent");
        return;
    }
    let used: Vec<String> = targets.iter().map(|p| text_or(p, "agent", "")).collect();
    let mut usual = String::new();
    let mut best = 0;
    for a in dedup(used.clone()) {
        let n = used.iter().filter(|x| **x == a).count();
        if n > best {
            best = n;
            usual = a;
        }
    }
    let mut order = installed.clone();
    order.sort_by_key(|a| *a != usual);
    let mut items = vec![ui::Item::Header(format!("用哪个 agent 询问这 {} 个会话？↑↓ 选择  Enter 启动  Esc 取消", targets.len()))];
    for a in &order {
        let label = if *a == usual { format!("{a}（原会话的 agent）") } else { a.clone() };
        items.push(ui::Item::Choice { key: a.clone(), label, enabled: true });
    }
    cx.push(MenuLayer::new(
        items,
        "",
        Box::new(move |agent: String, cx: &mut Cx| {
            // 关闭发起询问的列表，再在后台新开会话。
            cx.pop();
            let label = format!("正在启动 {agent}…");
            work.borrow_mut().background(&label, cx, move || {
super::actions::ask(&targets, &agent).map(Done::Jumped)
            });
        }),
    ));
}

/// 插件入口与看板共用：根据组件 id 构造页面。
pub fn page() -> Box<dyn Page> {
    Box::new(WorkPage::new())
}

#[cfg(test)]
pub fn fixture_page(trees: Vec<Value>, sessions: Vec<Value>, settings: Settings) -> WorkPage {
    let page = WorkPage::new();
    {
        let mut st = page.st.borrow_mut();
        st.apply_data(Data { trees, sessions, containers: vec![], orphans: vec![], settings, error: String::new() });
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        let raw: Map<String, Value> =
            serde_json::from_value(json!({"work": {"requirements": [{"prefix": "TASK", "short": "t", "side": "T"}]}})).unwrap();
        Settings::from_raw(&raw, None)
    }

    #[test]
    fn search_matching() {
        let s = settings();
        assert!(matches(&s, "task-007 merged", "/x/TASK-007 merged"));
        assert!(!matches(&s, "task-7", "/x/TASK-007"));
        assert!(!matches(&s, "task-7", "/x/XTASK-7"));
        // 配置了需求规则时编号词按字面匹配；没有规则时不计较连字符。
        assert!(!matches(&s, "task209", "task-209"));
        assert!(matches(&Settings::default(), "task209", "task-209"));
        let aliases = number_aliases(&s, &["TASK-007".into()], &[json!({"url": "https://g/a/-/merge_requests/3", "number": "3"})]);
        assert_eq!(aliases[0], ("需求 t007".to_string(), "TASK-007 TASK007 TASK-7 TASK7 t007 t7".to_string()));
        assert_eq!(aliases[1].0, "MR !3");
        assert_eq!(number_hits(&s, "t7", &aliases, "wt/x"), vec!["需求 t007".to_string()]);
    }

    #[test]
    fn tree_rows_group_and_sections() {
        let s = settings();
        let trees = vec![
            json!({"path": "/w/proj", "repo": "/w/proj", "main": true, "branch": "main", "advice": "主工作树"}),
            json!({"path": "/w/wt/a", "repo": "/w/proj", "branch": "feat-a", "advice": "可回收", "last_active_at": 10.0}),
            json!({"path": "/w/wt/b", "repo": "/w/proj", "branch": "TASK-3-b", "advice": "进行中", "files": [{"path": "x"}]}),
        ];
        let d = Inputs { trees: &trees, sessions: &[], containers: &[], orphans: &[], settings: &s };
        let rows = build_tree_rows(&d, "active");
        let names: Vec<String> = rows.iter().map(|r| r.cells[0].text.clone()).collect();
        assert_eq!(names, vec!["附属工作树", "○ wt/a", "○ wt/b", "主工作树", "○ proj"]);
        assert_eq!(rows[2].cells[3].text, "1");
        // 分支里的需求编号不在行名里，列入编号列。
        assert_eq!(rows[2].cells[9].text, "t003");
    }

    /// 用 ratatui 的 Buffer 驱动整个看板：页签、键盘流程、搜索、弹层与拖选。
    #[test]
    fn host_keyboard_and_drag() {
        use crate::board::app::Host;
        use crate::board::select::screen_text;
        use ratatui::crossterm::event::{KeyEvent, MouseButton, MouseEventKind};

        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-work").then(|| {
                let trees = vec![
                    json!({"path": "/w/proj", "repo": "/w/proj", "main": true, "branch": "main", "advice": "主工作树"}),
                    json!({"path": "/w/wt/a", "repo": "/w/proj", "branch": "feat-a", "advice": "可回收", "last_active_at": 10.0}),
                    json!({"path": "/w/wt/b", "repo": "/w/proj", "branch": "feat-b", "advice": "进行中"}),
                ];
                Box::new(fixture_page(trees, vec![], settings())) as Box<dyn Page>
            })
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-work");
        let mut cx = Cx::default();
        board.start("work-trees", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 120, 30));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains(" 工作树    代理会话     [ ] 切换子页签"), "{text}");
        assert!(text.contains("○ wt/a"), "{text}");
        assert!(text.contains("2 个附属工作树"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        // 搜索：输入即过滤
        key(&mut host, KeyCode::Char('/'));
        for c in "feat-b".chars() {
            key(&mut host, KeyCode::Char(c));
        }
        let text = draw(&mut host);
        assert!(text.contains("搜索“feat-b”命中 1 行"), "{text}");
        assert!(!text.contains("○ wt/a"), "{text}");
        // Enter 完成输入，Esc 清除搜索
        key(&mut host, KeyCode::Enter);
        key(&mut host, KeyCode::Esc);
        let text = draw(&mut host);
        assert!(text.contains("○ wt/a") && !text.contains("搜索“"), "{text}");
        // Enter 打开详情弹层，Esc 关闭
        key(&mut host, KeyCode::Enter);
        assert!(draw(&mut host).contains("J 原始记录"));
        key(&mut host, KeyCode::Char('J'));
        // 搜索清除后光标仍在 wt/b 上。
        assert!(draw(&mut host).contains("\"branch\": \"feat-b\""));
        key(&mut host, KeyCode::Esc);
        assert!(!draw(&mut host).contains("J 原始记录"));
        // 拖选：不触发任何操作，选区内文字可复制
        let text = draw(&mut host);
        let y = text.lines().position(|l| l.contains("○ wt/a")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 8, y + 1);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 8, y + 1);
        assert!(host.layers.is_empty());
        assert!(host.sel.active());
        // 按阅读顺序选取：起点到行尾，再到下一行的终点。
        let copied = host.sel.text(&host.screen);
        assert!(copied.starts_with("○ wt/a ") && copied.contains("feat-a") && copied.ends_with("\n  ○ wt/b"), "{copied}");
        // Ctrl+C 复制并清除选区（Herdr 外没有剪贴板工具时退回 OSC 52）
        host.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!host.sel.active());
        // Tab 切换顶层页签，Esc 回到上一个
        key(&mut host, KeyCode::Tab);
        assert!(draw(&mut host).contains("暂时打不开"));
        key(&mut host, KeyCode::BackTab);
        assert!(draw(&mut host).contains("○ wt/a"));
        key(&mut host, KeyCode::Char(']'));
        assert!(draw(&mut host).contains("活动 0 个，历史 0 个"));
        key(&mut host, KeyCode::Char('q'));
        assert!(host.exit);
    }
}
