//! 会话子页签：本机与各节点的 Herdr 会话、
//! 工作区、标签与 agent 状态，本机会话的挂载，以及未显示在任何会话中的终端。
//!
//! - Herdr 会话每 30 秒重扫一次，hc 终端随看板每 3 秒刷新；
//! - Enter/→/l 打开（会话：打开方式菜单；终端：退出看板并 attach），←/h 回到上一级，空格折叠；
//! - N 新建、m 挂载、e 重命名、s/S/R 启停重启、d 删除、x 停止或删除、v 选线路、n 新建 agent、
//!   . 显示默认会话与后台终端、y/Y 复制、r 刷新、L 日志、Esc 返回上一个页签。
//! 会话操作调用 session_write（创建、启停、删除、挂载）与 session_cmd（别名）；
//! fleet.toml 写法超出 tomlkit.rs 的改写范围时（删除后的引用清理、挂载、别名）在改动之前报错。

use std::collections::HashMap;
use std::sync::mpsc::Receiver;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use serde_json::{Value, json};

use super::app::{self, Bg, Cx, Layer, Level, MenuLayer, Page};
use super::choices::Confirm;
use super::mirrors;
use super::routemenu::{self, Subject};
use super::sessforms::{CreateSession, MountTarget, Rename};
use super::topo::{self, Topo, machine_display_name};
use super::tree::{Build, Cell, Seg, plain, seg};
use super::treepage::{self, Msg, Shell, Tx};
use super::ui;
use crate::config::{self, Fleet, truthy};
use crate::pyos::py_str;
use crate::sshconfig::Selection;
use crate::{sessions, session_write};

pub const KEYS: &str = "↑↓ 选择  Enter 打开  N 新建会话  m 挂载  e 重命名  s/S/R 启停重启  d 删除  v 选线路  n 新建 agent  . 默认会话  空格 折叠";

// ---- 会话数据 ----

#[derive(Clone, Debug, Default)]
pub struct Pane {
    pub pane_id: String,
    pub agent: String,
    pub status: String,
}

#[derive(Clone, Debug, Default)]
pub struct Tab {
    pub label: String,
    pub tab_id: String,
    pub panes: Vec<Pane>,
}

#[derive(Clone, Debug, Default)]
pub struct Ws {
    pub label: String,
    pub workspace_id: String,
    pub tabs: Vec<Tab>,
    /// agent 状态计数（按首次出现的顺序）。
    pub agents: Vec<(String, usize)>,
}

#[derive(Clone, Debug, Default)]
pub struct Sess {
    /// 节点名；本机为空串。
    pub node: String,
    pub name: String,
    pub running: bool,
    pub workspaces: Vec<Ws>,
}

impl Sess {
    pub fn key(&self) -> String {
        if self.node.is_empty() { self.name.clone() } else { format!("{}/{}", self.node, self.name) }
    }

    pub fn summary(&self) -> String {
        if !self.running {
            return "未运行".into();
        }
        let counts = self.counts();
        let mut parts = vec![format!("{} 工作区", self.workspaces.len())];
        for (k, word) in [("blocked", "待办"), ("working", "工作"), ("done", "完成"), ("idle", "空闲")] {
            let n = counts.iter().find(|(s, _)| s == k).map(|(_, n)| *n).unwrap_or(0);
            if n > 0 {
                parts.push(format!("{word} {n}"));
            }
        }
        parts.join("  ")
    }

    fn counts(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = Vec::new();
        for w in &self.workspaces {
            for (k, v) in &w.agents {
                match out.iter_mut().find(|(s, _)| s == k) {
                    Some(e) => e.1 += v,
                    None => out.push((k.clone(), *v)),
                }
            }
        }
        out
    }
}

fn text_of(v: Option<&Value>) -> String {
    v.filter(|x| truthy(x)).map(py_str).unwrap_or_default()
}

/// 工作区 → 标签 → 窗格。
pub fn workspaces(snap: &Value) -> Vec<Ws> {
    let empty = vec![];
    let panes = snap.get("panes").and_then(Value::as_array).unwrap_or(&empty);
    let tabs = snap.get("tabs").and_then(Value::as_array).unwrap_or(&empty);
    let mut out = Vec::new();
    for w in snap.get("workspaces").and_then(Value::as_array).unwrap_or(&empty) {
        let wid = w.get("workspace_id").cloned().unwrap_or(Value::Null);
        let mut agents: Vec<(String, usize)> = Vec::new();
        for p in panes.iter().filter(|p| p.get("workspace_id").cloned().unwrap_or(Value::Null) == wid && p.get("agent").is_some_and(truthy)) {
            let status = text_of(p.get("agent_status"));
            if status.is_empty() {
                continue;
            }
            match agents.iter_mut().find(|(s, _)| *s == status) {
                Some(e) => e.1 += 1,
                None => agents.push((status, 1)),
            }
        }
        let mut tab_list = Vec::new();
        for t in tabs.iter().filter(|t| t.get("workspace_id").cloned().unwrap_or(Value::Null) == wid) {
            let tid = t.get("tab_id").cloned().unwrap_or(Value::Null);
            let label = t.get("label").filter(|l| truthy(l)).or(t.get("tab_id")).map(py_str).unwrap_or_default();
            let ps = panes
                .iter()
                .filter(|p| p.get("tab_id").cloned().unwrap_or(Value::Null) == tid)
                .map(|p| Pane { pane_id: text_of(p.get("pane_id")), agent: text_of(p.get("agent")), status: text_of(p.get("agent_status")) })
                .collect();
            tab_list.push(Tab { label, tab_id: text_of(Some(&tid)), panes: ps });
        }
        let label = w.get("label").filter(|l| truthy(l)).cloned().unwrap_or(wid.clone());
        out.push(Ws { label: py_str(&label), workspace_id: text_of(Some(&wid)), tabs: tab_list, agents });
    }
    out
}

/// 一个本机会话的挂载。
#[derive(Clone, Debug)]
pub struct Mount {
    pub label: String,
    pub display: String,
    pub status: String,
    pub broken: bool,
    pub state: String,
}

pub struct Scan {
    /// [(节点（本机为空串）, 会话)]，按取得的顺序。
    pub data: Vec<(String, Vec<Sess>)>,
    pub mounts: HashMap<String, Vec<Mount>>,
    /// (节点, 会话, 窗格) → 位置。
    pub locations: HashMap<(String, String, String), String>,
}

/// 后台读取 Herdr 会话。
pub fn scan() -> Result<Scan, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node().name;
    let (found, unreachable) = sessions::scan_sessions(&fleet, &me)?;
    let mut mounts = HashMap::new();
    for s in found.iter().filter(|(n, _)| n.is_empty()).flat_map(|(_, items)| items) {
        let states = sessions::mount_states(&s.name, &fleet, Some(&found), &unreachable);
        let list = states
            .iter()
            .map(|m| Mount {
                label: m.label.clone(),
                display: sessions::mount_label(&fleet, &m.node, &m.remote),
                status: m.status_text(),
                broken: m.broken(),
                state: m.state.to_string(),
            })
            .collect();
        mounts.insert(s.name.clone(), list);
    }
    let data: Vec<(String, Vec<Sess>)> = found
        .iter()
        .map(|(node, items)| {
            (node.clone(), items.iter().map(|s| Sess { node: node.clone(), name: s.name.clone(), running: s.running, workspaces: workspaces(&s.snapshot) }).collect())
        })
        .collect();
    let mut locations = HashMap::new();
    for (nd, items) in &data {
        for sess in items {
            for w in &sess.workspaces {
                for tb in &w.tabs {
                    for p in &tb.panes {
                        let where_ = format!("{} › {} › {}", sess.name, w.label, tb.label);
                        let owner = if nd.is_empty() { me.clone() } else { nd.clone() };
                        let text = if nd.is_empty() { where_ } else { format!("{nd}:{where_}") };
                        locations.insert((owner, sess.name.clone(), p.pane_id.clone()), text);
                    }
                }
            }
        }
    }
    Ok(Scan { data, mounts, locations })
}

/// 终端显示在哪里。
pub fn location_of(t: &Value, fleet: &Fleet, locs: &HashMap<(String, String, String), String>) -> String {
    let mirror = topo::mirror_session(fleet);
    let mut found: Vec<(bool, String)> = Vec::new();
    let labels = t.get("labels").and_then(Value::as_object);
    for (key, pane) in labels.into_iter().flatten() {
        let Some(rest) = key.strip_prefix("hf.pane.") else { continue };
        let (owner, session) = rest.split_once('.').unwrap_or((rest, ""));
        if let Some(where_) = locs.get(&(owner.to_string(), session.to_string(), py_str(pane))) {
            let mut w = where_.clone();
            if let Some(tail) = w.strip_prefix(&format!("{owner}:")) {
                w = format!("{}:{tail}", machine_display_name(fleet, owner));
            }
            found.push((session == mirror, w));
        }
    }
    if let Some((_, w)) = found.iter().find(|(m, _)| !m) {
        return w.clone();
    }
    let where_ = labels.and_then(|l| l.get("where")).filter(|w| truthy(w)).map(py_str).unwrap_or_default();
    if !where_.is_empty() {
        return format!("▢ {}", topo::app_location(fleet, &where_));
    }
    if let Some((_, w)) = found.first() {
        return w.rsplit(" › ").next().unwrap_or(w).to_string();
    }
    let title = t.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let title = title.trim();
    if !title.is_empty() { title.to_string() } else { t.get("cwd").map(py_str).unwrap_or_default() }
}

// ---- 状态文字 ----

pub fn state_word(state: &str) -> Option<(&'static str, Color)> {
    match state {
        "blocked" => Some(("待办", Color::Red)),
        "working" => Some(("工作", Color::Yellow)),
        "done" => Some(("完成", Color::Green)),
        "idle" => Some(("空闲", Color::DarkGray)),
        _ => None,
    }
}

fn word_style(color: Color) -> Style {
    if color == Color::DarkGray { ui::dim() } else { Style::default().fg(color) }
}

/// 两格宽的状态词，未知状态为四个空格。
pub fn state_cell(state: &str) -> Seg {
    match state_word(state) {
        Some((w, c)) => seg(w, word_style(c)),
        None => plain("    "),
    }
}

pub fn states_cell(counts: &[(String, usize)]) -> Cell {
    let mut out = Vec::new();
    for k in ["blocked", "working", "done", "idle"] {
        let n = counts.iter().find(|(s, _)| s == k).map(|(_, n)| *n).unwrap_or(0);
        if n == 0 {
            continue;
        }
        if !out.is_empty() {
            out.push(plain("  "));
        }
        let (w, c) = state_word(k).unwrap();
        out.push(seg(format!("{w} {n}"), word_style(c)));
    }
    out
}

pub fn agent_short(agent: &str) -> &str {
    match agent {
        "claude-code" => "claude",
        "cursor-agent" => "cursor",
        a => a,
    }
}

// ---- 行数据 ----

#[derive(Clone, Default)]
pub struct Data {
    pub text: String,
    pub detail: String,
    pub session: Option<Sess>,
    /// 新建会话/agent 的默认环境：Some("") 为本机；None 表示没有。
    pub session_host: Option<String>,
    pub terminal: Option<Value>,
    pub mirror: Option<mirrors::Target>,
}

/// 会话页的树。
pub fn build(scan: &Scan, terms: &[Value], fleet: &Fleet, me: &str, show_all: bool) -> Build<Data> {
    let topology = Topo::new(fleet, me);
    let mirror = topo::mirror_session(fleet);
    let mut b: Build<Data> = Build::new();
    // 键是规范节点名；同名合并时后者覆盖。
    let mut sessions_by: Vec<(String, Vec<Sess>)> = Vec::new();
    for (name, items) in &scan.data {
        let key = topology.resolve(name);
        let kept: Vec<Sess> = items.iter().filter(|s| show_all || s.running || s.name != "default").cloned().collect();
        match sessions_by.iter_mut().find(|(k, _)| *k == key) {
            Some(e) => e.1 = kept,
            None => sessions_by.push((key, kept)),
        }
    }
    let names: Vec<String> = sessions_by.iter().map(|(k, _)| k.clone()).collect();
    let ordered = topology.ordered(names.iter());
    let parents: Vec<String> = ordered.iter().filter_map(|(_, p)| p.clone()).collect();
    let display = |s: &Sess| {
        let alias = fleet.session_alias(&s.node, &s.name, me);
        if alias.is_empty() { s.name.clone() } else { format!("{alias} ({})", s.name) }
    };
    for (name, parent) in &ordered {
        let items = sessions_by.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_slice());
        let title = topology.title(name, "");
        let status = items.map(|v| format!("{}/{} 运行中", v.iter().filter(|s| s.running).count(), v.len())).unwrap_or_default();
        let mut cell = vec![plain(title.clone())];
        if !status.is_empty() {
            cell.push(plain("  "));
            cell.push(seg(status.clone(), ui::dim()));
        }
        let host_text = format!("{title}  {status}").trim_end().to_string();
        let host_id = if name == me { String::new() } else { name.clone() };
        let allow = items.is_some_and(|v| !v.is_empty()) || parents.contains(name);
        b.put(
            format!("host\0{name}"),
            parent.as_ref().map(|p| format!("host\0{p}")).as_deref(),
            vec![cell],
            host_text.clone(),
            Data { text: host_text.clone(), detail: host_text, session_host: Some(host_id), ..Default::default() },
            true,
            allow,
            None,
        );
    }
    for (name, items) in &sessions_by {
        let host = format!("host\0{name}");
        for sess in items {
            let alias = fleet.session_alias(&sess.node, &sess.name, me);
            let disp = display(sess);
            let shown = if sess.node.is_empty() { disp.clone() } else { format!("{}/{disp}", machine_display_name(fleet, &sess.node)) };
            let mut cells: Vec<Cell> = if sess.running {
                vec![vec![seg(disp.clone(), ui::bold())], vec![plain(format!("{} 工作区", sess.workspaces.len()))], states_cell(&sess.counts())]
            } else {
                vec![vec![seg(disp.clone(), ui::dim())], vec![seg("未运行", ui::dim())], vec![]]
            };
            let mounts: Vec<Mount> = if sess.node.is_empty() { scan.mounts.get(&sess.name).cloned().unwrap_or_default() } else { vec![] };
            if !mounts.is_empty() {
                let bad = mounts.iter().filter(|m| m.broken).count();
                cells.push(vec![seg(format!("⇢ {} 挂载", mounts.iter().filter(|m| m.state != "extra").count()), ui::dim())]);
                if bad > 0 {
                    cells.push(vec![seg(format!("{bad} 处失效"), ui::fg(Color::Yellow))]);
                }
            }
            let owner = if sess.node.is_empty() { me } else { sess.node.as_str() };
            let canonical = if owner.is_empty() { sess.name.clone() } else { format!("{owner}/{}", sess.name) };
            let alias_note = if alias.is_empty() { format!(" · {canonical}") } else { format!(" · 原名 {canonical}") };
            let mut detail = format!("{shown}  {}{alias_note}", sess.summary());
            if sess.name == "default" {
                detail += "\n默认会话不可删除";
            }
            if !mounts.is_empty() {
                detail += &format!("\n挂载：{}", mounts.iter().map(|m| format!("{} {}", m.display, m.status)).collect::<Vec<_>>().join("；"));
            }
            let skey = format!("session\0{}", sess.key());
            let text = format!("{shown}  {}", sess.summary());
            let sdata = Data { text: text.clone(), detail, session: Some(sess.clone()), session_host: Some(sess.node.clone()), ..Default::default() };
            b.put(skey.clone(), Some(&host), cells, text, sdata, false, !sess.workspaces.is_empty() || !mounts.is_empty(), Some("session"));
            for m in &mounts {
                let color = if m.broken || m.state == "unreachable" { ui::fg(Color::Yellow) } else { ui::dim() };
                let label = format!("⇢ {}", m.display);
                let text = format!("{shown} ⇢ {}  {}", m.display, m.status);
                b.put(
                    format!("mount\0{}\0{}", sess.key(), m.label),
                    Some(&skey),
                    vec![vec![plain(label), plain("  "), seg(m.status.clone(), color)]],
                    text.clone(),
                    Data { text, detail: format!("{shown} 挂载 {}  {}", m.label, m.status), session: Some(sess.clone()), ..Default::default() },
                    false,
                    false,
                    None,
                );
            }
            for (wi, w) in sess.workspaces.iter().enumerate() {
                let workspace = if sess.name == mirror { topo::mirror_workspace_name(fleet, &w.label) } else { w.label.clone() };
                let wid = if w.workspace_id.is_empty() { format!("#{wi}") } else { w.workspace_id.clone() };
                let wkey = format!("workspace\0{}\0{wid}", sess.key());
                let text = format!("{shown} / {workspace}");
                b.put(
                    wkey.clone(),
                    Some(&skey),
                    vec![vec![plain(workspace.clone())], vec![plain(format!("{} 标签", w.tabs.len()))], states_cell(&w.agents)],
                    text.clone(),
                    Data { text, session: Some(sess.clone()), ..Default::default() },
                    false,
                    !w.tabs.is_empty(),
                    Some(&format!("workspace\0{}", sess.key())),
                );
                for (ti, tb) in w.tabs.iter().enumerate() {
                    let mut agents: Cell = Vec::new();
                    for p in tb.panes.iter().filter(|p| !p.agent.is_empty()) {
                        if !agents.is_empty() {
                            agents.push(plain("  "));
                        }
                        agents.push(plain(format!("{} ", agent_short(&p.agent))));
                        agents.push(state_cell(&p.status));
                    }
                    let tid = if tb.tab_id.is_empty() { format!("#{ti}") } else { tb.tab_id.clone() };
                    let text = format!("{shown} / {workspace} / {}", tb.label);
                    b.put(
                        format!("tab\0{}\0{wid}\0{tid}", sess.key()),
                        Some(&wkey),
                        vec![vec![plain(topo::cut(&tb.label, 50))], agents],
                        text.clone(),
                        Data { text, session: Some(sess.clone()), ..Default::default() },
                        false,
                        false,
                        Some(&wkey),
                    );
                }
            }
        }
    }
    // 未显示在任何会话中的终端，按同一套归属分组。
    let mut unshown: Vec<(String, Vec<&Value>)> = Vec::new();
    for t in terms {
        let labels = t.get("labels").and_then(Value::as_object);
        if labels.is_some_and(|l| l.keys().any(|k| k.starts_with("hf.pane.")) || l.get("herdr.space").is_some_and(truthy)) {
            continue;
        }
        let address = t.get("address").map(py_str).unwrap_or_default();
        let machine = address.split_once('/').map(|(m, _)| m).unwrap_or("");
        let key = topology.resolve(machine);
        match unshown.iter_mut().find(|(k, _)| *k == key) {
            Some(e) => e.1.push(t),
            None => unshown.push((key, vec![t])),
        }
    }
    let total: usize = unshown.iter().map(|(_, v)| v.len()).sum();
    let title = format!("未显示在任何会话中的终端\u{3000}{total} 个");
    b.put("unshown", None, vec![vec![plain(title.clone())]], title.clone(), Data { text: title, ..Default::default() }, true, true, None);
    let names: Vec<String> = unshown.iter().map(|(k, _)| k.clone()).collect();
    for (name, parent) in topology.ordered(names.iter()) {
        let title = topology.title(&name, "");
        let parent_key = parent.map(|p| format!("unshown-host\0{p}")).unwrap_or_else(|| "unshown".into());
        b.put(format!("unshown-host\0{name}"), Some(&parent_key), vec![vec![plain(title.clone())]], title.clone(), Data { text: title, ..Default::default() }, true, true, None);
    }
    for (name, items) in &unshown {
        for t in items {
            let loc = location_of(t, fleet, &scan.locations);
            let agent = t.get("agent").map(py_str).unwrap_or_default();
            let status = t.get("status").filter(|s| truthy(s)).map(py_str).unwrap_or_default();
            let address = t.get("address").map(py_str).unwrap_or_default();
            let text = format!("{loc}  {agent}  {status}");
            b.put(
                format!("unshown-terminal\0{address}"),
                Some(&format!("unshown-host\0{name}")),
                vec![vec![plain(loc)], vec![plain(agent)], vec![plain(status)], vec![seg(address.clone(), ui::dim())]],
                format!("{text}  {address}"),
                Data { text: format!("{text}  {address}"), terminal: Some((*t).clone()), ..Default::default() },
                false,
                false,
                Some("unshown-terminal"),
            );
        }
    }
    b
}

// ---- 终端详情与 attach ----

/// 终端详情（hc get）。
pub fn terminal_detail(address: &str, t: &Value, locs: &HashMap<(String, String, String), String>) -> String {
    let info = crate::hc::get(address).unwrap_or_else(|| t.clone());
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => return e,
    };
    let labels = info.get("labels").and_then(Value::as_object).cloned().unwrap_or_default();
    let fg = info.get("foreground").filter(|f| f.is_object()).cloned().unwrap_or(json!({}));
    let cwd = fg.get("cwd").filter(|c| truthy(c)).or(info.get("cwd")).map(py_str).unwrap_or_default();
    let argv: Vec<String> = fg.get("argv").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    let label = |k: &str| labels.get(k).map(py_str).unwrap_or_else(|| "-".into());
    let panes: Vec<String> = labels.iter().filter(|(k, _)| k.starts_with("hf.pane")).map(|(k, v)| format!("{k}={}", py_str(v))).collect();
    let where_ = labels.get("where").filter(|w| truthy(w)).map(py_str).unwrap_or_default();
    [
        format!("{address}  {}", location_of(&info, &fleet, locs)),
        format!("{}\u{3000}目录 {cwd}", info.get("title").filter(|x| truthy(x)).map(py_str).unwrap_or_default()),
        format!("前台：{}", argv.join(" ")),
        format!("会话：{} {}", label("hf.agent"), label("hf.session")),
        format!("位置：{} {}", topo::app_location(&fleet, &where_), panes.join(" ")),
    ]
    .join("\n")
}

/// 在 Herdr 中开新标签 attach，不在 Herdr 中时直接 attach（看板退出后执行）。
pub fn attach_after_exit(address: String) {
    app::after_exit(Box::new(move || {
        match std::env::var("HERDR_SOCKET_PATH").ok().filter(|s| !s.is_empty()) {
            Some(sock) => {
                // 变量存在即原样传（含空串），不存在时为 null。
                let ws = std::env::var("HERDR_WORKSPACE_ID").ok();
                let params = json!({"label": address, "focus": true, "env": {"HB_ATTACH": address}, "workspace_id": ws});
                match crate::pane::herdr_call(&sock, "tab.create", params, std::time::Duration::from_secs(10)) {
                    Ok(_) => {
                        println!("已在新标签打开 {address}");
                        0
                    }
                    Err(e) => {
                        eprintln!("hb: {e}");
                        1
                    }
                }
            }
            None => {
                let Some(hc) = crate::hc::find_tool("hc") else {
                    eprintln!("hb: 找不到 hc，请先安装 herdr-core");
                    return 1;
                };
                use std::os::unix::process::CommandExt;
                let err = std::process::Command::new(&hc).args(["attach", &address]).exec();
                eprintln!("hb: {err}");
                1
            }
        }
    }));
}

/// 本机新终端跟随调用看板的窗格。
pub fn default_agent_cwd() -> String {
    let plugin = std::env::var("HERDR_PLUGIN_ROOT").ok().filter(|s| !s.is_empty()).and_then(|p| std::fs::canonicalize(p).ok());
    let usable = |v: &str| -> Option<String> {
        let path = std::path::Path::new(v);
        if v.is_empty() || !path.is_absolute() || !path.is_dir() {
            return None;
        }
        let resolved = std::fs::canonicalize(path).ok()?;
        if plugin.as_ref().is_some_and(|p| resolved.starts_with(p)) {
            return None;
        }
        Some(v.to_string())
    };
    let raw = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").ok();
    if raw.is_some() || std::env::var_os("HERDR_PLUGIN_ID").is_some() {
        if let Ok(Value::Object(ctx)) = serde_json::from_str::<Value>(raw.as_deref().unwrap_or("{}")) {
            for key in ["focused_pane_cwd", "workspace_cwd"] {
                if let Some(cwd) = ctx.get(key).and_then(Value::as_str).and_then(usable) {
                    return cwd;
                }
            }
        }
    } else if let Some(cwd) = std::env::current_dir().ok().and_then(|d| usable(&d.to_string_lossy())) {
        return cwd;
    }
    crate::paths::home().to_string_lossy().into_owned()
}

/// 在机器上开一个 hc 持久 shell，再把 agent 命令敲进去。
pub fn new_agent(machine: Option<&str>, agent: &str, cwd: Option<&str>) -> Result<String, String> {
    let default = if machine.is_none() { Some(default_agent_cwd()) } else { None };
    let cwd = cwd.map(str::to_string).or(default);
    let address = crate::pane::run_bg(&[], cwd.as_deref(), machine, &[])?;
    crate::hc::call(&["send", &address, agent], std::time::Duration::from_secs(20))?;
    Ok(address)
}

// ---- 打开会话 ----

fn env_argv(sel: &Selection) -> Vec<String> {
    if sel.automatic() {
        return vec![];
    }
    let mut out = vec!["env".to_string()];
    for (k, v) in [("HB_CONNECT_VIA", &sel.via), ("HB_CONNECT_ROUTE", &sel.local_route), ("HB_CONNECT_ENTRY", &sel.entry), ("HB_CONNECT_EGRESS", &sel.egress)] {
        if let Some(v) = v {
            out.push(format!("{k}={v}"));
        }
    }
    out
}

fn hf_word() -> String {
    let exe = crate::routes::hf_bin();
    match crate::hc::which("hb") {
        Some(p) if p.to_string_lossy() == exe => "hb".into(),
        _ => exe,
    }
}

pub fn open_command(node: &str, name: &str, sel: Option<&Selection>) -> Vec<String> {
    if node.is_empty() {
        return vec![hf_word(), "herdr".into(), name.into()];
    }
    let exe = if crate::hc::which("herdr").is_some() {
        "herdr".to_string()
    } else {
        crate::apply::herdr_bin().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "herdr".into())
    };
    let mut argv = sel.map(env_argv).unwrap_or_default();
    argv.extend([exe, "--remote".into(), format!("{node}.hf"), "--session".into(), name.into()]);
    argv
}

/// 打开会话的菜单：选择线路（远程）、复制命令、新终端窗口、herdr-app 新标签、取消。
pub fn enter_menu(sess: &Sess, sel: Option<Selection>, fleet: &Fleet, tx: Tx, cx: &mut Cx) {
    let argv = open_command(&sess.node, &sess.name, sel.as_ref());
    let cmd = crate::devcall::shlex_join(&argv);
    let route = sel.as_ref().filter(|s| !s.automatic()).map(|s| format!(" · {}", s.label(fleet))).unwrap_or_default();
    // 标题单独占一行，后续预览可随弹窗宽度换行。
    let preview = format!("打开会话 {}{route}：\n{cmd}", sess.key());
    let mut items = Vec::new();
    let choice = |k: &str, l: &str| ui::Item::Choice { key: k.into(), label: l.into(), enabled: true };
    if !sess.node.is_empty() {
        items.push(choice("route", "选择连接线路…"));
    }
    items.push(choice("copy", "复制命令（在你想用的终端里粘贴执行）"));
    items.push(choice("terminal", "在新终端窗口打开"));
    if treepage::herdr_app().is_some() {
        items.push(choice("app", "在 herdr-app 新标签打开"));
    }
    items.push(choice("cancel", "取消"));
    let (sess, fleet) = (sess.clone(), fleet.clone());
    let menu = MenuLayer::new(
        items,
        "",
        Box::new(move |key: String, cx: &mut Cx| match key.as_str() {
            "route" => route_menu(&sess, &fleet, tx, cx),
            "copy" => cx.copy(cmd),
            "terminal" | "app" => {
                std::thread::spawn(move || {
                    let msg = if key == "terminal" { treepage::open_argv_in_terminal(&argv, &sess.key()) } else { treepage::open_in_app(&argv, &sess.key()) };
                    tx.info(msg, 8);
                });
            }
            _ => {}
        }),
    );
    cx.push(menu.with_preview(preview));
}

/// 远程会话的临时线路菜单，选定后回到打开方式菜单。
pub fn route_menu(sess: &Sess, fleet: &Fleet, tx: Tx, cx: &mut Cx) {
    if sess.node.is_empty() {
        cx.warn("本机会话不需要选择远程连接线路");
        return;
    }
    let Some(target) = fleet.host_by_name(&sess.node).cloned() else {
        cx.warn(format!("{} 所在机器未登记在舰队配置中", sess.key()));
        return;
    };
    let (s, f) = (sess.clone(), fleet.clone());
    let on_pick: routemenu::OnPick = Box::new(move |spec: String, cx: &mut Cx| match Selection::parse(&spec) {
        Ok(sel) => enter_menu(&s, Some(sel), &f, tx, cx),
        Err(e) => cx.error(e),
    });
    match routemenu::RouteMenu::new(fleet, Subject::Target(target), &format!("会话 {}", sess.key()), "", "", "", on_pick) {
        Ok(menu) => cx.push(menu),
        Err(e) => cx.error(e),
    }
}

/// 挂载或新建本机窗口后提供直接打开它的菜单。
pub fn offer_open_window(window: &str, summary: &str, tx: Tx, cx: &mut Cx) {
    let argv = open_command("", window, None);
    let cmd = crate::devcall::shlex_join(&argv);
    let choice = |k: &str, l: String| ui::Item::Choice { key: k.into(), label: l, enabled: true };
    let mut items = vec![ui::Item::Header(summary.to_string()), choice("terminal", format!("在新终端窗口打开 {window}"))];
    if treepage::herdr_app().is_some() {
        items.push(choice("app", format!("在 herdr-app 新标签打开 {window}")));
    }
    items.push(choice("copy", format!("复制打开命令（{cmd}）")));
    items.push(choice("cancel", "留在看板".into()));
    let window = window.to_string();
    cx.push(MenuLayer::new(
        items,
        "",
        Box::new(move |key: String, cx: &mut Cx| match key.as_str() {
            "copy" => cx.copy(cmd),
            "terminal" | "app" => {
                std::thread::spawn(move || {
                    let msg = if key == "terminal" { treepage::open_argv_in_terminal(&argv, &window) } else { treepage::open_in_app(&argv, &window) };
                    tx.info(msg, 8);
                });
            }
            _ => {}
        }),
    ));
}

/// 本机已有的 Herdr 窗口名（fleet.toml 已配置与本机已发现的会话）。
pub fn local_windows(fleet: &Fleet, data: Option<&[(String, Vec<Sess>)]>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let ok = |n: &str| n == "default" || sessions::is_named_session(n);
    for name in fleet.raw.get("sessions").and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
        if ok(name) && !names.contains(name) {
            names.push(name.clone());
        }
    }
    let found: Vec<String> = match data {
        Some(d) => d.iter().filter(|(n, _)| n.is_empty()).flat_map(|(_, v)| v.iter().map(|s| s.name.clone())).collect(),
        None => sessions::herdr_sessions().unwrap_or_default().into_iter().map(|s| s.name).collect(),
    };
    for n in found {
        if ok(&n) && !names.contains(&n) {
            names.push(n);
        }
    }
    names.sort_by_key(|n| (n != "default", n.clone()));
    names
}

pub fn current_session() -> Option<String> {
    std::env::var("HERDR_SOCKET_PATH").ok().filter(|s| !s.is_empty()).map(|s| crate::pane::session_name_from_socket(&s))
}

/// 把远程会话挂载到本机窗口；fleet.toml 的写法超出 tomlkit.rs 的改写范围时报错。
fn mount_to_window(window: &str, targets: &[String], ensure_local: bool) -> Result<String, String> {
    session_write::mount_to_window(window, targets, true, ensure_local)
}

/// 删除会话；清理引用的写法超出 tomlkit.rs 的改写范围时，在任何操作之前报错。
fn delete_session(sess: &Sess, cleanup: bool) -> (bool, String) {
    if cleanup && sess.name != "default" {
        if let Err(e) = session_write::cleanup_check(&sess.node, &sess.name) {
            return (false, e);
        }
    }
    session_write::delete_session(&sess.node, &sess.name, sess.running, cleanup).unwrap_or_else(|e| (false, e))
}

fn rename(sess: &Sess, alias: &str) -> Result<String, String> {
    crate::session_cmd::set_session_alias(&sess.node, &sess.name, alias)
}

fn level(ok: bool) -> Level {
    if ok { Level::Info } else { Level::Error }
}

// ---- 页面 ----

pub struct SessionsPage {
    pub shell: Shell<Data>,
    tx: Tx,
    rx: Receiver<Msg>,
    scan: Option<Scan>,
    mirrors: Vec<mirrors::Target>,
    mirror_scan: Option<Bg<Vec<mirrors::Target>>>,
    terms: Vec<Value>,
    show_all: bool,
    scanning: Option<Bg<Result<Scan, String>>>,
    loading: Option<Bg<Result<crate::board::fleetdata::Snapshot, String>>>,
    last_scan: Option<std::time::Instant>,
    detail_for: Option<(String, Bg<String>)>,
    /// 当前终端行的完整详情（复制当前行时附带）。
    terminal_detail: Option<(String, String)>,
    cursor_seen: Option<String>,
    /// 单元测试用：固定的舰队与本机名，不读配置。
    fixture: Option<(Fleet, String)>,
}

impl SessionsPage {
    pub fn new() -> SessionsPage {
        let (tx, rx) = treepage::bus();
        SessionsPage {
            shell: Shell::new(KEYS),
            tx,
            rx,
            scan: None,
            mirrors: vec![],
            mirror_scan: None,
            terms: Vec::new(),
            show_all: false,
            scanning: None,
            loading: None,
            last_scan: None,
            detail_for: None,
            terminal_detail: None,
            cursor_seen: None,
            fixture: None,
        }
    }

    fn rescan(&mut self) {
        if self.scanning.is_none() {
            self.last_scan = Some(std::time::Instant::now());
            self.scanning = Some(app::spawn(scan));
        }
    }

    fn reload(&mut self) {
        if self.fixture.is_none() && self.mirror_scan.is_none() {
            let mut nodes = vec![String::new()];
            if let Some(scan) = &self.scan {
                nodes.extend(scan.data.iter().filter(|(n, _)| !n.is_empty()).map(|(n, _)| n.clone()));
            }
            let previous = self.mirrors.clone();
            self.mirror_scan = Some(app::spawn(move || mirrors::scan(nodes, previous)));
        }
        if self.loading.is_none() {
            self.loading = Some(app::spawn(crate::board::fleetdata::snapshot));
        }
    }

    fn render(&mut self) {
        let Some(scan) = &self.scan else { return };
        let (fleet, me) = match &self.fixture {
            Some((f, m)) => (f.clone(), m.clone()),
            None => match config::load_fleet() {
                Ok(f) => (f, config::load_node().name),
                Err(_) => return,
            },
        };
        let mut b = build(scan, &self.terms, &fleet, &me, self.show_all);
        mirrors::build(&mut b, &self.mirrors, &fleet);
        self.shell.tree.update(b);
        self.cursor_moved(true);
    }

    fn current(&self) -> Data {
        self.shell.tree.current().map(|r| r.data.clone()).unwrap_or_default()
    }

    /// 光标换行后更新详情区。
    fn cursor_moved(&mut self, force: bool) {
        let key = self.shell.tree.cursor.clone();
        if !force && key == self.cursor_seen {
            return;
        }
        self.cursor_seen = key;
        self.terminal_detail = None;
        self.detail_for = None;
        let data = self.current();
        if let Some(t) = &data.terminal {
            let address = py_str(&t["address"]);
            if !(force && self.shell.detail_text.starts_with(&address)) {
                self.shell.detail_text = address.clone();
            }
            let (t, locs) = (t.clone(), self.scan.as_ref().map(|s| s.locations.clone()).unwrap_or_default());
            let a = address.clone();
            self.detail_for = Some((address, app::spawn(move || terminal_detail(&a, &t, &locs))));
            return;
        }
        self.shell.detail_text = if data.detail.is_empty() { data.text.clone() } else { data.detail.clone() };
    }

    fn need_session(&self, cx: &mut Cx) -> Option<Sess> {
        let s = self.current().session;
        if s.is_none() {
            cx.warn("请先把光标移到一个 Herdr 会话行");
        }
        s
    }

    fn open(&mut self, cx: &mut Cx) {
        let data = self.current();
        if let (Some(target), Some(scan)) = (data.mirror, &self.scan) {
            mirrors::open(target, scan, self.tx.clone(), cx);
        } else if let Some(t) = data.terminal {
            attach_after_exit(py_str(&t["address"]));
            cx.exit();
        } else if let Some(sess) = data.session {
            if let Ok(fleet) = config::load_fleet() {
                enter_menu(&sess, None, &fleet, self.tx.clone(), cx);
            }
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        let Some(sess) = self.need_session(cx) else { return };
        if sess.running {
            cx.notify(format!("{} 已在运行中", sess.key()));
            return;
        }
        cx.notify(format!("正在启动 {}…", sess.key()));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (ok, msg) = session_write::create_or_start(&sess.node, &sess.name).unwrap_or_else(|e| (false, e));
            tx.note(msg, level(ok), 8);
            tx.send(Msg::Rescan);
        });
    }

    fn is_current(sess: &Sess) -> bool {
        sess.node.is_empty() && current_session().as_deref() == Some(sess.name.as_str())
    }

    fn stop(&mut self, cx: &mut Cx) {
        let Some(sess) = self.need_session(cx) else { return };
        if !sess.running {
            cx.warn(format!("{} 当前未运行", sess.key()));
            return;
        }
        if Self::is_current(&sess) {
            cx.warn("不能停止看板所在的会话");
            return;
        }
        let steps = vec![format!("停止 {} 的 Herdr 服务（{}）", sess.key(), sess.summary()), "该会话的终端都在 hc 中继续运行，之后可以重新启动或打开".into()];
        let tx = self.tx.clone();
        cx.push(Confirm::simple(
            format!("停止会话 {}？", sess.key()),
            steps,
            Box::new(move |_, _| {
                std::thread::spawn(move || {
                    let (ok, msg) = session_write::stop(&sess.node, &sess.name).unwrap_or_else(|e| (false, e));
                    tx.note(msg, level(ok), 8);
                    tx.send(Msg::Rescan);
                });
            }),
        ));
    }

    fn restart(&mut self, cx: &mut Cx) {
        let Some(sess) = self.need_session(cx) else { return };
        if Self::is_current(&sess) {
            cx.warn("不能重启看板所在的会话");
            return;
        }
        let mut steps = Vec::new();
        if sess.running {
            steps.push(format!("停止 {} 的 Herdr 服务", sess.key()));
        }
        steps.push(format!("重新启动 {} 的 Herdr 服务（hc 终端不受影响）", sess.key()));
        let tx = self.tx.clone();
        cx.push(Confirm::simple(
            format!("重启会话 {}？", sess.key()),
            steps,
            Box::new(move |_, _| {
                std::thread::spawn(move || {
                    let (ok, msg) = session_write::restart(&sess.node, &sess.name, sess.running).unwrap_or_else(|e| (false, e));
                    tx.note(msg, level(ok), 8);
                    tx.send(Msg::Rescan);
                });
            }),
        ));
    }

    fn delete(&mut self, cx: &mut Cx) {
        let Some(sess) = self.need_session(cx) else { return };
        if sess.name == "default" {
            cx.warn(format!("不能删除默认会话 {}", sess.key()));
            return;
        }
        if Self::is_current(&sess) {
            cx.warn("不能删除看板所在的会话");
            return;
        }
        let s = sess.clone();
        let steps_for: super::choices::StepsFor = Box::new(move |opts| {
            let mut steps = Vec::new();
            if s.running {
                steps.push(format!("停止 {} 的 Herdr 服务（hc 终端不受影响）", s.key()));
            }
            steps.push(format!("删除会话 {} 的存档（工作区布局记录）", s.key()));
            if opts.get("cleanup").copied().unwrap_or(true) {
                steps.push("清理 fleet.toml 中该会话的挂载与显示别名引用".into());
            }
            steps
        });
        let tx = self.tx.clone();
        cx.push(Confirm::new(
            format!("删除会话 {}？", sess.key()),
            steps_for,
            vec![("cleanup", "同时清理 fleet.toml 中的挂载与别名引用", true)],
            Box::new(move |opts, _| {
                let cleanup = opts.get("cleanup").copied().unwrap_or(true);
                std::thread::spawn(move || {
                    let (ok, msg) = delete_session(&sess, cleanup);
                    tx.note(msg, level(ok), 10);
                    tx.send(Msg::Rescan);
                });
            }),
        ));
    }

    /// x：会话行停止或删除；终端行结束终端。
    fn kill(&mut self, cx: &mut Cx) {
        let data = self.current();
        if let Some(sess) = data.session {
            if sess.running && Self::is_current(&sess) {
                cx.warn("不能停止看板所在的会话");
                return;
            }
            if !sess.running && sess.name == "default" {
                cx.warn(format!("默认会话 {} 不可删除", sess.key()));
                return;
            }
            let steps = if sess.running {
                vec![format!("停止 {} 的 Herdr 服务（{}）", sess.key(), sess.summary()), "该会话的终端都在 hc 中继续运行，之后可以重新打开".into()]
            } else {
                vec![format!("删除已停止会话 {} 的存档（工作区布局记录）", sess.key())]
            };
            let tx = self.tx.clone();
            cx.push(Confirm::simple(
                format!("{}会话 {}？", if sess.running { "停止" } else { "删除" }, sess.key()),
                steps,
                Box::new(move |_, _| {
                    std::thread::spawn(move || {
                        let (_, msg) = if sess.running {
                            session_write::stop(&sess.node, &sess.name)
                        } else {
                            session_write::delete_session(&sess.node, &sess.name, false, false)
                        }
                        .unwrap_or_else(|e| (false, e));
                        tx.info(msg, 8);
                        tx.send(Msg::Rescan);
                    });
                }),
            ));
            return;
        }
        if let Some(t) = data.terminal {
            let address = py_str(&t["address"]);
            match crate::hc::call(&["kill", &address], std::time::Duration::from_secs(20)) {
                Ok(_) => cx.notify(format!("已结束 {address}")),
                Err(e) => cx.error(e),
            }
            self.reload();
        }
    }

    fn rename(&mut self, cx: &mut Cx) {
        let Some(sess) = self.need_session(cx) else { return };
        let Ok(fleet) = config::load_fleet() else { return };
        let me = config::load_node().name;
        let owner = if sess.node.is_empty() { me.clone() } else { sess.node.clone() };
        let canonical = if owner.is_empty() { sess.name.clone() } else { format!("{owner}/{}", sess.name) };
        let alias = fleet.session_alias(&sess.node, &sess.name, &me);
        let tx = self.tx.clone();
        cx.push(Rename::new(
            &canonical,
            &alias,
            Box::new(move |new_alias, _| {
                std::thread::spawn(move || {
                    match rename(&sess, &new_alias) {
                        Ok(msg) => tx.info(msg, 8),
                        Err(e) => tx.error(format!("重命名失败：{e}"), 10),
                    }
                    tx.send(Msg::Refresh);
                });
            }),
        ));
    }

    fn mount(&mut self, cx: &mut Cx) {
        let sess = self.current().session;
        let current = current_session();
        let Ok(fleet) = config::load_fleet() else { return };
        let remote = sess.as_ref().filter(|s| !s.node.is_empty());
        let Some(sess) = remote else {
            let target = sess.map(|s| s.name).or(current);
            match target {
                Some(win) => cx.push(super::picker::Picker::new(&win, fleet)),
                None => cx.warn("先选中一个会话，或按 N 新建会话"),
            }
            return;
        };
        if sess.name == "default" {
            cx.warn(format!("{} 可按回车手动打开", sess.key()));
            return;
        }
        let me = config::load_node().name;
        let windows = local_windows(&fleet, self.scan.as_ref().map(|s| s.data.as_slice()));
        let alias = fleet.session_alias(&sess.node, &sess.name, &me);
        let shown = format!("{}/{}", machine_display_name(&fleet, &sess.node), if alias.is_empty() { &sess.name } else { &alias });
        let key = sess.key();
        let tx = self.tx.clone();
        cx.push(MountTarget::new(
            &shown,
            &windows,
            current.as_deref(),
            &fleet,
            &me,
            Box::new(move |(window, is_new), cx| {
                let verb = if is_new { "正在新建本机窗口并挂载" } else { "正在保存挂载" };
                cx.notify(format!("{verb}：{key} → {window}…"));
                std::thread::spawn(move || match mount_to_window(&window, std::slice::from_ref(&key), is_new) {
                    Ok(msg) => {
                        tx.info(msg.clone(), 10);
                        tx.send(Msg::Rescan);
                        tx.send(Msg::Offer(window, msg));
                    }
                    Err(e) => tx.error(format!("保存挂载失败：{e}"), 10),
                });
            }),
        ));
    }

    fn new_session(&mut self, cx: &mut Cx) {
        let Ok(fleet) = config::load_fleet() else { return };
        let me = config::load_node().name;
        let topology = Topo::new(&fleet, &me);
        let default_node = self.current().session_host.unwrap_or_default();
        let mut env_nodes = vec![String::new()];
        for (n, _) in self.scan.as_ref().map(|s| s.data.as_slice()).unwrap_or(&[]) {
            if !n.is_empty() && !env_nodes.contains(n) && fleet.node(n).is_some() {
                env_nodes.push(n.clone());
            }
        }
        for n in &fleet.nodes {
            if n.name != me && !env_nodes.contains(&n.name) {
                env_nodes.push(n.name.clone());
            }
        }
        let environments: Vec<(String, String)> = env_nodes.iter().map(|n| (n.clone(), topology.title(if n.is_empty() { &me } else { n }, ""))).collect();
        let windows = local_windows(&fleet, self.scan.as_ref().map(|s| s.data.as_slice()));
        let current = current_session();
        let tx = self.tx.clone();
        let known = windows.clone();
        cx.push(CreateSession::new(
            environments,
            &default_node,
            windows,
            current.as_deref(),
            Box::new(move |(node, name, window), cx| {
                let key = if node.is_empty() { name.clone() } else { format!("{node}/{name}") };
                cx.notify(format!("正在创建并启动会话 {key}…"));
                std::thread::spawn(move || {
                    let (ok, msg) = session_write::create_or_start(&node, &name).unwrap_or_else(|e| (false, e));
                    if !ok {
                        tx.error(msg, 10);
                        return;
                    }
                    if !node.is_empty() && !window.is_empty() {
                        match mount_to_window(&window, std::slice::from_ref(&key), !known.contains(&window)) {
                            Ok(mount_msg) => {
                                let msg = format!("{msg}；{mount_msg}");
                                tx.info(msg.clone(), 10);
                                tx.send(Msg::Rescan);
                                tx.send(Msg::Offer(window, msg));
                            }
                            Err(e) => {
                                tx.error(format!("{msg}，但挂载失败：{e}"), 10);
                                tx.send(Msg::Rescan);
                            }
                        }
                        return;
                    }
                    tx.info(msg.clone(), 8);
                    tx.send(Msg::Rescan);
                    if node.is_empty() {
                        tx.send(Msg::Offer(name, msg));
                    }
                });
            }),
        ));
    }

    fn routes(&mut self, cx: &mut Cx) {
        if let Some(sess) = self.current().session {
            if let Ok(fleet) = config::load_fleet() {
                route_menu(&sess, &fleet, self.tx.clone(), cx);
            }
        }
    }

    fn new_agent_prompt(&mut self) {
        let host = self.current().session_host.filter(|h| !h.is_empty());
        let placeholder = format!("在 {} 上启动：<agent> [目录]，例如 codex ~/code/app", host.as_deref().unwrap_or("本机"));
        self.shell.ask = Some(treepage::Ask { input: ui::Input::default(), placeholder, machine: host });
    }

    fn submit_agent(&mut self, value: String, machine: Option<String>, cx: &mut Cx) {
        let parts = match crate::routes::shlex_split(&value) {
            Ok(p) => p,
            Err(e) => {
                cx.error(e);
                return;
            }
        };
        if parts.is_empty() {
            return;
        }
        match new_agent(machine.as_deref(), &parts[0], parts.get(1).map(String::as_str)) {
            Ok(address) => {
                attach_after_exit(address);
                cx.exit();
            }
            Err(e) => cx.error(e),
        }
    }

    fn copy_row(&self, cx: &mut Cx) {
        let data = self.current();
        let mut text = data.text.clone();
        if let (Some(t), Some((addr, detail))) = (&data.terminal, &self.terminal_detail) {
            if py_str(&t["address"]) == *addr {
                text = format!("{text}\n{detail}");
            }
        }
        if !text.is_empty() {
            cx.copy(text);
        }
    }

    fn drain(&mut self, cx: &mut Cx) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Note(t, l, s) => cx.note(t, l, s),
                Msg::Rescan => self.rescan(),
                Msg::Refresh => self.reload(),
                Msg::Log(line) => self.shell.log_line(line),
                Msg::Offer(window, summary) => offer_open_window(&window, &summary, self.tx.clone(), cx),
                Msg::Copy(text) => cx.copy(text),
                Msg::Custom(_) => {}
            }
        }
    }
}

impl Default for SessionsPage {
    fn default() -> Self {
        Self::new()
    }
}

impl Layer for SessionsPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.shell.draw(buf, area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if let Some(done) = self.shell.ask_key(k) {
            if let Some((value, machine)) = done {
                self.submit_agent(value, machine, cx);
            }
            return true;
        }
        if self.shell.tree.key(k) {
            self.cursor_moved(false);
            return true;
        }
        match k.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.open(cx),
            KeyCode::Left | KeyCode::Char('h') => {
                self.shell.tree.to_parent();
                self.cursor_moved(false);
            }
            KeyCode::Esc => cx.acts.push(app::Act::PrevTab),
            KeyCode::Char('N') => self.new_session(cx),
            KeyCode::Char('m') => self.mount(cx),
            KeyCode::Char('e') => self.rename(cx),
            KeyCode::Char('s') => self.start(cx),
            KeyCode::Char('S') => self.stop(cx),
            KeyCode::Char('R') => self.restart(cx),
            KeyCode::Char('d') => self.delete(cx),
            KeyCode::Char('x') => self.kill(cx),
            KeyCode::Char('v') => self.routes(cx),
            KeyCode::Char('n') => self.new_agent_prompt(),
            KeyCode::Char('.') => {
                self.show_all = !self.show_all;
                cx.notify(if self.show_all { "显示全部终端（含 hb 后台终端）" } else { "隐藏 hb 后台终端" });
                self.render();
                self.reload();
            }
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Char('Y') => cx.copy(self.shell.tree.copy_all()),
            KeyCode::Char('r') => self.reload(),
            KeyCode::Char('L') => self.shell.toggle_log(),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if self.shell.tree.click(x, y) {
            self.cursor_moved(false);
            if double {
                self.open(cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        self.shell.tree.wheel(down);
        self.cursor_moved(false);
    }

    fn tick(&mut self, cx: &mut Cx) {
        self.drain(cx);
        let mut changed = false;
        if let Some(rows) = self.mirror_scan.as_ref().and_then(Bg::poll) {
            self.mirrors = rows;
            self.mirror_scan = None;
            changed = true;
        }
        if let Some(r) = self.scanning.as_ref().and_then(Bg::poll) {
            self.scanning = None;
            match r {
                Ok(s) => {
                    self.scan = Some(s);
                    changed = true;
                }
                Err(e) => cx.error(e),
            }
        }
        if let Some(r) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match r {
                Ok(s) => {
                    self.terms = s.terminals;
                    changed = true;
                }
                Err(e) => cx.error(e),
            }
        }
        if changed {
            self.render();
        }
        if let Some((addr, bg)) = &self.detail_for {
            if let Some(text) = bg.poll() {
                if self.current().terminal.is_some_and(|t| py_str(&t["address"]) == *addr) {
                    self.shell.detail_text = text.clone();
                    self.terminal_detail = Some((addr.clone(), text));
                }
                self.detail_for = None;
            }
        }
        if self.last_scan.is_some_and(|t| t.elapsed() >= std::time::Duration::from_secs(30)) {
            self.rescan();
        }
    }

    fn typing(&self) -> bool {
        self.shell.ask.is_some()
    }
}

impl Page for SessionsPage {
    fn focus(&mut self, _cx: &mut Cx) {
        if self.fixture.is_some() {
            return;
        }
        if self.scan.is_none() {
            self.rescan();
        }
        self.reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        if self.fixture.is_none() {
            self.reload();
        }
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(SessionsPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::app::Host;
    use crate::board::select::screen_text;
    use ratatui::crossterm::event::{KeyEvent, MouseButton, MouseEventKind};

    const FLEET: &str = "[nodes.ctl]\nuser = \"a\"\n\n[nodes.mac-arm]\nuser = \"a\"\nhost = \"192.0.2.9\"\n\n[node_aliases]\nmac-arm = \"mac\"\n\n[session_aliases]\n\"ctl/alpha\" = \"主窗口\"\n";

    fn fixture() -> SessionsPage {
        let fleet = config::parse_fleet(config::parse_text(FLEET).unwrap(), false).unwrap();
        let snap = json!({"workspaces": [{"workspace_id": "w1", "label": "a"}], "tabs": [{"workspace_id": "w1", "tab_id": "t1", "label": "编辑"}],
            "panes": [{"workspace_id": "w1", "tab_id": "t1", "pane_id": "p1", "agent": "claude", "agent_status": "working"}]});
        let mut page = SessionsPage::new();
        page.fixture = Some((fleet, "ctl".into()));
        page.scan = Some(Scan {
            data: vec![
                (String::new(), vec![Sess { node: String::new(), name: "alpha".into(), running: true, workspaces: workspaces(&snap) },
                                     Sess { node: String::new(), name: "default".into(), running: false, workspaces: vec![] }]),
                ("mac-arm".into(), vec![Sess { node: "mac-arm".into(), name: "dev".into(), running: false, workspaces: vec![] }]),
            ],
            mounts: HashMap::new(),
            locations: HashMap::new(),
        });
        page.terms = vec![json!({"address": "mac-arm/t1", "title": "构建", "labels": {}, "agent": "claude", "status": "idle"})];
        page.last_scan = Some(std::time::Instant::now());
        page.render();
        page
    }

    #[test]
    fn host_keyboard_and_drag() {
        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-sessions").then(|| Box::new(fixture()) as Box<dyn Page>)
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-sessions");
        let mut cx = Cx::default();
        board.start("sessions", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 140, 34));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        let text = draw(&mut host);
        assert!(text.contains(KEYS), "{text}");
        for want in ["▼ ctl（本机）  1/1 运行中", "└── ▶ 主窗口 (alpha)  1 工作区  工作 1", "▼ mac  0/1 运行中", "└── dev               未运行",
                     "▼ 未显示在任何会话中的终端\u{3000}1 个", "    └── 构建  claude  idle  mac-arm/t1"] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        // 起初没有光标行；第二行是会话，空格展开到工作区与标签
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Down);
        assert!(draw(&mut host).contains("主窗口 (alpha)  1 工作区  工作 1 · 原名 ctl/alpha"));
        key(&mut host, KeyCode::Char(' '));
        let text = draw(&mut host);
        assert!(text.contains("    └── ▶ a  1 标签  工作 1"), "{text}");
        // . 显示未运行的 default
        key(&mut host, KeyCode::Char('.'));
        assert!(draw(&mut host).contains("1/2 运行中"));
        // S 停止：确认弹层，Esc 取消
        key(&mut host, KeyCode::Char('S'));
        let text = draw(&mut host);
        assert!(text.contains("停止会话 alpha？") && text.contains("Enter 执行  Esc 取消"), "{text}");
        key(&mut host, KeyCode::Esc);
        assert!(host.layers.is_empty());
        // Enter：打开方式菜单（本机会话没有选择线路）
        key(&mut host, KeyCode::Enter);
        let text = draw(&mut host);
        assert!(text.contains("打开会话 alpha：") && !text.contains("选择连接线路"), "{text}");
        key(&mut host, KeyCode::Esc);
        // 拖选只选中，不打开菜单
        let text = draw(&mut host);
        let y = text.lines().position(|l| l.contains("主窗口 (alpha)")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 4, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 12, y + 1);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 12, y + 1);
        assert!(host.layers.is_empty());
        assert!(host.sel.text(&host.screen).contains("主窗口"));
        // n：底部输入框，Esc 取消；Tab 期间不切页签
        host.sel.clear();
        key(&mut host, KeyCode::Char('n'));
        assert!(draw(&mut host).contains("在 本机 上启动：<agent> [目录]"));
        key(&mut host, KeyCode::Esc);
        assert!(!draw(&mut host).contains("在 本机 上启动"));
        key(&mut host, KeyCode::Char(']'));
        assert!(draw(&mut host).contains("桌面"));
    }
}
