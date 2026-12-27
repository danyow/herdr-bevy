//! 机器设置页、添加机器，以及机器操作的执行步骤。
//!
//! 设置页：[x] 勾选组件、角色与开关、维护、连接方式钉选与跳板策略，下方实时列出“应用后将依次执行”的步骤；
//! 按 a 或选“应用”后逐步执行并显示日志（重装时先弹出指纹核对），完成后重读机器信息并重建选项。
//! 步骤由 pystream 编排、逐行回传，日志同时写入 ops.log（前缀 `[机器]`）：接入、Herdr、tailscale、升级、提权与重装调用
//! 子进程 `hb fleet …`/`hb tailscale up`（指纹核对的提示转成确认），维护、跳板策略、开关与钉选线路在本进程内完成。

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::{Value, json};

use super::app::{self, Bg, Cx, Layer};
use super::fleetdata::{self, Inv};
use super::choices::{self as forms, Choice, Choices, Confirm, Event, Kind};
use super::machines::jump_summary;
use super::pystream::{self, Msg, PyRun};
use super::ui::{self, put};
use crate::config::{self, Fleet, truthy};

pub fn inv_json(inv: &Inv) -> Value {
    json!({"machine": inv.machine, "ok": inv.ok, "error": inv.error, "data": Value::Object(inv.data.clone())})
}

/// provision 将执行的步骤（node_install::provision）。
pub fn plan(inv: &Inv, herdr: bool, promote: bool) -> Vec<String> {
    // 节点从发布仓库下载 hb（node_install.rs）。
    let mut steps = vec!["安装或更新 hb（节点从发布仓库下载并校验 SHA256）".to_string()];
    if !inv.machine.is_empty() && !inv.data.get("node").is_some_and(truthy) {
        steps.push(format!("登记为节点 {}，分发舰队配置，生成 shell.sh 与 agent hook", inv.machine));
    }
    if herdr && !inv.has("herdr") {
        steps.push("安装 Herdr TUI（herdr.dev/install.sh）".into());
    }
    if promote {
        steps.push("提权为控制端：Herdr default_shell、守护进程、插件、hc 网格".into());
    }
    if !inv.machine.is_empty() && crate::ssh_access::policy_path().is_file() {
        steps.push("接入舰队 SSH 授权：固定签名公钥、安装运维连接公钥并暂存投递（需在运维端）".into());
    }
    steps
}

const SWITCHES: [(&str, &str); 3] = [("yolo", "YOLO（自动免审批）"), ("restore", "重启后自动恢复会话"), ("hc_wrap", "不在 hc 中启动时自动放进 hc")];

fn label_of(table: &[(&str, &str)], key: &str) -> String {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()).unwrap_or_else(|| key.to_string())
}

/// 按字符数补齐。
fn ljust(s: &str, n: usize) -> String {
    let len = s.chars().count();
    format!("{s}{}", " ".repeat(n.saturating_sub(len)))
}

fn ops_log_file() -> String {
    crate::paths::state_dir().join("ops.log").to_string_lossy().into_owned()
}

pub struct Settings {
    machine: String,
    inv: Inv,
    fleet: Option<Fleet>,
    node_name: Option<String>,
    choices: Choices,
    running: bool,
    lines: Vec<String>,
    log: ui::TextBox,
    log_focus: bool,
    route_initial: String,
    jump_entry_initial: String,
    jump_egress_initial: String,
    plan_text: String,
    run: Option<PyRun>,
    refreshing: Option<Bg<Inv>>,
    scroll: u16,
    view: Rect,
    choices_y: u16,
}

impl Settings {
    pub fn new(machine: &str, inv: Inv, reinstall: bool) -> Settings {
        let fleet = config::load_fleet().ok();
        let me = config::load_node().name;
        let node_name = fleet.as_ref().and_then(|f| if machine.is_empty() { f.node(&me) } else { f.node_by_hc(machine) }).map(|n| n.name.clone());
        let mut s = Settings {
            machine: machine.to_string(),
            inv,
            fleet,
            node_name,
            choices: Choices::new(vec![]),
            running: false,
            lines: Vec::new(),
            log: ui::TextBox::default(),
            log_focus: false,
            route_initial: String::new(),
            jump_entry_initial: String::new(),
            jump_egress_initial: String::new(),
            plan_text: String::new(),
            run: None,
            refreshing: None,
            scroll: 0,
            view: Rect::default(),
            choices_y: 0,
        };
        let items = s.items();
        s.choices = Choices::new(items);
        s.sync_enabled();
        if reinstall {
            // 添加机器后预选“接入 / 重装后重新接入”。
            s.choices.set_value("reinstall", true);
        }
        s.update_plan();
        s
    }

    fn node(&self) -> Option<&config::Node> {
        let name = self.node_name.as_ref()?;
        self.fleet.as_ref()?.node(name)
    }

    fn maintenance_items(&self) -> Vec<Choice> {
        if self.node_name.is_none() {
            return vec![];
        }
        let on = self.node().is_some_and(|n| n.raw.get("maintenance").is_some_and(truthy));
        vec![
            forms::header("维护"),
            forms::check("maintenance", "维护中（重装或停机期间暂停所有控制端对它的连接与同步，避免卡住）", on),
            forms::check("reinstall", "接入 / 重装后重新接入：新机器或重装后使用（核对主机指纹 → 连接 → 安装 hb → 接入 → tailscale）", false),
        ]
    }

    fn route_items(&mut self) -> Vec<Choice> {
        let (Some(fleet), Some(nd)) = (self.fleet.clone(), self.node().cloned()) else { return vec![] };
        if !crate::routes::has_routing(&nd) {
            return vec![];
        }
        let state = crate::routes::State::load();
        let entry = state.entry(&nd.name);
        let routes = crate::routes::routes_here(&fleet, &nd);
        let current = crate::routes::choose(&routes, &entry);
        let pinned = entry.get("pinned").filter(|v| truthy(v)).map(crate::pyos::py_str).unwrap_or_default();
        self.route_initial = pinned.clone();
        let mut items = vec![
            forms::header("连接方式（本机视角，空格选择）"),
            forms::radio("route", "", format!("自动选择延迟最低的（当前：{current}）"), pinned.is_empty()),
        ];
        for r in &routes {
            let hist = crate::routes::history_of(&entry, &r.name);
            let ms = crate::routes::latency(&hist);
            let stat = if hist.is_empty() {
                "未探测".to_string()
            } else {
                match ms {
                    Some(ms) if crate::routes::healthy(&hist) => format!("{ms:.0}ms"),
                    _ => "不可达".to_string(),
                }
            };
            items.push(forms::radio("route", r.name.clone(), format!("钉住 {} {} {}", ljust(&r.name, 12), ljust(&stat, 7), r.describe()), pinned == r.name));
        }
        items
    }

    fn jump_items(&mut self) -> Vec<Choice> {
        let Some(nd) = self.node().cloned() else { return vec![] };
        if nd.raw.get("parent").is_some_and(truthy) || nd.raw.get("container").is_some_and(truthy) || nd.tags.iter().any(|t| t == "container") {
            return vec![];
        }
        let Some(policy) = nd.jump.clone() else {
            return vec![forms::header("跳板策略：已禁用（fleet.toml 中的 jump 配置无效）")];
        };
        self.jump_entry_initial = policy.entry.clone();
        self.jump_egress_initial = policy.egress.clone();
        let mut items = vec![forms::header("跳板策略（作为跳板被连接与转发时，写入舰队配置）")];
        let mut extra = Vec::new();
        if !policy.relay_user.is_empty() {
            extra.push(format!("受限转发账号：{}", policy.relay_user));
        }
        if !policy.targets.is_empty() {
            extra.push(format!("逐目标覆盖：{} 项（在 fleet.toml 中维护）", policy.targets.len()));
        }
        if !extra.is_empty() {
            items.push(forms::header(format!("  {}", extra.join(" · "))));
        }
        for mode in config::JUMP_ENTRY {
            items.push(forms::radio("jump_entry", mode, format!("首跳：{}（{mode}）", label_of(&crate::jumps::ENTRY_LABELS, mode)), policy.entry == mode));
        }
        for mode in config::JUMP_EGRESS {
            let suffix = if matches!(mode, "direct" | "clash") && policy.relay_user.is_empty() { "（需配置 relay_user）" } else { "" };
            items.push(forms::radio("jump_egress", mode, format!("出站：{}（{mode}）{suffix}", label_of(&crate::jumps::EGRESS_LABELS, mode)), policy.egress == mode));
        }
        items
    }

    fn joined(&self) -> bool {
        self.inv.has("hf") && self.inv.data.get("node").is_some_and(truthy)
    }

    fn setting(&self, key: &str, node: Option<&str>) -> bool {
        self.fleet.as_ref().is_some_and(|f| truthy(&f.setting(key, node, None)))
    }

    fn items(&mut self) -> Vec<Choice> {
        let tail = vec![forms::header(""), forms::button("apply", "应用"), forms::button("close", "关闭")];
        if !self.inv.ok {
            let mut items = vec![forms::header(format!("当前不可用：{}", self.inv.error))];
            items.extend(self.maintenance_items());
            items.extend(self.route_items());
            items.extend(self.jump_items());
            items.extend(tail);
            return items;
        }
        let joined = self.joined();
        let has_herdr = self.inv.has("herdr");
        let mut items = vec![
            forms::header("组件"),
            forms::check("join", if joined { "更新 hb 并重新下发配置" } else { "接入舰队（安装 hb，登记节点，下发配置）" }, !joined),
            forms::check("herdr", format!("安装 Herdr TUI{}", if has_herdr { "（已安装）" } else { "" }), false).enabled(!has_herdr),
            forms::check("upgrade", "升级 hc 与 Herdr", false),
            forms::check("tailscale", "加入 tailnet（用 auth key 安装并登录 tailscale；已登录则只补连接方式）", false).enabled(joined).tag("needs_join"),
        ];
        items.push(forms::header("角色"));
        items.push(forms::check("controller", "控制端（Herdr 集成、守护进程、插件）", self.inv.controller()));
        items.push(forms::header("开关（写入舰队配置，分发到所有机器）"));
        for (key, label) in SWITCHES {
            let value = self.setting(key, self.node_name.as_deref());
            items.push(forms::check(format!("s-{key}"), label, value).enabled(self.node_name.is_some()).tag("needs_join"));
        }
        items.extend(self.maintenance_items());
        items.extend(self.route_items());
        items.extend(self.jump_items());
        items.extend(tail);
        items
    }

    /// 依赖“已接入”的选项：已接入，或本次勾选了“接入舰队”时即可选。
    fn sync_enabled(&mut self) {
        let joined = self.joined();
        let join = self.choices.value("join");
        let ok = joined || self.node_name.is_some() || join;
        for it in self.choices.items.iter_mut().filter(|it| it.tag == "needs_join") {
            it.enabled = if it.key == "tailscale" { joined || join } else { ok };
        }
    }

    /// 根据当前勾选算出步骤说明与对应的操作。
    fn ops(&self) -> (Vec<String>, Vec<Value>) {
        let m = self.machine.clone();
        let c = &self.choices;
        let mut titles: Vec<String> = Vec::new();
        let mut ops: Vec<Value> = Vec::new();
        if c.value("join") {
            titles.extend(plan(&self.inv, false, false));
            ops.push(json!({"kind": "join", "machine": m}));
        }
        if c.value("herdr") {
            titles.push("安装 Herdr TUI（herdr.dev/install.sh）".into());
            ops.push(json!({"kind": "herdr", "machine": m}));
        }
        if c.value("tailscale") {
            titles.push("加入 tailnet：安装并登录 tailscale，添加 tailscale 连接方式".into());
            ops.push(json!({"kind": "tailscale", "machine": m, "node": self.node_name.clone().unwrap_or_else(|| m.clone())}));
        }
        if c.value("upgrade") {
            titles.push("升级 hc 与 Herdr（hc update / herdr update）".into());
            ops.push(json!({"kind": "upgrade", "machine": m, "inv": inv_json(&self.inv)}));
        }
        let want = c.value("controller");
        if self.inv.ok && want != self.inv.controller() {
            titles.push(if want { "提权为控制端：Herdr default_shell、守护进程、插件、hc 网格" } else { "取消控制端：停止守护进程、还原 Herdr default_shell、注销插件" }.into());
            ops.push(json!({"kind": if want { "promote" } else { "demote" }, "machine": m}));
        }
        if let Some(nd) = self.node() {
            if c.has("maintenance") {
                let want_m = c.value("maintenance");
                if want_m != nd.raw.get("maintenance").is_some_and(truthy) {
                    titles.push(if want_m { "标记为维护中（各控制端暂停对它的连接与同步）" } else { "结束维护" }.into());
                    ops.push(json!({"kind": "maintenance", "node": self.node_name, "want": want_m}));
                }
            }
        }
        if c.value("reinstall") {
            titles.push("读取新主机密钥并请你核对指纹，确认后重新接入（会取消维护中）".into());
            ops.push(json!({"kind": "reinstall", "node": self.node_name}));
        }
        if let Some(choice) = c.radio("route") {
            if choice != self.route_initial {
                titles.push(format!("连接方式 → {}，并让 hc 重连", if choice.is_empty() { "自动".to_string() } else { format!("钉住 {choice}") }));
                ops.push(json!({"kind": "route", "node": self.node_name, "choice": choice}));
            }
        }
        let mut jump_changes: Vec<(String, String)> = Vec::new();
        if let Some(e) = c.radio("jump_entry").filter(|e| *e != self.jump_entry_initial) {
            jump_changes.push(("entry".into(), e));
        }
        if let Some(e) = c.radio("jump_egress").filter(|e| *e != self.jump_egress_initial) {
            jump_changes.push(("egress".into(), e));
        }
        if self.node_name.is_some() && !jump_changes.is_empty() {
            let desc: Vec<String> = jump_changes
                .iter()
                .map(|(k, v)| if k == "entry" { format!("首跳 {}", label_of(&crate::jumps::ENTRY_LABELS, v)) } else { format!("出站 {}", label_of(&crate::jumps::EGRESS_LABELS, v)) })
                .collect();
            titles.push(format!("跳板策略 → {}", desc.join(" / ")));
            ops.push(json!({"kind": "jump", "node": self.node_name, "changes": jump_changes}));
        }
        let target = self.node_name.clone().or_else(|| if c.value("join") { Some(m.clone()) } else { None });
        let mut changes: Vec<(String, bool)> = Vec::new();
        if let Some(target) = &target {
            for (key, label) in SWITCHES {
                let id = format!("s-{key}");
                if !c.has(&id) {
                    continue;
                }
                let value = c.value(&id);
                if value != self.setting(key, Some(target)) {
                    titles.push(format!("{label} → {}", if value { "开" } else { "关" }));
                    changes.push((key.to_string(), value));
                }
            }
        }
        if !changes.is_empty() {
            ops.push(json!({"kind": "switches", "target": target, "changes": changes}));
        }
        (titles, ops)
    }

    fn update_plan(&mut self) {
        let (titles, _) = self.ops();
        self.plan_text = if titles.is_empty() {
            "没有改动".into()
        } else {
            let mut lines = vec!["应用后将依次执行：".to_string()];
            lines.extend(titles.iter().enumerate().map(|(i, t)| format!("  {}. {t}", i + 1)));
            lines.join("\n")
        };
        let enabled = !titles.is_empty() && !self.running;
        self.choices.set_enabled("apply", enabled);
    }

    fn apply(&mut self) {
        let (_, ops) = self.ops();
        if ops.is_empty() || self.running {
            return;
        }
        self.running = true;
        self.update_plan();
        let target = if self.machine.is_empty() { "本机".to_string() } else { self.machine.clone() };
        let args = json!({"ops": ops, "prefix": format!("[{target}] "), "final": true});
        self.run = Some(pystream::start(&args));
    }

    fn push_log(&mut self, line: String) {
        self.lines.push(line);
        self.log.set(self.lines.join("\n"));
        self.log.top = usize::MAX / 2;
    }

    fn close(&mut self, cx: &mut Cx) {
        if self.running {
            cx.warn("操作进行中，完成后再关闭");
            return;
        }
        cx.pop();
        fleetdata::refresh_inventories(true);
    }

    fn refreshed(&mut self, inv: Inv) {
        self.inv = inv.clone();
        self.fleet = config::load_fleet().ok();
        fleetdata::set_inventory(inv);
        let cursor = self.choices.cursor;
        let mut items = self.items();
        for it in items.iter_mut() {
            if it.key == "join" {
                it.value = false;
            }
        }
        self.choices.items = items;
        self.choices.cursor = cursor.min(self.choices.items.len().saturating_sub(1));
        self.update_plan();
    }

    fn info(&self) -> (String, String) {
        let me = config::load_node().name;
        let mut name = if self.machine.is_empty() { format!("{me}（本机）") } else { self.machine.clone() };
        if let Some(alias) = self.node().map(|n| n.alias.clone()).filter(|a| !a.is_empty()) {
            name = if self.machine.is_empty() { format!("{alias}（本机）") } else { alias };
        }
        let line1 = format!("{name}    {} {}    用户 {}", self.inv.get("os"), self.inv.get("arch"), self.inv.get("user"));
        let line2 = ["herdr", "hc", "hf"]
            .iter()
            .map(|t| format!("{} {}", if *t == "hf" { "hb" } else { *t }, Some(self.inv.version(t)).filter(|v| !v.is_empty()).unwrap_or_else(|| "未安装".into())))
            .collect::<Vec<_>>()
            .join("  ");
        (line1, line2)
    }

    pub fn plan_text(&self) -> &str {
        &self.plan_text
    }
}

impl Layer for Settings {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rect = ui::centered(area, 100, 96, 90, 0);
        let outer = ui::frame(buf, rect);
        let inner = Rect { x: outer.x + 1, width: outer.width.saturating_sub(2), ..outer };
        self.view = inner;
        let w = inner.width as usize;
        // 先在一块足够高的虚拟画布上排版，再按滚动位置拷到屏幕上。
        let (l1, l2) = self.info();
        let mut head: Vec<String> = ui::wrap(&l1, w);
        head.extend(ui::wrap(&l2, w));
        let choices_h = self.choices.height(inner.width);
        let plan: Vec<String> = ui::wrap(&self.plan_text, w);
        let keys_text = format!(
            "↑↓/jk 移动  空格 切换  回车 确定  a 应用  ←/Esc 返回\nTab 进入日志：鼠标拖选或 Shift+方向键选择，Ctrl+C 复制；y 复制全部日志\n日志文件：{}",
            ops_log_file()
        );
        let keys: Vec<String> = ui::wrap(&keys_text, w);
        let fixed = head.len() as u16 + 1 + choices_h + 1 + plan.len() as u16 + 1 + keys.len() as u16;
        let log_h = inner.height.saturating_sub(fixed).max(6);
        let total = fixed + log_h;
        let mut canvas = Buffer::empty(Rect { x: inner.x, y: 0, width: inner.width, height: total });
        let mut y = 0;
        for line in &head {
            put(&mut canvas, inner.x, y, line, Style::default(), w);
            y += 1;
        }
        y += 1;
        self.choices_y = y;
        self.choices.focused = !self.log_focus;
        self.choices.draw(&mut canvas, Rect { x: inner.x, y, width: inner.width, height: choices_h });
        y += choices_h + 1;
        for line in &plan {
            put(&mut canvas, inner.x, y, line, ui::dim(), w);
            y += 1;
        }
        y += 1;
        for line in &keys {
            put(&mut canvas, inner.x, y, line, ui::dim(), w);
            y += 1;
        }
        ui::rule(&mut canvas, inner.x, y, inner.width);
        let log_style = if self.log_focus { Style::default() } else { Style::default() };
        self.log.draw(&mut canvas, Rect { x: inner.x, y: y + 1, width: inner.width, height: log_h.saturating_sub(1) }, log_style);
        // 光标所在的选项保持可见。
        let cursor_y = self.choices_y + self.choices.offset_of(self.choices.cursor, inner.width);
        if self.log_focus {
            self.scroll = total.saturating_sub(inner.height);
        } else if cursor_y < self.scroll {
            self.scroll = cursor_y.saturating_sub(1);
        } else if cursor_y >= self.scroll + inner.height {
            self.scroll = cursor_y + 1 - inner.height;
        }
        self.scroll = self.scroll.min(total.saturating_sub(inner.height));
        for row in 0..inner.height {
            let src = row + self.scroll;
            if src >= total {
                break;
            }
            for x in inner.x..inner.right() {
                buf[(x, inner.y + row)] = canvas[(x, src)].clone();
            }
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left | KeyCode::Char('h') => self.close(cx),
            KeyCode::Char('a') => self.apply(),
            KeyCode::Char('y') => {
                if self.lines.is_empty() {
                    cx.notify("还没有日志");
                } else {
                    cx.copy(self.lines.join("\n"));
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.log_focus = !self.log_focus,
            _ if self.log_focus => return self.log.key(k),
            _ if k.modifiers.contains(KeyModifiers::CONTROL) => return false,
            _ => match self.choices.key(k) {
                Some(Some(Event::Changed)) => {
                    self.sync_enabled();
                    self.update_plan();
                }
                Some(Some(Event::Pressed(key))) => match key.as_str() {
                    "apply" => self.apply(),
                    "close" => self.close(cx),
                    _ => {}
                },
                Some(None) => {}
                None => return false,
            },
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        if y < self.view.y || y >= self.view.bottom() {
            return;
        }
        let virt = y - self.view.y + self.scroll;
        if let Some(i) = self.choices.row_at(virt) {
            self.log_focus = false;
            self.choices.cursor = i;
        }
    }

    fn wheel(&mut self, down: bool) {
        self.log.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(run) = self.run.take() {
            let mut done = false;
            for msg in run.drain() {
                match msg {
                    Msg::Log(line) => self.push_log(line),
                    Msg::Ask { title, steps } => {
                        let (yes, no) = (run.answerer(), run.answerer());
                        cx.push(
                            Confirm::simple(title, steps, Box::new(move |_, _| pystream::answer_with(&yes, true)))
                                .on_cancel(Box::new(move |_| pystream::answer_with(&no, false))),
                        );
                    }
                    Msg::Done(_) => done = true,
                    Msg::Fail(e) => {
                        self.push_log(format!("✘ {e}"));
                        done = true;
                    }
                }
            }
            if done {
                self.running = false;
                let m = self.machine.clone();
                self.refreshing = Some(app::spawn(move || fleetdata::read_inventory(&m)));
            } else {
                self.run = Some(run);
            }
        }
        if let Some(inv) = self.refreshing.as_ref().and_then(Bg::poll) {
            self.refreshing = None;
            self.refreshed(inv);
        }
    }
}

// ---- 添加机器 ----

const FIELDS: [(&str, &str); 5] = [
    ("name", "名字（小写，例如 vps2）"),
    ("host", "IP 或域名"),
    ("user", "用户（默认 root）"),
    ("port", "ssh 端口（默认 22）"),
    ("proxy", "代理中转（可选，例如 http://127.0.0.1:7897）"),
];

pub type OnAdded = Box<dyn FnOnce(String, &mut Cx)>;

/// 添加新机器：填写后登记到舰队（node_install::add_node），再进入它的设置页完成接入。
pub struct AddMachine {
    inputs: Vec<ui::Input>,
    focus: usize,
    on_added: Option<OnAdded>,
    saving: Option<(String, Bg<Result<Value, String>>)>,
}

impl AddMachine {
    pub fn new(on_added: OnAdded) -> AddMachine {
        AddMachine { inputs: (0..FIELDS.len()).map(|_| ui::Input::default()).collect(), focus: 0, on_added: Some(on_added), saving: None }
    }

    fn submit(&mut self) {
        if self.saving.is_some() {
            return;
        }
        let v: BTreeMap<&str, String> = FIELDS.iter().zip(&self.inputs).map(|((k, _), i)| (*k, i.value.trim().to_string())).collect();
        let name = v["name"].clone();
                self.saving = Some((
            name,
            app::spawn(move || {
                // 与 node_install::add_node 相同的写法（按 tomlkit 的位置插入节点表）。
                let port = if v["port"].is_empty() { Ok(22) } else { v["port"].parse::<i64>().map_err(|_| format!("ssh 端口应为整数：{}", v["port"])) };
                let user = if v["user"].is_empty() { "root" } else { v["user"].as_str() };
                let added = port.and_then(|port| crate::node_install::add_node(&v["name"], &v["host"], user, port, &v["proxy"], &[]));
                Ok(match added {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"error": e}),
                })
            }),
        ));
    }
}

impl Layer for AddMachine {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let height = 2 + 2 + 3 * FIELDS.len() as u16 + 2;
        let rect = ui::centered(area, 100, 90, 0, height);
        let outer = ui::frame(buf, rect);
        let inner = Rect { x: outer.x + 1, y: outer.y + 1, width: outer.width.saturating_sub(2), height: outer.height.saturating_sub(2) };
        put(buf, inner.x, inner.y, "添加新机器\u{3000}Tab 切换\u{3000}最后一项回车提交\u{3000}Esc 返回", Style::default(), inner.width as usize);
        put(buf, inner.x, inner.y + 1, "提示：在服务商面板为 root 填入一把控制端公钥（hb fleet trust 可查看）", Style::default(), inner.width as usize);
        for (i, ((_, ph), input)) in FIELDS.iter().zip(&self.inputs).enumerate() {
            let y = inner.y + 2 + 3 * i as u16;
            if y + 3 > inner.bottom() + 1 {
                break;
            }
            let r = Rect { x: inner.x, y, width: inner.width, height: 3 };
            if i == self.focus {
                input.draw(buf, r, ph);
            } else {
                // 没有焦点的输入框只显示内容或占位文字，不显示光标。
                ui::clear(buf, r, Style::default());
                for x in r.left()..r.right() {
                    buf[(x, r.y)].set_symbol("▔").set_style(ui::fg(ratatui::style::Color::Indexed(240)));
                    buf[(x, r.y + 2)].set_symbol("▁").set_style(ui::fg(ratatui::style::Color::Indexed(240)));
                }
                let x = put(buf, r.x, r.y + 1, "> ", ui::dim(), r.width as usize);
                if input.value.is_empty() {
                    put(buf, x, r.y + 1, ph, ui::dim(), r.right().saturating_sub(x) as usize);
                } else {
                    put(buf, x, r.y + 1, &input.value, Style::default(), r.right().saturating_sub(x) as usize);
                }
            }
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc => cx.pop(),
            KeyCode::Tab => self.focus = (self.focus + 1) % FIELDS.len(),
            KeyCode::BackTab => self.focus = (self.focus + FIELDS.len() - 1) % FIELDS.len(),
            KeyCode::Enter => {
                if self.focus + 1 < FIELDS.len() {
                    self.focus += 1;
                } else {
                    self.submit();
                }
            }
            _ => {
                self.inputs[self.focus].key(k);
            }
        }
        true
    }

    fn click(&mut self, _x: u16, _y: u16, _double: bool, _cx: &mut Cx) {}

    fn tick(&mut self, cx: &mut Cx) {
        if let Some((name, bg)) = &self.saving {
            if let Some(result) = bg.poll() {
                let name = name.clone();
                self.saving = None;
                match result {
                    Ok(v) if v.get("ok").is_some() => {
                        cx.pop();
                        if let Some(f) = self.on_added.take() {
                            f(name, cx);
                        }
                    }
                    Ok(v) => cx.error(v.get("error").map(crate::pyos::py_str).unwrap_or_default()),
                    Err(e) => cx.error(e),
                }
            }
        }
    }

    fn typing(&self) -> bool {
        true
    }
}

#[allow(dead_code)]
fn _kind(_: Kind) {}
#[allow(dead_code)]
fn _js(n: Option<&config::Node>) -> String {
    jump_summary(n)
}
