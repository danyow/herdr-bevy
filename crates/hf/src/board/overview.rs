//! 总览页签与顶部舰队健康栏。
//!
//! - `Collector`：每 3 秒读 hc 机器与终端（fleetdata::snapshot），每 60 秒读较慢的本地状态（配置、线路缓存、巡检、
//!   残留、资源监视；上游余量与 VPS/上游流量），每 120 秒只读检查工作区入口目录，每 600 秒检查 hb 新版本，
//!   每 10 秒采样本机资源；任何一项更新后重新汇总待处理清单与健康栏。它挂在看板底层（`app::Header`），
//!   在每个页签都显示健康栏；总览页从同一份数据取清单。
//! - `OverviewPage`：按严重程度列出事项；Enter 跳到能处理的页签（工作区入口待同步时预览后确认同步），
//!   w 立刻检查并同步工作区入口，y 复制当前行，Esc 返回上一个页签。

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Map, Value, json};

use super::app::{self, Bg, Cx, Layer, Level, Page};
use super::fleetdata::{self, Inv, Snapshot};
use super::choices::Confirm;
use super::ui::{self, put};
use crate::config::{Fleet, truthy};
use crate::pyos::py_str;
use crate::rules_cmd::{BoardItem, BoardReport};

pub const KEYS: &str = "↑↓ 选择  Enter 去处理  w 检查并同步工作区入口  Esc 返回上一页";
const LATENCY_STALE_SECONDS: f64 = 24.0 * 3600.0;
const PENDING_LABELS: [(&str, &str); 3] = [("write", "创建"), ("stale", "更新"), ("move", "迁移")];

pub fn level_label(level: &str) -> &'static str {
    match level {
        "error" => "错误",
        "warn" => "警告",
        _ => "提示",
    }
}

fn level_rank(level: &str) -> usize {
    match level {
        "error" => 0,
        "warn" => 1,
        _ => 2,
    }
}

/// 一条待处理事项，tab 指向能继续处理它的页签；op 非空时 Enter 直接打开对应操作。
#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub level: String,
    pub title: String,
    pub detail: String,
    pub tab: String,
    pub action: String,
    pub op: String,
}

fn issue(level: &str, title: impl Into<String>, detail: impl Into<String>, tab: &str, action: impl Into<String>) -> Issue {
    Issue { level: level.into(), title: title.into(), detail: detail.into(), tab: tab.into(), action: action.into(), op: String::new() }
}

/// 按字符截取前 n 个。
fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// 提取版本号用于比较；无法识别时返回空。
pub fn version_key(text: &str) -> Vec<u64> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            // 尝试从这里匹配 \d+(\.\d+)+
            let mut j = i;
            let mut parts = Vec::new();
            loop {
                let start = j;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j == start {
                    break;
                }
                parts.push(chars[start..j].iter().collect::<String>());
                if j + 1 < chars.len() && chars[j] == '.' && chars[j + 1].is_ascii_digit() {
                    j += 1;
                    continue;
                }
                break;
            }
            if parts.len() >= 2 {
                return parts.iter().map(|p| p.parse().unwrap_or(u64::MAX)).collect();
            }
            // 正则从下一个位置重新尝试。
            i += 1;
            continue;
        }
        i += 1;
    }
    vec![]
}

fn shown(fleet: &Fleet, device: &str) -> String {
    fleet.node(device).map(|n| n.display_name().to_string()).unwrap_or_else(|| device.to_string())
}

fn is_container(fleet: &Fleet, node: &crate::config::Node) -> bool {
    node.raw.get("parent").is_some_and(truthy) || node.raw.get("container").is_some_and(truthy) || fleet.container_hosts.iter().any(|(n, _)| *n == node.name)
}

/// 本机 workspace-hc 角色用各来源的 via 给源节点另起的 hc 名字 → 源节点（按来源顺序）。
fn workspace_hc<'a>(fleet: &'a Fleet, local: &str) -> Vec<(String, &'a crate::config::Node)> {
    let Some(node) = fleet.node(local) else { return vec![] };
    let Some(workspace) = node.raw.get("workspace").and_then(Value::as_object) else { return vec![] };
    let mut out: Vec<(String, &crate::config::Node)> = Vec::new();
    for item in crate::roles::workspace_sources(workspace) {
        let via = item.get("via").and_then(Value::as_str).unwrap_or("");
        let source = item.get("source").map(py_str).unwrap_or_default();
        if let (false, Some(src)) = (via.is_empty(), fleet.node(&source)) {
            match out.iter_mut().find(|(v, _)| v == via) {
                Some(e) => e.1 = src,
                None => out.push((via.to_string(), src)),
            }
        }
    }
    out
}

fn where_of(fleet: &Fleet, address: &str, local: &str) -> String {
    let machine = if address.contains('/') { address.split('/').next().unwrap_or("") } else { "" };
    let node = if machine.is_empty() {
        fleet.node(local)
    } else {
        fleet.node_by_hc(machine).or_else(|| workspace_hc(fleet, local).into_iter().find(|(v, _)| v == machine).map(|(_, n)| n))
    };
    match node {
        Some(n) => n.display_name().to_string(),
        None if !machine.is_empty() => machine.to_string(),
        None if !local.is_empty() => local.to_string(),
        None => "本机".into(),
    }
}

fn temp_controller_issues(fleet: &Fleet) -> Vec<Issue> {
    let mut out = Vec::new();
    for node in &fleet.nodes {
        if !crate::roles::declared_roles(&node.raw).iter().any(|r| r == "temp-controller") {
            continue;
        }
        let entry = fleet.raw.get("role_params").and_then(Value::as_object).and_then(|p| p.get(&node.name)).and_then(Value::as_object);
        let cfg = entry.and_then(|e| e.get("temp-controller")).and_then(Value::as_object);
        let field = |k: &str| cfg.and_then(|c| c.get(k)).filter(|v| truthy(v)).map(py_str).unwrap_or_default().trim().to_string();
        let (reason, retire) = (field("reason"), field("retire_when"));
        let mut parts = vec!["能免密登录全舰队，经它工作时工作区隔离不生效".to_string()];
        if !reason.is_empty() {
            parts.push(format!("原因：{reason}"));
        }
        if !retire.is_empty() {
            parts.push(format!("撤掉条件：{retire}"));
        }
        out.push(issue(
            "warn",
            format!("待办：{} 仍是临时控制端", node.display_name()),
            parts.join("；"),
            "roles-matrix",
            format!("hb role retire {} temp-controller", node.name),
        ));
    }
    out
}

fn agent_issues(fleet: &Fleet, terminals: &[Value], local: &str) -> Vec<Issue> {
    let mut out = Vec::new();
    for row in terminals {
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "blocked" | "error") || row.get("state").and_then(Value::as_str) == Some("finished") {
            continue;
        }
        let address = row.get("address").map(py_str).unwrap_or_default();
        let place = where_of(fleet, &address, local);
        let agent = row.get("agent").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "程序".into());
        let cwd = row.get("cwd").map(py_str).unwrap_or_default();
        let detail = format!("{address} · {cwd}").trim_matches(|c| c == ' ' || c == '·').to_string();
        if status == "blocked" {
            out.push(issue("error", format!("{place} 的 {agent} 在等你处理"), detail, "sessions", "打开这个终端"));
        } else {
            out.push(issue("error", format!("{place} 的 {agent} 报错"), detail, "sessions", "查看终端输出"));
        }
    }
    out
}

fn machine_issues(fleet: &Fleet, machines: &[Value], inventories: &[(String, Inv)], local: &str) -> Vec<Issue> {
    let mut out = Vec::new();
    let mut states: Vec<(String, String)> = Vec::new();
    for row in machines {
        let name = row.get("name").map(py_str).unwrap_or_else(|| "None".into());
        let state = row.get("state").map(py_str).unwrap_or_default();
        match states.iter_mut().find(|(n, _)| *n == name) {
            Some(e) => e.1 = state,
            None => states.push((name, state)),
        }
    }
    let state_of = |name: &str| states.iter().find(|(n, _)| n == name).map(|(_, s)| s.clone());
    let mut by_node: Vec<(String, String)> = Vec::new();
    for (name, inv) in inventories {
        if !name.is_empty() && inv.ok && inv.has("node") {
            let node = inv.get("node");
            match by_node.iter_mut().find(|(n, _)| *n == node) {
                Some(e) => e.1 = name.clone(),
                None => by_node.push((node, name.clone())),
            }
        }
    }
    let workspace: Vec<(String, String)> =
        workspace_hc(fleet, local).into_iter().filter(|(via, _)| state_of(via).is_some()).map(|(via, target)| (target.name.clone(), via)).collect();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    for node in &fleet.nodes {
        if node.name == local {
            continue;
        }
        if node.raw.get("maintenance").is_some_and(truthy) {
            claimed.insert(node.hc().to_string());
            out.push(issue("info", format!("{} 维护中", node.display_name()), "已暂停对它的管理操作", "machines", "结束后取消维护"));
            continue;
        }
        let machine = if state_of(node.hc()).is_some() {
            Some(node.hc().to_string())
        } else {
            workspace.iter().rev().find(|(n, _)| *n == node.name).map(|(_, v)| v.clone())
        };
        if let Some(machine) = machine {
            let state = state_of(&machine).unwrap_or_default();
            claimed.insert(machine);
            if state != "connected" {
                out.push(issue("warn", format!("{} 未连接", node.display_name()), format!("hc 状态：{state}"), "machines", "检查设备和线路"));
            }
            continue;
        }
        let actual = by_node.iter().find(|(n, _)| *n == node.name).map(|(_, m)| m.clone());
        if let Some(actual) = actual.filter(|a| state_of(a).is_some()) {
            claimed.insert(actual.clone());
            out.push(issue(
                "warn",
                format!("{} 的 hc 名称不一致", node.display_name()),
                format!("hc 中叫 {actual}"),
                "machines",
                format!("设置 nodes.{}.hc_name = \"{actual}\"", node.name),
            ));
        } else if is_container(fleet, node) {
            out.push(issue("info", format!("容器 {} 未接入 hc", node.display_name()), "可能已停止或尚未接入", "machines", "需要时接入"));
        } else {
            out.push(issue("warn", format!("{} 未接入 hc", node.display_name()), "舰队已登记，本机 hc 没有它", "machines", "hb fleet sync"));
        }
    }
    for (name, _) in &states {
        if !claimed.contains(name) && fleet.node_by_hc(name).is_none() && !fleet.ssh_hosts.iter().any(|h| h.name == *name) {
            out.push(issue("info", format!("hc 机器 {name} 未登记到舰队"), "", "machines", "登记或移除"));
        }
    }
    for (name, inv) in inventories {
        if !name.is_empty() && state_of(name).as_deref() == Some("connected") && !inv.ok {
            out.push(issue("warn", format!("{name} 读取机器信息失败"), cut(&inv.error, 100), "machines", "检查该设备"));
        }
    }
    out
}

fn version_issues(inventories: &[(String, Inv)]) -> Vec<Issue> {
    let mut versions: Vec<(String, Vec<u64>)> = Vec::new();
    for (name, inv) in inventories {
        if inv.ok && inv.has("hf") {
            let key = version_key(&inv.get("hf"));
            if !key.is_empty() {
                let name = if name.is_empty() { "本机".to_string() } else { name.clone() };
                versions.push((name, key));
            }
        }
    }
    let Some(newest) = versions.iter().map(|(_, v)| v.clone()).max() else { return vec![] };
    let mut behind: Vec<String> = versions.iter().filter(|(_, v)| *v != newest).map(|(n, _)| n.clone()).collect();
    behind.sort();
    behind.dedup();
    if behind.is_empty() {
        return vec![];
    }
    let label = newest.iter().map(u64::to_string).collect::<Vec<_>>().join(".");
    vec![issue("warn", format!("{} 台设备的 hb 低于 {label}", behind.len()), behind.join("、"), "machines", "hb fleet upgrade")]
}

/// 本机版本与发布仓库上的最新版本。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Release {
    pub latest: String,
    pub error: String,
}

impl Release {
    pub fn newer(&self) -> bool {
        !self.latest.is_empty() && version_key(&self.latest) > version_key(crate::VERSION)
    }
    pub fn label(&self) -> String {
        if self.newer() { format!("hb {} · 有新版本 {}", crate::VERSION, self.latest) } else { format!("hb {}", crate::VERSION) }
    }
}

fn release_issues(release: Option<&Release>) -> Vec<Issue> {
    match release {
        Some(r) if r.newer() => vec![issue("info", format!("hb 有新版本 {}", r.latest), format!("本机 {}", crate::VERSION), "machines", "hb fleet upgrade")],
        _ => vec![],
    }
}

fn config_issues(fleet: &Fleet, config: Option<&Value>) -> Vec<Issue> {
    let mut out = Vec::new();
    let targets = fleet.raw.get("backup").filter(|b| truthy(b)).and_then(|b| b.get("targets")).is_some_and(truthy);
    if !targets {
        out.push(issue("warn", "没有配置异地备份", "[backup].targets 为空", "machines", "配置 rclone 目标"));
    }
    let Some(config) = config.filter(|c| truthy(c)) else { return out };
    if let Some(e) = config.get("last_error").filter(|v| truthy(v)) {
        out.push(issue("error", "配置拉取失败", cut(&py_str(e), 120), "machines", "hb config pull"));
    }
    if config.get("dirty").is_some_and(truthy) {
        out.push(issue("warn", "本机配置有未提交修改", "", "machines", "hb config publish"));
    }
    let empty = json!({});
    let notification = config.get("notification").filter(|v| truthy(v)).unwrap_or(&empty);
    let target = notification.get("target").filter(|v| truthy(v));
    if let Some(target) = target {
        let pending: Vec<&Value> =
            notification.get("nodes").and_then(Value::as_array).into_iter().flatten().filter(|row| row.get("head").unwrap_or(&Value::Null) != target).collect();
        if !pending.is_empty() {
            let names: Vec<String> = pending.iter().take(6).map(|r| r.get("display").filter(|v| truthy(v)).or_else(|| r.get("node")).map(py_str).unwrap_or_else(|| "None".into())).collect();
            out.push(issue("info", format!("{} 台设备还没拉取最新配置", pending.len()), names.join("、"), "machines", "在线后会自动重试"));
        }
    }
    out
}

/// 工作区入口检查的结果：None 表示本机不需要同步（没有这两个角色）。
fn pending_items(report: &BoardReport) -> Vec<&BoardItem> {
    report.items.iter().filter(|i| PENDING_LABELS.iter().any(|(s, _)| *s == i.state)).collect()
}

fn pending_label(state: &str) -> &'static str {
    PENDING_LABELS.iter().find(|(s, _)| *s == state).map(|(_, l)| *l).unwrap_or("")
}

fn rules_issues(report: Option<&BoardReport>) -> Vec<Issue> {
    let Some(report) = report else { return vec![] };
    if !report.error.is_empty() {
        return vec![issue("info", "工作区入口目录检查失败", cut(&report.error, 120), "machines", "检查来源设备的 hc 连接")];
    }
    let rows = pending_items(report);
    if rows.is_empty() {
        return vec![];
    }
    let counts: Vec<String> = PENDING_LABELS
        .iter()
        .filter_map(|(state, label)| {
            let n = rows.iter().filter(|i| i.state == *state).count();
            (n > 0).then(|| format!("{label} {n}"))
        })
        .collect();
    let mut sorted = rows.clone();
    sorted.sort_by_key(|i| PENDING_LABELS.iter().position(|(s, _)| *s == i.state).unwrap_or(9));
    let names: Vec<&str> = sorted.iter().take(4).map(|i| i.project.as_str()).collect();
    let more = if rows.len() > 4 { format!(" 等 {} 个", rows.len()) } else { String::new() };
    let mut item = issue("warn", format!("工作区入口待同步：{}", counts.join("，")), format!("{}{more}", names.join("、")), "roles", "Enter 预览并同步");
    item.op = "rules-sync".into();
    vec![item]
}

fn latency_issues(age: Option<f64>) -> Vec<Issue> {
    match age {
        None => vec![issue("info", "还没有线路测量数据", "", "latency", "按 S 扫描")],
        Some(age) if age > LATENCY_STALE_SECONDS => {
            vec![issue("info", format!("线路数据已有 {} 天未更新", (age / 86400.0).floor() as i64), "", "latency", "按 S 重新扫描")]
        }
        _ => vec![],
    }
}

fn patrol_issues(fleet: &Fleet, state: Option<&Map<String, Value>>) -> Vec<Issue> {
    let Some(state) = state.filter(|s| !s.is_empty()) else { return vec![] };
    let list = |k: &str| state.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let text = |row: &Value, k: &str| row.get(k).map(py_str).unwrap_or_default();
    let device = |row: &Value| shown(fleet, &row.get("device").map(py_str).unwrap_or_else(|| "None".into()));
    let mut out: Vec<Issue> = list("excess").iter().map(|r| issue("error", format!("{} 超出角色权限", device(r)), text(r, "finding"), "machines", text(r, "action"))).collect();
    out.extend(list("blocked").iter().map(|r| issue("error", format!("{} 巡检被阻断", device(r)), cut(&text(r, "detail"), 100), "machines", text(r, "step"))));
    out.extend(list("config").iter().map(|r| issue("error", format!("{} 舰队配置异常", device(r)), cut(&text(r, "detail"), 100), "machines", text(r, "step"))));
    // 扩展的巡检告警。
    out.extend(list("alerts").iter().filter_map(ext_issue));
    out
}

fn residue_issues(fleet: &Fleet, rows: Option<&[crate::residue::DeviceScan]>, skip_usage: bool) -> Vec<Issue> {
    let mut out = Vec::new();
    for row in rows.unwrap_or(&[]) {
        let alerts: Vec<&String> = row
            .alerts
            .iter()
            .filter(|t| t.starts_with("磁盘") || t.starts_with("内存") || t.starts_with("可回收"))
            .filter(|t| !(skip_usage && (t.starts_with("磁盘") || t.starts_with("内存"))))
            .collect();
        if !alerts.is_empty() {
            let text: Vec<&str> = alerts.iter().map(|s| s.as_str()).collect();
            out.push(issue("warn", format!("{} 资源需要关注", shown(fleet, &row.device)), text.join("，"), "roles-residue", "在“机器 › 残留盘点”查看"));
        }
    }
    out
}

fn monitor_issues(fleet: &Fleet, state: Option<&MonitorState>, now: f64) -> Vec<Issue> {
    let Some(state) = state else { return vec![] };
    if !state.data.enabled {
        return vec![];
    }
    let mut out = Vec::new();
    let at = state.data.at;
    if state.controller && at != 0.0 && now - at > 600f64.max(state.data.interval as f64 * 3.0) {
        out.push(issue("info", "资源采样已停止更新", format!("最近一次在 {}", crate::monitor::ago(now - at)), "monitor", "检查控制端的 hb 守护进程"));
    }
    for (name, found) in &state.data.rows {
        let Some(node) = fleet.node(name) else { continue };
        if found.is_empty() {
            continue;
        }
        let level = if found.iter().any(|(l, _)| *l == "error") { "error" } else { "warn" };
        let text: Vec<&str> = found.iter().map(|(_, t)| t.as_str()).collect();
        out.push(issue(level, format!("{} 资源告警", node.display_name()), text.join("，"), "monitor", "在“用量 › 资源”查看占用"));
    }
    out
}

pub struct MonitorState {
    pub data: crate::monitor::Overview,
    pub controller: bool,
}

/// 读取较慢的本地状态，在后台读出；None 表示还没读到。
#[derive(Default)]
pub struct Extra {
    pub config: Option<Value>,
    pub latency_age: Option<f64>,
    pub patrol: Option<Map<String, Value>>,
    pub residue: Option<Vec<crate::residue::DeviceScan>>,
    pub monitor: Option<MonitorState>,
    /// 流量与 SSH 登录的事项（traffic_issues、login_issues）。
    pub traffic: Vec<Issue>,
    /// 扩展给出的事项。
    pub ext: Vec<Issue>,
}

/// 任何一项失败都不影响总览显示。
pub fn load_extra(fleet: &Fleet) -> Extra {
    let controller = crate::config::load_node().controller;
    let patrol = crate::patrol::load_state();
    let mut extra = Extra {
        patrol: (!patrol.is_empty()).then_some(patrol),
        residue: Some(crate::residue::load_state().1),
        monitor: Some(MonitorState { data: crate::monitor::overview(fleet), controller }),
        config: crate::config_cmd::config_status().ok(),
        ..Default::default()
    };
    let updated = crate::latency::cache_updated_at(fleet);
    extra.latency_age = (updated != 0.0).then(|| (crate::pyos::now() - updated).max(0.0));
    let now = crate::pyos::now();
    extra.traffic = traffic_issues(fleet, controller, now);
    extra.traffic.extend(login_issues(fleet));
    extra.ext = ext_issues(controller);
    extra
}

/// 扩展的待处理事项；扩展出错时也列一条。
fn ext_issues(controller: bool) -> Vec<Issue> {
    let mut out = Vec::new();
    for (name, answer) in crate::ext::ask_all("overview", |_| serde_json::json!({"controller": controller})) {
        match answer {
            Ok(v) => out.extend(v["issues"].as_array().into_iter().flatten().filter_map(ext_issue)),
            Err(e) => out.push(issue("warn", format!("扩展 {name} 出错"), cut(&e, 100), "", "运行 hb doctor 查看")),
        }
    }
    out
}

fn ext_issue(row: &Value) -> Option<Issue> {
    let text = |k: &str| row[k].as_str().unwrap_or("").to_string();
    let level = match row["level"].as_str() {
        Some("error") => "error",
        Some("info") => "info",
        _ => "warn",
    };
    (!text("title").is_empty()).then(|| issue(level, text("title"), text("detail"), &text("tab"), text("step")))
}

/// SSH 登录过于频繁或登录残留过多的设备各一条，只提醒。
fn login_issues(fleet: &Fleet) -> Vec<Issue> {
    use crate::ssh_logins as l;
    let config = l::settings(fleet);
    let (_, rows) = l::load_state();
    if !config.enabled || rows.is_empty() {
        return vec![];
    }
    let names = l::Names::load(fleet);
    rows.iter()
        .filter_map(|row| {
            let title = fleet.host(&row.device)?.display_name().to_string();
            let found = l::findings(row, &config, &names);
            let text: Vec<&str> = found.iter().map(|(_, t)| t.as_str()).collect();
            (!found.is_empty()).then(|| issue("warn", format!("{title} SSH 登录提醒"), text.join("，"), "logins", "在“用量 › 登录”查看来源与趋势"))
        })
        .collect()
}

/// VPS 流量超过阈值的设备各一条、上游订阅一条，另外提示读取停止更新。
fn traffic_issues(fleet: &Fleet, controller: bool, now: f64) -> Vec<Issue> {
    use super::usage_traffic as t;
    let names = crate::traffic::targets(fleet);
    let feed = t::load_airport(fleet);
    if names.is_empty() && feed.is_none() {
        return vec![];
    }
    let config = t::settings(fleet);
    if !config.enabled {
        return vec![];
    }
    let mut out = Vec::new();
    if !names.is_empty() {
        let (at, rows) = t::load_state();
        // 只有控制端的守护进程会定时读取。
        if controller && at != 0.0 && now - at > 1800f64.max(config.interval as f64 * 3.0) {
            out.push(issue("info", "VPS 流量已停止更新", format!("最近一次在 {}", crate::monitor::ago(now - at)), "traffic", "检查控制端的 hb 守护进程"));
        }
        for (key, row) in &rows {
            let Some(name) = key.strip_prefix('s').filter(|n| names.iter().any(|x| x == n)) else { continue };
            let found = crate::traffic::findings(row, config.warn, config.error).unwrap_or_default();
            if found.is_empty() {
                continue;
            }
            // VPS 常登记在 ssh_hosts，显示名要在全部主机里找。
            let title = fleet.host(name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.to_string());
            let text: Vec<&str> = found.iter().map(|(_, t)| t.as_str()).collect();
            out.push(issue(super::usage::level_of(found.iter().map(|(l, _)| *l)), format!("{title} 流量告警"), text.join("，"), "traffic", "在“用量 › 流量”查看每日用量"));
        }
    }
    if let Some(feed) = feed {
        let found = t::airport_findings(&feed, &config, now);
        if !found.is_empty() {
            let text: Vec<&str> = found.iter().map(|(_, t)| t.as_str()).collect();
            out.push(issue(super::usage::level_of(found.iter().map(|(l, _)| *l)), format!("{} 上游流量告警", feed.name), text.join("，"), "traffic", "在“用量 › 流量”查看，Enter 刷新"));
        }
    }
    out
}

/// release.status（缓存有效期内不访问远端）。
fn load_release() -> Option<Release> {
    let fleet = crate::config::load_fleet().ok()?;
    let (latest, error) = crate::release::status(&fleet, crate::pyos::now());
    Some(Release { latest, error })
}

/// 核对本机的规则文件。Err 为读取舰队配置等的异常说明；模板写法无法复现时写进报告的 error。
fn rules_check(local: &str) -> Result<Option<BoardReport>, String> {
    let fleet = crate::config::load_fleet()?;
    crate::rules_cmd::board_check(&fleet, local)
}

/// rules.sync（不删除残留），返回 (提示, 是否失败)。
fn rules_sync(local: &str) -> (String, bool) {
    let report = crate::config::load_fleet().and_then(|fleet| crate::rules_cmd::board_sync(&fleet, local));
    match report {
        Ok(r) if !r.error.is_empty() => (format!("同步失败：{}", r.error), true),
        Ok(r) => {
            let done = r.items.iter().filter(|i| i.state == "ok" && i.detail.starts_with('已')).count();
            (format!("已同步 {done} 个工作区入口目录"), false)
        }
        Err(e) => (format!("同步失败：{e}"), true),
    }
}

/// 舰队节点中本机和 hc 已连接的数量。
pub fn online(fleet: &Fleet, machines: &[Value], local: &str) -> (usize, usize) {
    let state = |hc: &str| machines.iter().rev().find(|m| m.get("name").map(py_str).as_deref() == Some(hc)).and_then(|m| m.get("state").and_then(Value::as_str).map(str::to_string));
    let count = fleet.nodes.iter().filter(|n| n.name == local || state(n.hc()).as_deref() == Some("connected")).count();
    (count, fleet.nodes.len())
}

/// 顶部一行健康摘要。
pub fn headline(issues: &[Issue], connected: usize, total: usize, usage: &str, version: &str) -> String {
    let errors = issues.iter().filter(|i| i.level == "error").count();
    let warnings = issues.iter().filter(|i| i.level == "warn").count();
    let state = if errors > 0 || warnings > 0 {
        let mut parts = Vec::new();
        if errors > 0 {
            parts.push(format!("错误 {errors}"));
        }
        if warnings > 0 {
            parts.push(format!("警告 {warnings}"));
        }
        format!("待处理 {}", parts.join(" · "))
    } else {
        "状态正常".into()
    };
    let usage = if usage.is_empty() { String::new() } else { format!("{usage}  ") };
    let version = if version.is_empty() { String::new() } else { format!("{version}  ") };
    format!("舰队在线 {connected}/{total}  {state}  {usage}{version}按 g 查看总览")
}

/// 排序后的待处理清单（只分级别、保持原顺序）。
#[allow(clippy::too_many_arguments)]
pub fn collect(fleet: &Fleet, snap: &Snapshot, inventories: &[(String, Inv)], local: &str, extra: &Extra, release: Option<&Release>, rules: Option<&BoardReport>, now: f64) -> Vec<Issue> {
    let skip_usage = extra.monitor.as_ref().is_some_and(|m| m.data.enabled);
    let mut issues = Vec::new();
    issues.extend(temp_controller_issues(fleet));
    issues.extend(agent_issues(fleet, &snap.terminals, local));
    issues.extend(rules_issues(rules));
    issues.extend(patrol_issues(fleet, extra.patrol.as_ref()));
    issues.extend(monitor_issues(fleet, extra.monitor.as_ref(), now));
    issues.extend(extra.ext.iter().cloned());
    issues.extend(extra.traffic.iter().cloned());
    issues.extend(residue_issues(fleet, extra.residue.as_deref(), skip_usage));
    issues.extend(machine_issues(fleet, &snap.machines, inventories, local));
    issues.extend(version_issues(inventories));
    issues.extend(release_issues(release));
    issues.extend(config_issues(fleet, extra.config.as_ref()));
    issues.extend(latency_issues(extra.latency_age));
    issues.sort_by_key(|i| level_rank(&i.level));
    issues
}

/// 机器信息按本机在前、再按 hc 机器的顺序排列。
fn ordered_inventories(snap: &Snapshot) -> Vec<(String, Inv)> {
    let all = fleetdata::inventories();
    let mut order: Vec<String> = vec![String::new()];
    for m in &snap.machines {
        let name = m.get("name").map(py_str).unwrap_or_default();
        if !order.contains(&name) {
            order.push(name);
        }
    }
    let mut out: Vec<(String, Inv)> = order.iter().filter_map(|n| all.get(n).map(|i| (n.clone(), i.clone()))).collect();
    for (n, i) in all {
        if !order.contains(&n) {
            out.push((n, i));
        }
    }
    out
}

// ---- 汇总器：挂在看板底层，每个页签都在跑 ----

type Loaded = Result<(Snapshot, Fleet), String>;

/// 工作区入口检查的后台任务种类。
enum RulesJob {
    /// 定时检查（seq）。
    Load(u64, Bg<Result<Option<BoardReport>, String>>),
    /// w 立刻检查（seq）。
    Check(u64, Bg<Result<Option<BoardReport>, String>>),
    Sync(Bg<(String, bool)>),
}

pub struct State {
    pub issues: Vec<Issue>,
    pub headline: String,
    /// 收到过第一次 hc 快照。
    pub ready: bool,
    pub local: String,
    snap: Option<(Snapshot, Fleet)>,
    extra: Extra,
    release: Option<Release>,
    usage: String,
    rules_report: Option<BoardReport>,
    rules_seq: u64,
    rules_seen: HashSet<String>,
    rules_running: bool,
    rules_checking: bool,
    jobs: Vec<RulesJob>,
    loading: Option<Bg<Loaded>>,
    extra_bg: Option<Bg<Extra>>,
    release_bg: Option<Bg<Option<Release>>>,
    usage_bg: Option<Bg<String>>,
    last_load: Option<Instant>,
    last_extra: Option<Instant>,
    last_release: Option<Instant>,
    last_usage: Option<Instant>,
    last_rules: Option<Instant>,
    inventory_gen: u64,
    /// 待执行的界面请求（打开同步预览）。
    open_sync: bool,
}

impl State {
    fn new() -> State {
        State {
            issues: vec![],
            headline: "正在汇总舰队状态…".into(),
            ready: false,
            local: crate::config::load_node().name,
            snap: None,
            extra: Extra::default(),
            release: None,
            usage: String::new(),
            rules_report: None,
            rules_seq: 0,
            rules_seen: HashSet::new(),
            rules_running: false,
            rules_checking: false,
            jobs: vec![],
            loading: None,
            extra_bg: None,
            release_bg: None,
            usage_bg: None,
            last_load: None,
            last_extra: None,
            last_release: None,
            last_usage: None,
            last_rules: None,
            inventory_gen: u64::MAX,
            open_sync: false,
        }
    }

    fn due(last: Option<Instant>, secs: u64) -> bool {
        last.is_none_or(|t| t.elapsed() >= Duration::from_secs(secs))
    }

    /// 重新汇总清单与健康栏。
    fn recompute(&mut self) {
        let Some((snap, fleet)) = &self.snap else { return };
        let inventories = ordered_inventories(snap);
        self.issues = collect(fleet, snap, &inventories, &self.local, &self.extra, self.release.as_ref(), self.rules_report.as_ref(), crate::pyos::now());
        let (connected, total) = online(fleet, &snap.machines, &self.local);
        let version = self.release.as_ref().map(Release::label).unwrap_or_else(|| format!("hb {}", crate::VERSION));
        self.headline = headline(&self.issues, connected, total, &self.usage, &version);
    }

    fn load_rules(&mut self) {
        if self.rules_running || self.rules_checking {
            return;
        }
        self.last_rules = Some(Instant::now());
        self.rules_seq += 1;
        let local = self.local.clone();
        self.jobs.push(RulesJob::Load(self.rules_seq, app::spawn(move || rules_check(&local))));
    }

    /// 显示规则核对结果：序号过期的结果丢弃；有新的待创建目录时提示。
    fn show_rules(&mut self, report: Option<BoardReport>, seq: u64, announce: bool, cx: &mut Cx) {
        if seq != self.rules_seq {
            return;
        }
        if let Some(r) = report.as_ref().filter(|r| r.error.is_empty()) {
            let fresh: HashSet<String> = r.items.iter().filter(|i| i.state == "write").map(|i| i.project.clone()).collect();
            let added = fresh.difference(&self.rules_seen).count();
            self.rules_seen = fresh;
            if added > 0 && announce {
                cx.note(format!("发现 {added} 个工作区新目录，按 g 打开总览同步"), Level::Info, 8);
            }
        }
        self.rules_report = report;
        self.recompute();
    }

    /// w：立刻检查本机入口目录，有待同步的就打开预览。
    pub fn rules_check(&mut self, cx: &mut Cx) {
        if self.rules_running || self.rules_checking {
            cx.notify(if self.rules_running { "正在同步" } else { "正在检查" });
            return;
        }
        self.rules_checking = true;
        self.rules_seq += 1;
        cx.notify("正在检查工作区入口目录…");
        let local = self.local.clone();
        self.jobs.push(RulesJob::Check(self.rules_seq, app::spawn(move || rules_check(&local))));
    }

    fn rules_checked(&mut self, result: Result<Option<BoardReport>, String>, seq: u64, on_overview: bool, cx: &mut Cx) {
        self.rules_checking = false;
        let (report, failed) = match result {
            Ok(r) => (r, String::new()),
            Err(e) => (None, e),
        };
        let error = if failed.is_empty() { report.as_ref().map(|r| r.error.clone()).unwrap_or_default() } else { failed.clone() };
        if failed.is_empty() {
            self.show_rules(report.clone(), seq, false, cx);
        }
        if !error.is_empty() {
            cx.note(format!("检查失败：{error}"), Level::Error, 8);
        } else if report.is_none() {
            cx.note("本机没有 agent-rules 和 workspace-hc 角色，不需要同步", Level::Info, 8);
        } else if pending_items(report.as_ref().unwrap()).is_empty() {
            let left = report.as_ref().unwrap().items.iter().filter(|i| i.state != "ok").count();
            let extra = if left > 0 { format!("；{left} 个手写、残留或冲突的入口不处理") } else { String::new() };
            cx.note(format!("工作区入口没有待同步的目录{extra}"), Level::Info, 8);
        } else if on_overview {
            self.rules_sync(cx);
        } else {
            cx.note("有工作区入口待同步，按 g 打开总览", Level::Info, 8);
        }
    }

    /// 预览本机入口目录的变更，Enter 确认后同步（不删除残留）。
    pub fn rules_sync(&mut self, cx: &mut Cx) {
        let rows: Vec<BoardItem> = self.rules_report.as_ref().map(|r| pending_items(r).into_iter().cloned().collect()).unwrap_or_default();
        if rows.is_empty() || self.rules_running {
            cx.notify(if self.rules_running { "正在同步" } else { "没有需要同步的目录" });
            return;
        }
        let steps: Vec<String> = rows
            .iter()
            .map(|i| format!("{} {}{}", pending_label(&i.state), i.path, if i.detail.is_empty() { String::new() } else { format!("（{}）", i.detail) }))
            .collect();
        cx.push(Confirm::simple(
            "同步工作区入口目录（不删除残留，不覆盖手写文件）",
            steps,
            Box::new(|_, _cx: &mut Cx| {
                with(|s| s.open_sync = true);
            }),
        ));
    }

    fn run_rules_sync(&mut self, cx: &mut Cx) {
        self.rules_running = true;
        self.rules_seq += 1;
        cx.notify("正在同步工作区入口目录…");
        let local = self.local.clone();
        self.jobs.push(RulesJob::Sync(app::spawn(move || rules_sync(&local))));
    }

    /// 每轮事件循环调用：按各自的周期起后台读取，收取结果后重新汇总。
    pub fn tick(&mut self, active: &str, cx: &mut Cx) {
        if self.open_sync {
            self.open_sync = false;
            self.run_rules_sync(cx);
        }
        fleetdata::refresh_inventories(false);
        if self.loading.is_none() && Self::due(self.last_load, 3) {
            self.last_load = Some(Instant::now());
            self.loading = Some(app::spawn(|| {
                let snap = fleetdata::snapshot()?;
                let fleet = crate::config::load_fleet()?;
                Ok((snap, fleet))
            }));
        }
        if self.extra_bg.is_none() && Self::due(self.last_extra, 60) {
            self.last_extra = Some(Instant::now());
            self.extra_bg = Some(app::spawn(|| match crate::config::load_fleet() {
                Ok(f) => load_extra(&f),
                Err(_) => Extra::default(),
            }));
        }
        if self.release_bg.is_none() && Self::due(self.last_release, 600) {
            self.last_release = Some(Instant::now());
            self.release_bg = Some(app::spawn(load_release));
        }
        if self.usage_bg.is_none() && Self::due(self.last_usage, 10) {
            self.last_usage = Some(Instant::now());
            self.usage_bg = Some(app::spawn(|| crate::monitor::headline(&crate::monitor_sample::sample_local())));
        }
        if Self::due(self.last_rules, 120) {
            self.load_rules();
            self.last_rules = Some(Instant::now());
        }
        let mut changed = false;
        if let Some(result) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match result {
                Ok(data) => {
                    self.snap = Some(data);
                    self.ready = true;
                    changed = true;
                }
                Err(e) => cx.error(e),
            }
        }
        if let Some(extra) = self.extra_bg.as_ref().and_then(Bg::poll) {
            self.extra_bg = None;
            self.extra = extra;
            changed = true;
        }
        if let Some(release) = self.release_bg.as_ref().and_then(Bg::poll) {
            self.release_bg = None;
            if release.is_some() {
                self.release = release;
            }
            changed = true;
        }
        if let Some(usage) = self.usage_bg.as_ref().and_then(Bg::poll) {
            self.usage_bg = None;
            self.usage = usage;
            changed = true;
        }
        let generation = fleetdata::generation();
        if generation != self.inventory_gen {
            self.inventory_gen = generation;
            changed = true;
        }
        let jobs = std::mem::take(&mut self.jobs);
        for job in jobs {
            match job {
                RulesJob::Load(seq, bg) => match bg.poll() {
                    // 舰队配置暂时读不出时沿用上次结果。
                    Some(Ok(report)) => self.show_rules(report, seq, true, cx),
                    Some(Err(_)) => {}
                    None => self.jobs.push(RulesJob::Load(seq, bg)),
                },
                RulesJob::Check(seq, bg) => match bg.poll() {
                    Some(result) => {
                        let on_overview = active == "overview" && app::layer_count() == 0;
                        self.rules_checked(result, seq, on_overview, cx);
                    }
                    None => self.jobs.push(RulesJob::Check(seq, bg)),
                },
                RulesJob::Sync(bg) => match bg.poll() {
                    Some((message, failed)) => {
                        self.rules_running = false;
                        cx.note(message, if failed { Level::Error } else { Level::Info }, 8);
                        self.load_rules();
                    }
                    None => self.jobs.push(RulesJob::Sync(bg)),
                },
            }
        }
        if changed {
            self.recompute();
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<Rc<RefCell<State>>>> = const { RefCell::new(None) };
}

/// 本线程（界面线程）共用的汇总器。
pub fn shared() -> Rc<RefCell<State>> {
    STATE.with(|s| s.borrow_mut().get_or_insert_with(|| Rc::new(RefCell::new(State::new()))).clone())
}

/// 在回调里改汇总器（界面线程）。
fn with(f: impl FnOnce(&mut State)) {
    let state = shared();
    if let Ok(mut s) = state.try_borrow_mut() {
        f(&mut s);
    }
}

/// 看板顶部的健康栏。
pub struct Health {
    state: Rc<RefCell<State>>,
}

pub fn header() -> Box<dyn app::Header> {
    Box::new(Health { state: shared() })
}

impl app::Header for Health {
    fn text(&self) -> String {
        self.state.borrow().headline.clone()
    }
    fn tick(&mut self, active: &str, cx: &mut Cx) {
        self.state.borrow_mut().tick(active, cx);
    }
    fn refresh(&mut self) {
        self.state.borrow_mut().last_load = None;
    }
}

// ---- 总览页 ----

pub struct OverviewPage {
    state: Rc<RefCell<State>>,
    table: ui::Table,
    issues: Vec<Issue>,
    shown: bool,
}

pub fn page() -> Box<dyn Page> {
    let mut table = ui::Table::new(ui::columns(&[("级别", 6), ("事项", 38), ("说明", 36), ("建议", 30)]));
    table.zebra = true;
    Box::new(OverviewPage { state: shared(), table, issues: vec![], shown: false })
}

fn style_of(level: &str) -> Style {
    match level {
        "error" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        "warn" => Style::default().fg(Color::Yellow),
        _ => ui::dim(),
    }
}

impl OverviewPage {
    /// 刷新清单（show）；内容没变时不动，光标保持在同一行号。
    fn sync(&mut self) {
        let state = self.state.borrow();
        if !state.ready {
            return;
        }
        if self.shown && state.issues == self.issues {
            return;
        }
        self.issues = state.issues.clone();
        drop(state);
        self.shown = true;
        let mut rows: Vec<Vec<ui::Cell>> = self
            .issues
            .iter()
            .map(|i| vec![ui::styled(level_label(&i.level), style_of(&i.level)), ui::cell(&i.title), ui::cell(&i.detail), ui::cell(&i.action)])
            .collect();
        if rows.is_empty() {
            rows.push(vec![ui::styled("正常", ui::fg(Color::Green)), ui::cell("没有需要处理的事项"), ui::cell(""), ui::cell("")]);
        }
        let row = self.table.cursor;
        self.table.set_rows(rows);
        self.table.move_to(row);
    }

    fn selected(&self) -> Option<Issue> {
        self.issues.get(self.table.cursor).cloned()
    }

    fn open(&mut self, cx: &mut Cx) {
        let Some(item) = self.selected() else { return };
        if item.op == "rules-sync" {
            self.state.borrow_mut().rules_sync(cx);
        } else if !item.tab.is_empty() {
            cx.acts.push(app::Act::Show(item.tab.clone()));
        }
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(i) = self.selected() else { return };
        let text: Vec<&str> = [level_label(&i.level), i.title.as_str(), i.detail.as_str(), i.action.as_str()].into_iter().filter(|p| !p.is_empty()).collect();
        cx.copy(text.join("  "));
        cx.notify("已复制当前行");
    }
}

impl Layer for OverviewPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.sync();
        ui::clear(buf, area, Style::default());
        if area.height < 2 {
            return;
        }
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        put(buf, inner.x, inner.y, KEYS, ui::dim(), inner.width as usize);
        self.table.draw(buf, Rect { y: inner.y + 1, height: inner.height - 1, ..inner });
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter => self.open(cx),
            KeyCode::Char('w') => self.state.borrow_mut().rules_check(cx),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Esc => cx.acts.push(app::Act::PrevTab),
            _ => return self.table.key(k),
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(row) = self.table.row_at(x, y) {
            self.table.move_to(row);
            if double {
                self.open(cx);
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        self.table.wheel(down);
    }
}

impl Page for OverviewPage {
    fn keys(&self) -> String {
        KEYS.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(text: &str) -> Fleet {
        crate::config::parse_fleet(crate::config::parse_text(text).unwrap(), false).unwrap()
    }

    #[test]
    fn versions_and_headline() {
        assert_eq!(version_key("hb 0.1.178"), vec![0, 1, 178]);
        assert_eq!(version_key("v2 x 1.2"), vec![1, 2]);
        assert!(version_key("abc 7").is_empty());
        let issues = vec![issue("error", "a", "", "machines", ""), issue("warn", "b", "", "machines", "")];
        assert_eq!(headline(&issues, 2, 3, "本机 CPU 3%", "hb 1.0"), "舰队在线 2/3  待处理 错误 1 · 警告 1  本机 CPU 3%  hb 1.0  按 g 查看总览");
        assert_eq!(headline(&[], 1, 1, "", ""), "舰队在线 1/1  状态正常  按 g 查看总览");
    }

    #[test]
    fn collect_orders_by_level() {
        let f = fleet("[nodes.a]\nhost = \"1.2.3.4\"\n[nodes.b]\nhost = \"5.6.7.8\"\nmaintenance = true\n");
        let snap = Snapshot {
            machines: vec![json!({"name": "a", "state": "unreachable"}), json!({"name": "zz", "state": "connected"})],
            terminals: vec![json!({"address": "a/t1", "status": "blocked", "agent": "claude", "cwd": "/w"})],
        };
        let issues = collect(&f, &snap, &[], "me", &Extra::default(), None, None, 0.0);
        let titles: Vec<&str> = issues.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["a 的 claude 在等你处理", "a 未连接", "没有配置异地备份", "b 维护中", "hc 机器 zz 未登记到舰队", "还没有线路测量数据"]);
        assert_eq!(issues[0].detail, "a/t1 · /w");
    }

    #[test]
    fn host_keyboard_and_drag() {
        use crate::board::app::Host;
        use crate::board::select::screen_text;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

        // 汇总器填好固定的清单（不起后台读取）。
        {
            let state = shared();
            let mut s = state.borrow_mut();
            s.ready = true;
            s.headline = headline(&[], 1, 2, "", "hb 1.0");
            s.issues = vec![issue("error", "甲 报错", "a/t1", "machines", "查看终端输出"), issue("info", "还没有线路测量数据", "", "latency", "按 S 扫描")];
            let far = Some(Instant::now() + Duration::from_secs(3600));
            s.last_load = far;
            s.last_extra = far;
            s.last_release = far;
            s.last_usage = far;
            s.last_rules = far;
            s.inventory_gen = fleetdata::generation();
        }
        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-overview").then(page)
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-overview");
        board.header = Some(header());
        let mut cx = Cx::default();
        board.start("overview", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 140, 30));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].contains("舰队在线 1/2  状态正常  hb 1.0  按 g 查看总览"), "{text}");
        assert!(lines[2].contains(" 总览 "), "{text}");
        assert!(text.contains(KEYS), "{text}");
        assert!(text.contains("错误    甲 报错"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        // 拖选：只选中文字，不跳页签
        let y = lines.iter().position(|l| l.contains("甲 报错")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 20, y);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 20, y);
        assert!(host.sel.active());
        assert!(draw(&mut host).contains(KEYS));
        host.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        // ? 帮助页
        key(&mut host, KeyCode::Char('?'));
        let text = draw(&mut host);
        assert!(text.contains("舰队看板使用说明") && text.contains("当前页：总览"), "{text}");
        key(&mut host, KeyCode::Esc);
        // 命令面板：过滤到 Maximize，Enter 后页面占满，Esc 还原
        host.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        let text = draw(&mut host);
        assert!(text.contains("Keys") && text.contains("Screenshot"), "{text}");
        for c in "max".chars() {
            key(&mut host, KeyCode::Char(c));
        }
        let text = draw(&mut host);
        assert!(text.contains("Maximize") && !text.contains("Screenshot"), "{text}");
        key(&mut host, KeyCode::Enter);
        let text = draw(&mut host);
        assert!(text.contains("已最大化") && !text.contains("舰队在线"), "{text}");
        key(&mut host, KeyCode::Esc);
        assert!(draw(&mut host).contains("舰队在线"));
        // Enter 跳到事项所在页签（这里没有提供机器页，显示占位说明）
        key(&mut host, KeyCode::Enter);
        assert!(draw(&mut host).contains("暂时打不开"));
        key(&mut host, KeyCode::Char('g'));
        assert!(draw(&mut host).contains(KEYS));
        // Esc 回到上一个顶层页签
        key(&mut host, KeyCode::Esc);
        assert!(!draw(&mut host).contains(KEYS));
        key(&mut host, KeyCode::Char('q'));
        assert!(host.exit);
    }
}
