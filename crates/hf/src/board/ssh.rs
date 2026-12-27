//! 看板的 SSH 页：角色矩阵、全部机器、管理操作三个子页签，
//! 机器详情与各项操作的确认弹层，以及扫码登记手机（Whip）。
//!
//! - 数据来自 `ssh_cmd::status_data`（与 `hb ssh status --json` 同一份快照）。
//! - 操作直接调用 `ssh_ops`；它判定超出核对范围时（Ok(None)：回执日志结构异常等）报错，不做改动。
//! - Whip 配对是交互式会话（whip::Pairing），在后台线程执行，事件经通道送回，批准、拒绝或取消经通道送去；
//!   二维码用 qr.rs 在本机渲染。
//!
//! 矩阵是单元格光标：方向键移动，← 越过第一列到行名，↑ 越过第一行到表头，
//! Enter 或单击打开；拖选只复制。

use std::cell::RefCell;
use std::rc::Rc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Value, json};

use super::app::{self, Act, Bg, Cx, Layer, Page, Stream};
use super::forms::{Answer, Dialog, Field, Values};
use super::tabs;
use super::ui::{self, put};
use crate::pyos::py_str;
use crate::ssh_access::{self, ALL, WORKSPACE_SOURCE};
use crate::ssh_derive::VERIFIED;
use crate::ssh_ops::{self, Res};

pub const KEYS_ROLES: &str = "方向键 移动  Enter 查看这对角色涉及的机器  Esc 返回";
pub const KEYS_MACHINES: &str = "方向键 移动  Enter 机器详情  d 机器详情  Esc 返回角色矩阵或上一页";
pub const KEYS_OPERATIONS: &str = "↑↓ 选择  Enter 执行  Esc 返回";

fn keys_of(section: &str) -> &'static str {
    match section {
        "machines" => KEYS_MACHINES,
        "operations" => KEYS_OPERATIONS,
        "live" => "方向键 选择  Enter 查看并断开  r 刷新  Esc 返回",
        _ => KEYS_ROLES,
    }
}

fn s(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => py_str(other),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(crate::config::truthy)
}

fn target_label(t: &str) -> String {
    ssh_access::target_label(t).to_string()
}

// ---- 操作的执行 ----

/// 一项操作：由 ssh_ops 执行；它判定超出核对范围（回执日志结构异常等）时报错，不做改动。
struct Op {
    rust: Box<dyn FnOnce() -> ssh_ops::Run + Send>,
}

fn op(rust: impl FnOnce() -> ssh_ops::Run + Send + 'static) -> Op {
    Op { rust: Box::new(rust) }
}

fn clean_error(e: String) -> String {
    e.strip_prefix(ssh_ops::TRACEBACK).map(str::to_string).unwrap_or(e)
}

fn execute(op: Op) -> Res {
    match (op.rust)() {
        Ok(Some(res)) => res,
        Ok(None) => Res::with(vec![ssh_ops::LEDGER_UNUSUAL.into()], false),
        Err(e) => Res::with(vec![clean_error(e)], false),
    }
}

/// 读快照：回执日志结构异常时报错。
fn load_status() -> Result<Value, String> {
    match crate::ssh_cmd::status_data() {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(ssh_ops::LEDGER_UNUSUAL.into()),
        Err(e) => Err(clean_error(e)),
    }
}

// ---- 页面状态 ----

/// 矩阵光标所在：表头、行名或单元格。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Spot {
    Cell,
    Label,
    Header,
}

pub struct St {
    snapshot: Value,
    state_text: String,
    section: &'static str,
    expanded: Option<(String, String)>,
    rows: Vec<String>,
    columns: Vec<String>,
    row: usize,
    col: usize,
    spot: Spot,
    busy: bool,
    loading: Option<Bg<Result<Value, String>>>,
    running: Option<Bg<Res>>,
    live: Option<Bg<Result<crate::ssh_live::Snapshot, String>>>,
    live_rows: Vec<Value>,
    /// 管理操作菜单的光标（按操作 key 保持）。
    menu: ui::Menu,
    /// 测试用：不读本机状态。
    offline: bool,
    hscroll: usize,
    grid_area: Rect,
    label_w: u16,
    col_x: Vec<(u16, u16)>,
}

type Shared = Rc<RefCell<St>>;

pub struct SshPage {
    st: Shared,
}

pub fn page() -> Box<dyn Page> {
    Box::new(SshPage { st: Rc::new(RefCell::new(St::new(false))) })
}

impl St {
    fn new(offline: bool) -> St {
        St {
            snapshot: Value::Null,
            state_text: "读取 SSH 策略…".into(),
            section: "roles",
            expanded: None,
            rows: vec![],
            columns: vec![],
            row: 0,
            col: 0,
            spot: Spot::Cell,
            busy: false,
            loading: None,
            running: None,
            live: None,
            live_rows: vec![],
            menu: ui::Menu::new(vec![]),
            offline,
            hscroll: 0,
            grid_area: Rect::default(),
            label_w: 0,
            col_x: vec![],
        }
    }

    fn has(&self) -> bool {
        self.snapshot.is_object()
    }

    fn devices(&self) -> &serde_json::Map<String, Value> {
        static EMPTY: std::sync::OnceLock<serde_json::Map<String, Value>> = std::sync::OnceLock::new();
        self.snapshot["devices"].as_object().unwrap_or_else(|| EMPTY.get_or_init(serde_json::Map::new))
    }

    fn alias(&self, name: &str) -> String {
        s(&self.snapshot["devices"][name]["alias"])
    }

    fn reload(&mut self) {
        if self.offline {
            return;
        }
        if self.section == "live" {
            if self.live.is_none() {
                self.state_text = "读取 SSH 会话…".into();
                self.live = Some(app::spawn(|| crate::ssh_live::sessions("")));
            }
        } else if self.loading.is_none() {
            self.loading = Some(app::spawn(load_status));
        }
    }

    fn set_snapshot(&mut self, snapshot: Value) {
        if snapshot != self.snapshot {
            self.snapshot = snapshot;
            self.render();
        }
    }

    /// 状态行、矩阵或操作菜单。
    fn render(&mut self) {
        if self.section == "live" {
            self.reload();
            return;
        }
        if self.has() {
            self.state_text = self.policy_status();
        }
        if self.section == "operations" {
            let actions = self.management_actions();
            let selected = self.menu.current().map(str::to_string);
            let mut items: Vec<ui::Item> =
                actions.iter().map(|(k, l)| ui::Item::Choice { key: k.to_string(), label: l.to_string(), enabled: true }).collect();
            if items.is_empty() {
                let message = if self.has() { "策略编辑和凭据需要在可信运维端操作。" } else { "读取 SSH 策略…" };
                items.push(ui::Item::Choice { key: String::new(), label: message.into(), enabled: false });
            }
            self.menu = ui::Menu::new(items);
            if let Some(key) = selected {
                self.menu.select_key(&key);
            }
        } else if self.has() {
            self.render_grid();
        }
    }

    /// 策略状态的说明文字。
    fn policy_status(&self) -> String {
        let data = &self.snapshot;
        let devices = self.devices();
        let enrolled = devices.values().filter(|d| d["enrolled"] == true).count();
        let initialized = data["initialized"] == true;
        let phase = if data["active"] == true {
            "已启用"
        } else if initialized {
            "待启用"
        } else {
            "尚未初始化"
        };
        let version = if initialized { format!(" {} · ", s(&data["revision"])) } else { String::new() };
        let mut state = format!("SSH 策略{version}{phase} · 已纳管 {enrolled}/{} 台", devices.len());
        let problem = s(&data["problem"]);
        if !initialized && problem.is_empty() {
            state += "\n未启用前，现有 SSH 登录不受影响。按 ] 切到“管理操作”，开始登记设备。";
        }
        if !problem.is_empty() {
            state += &format!("\n{problem}");
        } else if self.section == "roles" {
            state += "\n角色授权（来自角色目录，hb ssh sync 签名生效）· 行为发起角色 · 列为可登录的目标";
        } else if self.section == "machines" {
            state += "\n行发起 · 列接收";
            if enrolled < devices.len() {
                state += " · 「·」表示待登记";
            }
            if let Some((src, dst)) = &self.expanded
                && (!src.is_empty() || !dst.is_empty())
            {
                let a = if src.is_empty() { "全部".to_string() } else { src.clone() };
                let b = if dst.is_empty() { "全部".to_string() } else { target_label(dst) };
                state += &format!("\n{a} → {b}");
            }
        }
        state
    }

    fn grants(&self) -> serde_json::Map<String, Value> {
        self.snapshot["grants"].as_object().cloned().unwrap_or_default()
    }

    fn render_grid(&mut self) {
        let devices = self.devices().clone();
        match self.expanded.clone() {
            None => {
                let grants = self.grants();
                let mut named: Vec<String> = grants
                    .values()
                    .flat_map(|t| t.as_array().cloned().unwrap_or_default())
                    .map(|t| s(&t))
                    .filter(|t| t != ALL && t != WORKSPACE_SOURCE)
                    .collect();
                named.sort();
                named.dedup();
                let mut rows: Vec<String> = grants.keys().cloned().collect();
                rows.sort();
                self.rows = rows;
                self.columns = [ALL.to_string(), WORKSPACE_SOURCE.to_string()].into_iter().chain(named).collect();
            }
            Some((src, dst)) => {
                self.rows = devices
                    .iter()
                    .filter(|(_, r)| src.is_empty() || r["roles"].as_array().is_some_and(|a| a.iter().any(|x| x == src.as_str())))
                    .map(|(n, _)| n.clone())
                    .collect();
                if dst == WORKSPACE_SOURCE {
                    let sources: Vec<String> = self.rows.iter().flat_map(|n| ssh_access::workspace_targets(&devices[n])).collect();
                    self.columns = devices.keys().filter(|n| sources.contains(n)).cloned().collect();
                } else {
                    // 外部发起端只发起登录，不作为接收列。
                    self.columns = devices
                        .iter()
                        .filter(|(_, r)| {
                            !truthy(r.get("external"))
                                && (dst.is_empty() || dst == ALL || r["roles"].as_array().is_some_and(|a| a.iter().any(|x| x == dst.as_str())))
                        })
                        .map(|(n, _)| n.clone())
                        .collect();
                }
            }
        }
        if !self.rows.is_empty() && !self.columns.is_empty() {
            self.row = self.row.min(self.rows.len() - 1);
            self.col = self.col.min(self.columns.len() - 1);
        } else {
            self.row = 0;
            self.col = 0;
            self.spot = Spot::Cell;
        }
    }

    fn header_text(&self, c: usize) -> String {
        let name = &self.columns[c];
        if self.expanded.is_none() { target_label(name) } else { self.alias(name) }
    }

    fn label_text(&self, r: usize) -> String {
        let name = &self.rows[r];
        if self.expanded.is_none() { name.clone() } else { self.alias(name) }
    }

    /// 单元格文字与样式。
    fn cell(&self, r: usize, c: usize) -> (String, Style) {
        let source = &self.rows[r];
        let target = &self.columns[c];
        let green = ui::fg(Color::Green);
        let yellow = ui::fg(Color::Yellow);
        if self.expanded.is_none() {
            let allowed = self.snapshot["grants"][source].as_array().is_some_and(|a| a.iter().any(|t| t == target.as_str()));
            return if allowed { ("允许".into(), green) } else { ("—".into(), ui::dim()) };
        }
        if source == target {
            return ("—".into(), ui::dim());
        }
        let row = &self.snapshot["matrix"][source][target];
        let reason = s(&row["reason"]);
        if reason == "未纳管" {
            return ("·".into(), ui::dim());
        }
        let allowed = row["allowed"] == true;
        let mut label = if allowed { "允许" } else { "拒绝" }.to_string();
        if reason == "机器隔离" {
            label = "隔离".into();
        }
        let status = s(&row["status"]);
        if status != VERIFIED {
            label += &format!(" · {status}");
        }
        (label, if allowed { green } else { yellow })
    }

    fn selection(&self) -> Option<(String, String)> {
        if self.row < self.rows.len() && self.col < self.columns.len() {
            return Some((self.rows[self.row].clone(), self.columns[self.col].clone()));
        }
        None
    }

    /// 当前所选单元格的说明文字。
    fn info(&self) -> String {
        let Some(pair) = self.selection() else {
            return "当前角色组合还没有纳管设备。通过「全部机器」登记设备。".into();
        };
        if self.expanded.is_none() {
            return format!("{} → {} · 回车或单击展开对应机器", pair.0, target_label(&pair.1));
        }
        if pair.0 == pair.1 {
            return format!("{} · 本机 · 点机器名看详情", self.alias(&pair.0));
        }
        let (source, target) = pair;
        let row = &self.snapshot["matrix"][&source][&target];
        let account = s(&row["account"]);
        let direction =
            format!("{} → {} / {}", self.alias(&source), self.alias(&target), if account.is_empty() { "—" } else { &account });
        let mut names = vec![source.clone()];
        if target != source {
            names.push(target.clone());
        }
        let pending: Vec<String> =
            names.iter().filter(|n| self.snapshot["devices"][n.as_str()]["enrolled"] != true).map(|n| self.alias(n)).collect();
        let detail = if !pending.is_empty() {
            format!("{}待登记 SSH 授权 · 回车查看", pending.join("、"))
        } else {
            format!("{} · 接收端 {} · 点机器名看详情", s(&row["reason"]), s(&row["status"]))
        };
        format!("{direction}\n{detail}")
    }

    fn management_actions(&self) -> Vec<(&'static str, &'static str)> {
        let mut actions = Vec::new();
        if !self.has() {
            return actions;
        }
        if !self.devices().is_empty() {
            actions.push(("devices", "机器详情"));
        }
        if self.snapshot["initialized"] != true {
            actions.push(("init", "初始化运维端"));
        } else if self.snapshot["operator"] == true {
            actions.extend([
                ("sync", "按角色同步授权"),
                ("apply", "应用策略"),
                ("credentials", "运维凭据"),
                ("whip", "扫码登记手机（Whip）"),
                ("external", "登记外部发起端（手机、平板）"),
            ]);
        }
        actions
    }
}

// ---- 操作 ----

fn run_op(st: &Shared, cx: &mut Cx, op: Op) {
    let mut me = st.borrow_mut();
    if me.busy {
        cx.warn("正在执行 SSH 操作");
        return;
    }
    me.busy = true;
    me.running = Some(app::spawn(move || execute(op)));
}

fn open_live(st: &Shared, cx: &mut Cx) {
    let Some(row) = st.borrow().live_rows.get(st.borrow().menu.cursor).cloned() else { return };
    let st = st.clone();
    cx.push(Dialog::new("断开 SSH 会话？", vec![
        crate::ssh_live::label(&row),
        "该连接承载的通道会结束，托管连接可能自动重连。".into(),
    ]).on_answer(move |_, cx| {
        run_op(&st, cx, op(move || {
            let line = crate::ssh_live::disconnect(s(&row["target"]).as_str(), s(&row["id"]).as_str(), s(&row["expect"]).as_str())?;
            Ok(Some(Res::new(vec![line])))
        }));
    }));
}

fn show_section(st: &Shared, cx: &mut Cx, section: &'static str, roles: (String, String)) {
    let changed;
    {
        let mut me = st.borrow_mut();
        changed = section != me.section;
        me.section = section;
        if changed && section == "live" {
            me.menu = ui::Menu::new(vec![]);
            me.live_rows.clear();
        }
        me.expanded = (section == "machines").then_some(roles);
        me.spot = Spot::Cell;
        me.hscroll = 0;
        me.render();
    }
    if changed {
        let key = tabs::sub_for("pane-ssh", section);
        if !key.is_empty() {
            cx.acts.push(Act::Show(key.into()));
        }
    }
}

fn require_operator(st: &Shared, cx: &mut Cx) -> bool {
    if st.borrow().snapshot["operator"] == true {
        return true;
    }
    cx.warn("请在可信运维端操作 SSH 策略");
    false
}

/// 确认后执行；字段值交给 make 生成操作。
fn form(st: &Shared, cx: &mut Cx, title: String, lines: Vec<String>, fields: Vec<Field>, make: impl FnOnce(Values) -> Op + 'static) {
    let st = st.clone();
    cx.push(Dialog::new(title, lines).fields(fields).on_answer(move |answer, cx| {
        if let Answer::Values(v) = answer {
            run_op(&st, cx, make(v));
        }
    }));
}

fn pick_device(st: &Shared, cx: &mut Cx) {
    let choices: Vec<(String, String)> = st.borrow().devices().iter().map(|(n, r)| (n.clone(), s(&r["alias"]))).collect();
    if choices.is_empty() {
        return;
    }
    let st2 = st.clone();
    cx.push(Dialog::new("选择机器", vec![]).choices(choices).on_answer(move |a, cx| {
        if let Answer::Choice(name) = a {
            open_device(&st2, cx, &name);
        }
    }));
}

fn open_device(st: &Shared, cx: &mut Cx, name: &str) {
    let me = st.borrow();
    let data = &me.snapshot["devices"];
    let row = &data[name];
    if row.is_null() {
        return;
    }
    if truthy(row.get("external")) {
        drop(me);
        open_external(st, cx, name);
        return;
    }
    let receipt = &row["receipt"];
    let account = s(&row["account"]);
    let role_label = s(&row["role_label"]);
    let mut lines = vec![
        format!("登录账户 {} · {}", if account.is_empty() { "—" } else { &account }, if role_label.is_empty() { "未纳管" } else { &role_label }),
        format!("{} · {}", s(&receipt["status"]), s(&receipt["detail"])),
    ];
    lines.extend(row["keys"].as_array().into_iter().flatten().map(|f| format!("公钥指纹 {}", s(f))));
    for (target, cell) in me.snapshot["matrix"][name].as_object().into_iter().flatten() {
        if cell["allowed"] == true && s(&cell["status"]) != VERIFIED {
            lines.push(format!("等待 {} · {}", s(&data[target]["alias"]), s(&cell["status"])));
        }
    }
    let level = row["level"].as_i64().unwrap_or(0);
    if level != 0 {
        lines.push(format!("{} · {}", ssh_access::level_label(level), s(&row["reason"])));
        for (label, check) in row["network"].as_object().into_iter().flatten() {
            lines.push(format!("线路 {label} · {} · {}", s(&check["status"]), s(&check["detail"])));
        }
        for (peer, check) in row["sessions"].as_object().into_iter().flatten() {
            lines.push(format!("{peer} 的会话 · {} · {}", s(&check["status"]), s(&check["detail"])));
        }
    }
    let mut choices: Vec<(&str, &str)> = Vec::new();
    if me.snapshot["operator"] == true {
        if level == 0 {
            choices.push(("enroll", "登记或编辑"));
        }
        if row["enrolled"] == true {
            if s(&row["kind"]) != "ssh" && level == 0 {
                choices.extend([("rotate", "登记轮换公钥"), ("revoke", "撤销公钥")]);
            }
            if me.snapshot["active"] == true {
                choices.extend([("isolate", "应急隔离"), ("retry", "重试回读")]);
            }
            if level != 0 {
                choices.push(("recover", "可信恢复"));
                if truthy(row.get("network")) {
                    choices.push(("ack", "记录机外回读"));
                }
            }
        }
    }
    if name == crate::config::load_node().name {
        choices.push(("key", "生成或查看本机公钥"));
    }
    let title = s(&row["alias"]);
    drop(me);
    let st2 = st.clone();
    let name = name.to_string();
    cx.push(
        Dialog::new(title, lines)
            .choices(choices.into_iter().map(|(k, l)| (k.to_string(), l.to_string())).collect())
            .on_answer(move |a, cx| {
                if let Answer::Choice(action) = a {
                    device_action(&st2, cx, &name, &action);
                }
            }),
    );
}

fn open_external(st: &Shared, cx: &mut Cx, name: &str) {
    let me = st.borrow();
    let data = &me.snapshot["devices"];
    let row = &data[name];
    let targets: Vec<String> = me.snapshot["matrix"][name]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(t, c)| c["allowed"] == true && t.as_str() != name)
        .map(|(t, _)| s(&data[t]["alias"]))
        .collect();
    let role_label = s(&row["role_label"]);
    let joined = targets.join("、");
    let mut lines = vec![
        format!("外部发起端 · 登记名 {name} · 角色 {}", if role_label.is_empty() { "无" } else { &role_label }),
        format!("可登录：{}", if joined.is_empty() { "无" } else { &joined }),
    ];
    lines.extend(row["keys"].as_array().into_iter().flatten().map(|f| format!("公钥指纹 {}", s(f))));
    let level = row["level"].as_i64().unwrap_or(0);
    if level != 0 {
        lines.push(format!("{} · {}", ssh_access::level_label(level), s(&row["reason"])));
    }
    let mut choices: Vec<(&str, &str)> = Vec::new();
    if me.snapshot["operator"] == true {
        if level == 0 {
            choices.extend([("rotate", "登记轮换公钥"), ("revoke", "撤销其中一把公钥")]);
            if me.snapshot["active"] == true {
                choices.push(("isolate", "应急撤销授权（1 级隔离）"));
            }
        } else {
            choices.push(("recover", "可信恢复"));
        }
        choices.push(("remove", "撤销外部发起端"));
    }
    let title = s(&row["alias"]);
    drop(me);
    let st2 = st.clone();
    let name = name.to_string();
    cx.push(
        Dialog::new(title, lines)
            .choices(choices.into_iter().map(|(k, l)| (k.to_string(), l.to_string())).collect())
            .on_answer(move |a, cx| {
                if let Answer::Choice(action) = a {
                    device_action(&st2, cx, &name, &action);
                }
            }),
    );
}

fn host_keys(v: &str) -> Option<Vec<String>> {
    (!v.is_empty()).then(|| vec![v.to_string()])
}

fn device_action(st: &Shared, cx: &mut Cx, name: &str, action: &str) {
    let row = st.borrow().snapshot["devices"][name].clone();
    let n = name.to_string();
    match action {
        "key" => run_op(
            st,
            cx,
            op(
                || ssh_access::device_key(false).map(|k| Some(Res::new(vec![k])))),
        ),
        "enroll" => {
            let endpoint = row["endpoint"].clone();
            let port = match &endpoint["port"] {
                Value::Null => String::new(),
                p => s(p),
            };
            let fields = vec![
                Field::text("account", "受管登录账户", &s(&row["account"])),
                Field::text("host", "独立管理连接的主机", &s(&endpoint["host"])),
                Field::text("port", "端口（留空沿用配置）", &port),
                Field::text("host-key", "已核对的主机公钥（留空沿用配置）", ""),
                Field::text("public", "发起方专用公钥（可留空）", ""),
            ];
            let lines = vec!["先从独立入口核对目标账户、主机指纹和备用控制台。".into(), "SSH 授权按舰队角色推导，在“机器 › 设备角色”修改角色。".into()];
            form(st, cx, format!("登记 {name}"), lines, fields, move |v| {
                let (account, host, port_text, hk, public) =
                    (v["account"].clone(), v["host"].clone(), v["port"].clone(), v["host-key"].clone(), v["public"].clone());
                let port = if port_text.trim().is_empty() { Some(0) } else { port_text.trim().parse::<i64>().ok().filter(|p| (1..=65535).contains(p)) };
                let n2 = n.clone();
                op(
                    move || match port {
                        Some(port) => ssh_ops::enroll(&n2, &account, &public, &host, port, host_keys(&hk), "/run/keys/authorized_keys"),
                        None => Err(format!("端口应为 1-65535 的整数：{port_text}")),
                    })
            });
        }
        "rotate" => form(
            st,
            cx,
            format!("轮换 {name} 的公钥"),
            vec!["从发起设备运行 hb ssh key --new，粘贴输出的公钥。".into()],
            vec![Field::text("public", "新公钥", "")],
            move |v| {
                let public = v["public"].clone();
                let n2 = n.clone();
                op(move || ssh_ops::rotate(&n2, &public, ""))
            },
        ),
        "revoke" => {
            let choices: Vec<(String, String)> = row["keys"].as_array().into_iter().flatten().map(|k| (s(k), s(k))).collect();
            if !choices.is_empty() {
                let st2 = st.clone();
                cx.push(Dialog::new(format!("撤销 {name} 的公钥"), vec![]).choices(choices).on_answer(move |a, cx| {
                    if let Answer::Choice(key) = a {
                        revoke(&st2, cx, &n, &key);
                    }
                }));
            }
        }
        "retry" => run_op(st, cx, op(move || ssh_ops::apply(false, &n))),
        "remove" => {
            let st2 = st.clone();
            cx.push(
                Dialog::new(
                    format!("撤销外部发起端 {}？", s(&row["alias"])),
                    vec!["删除登记并把公钥指纹记入已撤销名单，各接收端随即撤下它的授权。".into(), "同一把公钥不能再次登记，设备需要生成新密钥。".into()],
                )
                .on_answer(move |_, cx| {
                    let n2 = n.clone();
                    run_op(&st2, cx, op(move || ssh_ops::remove_external(&n2)));
                }),
            );
        }
        "isolate" => isolation(st, cx, name, row["level"].as_i64().unwrap_or(0)),
        "recover" => form(
            st,
            cx,
            format!("恢复 {name}"),
            vec!["从带外入口核对机器身份后，输入规范机器名确认。".into()],
            vec![
                Field::text("verified", "确认机器名", ""),
                Field::text("public", "新的发起方公钥", ""),
                Field::text("host-key", "核对后的新主机公钥（可留空）", ""),
                Field::text("tailnet", "核对后的新 Tailnet 设备 ID（可留空）", ""),
            ],
            move |v| {
                let verified = v["verified"] == n;
                let (public, hk, tailnet) = (v["public"].clone(), v["host-key"].clone(), v["tailnet"].clone());
                let n2 = n.clone();
                op(
                    move || ssh_ops::recover(&n2, &public, &host_keys(&hk).unwrap_or_default(), verified, &tailnet))
            },
        ),
        "ack" => {
            let lines: Vec<(String, String)> = row["network"].as_object().into_iter().flatten().map(|(l, _)| (l.clone(), l.clone())).collect();
            let first = lines.first().map(|l| l.0.clone()).unwrap_or_default();
            let fields = vec![
                Field::select("line", "线路", &first, lines),
                Field::text("evidence", "实际观察到的状态", ""),
                Field::select("phase", "回读阶段", "isolate", vec![("isolate".into(), "隔离".into()), ("restore".into(), "恢复".into())]),
            ];
            form(st, cx, format!("记录 {name} 的机外回读"), vec![], fields, move |v| {
                let (line, evidence, restored) = (v["line"].clone(), v["evidence"].clone(), v["phase"] == "restore");
                let n2 = n.clone();
                let (l2, e2) = (line.clone(), evidence.clone());
                op(move || ssh_ops::acknowledge(&n2, &l2, &e2, restored))
            });
        }
        _ => {}
    }
}

fn revoke(st: &Shared, cx: &mut Cx, name: &str, key: &str) {
    let st2 = st.clone();
    let (n, k) = (name.to_string(), key.to_string());
    cx.push(Dialog::new(format!("撤销 {name} 的公钥？"), vec![key.to_string()]).on_answer(move |_, cx| {
        let (n2, k2) = (n.clone(), k.clone());
        run_op(&st2, cx, op(move || ssh_ops::rotate(&n2, "", &k2)));
    }));
}

fn isolation(st: &Shared, cx: &mut Cx, name: &str, current: i64) {
    // 外部发起端没有可切断的会话和线路，只能撤销授权。
    let external = truthy(st.borrow().snapshot["devices"][name].get("external"));
    let top = if external { 1 } else { 3 };
    let choices: Vec<(String, String)> =
        (1..=3).filter(|l| current <= *l && *l <= top).map(|l| (l.to_string(), format!("{l} 级 · {}", ssh_access::level_label(l)))).collect();
    let st2 = st.clone();
    let n = name.to_string();
    cx.push(Dialog::new(format!("隔离 {name}"), vec![]).choices(choices).on_answer(move |a, cx| {
        let Answer::Choice(value) = a else { return };
        let level: i64 = value.parse().unwrap_or(1);
        let lines = match crate::ssh_cmd::preview_lines(false, &n, level) {
            Ok(lines) => lines,
            Err(e) => {
                cx.error(clean_error(e));
                return;
            }
        };
        let revision = st2.borrow().snapshot["revision"].as_i64().unwrap_or(0);
        let n2 = n.clone();
        form(&st2, cx, format!("确认隔离 {n}"), lines, vec![Field::text("reason", "操作原因", "")], move |v| {
            let reason = v["reason"].clone();
            let r2 = reason.clone();
            op(
                move || ssh_ops::isolate_expected(&n2, level, &r2, revision))
        });
    }));
}

fn add_external(st: &Shared, cx: &mut Cx) {
    if !require_operator(st, cx) {
        return;
    }
    let roles: Vec<(String, String)> = ssh_ops::external_roles(&st.borrow().grants()).into_iter().map(|r| (r.clone(), r)).collect();
    if roles.is_empty() {
        cx.warn("角色目录还没有适合外部发起端的角色");
        return;
    }
    let lines = vec![
        "手机等不装 hb 的设备：在设备上的 SSH 客户端生成 Ed25519 密钥，复制公钥粘贴到下面。".into(),
        "授权按所选角色推导，确认后签名并投递给可登录的接收端。".into(),
    ];
    let first = roles[0].0.clone();
    let fields = vec![
        Field::text("name", "登记名（字母、数字、点、下划线、连字符）", ""),
        Field::text("alias", "显示名（可留空）", ""),
        Field::select("role", "舰队角色", &first, roles),
        Field::text("public", "Ed25519 公钥", ""),
    ];
    form(st, cx, "登记外部发起端".into(), lines, fields, move |v| {
        let (name, alias, public, role) = (v["name"].clone(), v["alias"].clone(), v["public"].clone(), v["role"].clone());
        let (n2, a2, p2, r2) = (name.clone(), alias.clone(), public.clone(), role.clone());
        op(move || ssh_ops::add_external(&n2, &a2, &p2, &[r2]))
    });
}

fn pair_whip(st: &Shared, cx: &mut Cx) {
    if !require_operator(st, cx) {
        return;
    }
    let me = st.borrow();
    let devices = me.devices().clone();
    let targets: Vec<(String, String)> = devices
        .iter()
        .filter(|(_, r)| s(&r["kind"]) == "hf" && !truthy(r.get("external")) && truthy(r.get("enrolled")) && !truthy(r.get("level")))
        .map(|(n, r)| (n.clone(), s(&r["alias"])))
        .collect();
    if targets.is_empty() {
        drop(me);
        cx.warn("还没有可添加到 Whip 的 hb 工作站");
        return;
    }
    let my = crate::config::load_node().name;
    let default = if targets.iter().any(|(n, _)| *n == my) { my } else { targets[0].0.clone() };
    let roles: Vec<(String, String)> = ssh_ops::external_roles(&me.grants()).into_iter().map(|r| (r.clone(), r)).collect();
    drop(me);
    let phones: Vec<&String> = devices.iter().filter(|(_, r)| truthy(r.get("external"))).map(|(n, _)| n).collect();
    let mut second = "已登记的手机填原登记名。扫码生成的新公钥只授权登录这次选中的工作站。".to_string();
    if !phones.is_empty() {
        second += &format!("已登记：{}", phones.iter().map(|n| s(&devices[n.as_str()]["alias"])).collect::<Vec<_>>().join("、"));
    }
    let lines = vec!["手机上的 Whip 扫码后提交自己的公钥，在这里核对校验码批准，公钥按角色签名登记并投递。".into(), second];
    let default_name = if phones.len() == 1 { s(&devices[phones[0].as_str()]["alias"]) } else { String::new() };
    let mut fields = vec![
        Field::text("name", "登记名或已登记手机的显示名", &default_name),
        Field::text("alias", "显示名（留空用 Whip 报上的设备名）", ""),
        Field::select("target", "要添加到 Whip 的工作站", &default, targets),
        Field::text("herdr", "Herdr 会话（留空用目标机上正在使用的会话）", ""),
    ];
    if !roles.is_empty() {
        let first = roles[0].0.clone();
        fields.push(Field::select("role", "新登记时的舰队角色", &first, roles));
    }
    let st2 = st.clone();
    cx.push(Dialog::new("扫码登记手机（Whip）", lines).fields(fields).on_answer(move |a, cx| {
        if let Answer::Values(v) = a {
            let role = v.get("role").filter(|r| !r.is_empty()).cloned().unwrap_or_else(|| "mobile".into());
            cx.push(WhipPair::start(st2.clone(), json!({"name": v["name"], "target": v["target"], "role": role, "alias": v["alias"], "herdr": v["herdr"].trim()})));
        }
    }));
}

fn credentials(st: &Shared, cx: &mut Cx) {
    form(
        st,
        cx,
        "运维凭据".into(),
        vec!["令牌用独立的 age 身份加密后推送到配置仓库。".into()],
        vec![Field::text("name", "凭据名称", "tailscale"), Field::text("token", "管理令牌", "").password()],
        |v| {
            let (name, token) = (v["name"].clone(), v["token"].clone());
            let (n2, t2) = (name.clone(), token.clone());
            op(
                move || {
                    ssh_ops::secret_recipient(true)?;
                    ssh_ops::set_secret(&n2, &t2)
                })
        },
    );
}

fn sync(st: &Shared, cx: &mut Cx) {
    if !require_operator(st, cx) {
        return;
    }
    let preview = match ssh_ops::sync(false, "") {
        Ok(Some(res)) => res,
        Ok(None) => Res::with(vec![ssh_ops::LEDGER_UNUSUAL.into()], false),
        Err(e) => {
            cx.error(clean_error(e));
            return;
        }
    };
    let mut lines = preview.lines;
    if lines.last().is_some_and(|l| l.starts_with("预览完成")) {
        lines.pop();
        let st2 = st.clone();
        cx.push(Dialog::new("按角色同步 SSH 授权", lines).on_answer(move |_, cx| {
            run_op(&st2, cx, op(|| ssh_ops::sync(true, "")));
        }));
    } else {
        cx.push(Dialog::info("按角色同步 SSH 授权", lines));
    }
}

fn apply(st: &Shared, cx: &mut Cx) {
    let (initialized, problem, active) = {
        let me = st.borrow();
        (me.snapshot["initialized"] == true, s(&me.snapshot["problem"]), me.snapshot["active"] == true)
    };
    if !initialized {
        if !problem.is_empty() {
            cx.warn(problem);
            return;
        }
        let st2 = st.clone();
        cx.push(Dialog::new("初始化运维端", vec!["在健康的运维电脑生成独立签名和管理连接密钥。".into()]).on_answer(move |_, cx| {
            run_op(&st2, cx, op(ssh_ops::init));
        }));
        return;
    }
    if !require_operator(st, cx) {
        return;
    }
    let choices: Vec<(String, String)> = if active {
        vec![("apply".into(), "重新分发并回读".into())]
    } else {
        vec![("apply".into(), "暂存授权".into()), ("activate".into(), "启用矩阵并撤下旧授权".into())]
    };
    let st2 = st.clone();
    cx.push(Dialog::new("策略操作", vec![]).choices(choices).on_answer(move |a, cx| {
        let Answer::Choice(value) = a else { return };
        let activate = value == "activate";
        let preview = match crate::ssh_cmd::preview_lines(activate, "", 1) {
            Ok(lines) => lines,
            Err(e) => {
                cx.error(clean_error(e));
                return;
            }
        };
        let st3 = st2.clone();
        cx.push(Dialog::new("应用 SSH 策略", preview).on_answer(move |_, cx| {
            run_op(&st3, cx, op(move || ssh_ops::apply(activate, "")));
        }));
    }));
}

fn run_management(st: &Shared, cx: &mut Cx, key: &str) {
    match key {
        "devices" => pick_device(st, cx),
        "init" | "apply" => apply(st, cx),
        "sync" => sync(st, cx),
        "credentials" => credentials(st, cx),
        "whip" => pair_whip(st, cx),
        "external" => add_external(st, cx),
        _ => {}
    }
}

fn open_heading(st: &Shared, cx: &mut Cx, name: &str, source: bool) {
    let (expanded, in_rows, in_cols, device) = {
        let me = st.borrow();
        (me.expanded.is_some(), me.rows.iter().any(|r| r == name), me.columns.iter().any(|c| c == name), me.devices().contains_key(name))
    };
    if !expanded && (if source { in_rows } else { in_cols }) {
        let roles = if source { (name.to_string(), String::new()) } else { (String::new(), name.to_string()) };
        show_section(st, cx, "machines", roles);
    } else if expanded && device {
        open_device(st, cx, name);
    }
}

fn select_cell(st: &Shared, cx: &mut Cx) {
    let (pair, expanded) = {
        let me = st.borrow();
        (me.selection(), me.expanded.is_some())
    };
    let Some((source, target)) = pair else { return };
    if !expanded {
        show_section(st, cx, "machines", (source, target));
        return;
    }
    // 授权完全由角色决定，单元格只查看机器详情。
    let enrolled = st.borrow().snapshot["devices"][&target]["enrolled"] == true;
    open_device(st, cx, if enrolled { &source } else { &target });
}

fn activate_spot(st: &Shared, cx: &mut Cx) {
    let (spot, row, col) = {
        let me = st.borrow();
        (me.spot, me.rows.get(me.row).cloned(), me.columns.get(me.col).cloned())
    };
    match spot {
        Spot::Header => {
            if let Some(c) = col {
                open_heading(st, cx, &c, false);
            }
        }
        Spot::Label => {
            if let Some(r) = row {
                open_heading(st, cx, &r, true);
            }
        }
        Spot::Cell => select_cell(st, cx),
    }
}

// ---- 页面 ----

impl SshPage {
    #[cfg(test)]
    fn fixture(snapshot: Value) -> SshPage {
        let mut st = St::new(true);
        st.snapshot = snapshot;
        st.render();
        SshPage { st: Rc::new(RefCell::new(st)) }
    }

    fn draw_grid(&self, buf: &mut Buffer, area: Rect) {
        let mut me = self.st.borrow_mut();
        me.grid_area = area;
        if area.height == 0 || me.rows.is_empty() && me.columns.is_empty() {
            return;
        }
        let labels: Vec<String> = (0..me.rows.len()).map(|r| me.label_text(r)).collect();
        let headers: Vec<String> = (0..me.columns.len()).map(|c| me.header_text(c)).collect();
        let cells: Vec<Vec<(String, Style)>> = (0..me.rows.len()).map(|r| (0..me.columns.len()).map(|c| me.cell(r, c)).collect()).collect();
        let label_w = labels.iter().map(|l| ui::sw(l)).max().unwrap_or(0) as u16 + 2;
        let widths: Vec<u16> = (0..me.columns.len())
            .map(|c| (cells.iter().map(|row| ui::sw(&row[c].0)).max().unwrap_or(0).max(ui::sw(&headers[c])) as u16) + 2)
            .collect();
        // 水平滚动：光标列可见
        let room = area.width.saturating_sub(label_w);
        if me.col < me.hscroll {
            me.hscroll = me.col;
        }
        while me.hscroll < me.col && widths[me.hscroll..=me.col].iter().sum::<u16>() > room {
            me.hscroll += 1;
        }
        let body_h = area.height.saturating_sub(1) as usize;
        let top = if me.row >= body_h { me.row + 1 - body_h } else { 0 };
        me.label_w = label_w;
        let under = Style::default().add_modifier(Modifier::UNDERLINED);
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let mut col_x = Vec::new();
        let mut x = area.x + label_w;
        for c in me.hscroll..me.columns.len() {
            if x >= area.right() {
                break;
            }
            let w = widths[c];
            col_x.push((x, c as u16));
            let st = if me.spot == Spot::Header && me.col == c { under.patch(rev) } else { under.add_modifier(Modifier::BOLD) };
            put(buf, x + 1, area.y, &headers[c], st, (w - 2).min(area.right().saturating_sub(x + 1)) as usize);
            x += w;
        }
        for (i, r) in (top..me.rows.len()).take(body_h).enumerate() {
            let y = area.y + 1 + i as u16;
            let st = if me.spot == Spot::Label && me.row == r { under.patch(rev) } else { under };
            put(buf, area.x + 1, y, &labels[r], st, (label_w - 2) as usize);
            let mut x = area.x + label_w;
            for c in me.hscroll..me.columns.len() {
                if x >= area.right() {
                    break;
                }
                let w = widths[c];
                let (text, style) = &cells[r][c];
                let sel = me.spot == Spot::Cell && me.row == r && me.col == c;
                let style = if sel { style.add_modifier(Modifier::REVERSED) } else { *style };
                if sel {
                    put(buf, x, y, &" ".repeat(w as usize), style, area.right().saturating_sub(x) as usize);
                }
                put(buf, x + 1, y, text, style, (w - 2).min(area.right().saturating_sub(x + 1)) as usize);
                x += w;
            }
        }
        me.col_x = col_x;
    }

    fn grid_key(&self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let mut me = self.st.borrow_mut();
        let (nr, nc) = (me.rows.len(), me.columns.len());
        match k.code {
            KeyCode::Up => match me.spot {
                Spot::Cell if me.row == 0 => me.spot = Spot::Header,
                Spot::Cell | Spot::Label => me.row = me.row.saturating_sub(1),
                Spot::Header => {}
            },
            KeyCode::Down => match me.spot {
                Spot::Header => me.spot = Spot::Cell,
                _ => me.row = (me.row + 1).min(nr.saturating_sub(1)),
            },
            KeyCode::Left => match me.spot {
                Spot::Cell if me.col == 0 => me.spot = Spot::Label,
                Spot::Cell | Spot::Header => me.col = me.col.saturating_sub(1),
                Spot::Label => {}
            },
            KeyCode::Right => match me.spot {
                Spot::Label => me.spot = Spot::Cell,
                _ => me.col = (me.col + 1).min(nc.saturating_sub(1)),
            },
            KeyCode::Home => me.col = 0,
            KeyCode::End => me.col = nc.saturating_sub(1),
            KeyCode::PageUp => me.row = me.row.saturating_sub(10),
            KeyCode::PageDown => me.row = (me.row + 10).min(nr.saturating_sub(1)),
            KeyCode::Enter => {
                drop(me);
                activate_spot(&self.st, cx);
            }
            _ => return false,
        }
        true
    }
}

impl Layer for SshPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        if area.height < 3 {
            return;
        }
        let (section, state, info) = {
            let me = self.st.borrow();
            let info = if !matches!(me.section, "operations" | "live") && me.has() { me.info() } else { String::new() };
            (me.section, me.state_text.clone(), info)
        };
        let width = area.width.saturating_sub(2);
        let mut y = area.y;
        put(buf, area.x + 1, y, keys_of(section), ui::dim(), width as usize);
        y += 1;
        for line in state.split('\n').flat_map(|l| ui::wrap(l, width as usize)) {
            if y >= area.bottom() {
                break;
            }
            put(buf, area.x + 1, y, &line, Style::default(), width as usize);
            y += 1;
        }
        if section == "live" {
            let rect = Rect { x: area.x + 1, y, width, height: area.bottom().saturating_sub(y) };
            let mut me = self.st.borrow_mut();
            me.grid_area = rect;
            let top = me.menu.cursor.saturating_add(1).saturating_sub(rect.height as usize);
            let view = ui::Menu { items: me.menu.items.iter().skip(top).take(rect.height as usize).cloned().collect(),
                cursor: me.menu.cursor.saturating_sub(top) };
            view.draw(buf, rect);
            return;
        }
        if section == "operations" {
            let rect = Rect { x: area.x + 1, y, width, height: area.bottom().saturating_sub(y) };
            self.st.borrow().menu.draw(buf, rect);
            self.st.borrow_mut().grid_area = rect;
            return;
        }
        let info_lines: Vec<String> = info.split('\n').flat_map(|l| ui::wrap(l, width as usize)).collect();
        let info_h = (info_lines.len() as u16).max(2);
        let grid = Rect { x: area.x, y, width: area.width, height: area.bottom().saturating_sub(y + info_h) };
        self.draw_grid(buf, grid);
        let mut y = grid.bottom();
        for line in info_lines {
            put(buf, area.x + 1, y, &line, Style::default(), width as usize);
            y += 1;
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let section = self.st.borrow().section;
        if section == "live" && k.code != KeyCode::Esc {
            return match k.code {
                KeyCode::Enter => { open_live(&self.st, cx); true }
                KeyCode::Char('r') if k.modifiers.is_empty() => { self.st.borrow_mut().reload(); true }
                _ if !self.st.borrow().menu.items.is_empty() => self.st.borrow_mut().menu.key(k),
                _ => false,
            };
        }
        match k.code {
            KeyCode::Esc => {
                let back = {
                    let me = self.st.borrow();
                    me.section == "machines" && me.expanded.as_ref().is_some_and(|(a, b)| !a.is_empty() || !b.is_empty())
                };
                if back {
                    show_section(&self.st, cx, "roles", Default::default());
                } else {
                    cx.acts.push(Act::PrevTab);
                }
                return true;
            }
            KeyCode::Char('d') if k.modifiers.is_empty() => {
                let (pair, expanded) = {
                    let me = self.st.borrow();
                    (me.selection(), me.expanded.is_some())
                };
                match pair {
                    Some((source, _)) if expanded => open_device(&self.st, cx, &source),
                    _ => pick_device(&self.st, cx),
                }
                return true;
            }
            _ => {}
        }
        if section == "operations" {
            if k.code == KeyCode::Enter {
                let key = self.st.borrow().menu.current().map(str::to_string);
                if let Some(key) = key {
                    run_management(&self.st, cx, &key);
                }
                return true;
            }
            return self.st.borrow_mut().menu.key(k) || matches!(k.code, KeyCode::Home | KeyCode::End);
        }
        self.grid_key(k, cx)
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, cx: &mut Cx) {
        let section = self.st.borrow().section;
        if section == "live" {
            let mut me = self.st.borrow_mut();
            let a = me.grid_area;
            if x >= a.x && x < a.right() && y >= a.y && y < a.bottom() {
                let top = me.menu.cursor.saturating_add(1).saturating_sub(a.height as usize);
                let i = top + (y - a.y) as usize;
                if i < me.live_rows.len() { me.menu.cursor = i; }
            }
            return;
        }
        if section == "operations" {
            let area = self.st.borrow().grid_area;
            let hit = self.st.borrow().menu.row_at(area, y);
            if let Some(i) = hit {
                self.st.borrow_mut().menu.cursor = i;
                let key = self.st.borrow().menu.current().map(str::to_string);
                if let Some(key) = key {
                    run_management(&self.st, cx, &key);
                }
            }
            return;
        }
        // 单击直接打开：表头、行名与单元格。
        let spot = {
            let mut me = self.st.borrow_mut();
            let a = me.grid_area;
            if x < a.x || x >= a.right() || y < a.y || y >= a.bottom() || me.rows.is_empty() {
                return;
            }
            let body_h = a.height.saturating_sub(1) as usize;
            let top = if me.row >= body_h { me.row + 1 - body_h } else { 0 };
            let col = me.col_x.iter().rev().find(|(cx0, _)| x >= *cx0).map(|(_, c)| *c as usize);
            if y == a.y {
                let Some(c) = col.filter(|_| x >= a.x + me.label_w) else { return };
                me.col = c;
                me.spot = Spot::Header;
            } else {
                let r = top + (y - a.y - 1) as usize;
                if r >= me.rows.len() {
                    return;
                }
                me.row = r;
                if x < a.x + me.label_w {
                    me.spot = Spot::Label;
                } else if let Some(c) = col {
                    me.col = c;
                    me.spot = Spot::Cell;
                } else {
                    return;
                }
            }
            me.spot
        };
        let _ = spot;
        activate_spot(&self.st, cx);
    }

    fn tick(&mut self, cx: &mut Cx) {
        let mut me = self.st.borrow_mut();
        if let Some(done) = me.live.as_ref().and_then(|b| b.poll()) {
            me.live = None;
            if me.section == "live" {
                match done {
                    Ok(snapshot) => {
                        me.state_text = format!("{} 条 SSH 会话", snapshot.rows.len());
                        let errors = snapshot.errors.into_iter().map(ui::Item::Header);
                        if errors.len() != 0 {
                            me.state_text.push_str("（部分设备读取失败，见列表末尾）");
                        }
                        me.live_rows = snapshot.rows;
                        me.menu = ui::Menu::new(me.live_rows.iter().enumerate().map(|(i, r)| ui::Item::Choice {
                            key: i.to_string(), label: crate::ssh_live::label(r), enabled: true,
                        }).chain(errors).collect());
                    }
                    Err(e) => me.state_text = e,
                }
            }
        }
        if let Some(done) = me.loading.as_ref().and_then(|b| b.poll()) {
            me.loading = None;
            match done {
                Ok(snapshot) if me.section != "live" => me.set_snapshot(snapshot),
                Ok(_) => {},
                Err(e) => me.state_text = e,
            }
        }
        if let Some(res) = me.running.as_ref().and_then(|b| b.poll()) {
            me.running = None;
            me.busy = false;
            me.reload();
            drop(me);
            cx.push(Dialog::info("SSH 操作结果", res.lines));
        }
    }
}

impl Page for SshPage {
    fn set_mode(&mut self, mode: &str, cx: &mut Cx) {
        let section = match mode {
            "machines" => "machines",
            "operations" => "operations",
            "live" => "live",
            _ => "roles",
        };
        if section != self.st.borrow().section {
            show_section(&self.st, cx, section, Default::default());
            // show_section 发出的 Show 与看板此刻的切换相同，去掉避免重复。
            cx.acts.retain(|a| !matches!(a, Act::Show(_)));
        }
    }
    fn focus(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        self.st.borrow_mut().reload();
    }
    fn keys(&self) -> String {
        keys_of(self.st.borrow().section).into()
    }
}

// ---- Whip 扫码配对 ----

const KEYS_WAITING: &str = "用手机 Whip 新建主机时选扫码  Esc 取消配对";
const KEYS_DECIDE: &str = "Enter 批准  n 拒绝（配对码仍有效）  Esc 取消配对";
const KEYS_DONE: &str = "Esc 返回";

/// 配对流程（whip::Pairing），在后台线程执行；事件经 `tx` 送回，批准或拒绝从 `decisions` 读取。
fn whip_session(args: Value, tx: std::sync::mpsc::Sender<Value>, decisions: std::sync::mpsc::Receiver<String>, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use crate::whip::{self, Pairing};
    let emit = |v: Value| {
        let _ = tx.send(v);
    };
    let mut p = Pairing::new(&s(&args["name"]), &s(&args["target"]), vec![s(&args["role"])], &s(&args["alias"]), "", whip::DEFAULT_TTL);
    p.cancel = cancel;
    p.herdr_session = s(&args["herdr"]);
    let code = match p.start() {
        Ok(c) => c,
        Err(e) => return emit(json!({"event": "error", "message": e})),
    };
    let ttl = p.info.get("ttl").and_then(Value::as_i64).unwrap_or(whip::DEFAULT_TTL);
    let intro = format!(
        "{} · {}@{}:{} · {}内有效\n主机公钥 {}\n{}",
        p.info_text("alias"),
        p.info_text("user"),
        p.info_text("address"),
        p.info_text("port"),
        whip::ttl_label(ttl),
        p.info_text("host_key"),
        p.info_text("herdr_hint")
    );
    emit(json!({"event": "ready", "code": code, "intro": intro}));
    let mut ok = false;
    loop {
        let request = match p.wait() {
            Ok(r) => r,
            Err(e) => {
                p.lines.push(e);
                emit(json!({"event": "lines", "lines": std::mem::take(&mut p.lines)}));
                break;
            }
        };
        let lines = std::mem::take(&mut p.lines);
        let request = match request {
            Some(r) if r.state != "present" => r,
            other => {
                ok = other.is_some();
                emit(json!({"event": "lines", "lines": lines}));
                break;
            }
        };
        let text = format!("{}\n公钥 {}\n校验码 {}（与手机屏幕上一致才批准）", p.request_summary(&request), request.fingerprint, request.code);
        emit(json!({"event": "request", "lines": lines, "text": text}));
        match decisions.recv().as_deref() {
            Ok("approve") => {
                emit(json!({"event": "registering", "text": format!("正在签名登记 {} 并投递授权…", p.name)}));
                ok = p.approve(&request);
                emit(json!({"event": "lines", "lines": std::mem::take(&mut p.lines)}));
                break;
            }
            Ok("reject") => {
                p.reject(&request);
                emit(json!({"event": "rejected", "lines": std::mem::take(&mut p.lines)}));
            }
            _ => break,
        }
    }
    p.close();
    emit(json!({"event": "done", "ok": ok}));
}

pub struct WhipPair {
    st: Shared,
    state: &'static str,
    keys: &'static str,
    status: String,
    intro: String,
    qr: Vec<Vec<bool>>,
    history: Vec<String>,
    events: Option<Stream<Value>>,
    decisions: Option<std::sync::mpsc::Sender<String>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl WhipPair {
    fn start(st: Shared, args: Value) -> WhipPair {
        let target = s(&args["target"]);
        let mut me = WhipPair {
            st,
            state: "starting",
            keys: KEYS_DONE,
            status: format!("正在 {target} 上开启配对会话…"),
            intro: String::new(),
            qr: vec![],
            history: vec![],
            events: None,
            decisions: None,
            cancel: Default::default(),
        };
        let (decide, decisions) = std::sync::mpsc::channel();
        me.decisions = Some(decide);
        let cancel = me.cancel.clone();
        me.events = Some(app::stream(move |tx| whip_session(args, tx, decisions, cancel)));
        me
    }

    fn send(&mut self, word: &str) {
        if let Some(tx) = self.decisions.as_ref() {
            let _ = tx.send(word.to_string());
        }
    }

    /// 中断等待：配对线程随即关闭目标机会话，撤下临时授权。
    fn interrupt(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn lines(v: &Value) -> Vec<String> {
        v["lines"].as_array().into_iter().flatten().map(s).collect()
    }
}

impl Drop for WhipPair {
    fn drop(&mut self) {
        if self.state != "done" {
            self.send("cancel");
            self.interrupt();
        }
    }
}

impl Layer for WhipPair {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let center = |buf: &mut Buffer, y: u16, text: &str, style: Style| {
            let w = ui::sw(text) as u16;
            let x = area.x + area.width.saturating_sub(w) / 2;
            put(buf, x, y, text, style, area.width as usize);
        };
        let mut y = area.y;
        center(buf, y, self.keys, ui::dim());
        y += 1;
        for line in self.status.split('\n').flat_map(|l| ui::wrap(l, area.width as usize)) {
            if y >= area.bottom() {
                break;
            }
            center(buf, y, &line, Style::default());
            y += 1;
        }
        y += 1;
        if self.qr.is_empty() {
            return;
        }
        let w = self.qr[0].len() as u16;
        let x0 = area.x + area.width.saturating_sub(w) / 2;
        let blank = vec![false; self.qr[0].len()];
        let color = |v: bool| if v { Color::Rgb(0, 0, 0) } else { Color::Rgb(255, 255, 255) };
        for row in (0..self.qr.len()).step_by(2) {
            if y >= area.bottom() {
                break;
            }
            let top = &self.qr[row];
            let bottom = self.qr.get(row + 1).unwrap_or(&blank);
            for (i, (&upper, &lower)) in top.iter().zip(bottom).enumerate() {
                let x = x0 + i as u16;
                if x >= area.right() {
                    break;
                }
                let glyph = if upper == lower { " " } else { "▀" };
                buf[(x, y)].set_symbol(glyph).set_style(Style::default().fg(color(upper)).bg(color(lower)));
            }
            y += 1;
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter | KeyCode::Char('n') if self.state == "deciding" => {
                self.state = "decided";
                self.send(if k.code == KeyCode::Enter { "approve" } else { "reject" });
            }
            KeyCode::Esc => {
                if self.state == "registering" {
                    cx.warn("正在登记，完成后再返回");
                    return true;
                }
                if matches!(self.state, "deciding" | "decided") {
                    self.send("cancel");
                } else if self.state != "done" {
                    // 中断等待：辅助进程的 finally 关闭目标机会话，撤下临时授权。
                    self.interrupt();
                }
                self.state = "done";
                cx.pop();
                self.st.borrow_mut().reload();
            }
            _ => {}
        }
        true
    }

    fn tick(&mut self, _cx: &mut Cx) {
        let Some(events) = self.events.as_ref() else { return };
        for ev in events.drain() {
            match ev["event"].as_str().unwrap_or("") {
                "error" => {
                    self.state = "done";
                    self.keys = KEYS_DONE;
                    self.status = format!("无法开启配对：{}", s(&ev["message"]));
                }
                "ready" => {
                    self.state = "waiting";
                    self.keys = KEYS_WAITING;
                    self.intro = s(&ev["intro"]);
                    self.status = self.intro.clone();
                    self.qr = crate::qr::matrix(&s(&ev["code"])).unwrap_or_default();
                }
                "request" => {
                    self.history.extend(Self::lines(&ev));
                    let mut shown: Vec<String> = self.history.iter().rev().take(3).rev().cloned().collect();
                    shown.push(s(&ev["text"]));
                    self.state = "deciding";
                    self.keys = KEYS_DECIDE;
                    self.status = shown.join("\n");
                }
                "registering" => {
                    self.state = "registering";
                    self.keys = "登记中，请稍候…";
                    self.status = s(&ev["text"]);
                }
                "rejected" => {
                    self.history.extend(Self::lines(&ev));
                    self.state = "waiting";
                    self.keys = KEYS_WAITING;
                    self.status = format!("{}\n{}", self.intro, self.history.last().cloned().unwrap_or_default());
                }
                "lines" => self.history.extend(Self::lines(&ev)),
                "done" => {
                    self.state = "done";
                    self.keys = KEYS_DONE;
                    let result = if ev["ok"] == true { "配对完成" } else { "配对未完成" };
                    self.status = std::iter::once(result.to_string()).chain(self.history.iter().cloned()).collect::<Vec<_>>().join("\n");
                    self.qr.clear();
                }
                "exit" if self.state != "done" => {
                    // 辅助进程异常退出：说明放进状态区。
                    self.state = "done";
                    self.keys = KEYS_DONE;
                    let err = s(&ev["error"]);
                    self.status = format!("配对未完成{}", if err.is_empty() { String::new() } else { format!("\n{err}") });
                    self.qr.clear();
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::app::Host;
    use crate::board::select::screen_text;
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};

    fn snapshot() -> Value {
        let receipt = json!({"status": "已验证", "detail": "回读一致"});
        let dev = |alias: &str, roles: Value, external: bool| {
            json!({"alias": alias, "enrolled": true, "external": external, "roles": roles, "workspace": null,
                   "role_label": "workstation", "account": if external { "" } else { "agent" }, "keys": ["SHA256:aaa"], "kind": "hf",
                   "endpoint": null, "level": 0, "receipt": receipt, "network": {}, "sessions": {}})
        };
        let devices = json!({
            "box": dev("box", json!(["workstation"]), false),
            "mac-arm": dev("mac", json!(["workstation"]), false),
            "phone": dev("手机", json!(["mobile"]), true),
        });
        let mut matrix = serde_json::Map::new();
        for a in ["box", "mac-arm", "phone"] {
            let mut row = serde_json::Map::new();
            for b in ["box", "mac-arm", "phone"] {
                row.insert(b.into(), json!({"allowed": a != b && b != "phone", "reason": "角色授权", "account": "agent", "status": "已验证"}));
            }
            matrix.insert(a.into(), Value::Object(row));
        }
        json!({"initialized": true, "active": true, "revision": 7, "operator": true, "devices": devices, "matrix": matrix,
               "grants": {"mobile": ["workstation"], "workstation": ["*"]}, "grants_drift": false, "problem": ""})
    }

    fn host() -> Host {
        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-ssh").then(|| Box::new(SshPage::fixture(snapshot())) as Box<dyn Page>)
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-ssh");
        let mut cx = Cx::default();
        board.start("ssh-roles", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        host
    }

    fn draw(host: &mut Host) -> String {
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, 30));
        host.draw(&mut buf);
        screen_text(&buf)
    }

    #[test]
    fn roles_matrix_expand_and_back() {
        let mut host = host();
        let text = draw(&mut host);
        assert!(text.contains(KEYS_ROLES), "{text}");
        assert!(text.contains("SSH 策略 7 · 已启用 · 已纳管 3/3 台"), "{text}");
        assert!(text.contains("全部受管机器") && text.contains("自己的工作区来源") && text.contains("workstation"), "{text}");
        assert!(text.contains("mobile → 全部受管机器 · 回车或单击展开对应机器"), "{text}");
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        // 第二行 workstation → 全部：Enter 展开到全部机器
        key(&mut host, KeyCode::Down);
        key(&mut host, KeyCode::Enter);
        let text = draw(&mut host);
        assert!(text.contains(KEYS_MACHINES), "{text}");
        assert!(text.contains("workstation → 全部受管机器"), "{text}");
        assert!(text.contains("mac → box / agent"), "{text}");
        assert!(text.contains(" mac  允许 "), "{text}");
        // 手机不作为接收列
        assert!(!text.lines().any(|l| l.contains("手机") && l.contains("box") && l.contains("mac")), "{text}");
        // d 打开机器详情，Esc 关闭
        key(&mut host, KeyCode::Char('d'));
        let text = draw(&mut host);
        assert!(text.contains("登录账户 agent · workstation") && text.contains("▶ 应急隔离"), "{text}");
        key(&mut host, KeyCode::Esc);
        // Esc 回角色矩阵
        key(&mut host, KeyCode::Esc);
        assert!(draw(&mut host).contains(KEYS_ROLES));
        // ] 切到管理操作
        key(&mut host, KeyCode::Char(']'));
        key(&mut host, KeyCode::Char(']'));
        let text = draw(&mut host);
        assert!(text.contains("▶ 按角色同步授权") && text.contains("▶ 登记外部发起端（手机、平板）"), "{text}");
        // 拖选只复制，不打开任何弹层
        let y = text.lines().position(|l| l.contains("按角色同步授权")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 12, y + 1);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 12, y + 1);
        assert!(host.layers.is_empty());
        assert!(host.sel.text(&host.screen).contains("按角色同步授权"));
    }

    #[test]
    fn row_label_opens_machines_by_role() {
        let mut host = host();
        draw(&mut host);
        let key = |host: &mut Host, code: KeyCode| host.key(KeyEvent::from(code));
        key(&mut host, KeyCode::Left); // 行名 mobile
        key(&mut host, KeyCode::Enter);
        let text = draw(&mut host);
        assert!(text.contains("mobile → 全部"), "{text}");
        // 行只有手机
        assert!(text.contains("手机"), "{text}");
        // 外部发起端详情
        key(&mut host, KeyCode::Char('d'));
        let text = draw(&mut host);
        assert!(text.contains("外部发起端 · 登记名 phone · 角色 workstation"), "{text}");
        assert!(text.contains("可登录：box、mac") && text.contains("▶ 撤销外部发起端"), "{text}");
    }
}
