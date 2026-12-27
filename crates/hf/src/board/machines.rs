//! 机器页签。
//!
//! 按容器归属组织的机器树：hc 机器（状态图标、别名标题、控制端/未接入/不可用/跳板/YOLO 关/hf 可升级标记、终端数）、
//! 其下的容器分支与终端（状态词、agent、位置、地址），没有 hc 入口的 SSH 主机、舰队已登记但未加入 hc 的节点，
//! 以及最后的外部设备分组。下方是详情区（机器行：版本、系统、用户、跳板摘要；终端行：hc get 的详情）和日志面板。
//!
//! 接入、提权、升级等操作经 pystream 执行（子进程 `hb fleet …` 等），逐行显示在日志面板并写入 ops.log；
//! 读取类数据（hc 快照、机器信息、Herdr 会话位置、外部设备）与 v 选线路后打开 SSH 也由本程序完成。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Value, json};

use super::app::{self, Act, Bg, Cx, Layer, Level, Page};
use super::fleetdata::{self, Inv};
use super::choices::Confirm;
use super::machine_settings::{self, AddMachine, Settings};
use super::pystream::{self, Msg, PyRun};
use super::routemenu::{RouteMenu, Subject};
use super::sessions::location_of;
use super::topo::{Topo, app_location, cut};
use super::tree::{self, Build, Cell, Seg, Tree, plain, seg};
use super::ui::{self, put};
use crate::config::{self, Fleet, Node, truthy};
use crate::pyos::py_str;

pub const KEYS: &str = "↑↓ 选择  Enter 机器设置  v 选线路  a 接入/更新  c 控制端  t 临时控制端  u 升级  A 添加机器  n 新建 agent  x 结束终端";
const LOC_W: usize = 52;

// ---- 显示工具 ----

pub fn state_word(state: &str) -> Option<(&'static str, Style)> {
    match state {
        "blocked" => Some(("待办", ui::fg(Color::Red))),
        "working" => Some(("工作", ui::fg(Color::Yellow))),
        "done" => Some(("完成", ui::fg(Color::Green))),
        "idle" => Some(("空闲", ui::dim())),
        _ => None,
    }
}

pub fn machine_icon(state: &str) -> &'static str {
    match state {
        "connected" => "🟢",
        "connecting" => "🟡",
        "needs_login" | "unreachable" => "🔴",
        "维护中" => "🔧",
        "未加入 hc" => "⚪",
        _ => "🔴",
    }
}

pub fn agent_short(agent: &str) -> String {
    match agent {
        "claude-code" => "claude".into(),
        "cursor-agent" => "cursor".into(),
        a => a.to_string(),
    }
}

const SHELLS: [&str; 7] = ["bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh"];

/// 按显示宽度补齐。
pub fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(ui::sw(text))))
}

fn is_container_raw(node: &Node) -> bool {
    node.raw.get("parent").is_some_and(truthy) || node.raw.get("container").is_some_and(truthy) || node.tags.iter().any(|t| t == "container")
}

fn short_label(table: &[(&str, &str)], key: &str) -> String {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()).unwrap_or_else(|| key.to_string())
}

const ENTRY_SHORT: [(&str, &str); 4] = [("auto", "自动"), ("direct", "直连"), ("clash", "Clash"), ("tailscale", "TS")];
const EGRESS_SHORT: [(&str, &str); 4] = [("system", "系统"), ("direct", "直连"), ("clash", "Clash"), ("tailscale", "TS")];

/// 机器列表行尾的简短跳板标记。
pub fn jump_badge(node: Option<&Node>) -> String {
    let Some(node) = node else { return String::new() };
    if is_container_raw(node) || node.raw.get("maintenance").is_some_and(truthy) {
        return String::new();
    }
    let Some(policy) = &node.jump else { return "跳板禁用".into() };
    if !policy.relay_user.is_empty() {
        return format!("跳板({})", policy.relay_user);
    }
    if policy.entry != "auto" || policy.egress != "system" || !policy.targets.is_empty() {
        return format!("跳板({}→{})", short_label(&ENTRY_SHORT, &policy.entry), short_label(&EGRESS_SHORT, &policy.egress));
    }
    "跳板".into()
}

/// 详情区与设置页的跳板策略摘要。
pub fn jump_summary(node: Option<&Node>) -> String {
    let Some(node) = node else { return String::new() };
    if is_container_raw(node) {
        return String::new();
    }
    if node.raw.get("maintenance").is_some_and(truthy) {
        return "跳板：暂停（维护中）".into();
    }
    let Some(policy) = &node.jump else { return "跳板：已禁用（fleet.toml 中的 jump 配置无效）".into() };
    let mut parts = vec![
        format!("首跳 {}", short_label(&crate::jumps::ENTRY_LABELS, &policy.entry)),
        format!("出站 {}", short_label(&crate::jumps::EGRESS_LABELS, &policy.egress)),
    ];
    if !policy.relay_user.is_empty() {
        parts.push(format!("转发账号 {}", policy.relay_user));
    }
    if !policy.targets.is_empty() {
        parts.push(format!("目标覆盖 {} 项", policy.targets.len()));
    }
    let custom = policy.entry != "auto" || policy.egress != "system" || !policy.targets.is_empty();
    let mode = if !policy.relay_user.is_empty() { "受限跳板" } else if custom { "自定义" } else { "默认" };
    format!("跳板：{mode}（{}）", parts.join(" · "))
}

// ---- 终端所在位置 ----

/// (控制端节点, 会话, 窗格) → 显示位置。
pub type Locations = HashMap<(String, String, String), String>;

fn snapshot_tabs(snap: &Value, session: &str, node: &str, me: &str, out: &mut Locations) {
    let arr = |k: &str| snap.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let (panes, tabs) = (arr("panes"), arr("tabs"));
    for w in arr("workspaces") {
        let wid = w.get("workspace_id").cloned().unwrap_or(Value::Null);
        let wlabel = w.get("label").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| py_str(&wid));
        for t in tabs.iter().filter(|t| t.get("workspace_id").cloned().unwrap_or(Value::Null) == wid) {
            let tid = t.get("tab_id").cloned().unwrap_or(Value::Null);
            let tlabel = t.get("label").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| py_str(&tid));
            for p in panes.iter().filter(|p| p.get("tab_id").cloned().unwrap_or(Value::Null) == tid) {
                let place = format!("{session} › {wlabel} › {tlabel}");
                let owner = if node.is_empty() { me } else { node };
                let shown = if node.is_empty() { place } else { format!("{node}:{place}") };
                out.insert((owner.to_string(), session.to_string(), p.get("pane_id").map(py_str).unwrap_or_default()), shown);
            }
        }
    }
}

/// 扫描本机与各节点的 Herdr 会话，得到窗格位置。
pub fn scan_locations(fleet: &Fleet, me: &str) -> Locations {
    let mut out = Locations::new();
    for s in crate::sessions::herdr_sessions().unwrap_or_default() {
        if !s.running {
            continue;
        }
        if let Ok(res) = crate::pane::herdr_call(&s.socket_path, "session.snapshot", json!({}), Duration::from_secs(3)) {
            let snap = res.get("snapshot").cloned().unwrap_or(res);
            snapshot_tabs(&snap, &s.name, "", me, &mut out);
        }
    }
    let targets = crate::sessions::herdr_nodes(fleet, me);
    let found: Vec<(String, Value)> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|n| {
                let machine = fleet.node(n).map(|n| n.hc().to_string()).unwrap_or_default();
                let node = n.clone();
                scope.spawn(move || {
                    let (code, text) = crate::roles::sh(fleet, &machine, &crate::sessions::remote_script(machine.is_empty()), 40);
                    let data = if code == 0 { crate::roles::splitlines(&text).last().and_then(|l| serde_json::from_str(l).ok()) } else { None };
                    (node, data.unwrap_or(Value::Null))
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (node, data) in found {
        for it in data.as_array().into_iter().flatten() {
            if let Some(snap) = it.get("snapshot").filter(|s| truthy(s)) {
                snapshot_tabs(snap, &it.get("name").map(py_str).unwrap_or_default(), &node, me, &mut out);
            }
        }
    }
    out
}

// ---- 外部设备 ----

#[derive(Clone)]
pub struct External {
    name: String,
    summary: String,
    detail: String,
}

/// 签名策略里的外部发起端、设备订阅与扩展给出的设备合成一份，按登记名排序。
/// 扩展的 `lines` 插在标题之后，`summary` 接在行尾；显示名先取签名策略里的，再取扩展的。
fn external_rows(fleet: &Fleet, extra: &[ExtDevice]) -> Vec<External> {
    let shown = |t: &str| fleet.host(t).map(|n| n.display_name().to_string()).unwrap_or_else(|| t.to_string());
    let mut externals: Vec<(String, Value, Vec<String>, i64)> = Vec::new();
    if let Ok(Some((policy, _))) = crate::ssh_access::desired() {
        let mut rows = policy.externals();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, row) in rows {
            let targets: Vec<String> = policy.receivers().iter().filter(|t| policy.decide(&name, t).allowed).map(|t| shown(t)).collect();
            let level = policy.level(&name);
            externals.push((name, row, targets, level));
        }
    }
    let devices: Vec<(String, Vec<String>)> = crate::clash_compose::mobile_devices(fleet).unwrap_or_default();
    let mut gateways: Vec<(String, String)> = fleet.hosts().filter(|h| h.raw.contains_key("tailnet_gateway")).map(|h| (h.name.clone(), h.display_name().to_string())).collect();
    gateways.sort();
    let gateways: Vec<String> = gateways.into_iter().map(|(_, d)| d).collect();
    let found: Vec<&ExtDevice> = extra.iter().filter(|e| !e.failed).collect();
    let mut names: Vec<String> = externals.iter().map(|e| e.0.clone()).chain(devices.iter().map(|d| d.0.clone())).chain(found.iter().map(|e| e.name.clone())).collect();
    names.sort();
    names.dedup();
    let strings = |v: &Value| v.as_array().into_iter().flatten().map(py_str).collect::<Vec<_>>();
    let mut out = Vec::new();
    for name in names {
        let ext = externals.iter().find(|e| e.0 == name);
        let dev = devices.iter().find(|d| d.0 == name);
        let mine = || found.iter().filter(|e| e.name == name);
        let alias = ext.map(|e| py_str(&e.1["alias"])).or_else(|| mine().map(|e| e.alias.clone()).find(|a| !a.is_empty())).unwrap_or_else(|| name.clone());
        let title = if alias != name { format!("{alias}（{name}）") } else { name.clone() };
        let mut lines = vec![title, "外部设备：不装 hb，不接收登录；授权与订阅由控制端管理".to_string()];
        let ssh = if let Some((_, row, targets, level)) = ext {
            let roles = strings(&row["roles"]).join("、");
            let roles = if roles.is_empty() { "无".to_string() } else { roles };
            let target_text = if targets.is_empty() { "无".to_string() } else { targets.join("、") };
            lines.push(format!("SSH 角色：{roles}"));
            lines.push(format!("可登录：{target_text}"));
            for key in row["keys"].as_array().into_iter().flatten() {
                lines.push(format!("公钥 {}", crate::ssh_access::fingerprint(key.as_str().unwrap_or(""))));
            }
            if *level != 0 {
                lines.push("已隔离：授权已撤销，恢复走 hb ssh recover".into());
            }
            format!("{roles} · 可登录 {} 台{}", targets.len(), if *level != 0 { " · 已隔离" } else { "" })
        } else {
            lines.push(format!("SSH：未登记，用 hb ssh external add {name} --role mobile --public-key <文件> 登记"));
            "未登记 SSH".into()
        };
        let sub = match dev {
            None => {
                lines.push("设备订阅：未登记".into());
                "无订阅"
            }
            Some((_, via)) if !via.is_empty() => {
                let local = if gateways.is_empty() { String::new() } else { format!("局域网网关 {}，", gateways.join("、")) };
                lines.push(format!("设备订阅：已登记，舰队内网经 {local}公网出口 {}；重新发布用 hb clash publish {name}", via.join("、")));
                "订阅 · 舰队内网"
            }
            Some(_) => {
                lines.push(format!("设备订阅：已登记，未开舰队内网（tailnet_via）；重新发布用 hb clash publish {name}"));
                "订阅"
            }
        };
        let mut summary = format!("📱 {alias}  {ssh}  {sub}");
        for e in mine() {
            lines.splice(1..1, e.lines.iter().cloned());
            if !e.summary.is_empty() {
                summary = format!("{summary}  {}", e.summary);
            }
        }
        out.push(External { name: name.clone(), summary, detail: lines.join("\n") });
    }
    // 读取失败的扩展单独占一行。
    out.extend(extra.iter().filter(|e| e.failed).map(|e| External { name: e.name.clone(), summary: e.summary.clone(), detail: format!("{}\n{}", e.name, e.lines.join("\n")) }));
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 扩展给出的外部设备信息。
struct ExtDevice {
    name: String,
    alias: String,
    summary: String,
    lines: Vec<String>,
    /// 不是设备，而是读取失败的说明。
    failed: bool,
}

/// 向扩展询问；在后台线程里调用。
fn ext_devices() -> Vec<ExtDevice> {
    let mut out = Vec::new();
    for (ext, answer) in crate::ext::ask_all("devices", |_| serde_json::json!({})) {
        match answer {
            Ok(v) => {
                for row in v["devices"].as_array().into_iter().flatten() {
                    let text = |k: &str| row[k].as_str().unwrap_or("").to_string();
                    if !text("name").is_empty() {
                        let lines = row["lines"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                        out.push(ExtDevice { name: text("name"), alias: text("alias"), summary: text("summary"), lines, failed: false });
                    }
                }
            }
            Err(e) => out.push(ExtDevice { name: format!("扩展 {ext}"), alias: String::new(), summary: "读取失败".into(), lines: vec![e], failed: true }),
        }
    }
    out
}

// ---- 行数据 ----

#[derive(Clone, Debug, Default)]
pub struct Data {
    /// Some 表示机器行或其终端（本机为空串）；None 表示没有 hc 入口的行。
    pub machine: Option<String>,
    pub node: Option<String>,
    pub ssh_host: Option<String>,
    pub terminal: Option<Value>,
    pub state: String,
    pub detail: String,
    pub text: String,
}

/// 渲染所需的输入。
pub struct Inputs<'a> {
    pub topo: &'a Topo,
    pub machines: &'a [Value],
    pub terminals: &'a [Value],
    pub inventories: &'a std::collections::BTreeMap<String, Inv>,
    pub locs: &'a Locations,
    pub show_all: bool,
}

fn styled_marks(marks: &[(String, Style)]) -> Vec<Seg> {
    let mut out = Vec::new();
    for (i, (text, style)) in marks.iter().enumerate() {
        if i > 0 {
            out.push(seg("  ", ui::bold()));
        }
        out.push(seg(text.clone(), style.add_modifier(Modifier::BOLD)));
    }
    out
}

/// 机器树。
pub fn build_rows(d: &Inputs, externals: &[External]) -> Build<Data> {
    let topo = d.topo;
    let fleet = &topo.fleet;
    let mut machines: Vec<(String, String)> = vec![(topo.local.clone(), String::new())];
    let mut states: HashMap<String, String> = HashMap::new();
    let setdefault = |list: &mut Vec<(String, String)>, k: String, v: String| {
        if !list.iter().any(|(n, _)| *n == k) {
            list.push((k, v));
        }
    };
    for m in d.machines {
        let name = m.get("name").map(py_str).unwrap_or_default();
        setdefault(&mut machines, topo.resolve(&name), name.clone());
        states.insert(name, m.get("state").map(py_str).unwrap_or_default());
    }
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for t in d.terminals {
        let address = t.get("address").map(py_str).unwrap_or_default();
        let machine = if address.contains('/') { address.split('/').next().unwrap_or("").to_string() } else { String::new() };
        let name = topo.resolve(&machine);
        setdefault(&mut machines, name.clone(), machine);
        match groups.iter_mut().find(|(n, _)| *n == name) {
            Some(g) => g.1.push(t.clone()),
            None => groups.push((name, vec![t.clone()])),
        }
    }
    for n in &fleet.nodes {
        if !machines.iter().any(|(k, _)| *k == n.name) {
            machines.push((n.name.clone(), n.hc().to_string()));
            states.insert(n.hc().to_string(), if n.raw.get("maintenance").is_some_and(truthy) { "维护中" } else { "未加入 hc" }.into());
        }
    }
    let local_hf = d.inventories.get("").map(|i| i.version("hf")).unwrap_or_default();
    let names: Vec<String> = machines.iter().map(|(k, _)| k.clone()).chain(fleet.ssh_hosts.iter().map(|h| h.name.clone())).collect();
    let ordered = topo.ordered(names.iter());
    let parents: HashSet<String> = ordered.iter().filter_map(|(_, p)| p.clone()).collect();
    let mut b: Build<Data> = Build::new();
    let mut visible_groups: Vec<(String, Vec<Value>, Data)> = Vec::new();
    for (name, parent) in &ordered {
        let key = format!("host\u{1}{name}");
        let parent_key = parent.as_ref().map(|p| format!("host\u{1}{p}"));
        let machine = machines.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        let cfg = fleet.node(name);
        let title = topo.title(name, &machine.clone().filter(|m| !m.is_empty()).unwrap_or_else(|| cfg.map(|c| c.hc().to_string()).unwrap_or_default()));
        let Some(machine) = machine else {
            // 没有 hc 入口的宿主机也可以承载容器分支。
            let host = fleet.ssh_hosts.iter().find(|h| h.name == *name);
            let mut title = title;
            let mut data = Data { text: title.clone(), ..Default::default() };
            if let Some(host) = host {
                let badge = jump_badge(Some(host));
                title += &format!("  SSH{}", if badge.is_empty() { String::new() } else { format!("  {badge}") });
                let summary = jump_summary(Some(host));
                let mut lines = vec![title.clone(), format!("ssh {}.hf", host.display_name())];
                if !summary.is_empty() {
                    lines.push(summary);
                }
                data = Data { ssh_host: Some(host.display_name().to_string()), node: Some(host.name.clone()), text: title.clone(), detail: lines.join("\n"), ..Default::default() };
            }
            b.put(key, parent_key.as_deref(), vec![vec![plain(title.clone())]], title, data, true, parents.contains(name), None);
            continue;
        };
        let yolo = truthy(&fleet.setting("yolo", cfg.map(|c| c.name.as_str()), None));
        let inv = d.inventories.get(&machine);
        let state = states.get(&machine).cloned().unwrap_or_else(|| "connected".into());
        let mut marks: Vec<(String, Style)> = Vec::new();
        match inv {
            Some(i) if i.ok && i.controller() => marks.push(("控制端".into(), Style::default())),
            Some(i) if i.ok && !i.has("hf") => marks.push(("未接入".into(), Style::default())),
            Some(i) if !i.ok => marks.push(("不可用".into(), Style::default())),
            _ => {}
        }
        let badge = jump_badge(cfg);
        if !badge.is_empty() {
            marks.push((badge, Style::default()));
        }
        if !yolo {
            marks.push(("YOLO 关".into(), ui::fg(Color::Red)));
        }
        if let Some(i) = inv.filter(|i| i.ok) {
            let v = i.version("hf");
            if !v.is_empty() && !local_hf.is_empty() && v != local_hf {
                marks.push(("hb 可升级".into(), ui::fg(Color::Yellow)));
            }
        }
        let terms = groups.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone()).unwrap_or_default();
        let keep = |t: &Value| t.get("labels").and_then(|l| l.get("hf.keep")).is_some_and(truthy);
        let hidden = terms.iter().filter(|t| !d.show_all && keep(t)).count();
        let visible: Vec<Value> = terms.into_iter().filter(|t| d.show_all || !keep(t)).collect();
        let count = format!("{} 个终端{}", visible.len(), if hidden > 0 { format!("（另有 {hidden} 个后台）") } else { String::new() });
        let icon = machine_icon(&state);
        let plain_marks = marks.iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>().join("  ");
        let head_text = format!("{icon} {title}  {plain_marks}  {count}");
        let mut label: Cell = vec![plain(format!("{icon} {title}  "))];
        if !marks.is_empty() {
            label.extend(styled_marks(&marks));
            label.push(plain("  "));
        }
        label.push(seg(count, ui::dim()));
        let data = Data {
            machine: Some(machine.clone()),
            node: cfg.map(|c| c.name.clone()),
            state,
            text: head_text.clone(),
            ..Default::default()
        };
        b.put(key, parent_key.as_deref(), vec![label], head_text, data.clone(), true, true, None);
        visible_groups.push((name.clone(), visible, data));
    }
    // 先列容器分支，再列该节点自己的终端。
    for (name, terms, branch) in visible_groups {
        let parent = format!("host\u{1}{name}");
        for t in terms {
            let raw_agent = t.get("agent").map(py_str).unwrap_or_default();
            let agent = agent_short(&raw_agent);
            let is_shell = agent.is_empty() || SHELLS.contains(&agent.as_str());
            let st = t.get("status").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let loc = cut(&location_of(&t, fleet, d.locs), LOC_W);
            let address = t.get("address").map(py_str).unwrap_or_default();
            let short = address.rsplit('/').next().unwrap_or("").to_string();
            let word = state_word(&st);
            let text = format!("{} {} {} {short}", pad(word.map(|w| w.0).unwrap_or(""), 4), pad(&agent, 7), pad(&loc, LOC_W));
            let body = format!("{} {} ", pad(&agent, 7), pad(&loc, LOC_W));
            let mut label: Cell = match word {
                Some((w, style)) => vec![seg(w, style)],
                None => vec![plain("    ")],
            };
            label.push(plain(" "));
            label.push(if is_shell { seg(body, ui::dim()) } else { plain(body) });
            label.push(seg(short, ui::dim()));
            let data = Data { terminal: Some(t.clone()), text: text.clone(), ..branch.clone() };
            b.put(format!("terminal\u{1}{address}"), Some(&parent), vec![label], text, data, false, false, None);
        }
    }
    if !externals.is_empty() {
        let head_text = format!("外部设备  {} 台  手机、平板，不装 hb", externals.len());
        let data = Data {
            text: head_text.clone(),
            detail: format!("{head_text}\nSSH 授权：hb ssh external list；设备订阅：hb clash publish <设备>"),
            ..Default::default()
        };
        let label = vec![seg("外部设备", ui::bold()), seg(format!("  {} 台  手机、平板，不装 hb", externals.len()), ui::dim())];
        let head = b.put("external", None, vec![label], head_text, data, true, true, None);
        for item in externals {
            let data = Data { text: item.summary.clone(), detail: item.detail.clone(), ..Default::default() };
            b.put(format!("external\u{1}{}", item.name), Some(&head), vec![vec![plain(item.summary.clone())]], item.summary.clone(), data, false, false, None);
        }
    }
    b
}

// ---- 打开终端 ----

// 退出看板后 attach：与会话页共用 sessions::attach_after_exit。

// ---- 页面 ----

/// 弹层回调交回页面的请求。
pub enum Cmd {
    RunOp { title: String, label: String, ops: Vec<Value> },
    Ssh { node: String, spec: String },
    OpenSettings { machine: String, inv: Inv, reinstall: bool },
}

pub type Queue = Rc<RefCell<Vec<Cmd>>>;

struct NewAgent {
    machine: Option<String>,
    input: ui::Input,
}

/// 打开临时控制端前依次询问原因与撤除条件。
struct TempAsk {
    node: String,
    reason: Option<String>,
    input: ui::Input,
}

pub struct MachinesPage {
    pub tree: Tree<Data>,
    machines: Vec<Value>,
    terminals: Vec<Value>,
    locs: Locations,
    show_all: bool,
    loading: Option<Bg<Result<fleetdata::Snapshot, String>>>,
    scanning: Option<Bg<Locations>>,
    last_scan: Option<Instant>,
    externals: Vec<External>,
    externals_at: Option<Instant>,
    ext_devices: Vec<ExtDevice>,
    ext_bg: Option<Bg<Vec<ExtDevice>>>,
    inv_gen: u64,
    loaded: bool,
    detail: ui::TextBox,
    terminal_detail: Option<(String, String)>,
    detail_bg: Option<(String, Bg<Option<Value>>)>,
    log_lines: Vec<String>,
    log_shown: bool,
    log: ui::TextBox,
    busy: bool,
    op: Option<(String, PyRun)>,
    queue: Queue,
    fetching: Option<(String, Bg<Inv>)>,
    ask: Option<NewAgent>,
    temp_ask: Option<TempAsk>,
    new_agent: Option<Bg<Result<String, String>>>,
    ssh: Option<Bg<Result<(String, String), String>>>,
    tree_area: Rect,
}

impl Default for MachinesPage {
    fn default() -> Self {
        Self::new()
    }
}

fn me() -> String {
    config::load_node().name
}

impl MachinesPage {
    pub fn new() -> MachinesPage {
        let mut tree = Tree::new();
        tree.start_unselected = true;
        MachinesPage {
            tree,
            machines: Vec::new(),
            terminals: Vec::new(),
            locs: Locations::new(),
            show_all: false,
            loading: None,
            scanning: None,
            last_scan: None,
            externals: Vec::new(),
            externals_at: None,
            ext_devices: Vec::new(),
            ext_bg: None,
            inv_gen: u64::MAX,
            loaded: false,
            detail: ui::TextBox::default(),
            terminal_detail: None,
            detail_bg: None,
            log_lines: Vec::new(),
            log_shown: false,
            log: ui::TextBox::default(),
            busy: false,
            op: None,
            queue: Rc::new(RefCell::new(Vec::new())),
            fetching: None,
            ask: None,
            temp_ask: None,
            new_agent: None,
            ssh: None,
            tree_area: Rect::default(),
        }
    }

    /// 重读 hc 机器与终端；Herdr 会话位置每 30 秒、机器信息每 60 秒在后台重读。
    pub fn reload(&mut self) {
        if self.loading.is_none() {
            self.loading = Some(app::spawn(fleetdata::snapshot));
        }
        if self.scanning.is_none() && self.last_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
            self.last_scan = Some(Instant::now());
            self.scanning = Some(app::spawn(|| match config::load_fleet() {
                Ok(fleet) => scan_locations(&fleet, &me()),
                Err(_) => Locations::new(),
            }));
        }
        fleetdata::refresh_inventories(false);
    }

    pub fn render(&mut self) {
        let Ok(fleet) = config::load_fleet() else { return };
        if self.externals_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            self.externals = external_rows(&fleet, &self.ext_devices);
            self.externals_at = Some(Instant::now());
            if self.ext_bg.is_none() {
                self.ext_bg = Some(app::spawn(ext_devices));
            }
        }
        let topo = Topo::new(&fleet, &me());
        let inventories = fleetdata::inventories();
        let inputs = Inputs { topo: &topo, machines: &self.machines, terminals: &self.terminals, inventories: &inventories, locs: &self.locs, show_all: self.show_all };
        let build = build_rows(&inputs, &self.externals);
        let before = self.tree.cursor.clone();
        self.tree.update(build);
        if self.tree.cursor != before || self.detail.text.is_empty() {
            self.update_detail();
        } else {
            self.update_detail_keep();
        }
    }

    fn current(&self) -> Option<&Data> {
        self.tree.current().map(|r| &r.data)
    }

    /// 刷新时内容可能变化，终端行沿用已取到的详情。
    fn update_detail_keep(&mut self) {
        let address = self.current().and_then(|d| d.terminal.as_ref()).map(|t| t.get("address").map(py_str).unwrap_or_default());
        if let (Some(a), Some((b, text))) = (address.as_ref(), self.terminal_detail.as_ref()) {
            if a == b {
                let text = text.clone();
                self.detail.set(text);
                return;
            }
        }
        if address.is_some() && self.detail_bg.is_some() {
            return;
        }
        self.update_detail();
    }

    fn update_detail(&mut self) {
        self.terminal_detail = None;
        self.detail_bg = None;
        let Some(data) = self.current().cloned() else {
            self.detail.set("");
            return;
        };
        if let Some(t) = &data.terminal {
            let address = t.get("address").map(py_str).unwrap_or_default();
            self.detail.set(address.clone());
            let a = address.clone();
            self.detail_bg = Some((address, app::spawn(move || crate::hc::get(&a))));
            return;
        }
        let mut text = if data.detail.is_empty() { data.text.clone() } else { data.detail.clone() };
        if let Some(machine) = &data.machine {
            if let Some(inv) = fleetdata::inventory_of(machine) {
                let vers = if inv.ok {
                    ["herdr", "hc", "hf"].iter().map(|x| format!("{} {}", if *x == "hf" { "hb" } else { *x }, Some(inv.version(x)).filter(|v| !v.is_empty()).unwrap_or_else(|| "—".into()))).collect::<Vec<_>>().join("  ")
                } else {
                    inv.error.clone()
                };
                let info = if inv.ok { format!("{} {}  用户 {}", inv.get("os"), inv.get("arch"), inv.get("user")) } else { String::new() };
                let fleet = config::load_fleet().ok();
                let cfg = fleet.as_ref().and_then(|f| f.host_by_name(data.node.as_deref().unwrap_or("")).cloned());
                let jump_line = jump_summary(cfg.as_ref());
                let mut parts = vec![text, vers];
                if !info.is_empty() {
                    parts.push(info);
                }
                if !jump_line.is_empty() {
                    parts.push(jump_line);
                }
                text = parts.join("\n");
            }
        }
        self.detail.set(text);
    }

    fn terminal_text(&self, address: &str, info: &Value) -> String {
        let Ok(fleet) = config::load_fleet() else { return address.to_string() };
        let labels = info.get("labels").and_then(Value::as_object).cloned().unwrap_or_default();
        let fg = info.get("foreground").cloned().unwrap_or(Value::Null);
        let cwd = fg.get("cwd").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| info.get("cwd").map(py_str).unwrap_or_default());
        let argv: Vec<String> = fg.get("argv").and_then(Value::as_array).into_iter().flatten().map(py_str).collect();
        let label = |k: &str| labels.get(k).map(py_str).unwrap_or_else(|| "-".into());
        let place = labels.get("where").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let panes: Vec<String> = labels.iter().filter(|(k, _)| k.starts_with("hf.pane")).map(|(k, v)| format!("{k}={}", py_str(v))).collect();
        [
            format!("{address}  {}", location_of(info, &fleet, &self.locs)),
            format!("{}\u{3000}目录 {cwd}", info.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default()),
            format!("前台：{}", argv.join(" ")),
            format!("会话：{} {}", label("hf.agent"), label("hf.session")),
            format!("位置：{} {}", app_location(&fleet, &place), panes.join(" ")),
        ]
        .join("\n")
    }

    pub fn log_line(&mut self, line: &str) {
        self.log_shown = true;
        self.log_lines.push(line.to_string());
        self.log.set(self.log_lines.join("\n"));
        self.log.top = usize::MAX; // 绘制时滚到底
    }

    /// 当前光标所在的机器（'' 为本机）；不是机器行时为 None。
    fn machine(&self) -> Option<String> {
        self.current().and_then(|d| d.machine.clone())
    }

    /// 机器信息还没取到或不可用时提示。
    fn inv(&self, machine: &str, cx: &mut Cx) -> Option<Inv> {
        match fleetdata::inventory_of(machine) {
            Some(inv) if inv.ok => Some(inv),
            _ => {
                cx.warn(format!("{} 的信息还没取到或不可用（按 i 刷新）", if machine.is_empty() { "本机" } else { machine }));
                None
            }
        }
    }

    fn run_op(&mut self, title: &str, label: &str, ops: Vec<Value>, cx: &mut Cx) {
        if self.busy {
            cx.warn("已有操作在进行中");
            return;
        }
        self.busy = true;
        self.log_line(&format!("—— {title} ——"));
        let args = json!({"ops": ops, "prefix": "", "final": false});
        self.op = Some((title.to_string(), { let _ = label; pystream::start(&args) }));
    }

    fn ask(&self, title: String, steps: Box<dyn Fn(&std::collections::BTreeMap<String, bool>) -> Vec<String>>, options: Vec<(&str, &str, bool)>, then: Box<dyn FnOnce(std::collections::BTreeMap<String, bool>) -> Cmd>, cx: &mut Cx) {
        let queue = self.queue.clone();
        cx.push(Confirm::new(title, steps, options, Box::new(move |values, _cx| queue.borrow_mut().push(then(values)))));
    }

    fn provision(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        let Some(inv) = self.inv(&machine, cx) else { return };
        let name = if machine.is_empty() { "本机".to_string() } else { machine.clone() };
        let plan_inv = inv.clone();
        let m = machine.clone();
        self.ask(
            format!("接入 / 更新 {name}"),
            Box::new(move |o| machine_settings::plan(&plan_inv, o.get("herdr") == Some(&true), o.get("promote") == Some(&true))),
            vec![("herdr", "同时安装 Herdr TUI", !inv.has("herdr")), ("promote", "提权为控制端", inv.controller())],
            Box::new(move |o| Cmd::RunOp {
                title: format!("接入 {name}"),
                label: "provision".into(),
                ops: vec![json!({"kind": "provision", "machine": m, "herdr": o.get("herdr") == Some(&true), "promote": o.get("promote") == Some(&true)})],
            }),
            cx,
        );
    }

    fn control(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        let Some(inv) = self.inv(&machine, cx) else { return };
        let name = if machine.is_empty() { "本机".to_string() } else { machine.clone() };
        if !inv.has("hf") {
            cx.warn(format!("{name} 还没装 hb，先按 a 接入"));
            return;
        }
        let m = machine.clone();
        if inv.controller() {
            let steps = vec!["停止守护进程、还原 Herdr default_shell、注销插件".to_string()];
            self.ask(
                format!("取消 {name} 的控制端角色"),
                Box::new(move |_| steps.clone()),
                vec![],
                Box::new(move |_| Cmd::RunOp { title: format!("取消控制端 {name}"), label: "demote".into(), ops: vec![json!({"kind": "demote", "machine": m})] }),
                cx,
            );
        } else {
            let mut steps: Vec<String> =
                ["设置 Herdr default_shell（新窗格进入 hc）", "安装守护进程（Linux systemd / macOS launchd）", "注册 Herdr 插件", "把其他节点加入 hc machine"].map(String::from).to_vec();
            if !inv.has("herdr") {
                steps.insert(0, "警告：未安装 Herdr，只会安装守护进程（可先按 h 安装）".into());
            }
            self.ask(
                format!("提权 {name} 为控制端"),
                Box::new(move |_| steps.clone()),
                vec![],
                Box::new(move |_| Cmd::RunOp { title: format!("提权 {name}"), label: "promote".into(), ops: vec![json!({"kind": "promote", "machine": m})] }),
                cx,
            );
        }
    }

    /// 临时控制端开关：已声明的关闭，没有声明的先问原因与撤除条件再打开。
    fn temp_switch(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        let fleet = match config::load_fleet() {
            Ok(f) => f,
            Err(e) => return cx.error(e.to_string()),
        };
        let node = if machine.is_empty() { fleet.node(&me()) } else { fleet.node_by_hc(&machine) };
        let Some(node) = node else {
            cx.warn(format!("{} 还没有接入舰队，先按 a 接入", if machine.is_empty() { "本机" } else { &machine }));
            return;
        };
        let roles = crate::roles::declared_roles(&node.raw);
        let name = node.name.clone();
        if roles.iter().any(|r| r == "controller") {
            cx.warn(format!("{name} 是长期控制端，不能用这个开关"));
        } else if roles.iter().any(|r| r == crate::temp_control::ROLE) {
            let steps = ["移除临时控制端角色", "收回它的 SSH 授权、控制端公钥和 Deploy Key", "在设备上取消控制端（设备离线时要等它上线后再关一次）", "回读确认已生效"].map(String::from).to_vec();
            self.ask(
                format!("关闭临时控制端 {name}"),
                Box::new(move |_| steps.clone()),
                vec![],
                Box::new(move |_| Cmd::RunOp { title: format!("关闭临时控制端 {name}"), label: "temp".into(), ops: vec![json!({"kind": "temp", "node": name, "want": false})] }),
                cx,
            );
        } else {
            self.temp_ask = Some(TempAsk { node: name, reason: None, input: ui::Input::default() });
        }
    }

    /// 两个问题都答完后列出步骤，确认才打开。
    fn submit_temp(&mut self, cx: &mut Cx) {
        let Some(mut ask) = self.temp_ask.take() else { return };
        let answer = ask.input.value.trim().to_string();
        if answer.is_empty() {
            cx.warn("不能留空；按 Esc 取消");
            self.temp_ask = Some(ask);
            return;
        }
        let Some(reason) = ask.reason.take() else {
            self.temp_ask = Some(TempAsk { node: ask.node, reason: Some(answer), input: ui::Input::default() });
            return;
        };
        let (name, until) = (ask.node, answer);
        let steps = vec![
            "警告：打开后它能免密登录全舰队，经它工作时工作区隔离不生效".to_string(),
            format!("原因：{reason}"),
            format!("撤除条件：{until}"),
            "写入临时控制端角色并更新 SSH 授权".to_string(),
            "在设备上提权：守护进程、Herdr 集成、hc 网格".to_string(),
        ];
        self.ask(
            format!("打开临时控制端 {name}"),
            Box::new(move |_| steps.clone()),
            vec![],
            Box::new(move |_| Cmd::RunOp {
                title: format!("打开临时控制端 {name}"),
                label: "temp".into(),
                ops: vec![json!({"kind": "temp", "node": name, "want": true, "reason": reason, "until": until})],
            }),
            cx,
        );
    }

    fn install_herdr(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        let Some(inv) = self.inv(&machine, cx) else { return };
        if inv.has("herdr") {
            cx.notify(format!("已安装 {}", inv.get("herdr")));
            return;
        }
        let m = machine.clone();
        let steps = vec!["curl -fsSL https://herdr.dev/install.sh | sh".to_string()];
        self.ask(
            format!("在 {} 安装 Herdr TUI", if machine.is_empty() { "本机" } else { &machine }),
            Box::new(move |_| steps.clone()),
            vec![],
            Box::new(move |_| Cmd::RunOp { title: "安装 Herdr".into(), label: "install-herdr".into(), ops: vec![json!({"kind": "herdr", "machine": m})] }),
            cx,
        );
    }

    fn upgrade(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        let Some(inv) = self.inv(&machine, cx) else { return };
        let steps: Vec<String> = [("hc update", inv.has("hc")), ("herdr update", inv.has("herdr")), ("重新安装 hb 并应用配置", !machine.is_empty() && inv.has("hf"))]
            .iter()
            .filter(|(_, ok)| *ok)
            .map(|(s, _)| s.to_string())
            .collect();
        let m = machine.clone();
        let inv_json = machine_settings::inv_json(&inv);
        self.ask(
            format!("升级 {}", if machine.is_empty() { "本机" } else { &machine }),
            Box::new(move |_| steps.clone()),
            vec![],
            Box::new(move |_| Cmd::RunOp { title: "升级".into(), label: "upgrade".into(), ops: vec![json!({"kind": "upgrade", "machine": m, "inv": inv_json})] }),
            cx,
        );
    }

    fn settings(&mut self, cx: &mut Cx) {
        let Some(machine) = self.machine() else { return };
        match fleetdata::inventory_of(&machine) {
            Some(inv) => cx.push(Settings::new(&machine, inv, false)),
            None => {
                cx.notify("正在读取机器信息，请稍候…");
                let m = machine.clone();
                self.fetching = Some((machine, app::spawn(move || fleetdata::read_inventory(&m))));
            }
        }
    }

    fn kill(&mut self, cx: &mut Cx) {
        let Some(t) = self.current().and_then(|d| d.terminal.clone()) else { return };
        let address = t.get("address").map(py_str).unwrap_or_default();
        match crate::hc::call(&["kill", &address], Duration::from_secs(30)) {
            Ok(_) => cx.notify(format!("已结束 {address}")),
            Err(e) => cx.error(e),
        }
        self.reload();
    }

    /// v：为机器行选择本次连接线路，确认后在新终端打开 SSH。
    fn routes(&mut self, cx: &mut Cx) {
        let Some(data) = self.current().cloned() else { return };
        let Ok(fleet) = config::load_fleet() else { return };
        let name = data.node.clone().or_else(|| data.ssh_host.clone()).unwrap_or_default();
        let mut node = if name.is_empty() { None } else { fleet.host_by_name(&name).cloned() };
        if node.is_none() {
            if let Some(m) = data.machine.as_ref().filter(|m| !m.is_empty()) {
                node = fleet.node_by_hc(m).cloned();
            }
        }
        let Some(target) = node else {
            if data.machine.is_some() || data.ssh_host.is_some() {
                cx.warn("这台机器没有登记可用的连接线路");
            }
            return;
        };
        let queue = self.queue.clone();
        let target_name = target.name.clone();
        let heading = format!("机器 {}", target.display_name());
        let on_pick: super::routemenu::OnPick = Box::new(move |spec: String, _cx: &mut Cx| {
            queue.borrow_mut().push(Cmd::Ssh { node: target_name, spec });
        });
        match RouteMenu::new(&fleet, Subject::Target(target), &heading, "", "", "", on_pick) {
            Ok(menu) => cx.push(menu),
            Err(e) => cx.error(e),
        }
    }

    fn new_agent_prompt(&mut self, cx: &mut Cx) {
        let Some(data) = self.current().cloned() else {
            self.ask = Some(NewAgent { machine: None, input: ui::Input::default() });
            return;
        };
        if let Some(host) = &data.ssh_host {
            cx.notify(format!("通过 ssh {host}.hf 连接"));
            return;
        }
        let machine = data.machine.filter(|m| !m.is_empty());
        self.ask = Some(NewAgent { machine, input: ui::Input::default() });
    }

    fn submit_agent(&mut self, cx: &mut Cx) {
        let Some(ask) = self.ask.take() else { return };
        let parts = match crate::routes::shlex_split(&ask.input.value) {
            Ok(p) => p,
            Err(e) => {
                cx.error(e);
                return;
            }
        };
        if parts.is_empty() {
            return;
        }
        // 与会话页共用同一个新建 agent 的实现。
        let (machine, agent, cwd) = (ask.machine.clone(), parts[0].clone(), parts.get(1).cloned());
        self.new_agent = Some(app::spawn(move || super::sessions::new_agent(machine.as_deref(), &agent, cwd.as_deref())));
        let _ = cx;
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(data) = self.current() else { return };
        let mut text = data.text.clone();
        let address = data.terminal.as_ref().map(|t| t.get("address").map(py_str).unwrap_or_default());
        if let (Some(a), Some((b, detail))) = (address, &self.terminal_detail) {
            if a == *b {
                text = format!("{text}\n{detail}");
            }
        }
        if !text.is_empty() {
            cx.copy(text);
        }
    }

    fn enter(&mut self, cx: &mut Cx) {
        let Some(data) = self.current().cloned() else { return };
        if let Some(t) = &data.terminal {
            super::sessions::attach_after_exit(t.get("address").map(py_str).unwrap_or_default());
            cx.exit();
        } else if data.machine.is_some() {
            self.settings(cx);
        }
    }

    fn handle(&mut self, cmd: Cmd, cx: &mut Cx) {
        match cmd {
            Cmd::RunOp { title, label, ops } => self.run_op(&title, &label, ops, cx),
            Cmd::OpenSettings { machine, inv, reinstall } => cx.push(Settings::new(&machine, inv, reinstall)),
            Cmd::Ssh { node, spec } => {
                self.ssh = Some(app::spawn(move || {
                    let fleet = crate::config::load_fleet()?;
                    let target = fleet.host(&node).cloned().ok_or_else(|| format!("'{node}'"))?;
                    let selection = crate::sshconfig::Selection::parse(&spec)?;
                    let argv = crate::route_probe::ssh_argv_interactive(&fleet, &target, &selection)?;
                    let message = super::treepage::open_argv_in_terminal(&argv, &format!("{} 的 SSH", target.display_name()));
                    Ok((message, crate::devcall::shlex_join(&argv)))
                }));
            }
        }
    }

    fn poll_op(&mut self, cx: &mut Cx) {
        let Some((title, run)) = self.op.take() else { return };
        let mut finished: Option<bool> = None;
        for msg in run.drain() {
            match msg {
                Msg::Log(line) => self.log_line(&line),
                Msg::Ask { title, steps } => {
                    let yes = run.answerer();
                    let no = run.answerer();
                    cx.push(
                        Confirm::simple(title, steps, Box::new(move |_, _| pystream::answer_with(&yes, true)))
                            .on_cancel(Box::new(move |_| pystream::answer_with(&no, false))),
                    );
                }
                Msg::Done(ok) => finished = Some(ok),
                Msg::Fail(e) => {
                    self.log_line(&format!("✘ {e}"));
                    finished = Some(false);
                }
            }
        }
        match finished {
            None => self.op = Some((title, run)),
            Some(ok) => {
                self.busy = false;
                if ok {
                    cx.notify(format!("{title}：完成"));
                } else {
                    cx.note(format!("{title}：失败，见日志"), Level::Error, 10);
                }
                fleetdata::refresh_inventories(true);
            }
        }
    }
}

impl Layer for MachinesPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        if area.height < 3 {
            return;
        }
        put(buf, area.x + 1, area.y, KEYS, ui::dim(), area.width.saturating_sub(1) as usize);
        let mut bottom = area.bottom();
        if let Some(ask) = &self.ask {
            let h = 3.min(bottom.saturating_sub(area.y + 1));
            bottom -= h;
            let machine = ask.machine.clone().unwrap_or_else(|| "本机".into());
            ask.input.draw(buf, Rect { x: area.x, y: bottom, width: area.width, height: h }, &format!("在 {machine} 上启动：<agent> [目录]，例如 codex ~/code/app"));
        }
        if let Some(ask) = &self.temp_ask {
            let h = 3.min(bottom.saturating_sub(area.y + 1));
            bottom -= h;
            let title = if ask.reason.is_none() { "打开的原因" } else { "撤除条件：什么时候关闭" };
            ask.input.draw(buf, Rect { x: area.x, y: bottom, width: area.width, height: h }, &format!("把 {} 打开为临时控制端 · {title}", ask.node));
        }
        if self.log_shown {
            let h = 10.min(bottom.saturating_sub(area.y + 3));
            if h >= 2 {
                bottom -= h;
                ui::rule(buf, area.x, bottom, area.width);
                let r = Rect { x: area.x + 1, y: bottom + 1, width: area.width.saturating_sub(2), height: h - 1 };
                if self.log.top == usize::MAX {
                    self.log.top = usize::MAX / 2;
                }
                self.log.draw(buf, r, Style::default());
            }
        }
        if !self.detail.text.trim().is_empty() {
            let h = 5.min(bottom.saturating_sub(area.y + 3));
            if h >= 2 {
                bottom -= h;
                ui::rule(buf, area.x, bottom, area.width);
                self.detail.draw(buf, Rect { x: area.x + 1, y: bottom + 1, width: area.width.saturating_sub(2), height: h - 1 }, Style::default());
            }
        }
        self.tree_area = Rect { x: area.x, y: area.y + 1, width: area.width, height: bottom.saturating_sub(area.y + 1) };
        if !self.loaded && self.tree.rows.is_empty() {
            return;
        }
        self.tree.draw(buf, self.tree_area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if let Some(ask) = self.ask.as_mut() {
            match k.code {
                KeyCode::Enter => self.submit_agent(cx),
                KeyCode::Esc => self.ask = None,
                _ => {
                    ask.input.key(k);
                }
            }
            return true;
        }
        if let Some(ask) = self.temp_ask.as_mut() {
            match k.code {
                KeyCode::Enter => self.submit_temp(cx),
                KeyCode::Esc => self.temp_ask = None,
                _ => {
                    ask.input.key(k);
                }
            }
            return true;
        }
        let before = self.tree.cursor.clone();
        let handled = match k.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                self.enter(cx);
                true
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.tree.to_parent();
                true
            }
            KeyCode::Esc => {
                cx.acts.push(Act::PrevTab);
                true
            }
            KeyCode::Char('v') => {
                self.routes(cx);
                true
            }
            KeyCode::Char('a') => {
                self.provision(cx);
                true
            }
            KeyCode::Char('c') => {
                self.control(cx);
                true
            }
            KeyCode::Char('t') => {
                self.temp_switch(cx);
                true
            }
            KeyCode::Char('H') => {
                self.install_herdr(cx);
                true
            }
            KeyCode::Char('u') => {
                self.upgrade(cx);
                true
            }
            KeyCode::Char('i') => {
                fleetdata::refresh_inventories(true);
                true
            }
            KeyCode::Char('L') => {
                self.log_shown = !self.log_shown;
                true
            }
            KeyCode::Char('A') => {
                let queue = self.queue.clone();
                cx.push(AddMachine::new(Box::new(move |name: String, cx: &mut Cx| {
                    cx.notify(format!("已登记 {name}，在设置页勾选“接入”并应用"));
                    let inv = Inv::pending(&name, "尚未接入");
                    queue.borrow_mut().push(Cmd::OpenSettings { machine: name, inv, reinstall: true });
                })));
                true
            }
            KeyCode::Char('n') => {
                self.new_agent_prompt(cx);
                true
            }
            KeyCode::Char('x') => {
                self.kill(cx);
                true
            }
            KeyCode::Char('.') => {
                self.show_all = !self.show_all;
                cx.notify(if self.show_all { "显示全部终端（含 hb 后台终端）" } else { "隐藏 hb 后台终端" });
                self.render();
                self.reload();
                true
            }
            KeyCode::Char('y') => {
                self.copy_row(cx);
                true
            }
            KeyCode::Char('Y') => {
                cx.copy(self.tree.copy_all());
                true
            }
            KeyCode::Char('r') => {
                self.reload();
                true
            }
            _ => self.tree.key(k),
        };
        if self.tree.cursor != before {
            self.update_detail();
        }
        handled
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        let before = self.tree.cursor.clone();
        if self.tree.click(x, y) {
            if self.tree.cursor != before {
                self.update_detail();
            }
            if double {
                self.enter(cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        let before = self.tree.cursor.clone();
        self.tree.wheel(down);
        if self.tree.cursor != before {
            self.update_detail();
        }
    }

    fn tick(&mut self, cx: &mut Cx) {
        let mut changed = false;
        if let Some(result) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match result {
                Ok(snap) => {
                    self.machines = snap.machines;
                    self.terminals = snap.terminals;
                    self.loaded = true;
                    changed = true;
                }
                Err(e) => cx.error(e),
            }
        }
        if let Some(locs) = self.scanning.as_ref().and_then(Bg::poll) {
            self.scanning = None;
            self.locs = locs;
            changed = true;
        }
        if let Some(found) = self.ext_bg.as_ref().and_then(Bg::poll) {
            self.ext_bg = None;
            if !found.is_empty() || !self.ext_devices.is_empty() {
                self.ext_devices = found;
                if let Ok(fleet) = config::load_fleet() {
                    self.externals = external_rows(&fleet, &self.ext_devices);
                }
                changed = true;
            }
        }
        let generation = fleetdata::generation();
        if generation != self.inv_gen && self.loaded {
            self.inv_gen = generation;
            changed = true;
        }
        if changed && self.loaded {
            self.render();
        }
        if let Some((address, bg)) = &self.detail_bg {
            if let Some(info) = bg.poll() {
                let address = address.clone();
                self.detail_bg = None;
                let current = self.current().and_then(|d| d.terminal.as_ref()).map(|t| t.get("address").map(py_str).unwrap_or_default());
                if current.as_deref() == Some(address.as_str()) {
                    let info = info.unwrap_or_else(|| self.current().and_then(|d| d.terminal.clone()).unwrap_or(Value::Null));
                    let text = self.terminal_text(&address, &info);
                    self.terminal_detail = Some((address, text.clone()));
                    self.detail.set(text);
                }
            }
        }
        if let Some((machine, bg)) = &self.fetching {
            if let Some(inv) = bg.poll() {
                let machine = machine.clone();
                self.fetching = None;
                fleetdata::set_inventory(inv.clone());
                cx.push(Settings::new(&machine, inv, false));
            }
        }
        if let Some(result) = self.new_agent.as_ref().and_then(Bg::poll) {
            self.new_agent = None;
            match result {
                Ok(address) => {
                    super::sessions::attach_after_exit(address);
                    cx.exit();
                }
                Err(e) => cx.error(e),
            }
        }
        if let Some(result) = self.ssh.as_ref().and_then(Bg::poll) {
            self.ssh = None;
            match result {
                Ok((msg, command)) => {
                    cx.note(msg.clone(), Level::Info, 10);
                    if !msg.starts_with('已') {
                        cx.copy(command);
                    }
                }
                Err(e) => cx.error(e),
            }
        }
        self.poll_op(cx);
        let cmds: Vec<Cmd> = self.queue.borrow_mut().drain(..).collect();
        for cmd in cmds {
            self.handle(cmd, cx);
        }
    }

    fn typing(&self) -> bool {
        self.ask.is_some() || self.temp_ask.is_some()
    }
}

impl Page for MachinesPage {
    fn focus(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(MachinesPage::new())
}

#[allow(unused)]
fn _unused(_: &tree::Row<Data>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};

    const FLEET: &str = r#"
[defaults]
yolo = true
[nodes.ctl]
[nodes.mac]
yolo = false
[nodes.box]
parent = "ctl"
[ssh_hosts.vps]
host = "198.51.100.7"
"#;

    fn fleet() -> Fleet {
        let raw: toml::Value = toml::from_str(FLEET).unwrap();
        let Value::Object(table) = config::toml_to_json(raw) else { panic!() };
        config::parse_fleet(table, false).unwrap()
    }

    fn rows() -> Build<Data> {
        let topo = Topo::new(&fleet(), "ctl");
        let machines = vec![json!({"name": "mac", "state": "connected"}), json!({"name": "box", "state": "offline"})];
        let terminals = vec![
            json!({"address": "mac/t-1", "agent": "claude-code", "status": "working", "title": "", "cwd": "/w", "labels": {}}),
            json!({"address": "t-2", "agent": "bash", "status": "", "title": "壳", "labels": {}}),
            json!({"address": "mac/t-3", "agent": "codex", "status": "blocked", "title": "后台", "labels": {"hf.keep": "x"}}),
        ];
        let mut inventories = std::collections::BTreeMap::new();
        let data = json!({"hf": "hb 0.1.1", "node": "mac"}).as_object().unwrap().clone();
        inventories.insert("mac".to_string(), Inv { machine: "mac".into(), ok: true, error: String::new(), data });
        let local = json!({"hf": "hb 0.1.2", "controller": "true"}).as_object().unwrap().clone();
        inventories.insert(String::new(), Inv { machine: String::new(), ok: true, error: String::new(), data: local });
        let locs = Locations::new();
        let inputs = Inputs { topo: &topo, machines: &machines, terminals: &terminals, inventories: &inventories, locs: &locs, show_all: false };
        build_rows(&inputs, &[])
    }

    #[test]
    fn machine_rows() {
        let mut t = Tree::new();
        t.update(rows());
        let lines: Vec<String> = tree::lines(&t).iter().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
        assert_eq!(
            lines,
            vec![
                "▼ 🟢 ctl（本机） 控制端 跳板 1 个终端",
                "├── ▼ 🔴 box（容器） 0 个终端",
                "└── bash 壳 t-2",
                "▼ 🟢 mac 跳板 YOLO 关 hb 可升级 1 个终端（另有 1 个后台）",
                "└── 工作 claude /w t-1",
                "vps SSH 跳板",
            ]
        );
        assert_eq!(jump_summary(fleet().host("vps")), "跳板：默认（首跳 自动选路 · 出站 系统路由）");
        assert_eq!(cut("一二三四", 5), "一二…");
    }

    #[test]
    fn host_keyboard_and_drag() {
        let mut page = MachinesPage::new();
        page.loaded = true;
        page.tree.update(rows());
        let mut host = app::Host::new(Box::new(app::Blank));
        host.layers.push(Box::new(page));
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, 30));
        host.draw(&mut buf);
        let key = |code| KeyEvent { code, modifiers: KeyModifiers::NONE, kind: KeyEventKind::Press, state: KeyEventState::NONE };
        // 第一次 ↓ 选中第一行；空格折叠
        host.key(key(KeyCode::Down));
        host.key(key(KeyCode::Char(' ')));
        host.draw(&mut buf);
        let screen: String = (0..30).map(|y| (0..120).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect();
        let compact = screen.replace(' ', "");
        assert!(compact.contains("▶🟢ctl"), "{screen}");
        assert!(!compact.contains("壳"));
        // 拖选操作提示：不触发操作，弹层不变
        host.mouse(ratatui::crossterm::event::MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left), 1, 0);
        host.mouse(ratatui::crossterm::event::MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left), 10, 0);
        host.mouse(ratatui::crossterm::event::MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left), 10, 0);
        assert_eq!(host.layers.len(), 1);
        assert!(!host.exit);
    }
}
