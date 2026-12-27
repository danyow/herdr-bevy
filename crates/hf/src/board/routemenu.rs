//! 线路菜单：会话、桌面、机器行按 v，挂载远程会话按 r。
//!
//! - 条目：自动选路（显示当前会选中的线路）、本机直连、经本机 Clash、经 Tailscale、其余登记的 ssh 线路（经线路 <名>）、
//!   经宿主机、经各跳板、取消；不可用的线路变暗并注明原因（如“需要角色 wg-peer”），当前保存的线路标“（当前）”。
//! - 最近探测确认不通的线路直接标“最近探测不通”，P 测全部时跳过，选中后按 p 仍可重测。
//! - p 测选中线路、P 测全部：每行在后台测量（最多 4 条同时进行，route_probe::probe_route），结果写在该行后面。
//! - 选中跳板后按 e 逐段选路（JumpPathMenu）：第一跳、第二跳（受限跳板经 SSH 查询实际允许的出站方式），
//!   p 测当前路径，“打开此路径”返回 `via:<跳板>/<首跳>/<出站>`。
//! - 选定后回调收到线路说明（auto、direct/clash/tailscale/parent、route:<线路名>、via:<跳板>[/<首跳>/<出站>]），可用 Selection::parse 解析。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::{Value, json};

use super::app::{self, Bg, Chosen, Cx, Layer, MenuLayer};
use super::ui::{self, put};
use crate::config::{Fleet, Node};
use crate::services::Service;
use crate::{connections, jumps, routes};

const PROBE_SLOTS: usize = 4;

/// 线路菜单的对象：桌面服务，或一台机器（远程会话、挂载、机器行都按机器选路）。
#[derive(Clone)]
pub enum Subject {
    Service(Service),
    Target(Node),
}

/// 选定线路后的回调，参数是线路说明。
pub type OnPick = Box<dyn FnOnce(String, &mut Cx)>;

fn policy() -> Option<crate::ssh_access::Policy> {
    crate::ssh_access::runtime().ok().flatten()
}

fn me() -> String {
    crate::config::load_node().name
}

pub struct RouteMenu {
    fleet: Fleet,
    subject: Subject,
    target: Node,
    menu: ui::Menu,
    /// 键 → 基本文字（不含测量结果）。
    base: HashMap<String, String>,
    local: Vec<String>,
    /// 最近探测确认不通的本机线路键：P 测全部时跳过。
    dead: HashSet<String>,
    jumps: Vec<String>,
    hints: Vec<String>,
    probing: HashMap<String, Bg<String>>,
    queue: VecDeque<String>,
    on_pick: Option<OnPick>,
    /// 逐段选路的结果（首跳, 出站），经通道交回。
    path: Option<(String, Receiver<(String, String)>)>,
    area: Rect,
}

impl RouteMenu {
    /// heading 只用于机器对象（为空时用显示名）；purpose 默认“本次连接线路”；confirm 默认“回车打开”；saved 是当前保存的线路。
    pub fn new(fleet: &Fleet, subject: Subject, heading: &str, purpose: &str, confirm: &str, saved: &str, on_pick: OnPick) -> Result<RouteMenu, String> {
        let state = routes::State::load();
        let (target, title, local) = match &subject {
            Subject::Service(svc) => {
                let target = fleet.host_by_name(&svc.node).cloned().ok_or_else(|| format!("{} 所在机器未登记在舰队配置中", svc.key()))?;
                let local = connections::selectable_routes(fleet, &target, false, &state);
                (target, svc.label.clone(), local)
            }
            Subject::Target(node) => {
                let local = connections::selectable_routes(fleet, node, true, &state);
                let title = if heading.is_empty() { node.display_name().to_string() } else { heading.to_string() };
                (node.clone(), title, local)
            }
        };
        let jumps = connections::jump_routes(fleet, &target, &me());
        let policy = policy();
        let auto = match routes::tcp_route(fleet, &target, &state, policy.as_ref()) {
            Ok(Some(route)) => format!("自动选路 · {}", connections::route_label(fleet, &route)),
            _ => "自动选路 · 当前无可用线路".to_string(),
        };
        let purpose = if purpose.is_empty() { "本次连接线路" } else { purpose };
        let has = |k: &str| local.iter().any(|(n, _)| n == k);
        let mut labels: Vec<(String, String)> = [("direct", "本机直连"), ("clash", "经本机 Clash"), ("tailscale", "经 Tailscale"), ("parent", "经宿主机")]
            .iter()
            .filter(|(k, _)| !matches!(*k, "tailscale" | "parent") || has(k))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some((_, parent)) = local.iter().find(|(n, _)| n == "parent") {
            if let Some(entry) = labels.iter_mut().find(|(k, _)| k == "parent") {
                entry.1 = connections::route_label(fleet, parent);
            }
        }
        // 其余登记的 ssh 线路（例如 wireguard）；本机缺少所需角色的也列出并写明原因，不让人等超时。
        let mut named: Vec<(String, String)> = local
            .iter()
            .filter(|(k, _)| routes::named_key(k).is_some())
            .map(|(k, r)| (k.clone(), format!("经线路 {} · {}:{}", routes::named_key(k).unwrap_or(""), r.host, r.port)))
            .collect();
        let mut reasons: HashMap<String, String> = HashMap::new();
        for (key, route, reason) in routes::named_unavailable(fleet, &target) {
            named.push((key.clone(), format!("经线路 {} · {}:{}", route.name, route.host, route.port)));
            reasons.insert(key, reason);
        }
        let at = labels.iter().position(|(k, _)| k == "parent").unwrap_or(labels.len());
        labels.splice(at..at, named);
        // 探测确认不通的线路：直接标出。clash 与直连共用同一个登记名，历史对不上它，不标。
        let history = state.entry(&target.name);
        let dead: HashSet<String> = local.iter().filter(|(k, r)| k.as_str() != "clash" && routes::known_dead(&history, r)).map(|(k, _)| k.clone()).collect();
        for name in &jumps {
            let shown = fleet.host_by_name(name).map(|n| n.display_name().to_string()).unwrap_or_else(|| name.clone());
            labels.push((format!("via:{name}"), format!("经跳板 {shown}")));
        }
        let initial = saved.split('/').next().unwrap_or("").to_string();
        let mut base = HashMap::new();
        let mut items = vec![ui::Item::Header(format!("{title} · {purpose}"))];
        let mut entries = vec![("auto".to_string(), auto, true)];
        for (key, label) in labels {
            let enabled = has(&key) || key.starts_with("via:");
            let label = if dead.contains(&key) { format!("{label} · 最近探测不通（按 p 重测）") } else { label };
            entries.push((key, label, enabled));
        }
        entries.push(("cancel".into(), "取消".into(), true));
        for (key, label, enabled) in entries {
            let label = if !initial.is_empty() && key == initial { format!("{label}（当前）") } else { label };
            base.insert(key.clone(), label.clone());
            let shown = match (enabled, reasons.get(&key)) {
                (true, _) => label,
                (false, Some(reason)) => format!("{label} · {reason}"),
                (false, None) => format!("{label} · 不可用"),
            };
            items.push(ui::Item::Choice { key, label: shown, enabled });
        }
        let mut menu = ui::Menu::new(items);
        if !initial.is_empty() {
            menu.select_key(&initial);
        }
        let confirm = if confirm.is_empty() { "回车打开" } else { confirm };
        let mut hints = Vec::new();
        if !local.is_empty() || !jumps.is_empty() {
            hints.push(format!("{confirm} · p 测选中 · P 测全部 · 稳定交互与吞吐测速"));
        }
        if !jumps.is_empty() {
            hints.push("选中跳板后按 e 逐段选路".into());
        }
        Ok(RouteMenu {
            fleet: fleet.clone(),
            subject,
            target,
            menu,
            base,
            local: local.into_iter().map(|(n, _)| n).collect(),
            dead,
            jumps,
            hints,
            probing: HashMap::new(),
            queue: VecDeque::new(),
            on_pick: Some(on_pick),
            path: None,
            area: Rect::default(),
        })
    }

    fn set_label(&mut self, key: &str, suffix: &str) {
        let base = self.base.get(key).cloned().unwrap_or_default();
        for it in self.menu.items.iter_mut() {
            if let ui::Item::Choice { key: k, label, .. } = it {
                if k == key {
                    *label = if suffix.is_empty() { base.clone() } else { format!("{base} · {suffix}") };
                }
            }
        }
    }

    fn measurable(&self, key: &str) -> bool {
        self.local.iter().any(|k| k == key) || key.starts_with("via:")
    }

    fn probe(&mut self, all: bool, cx: &mut Cx) {
        let selected = self.menu.current().map(str::to_string).unwrap_or_default();
        let keys: Vec<String> = self
            .menu
            .items
            .iter()
            .filter_map(|it| match it {
                ui::Item::Choice { key, .. } if self.measurable(key) && ((all && !self.dead.contains(key)) || *key == selected) => Some(key.clone()),
                _ => None,
            })
            .collect();
        if keys.is_empty() {
            cx.notify(if !self.local.is_empty() || !self.jumps.is_empty() { "先选中要测量的线路" } else { "没有可测量的线路" });
            return;
        }
        for key in keys {
            if self.probing.contains_key(&key) || self.queue.contains(&key) {
                continue;
            }
            self.set_label(&key, "测量中…");
            self.queue.push_back(key);
        }
        self.start_probes();
    }

    fn start_probes(&mut self) {
        while self.probing.len() < PROBE_SLOTS {
            let Some(key) = self.queue.pop_front() else { break };
            let args = probe_args(&self.subject, &self.target, &key, None, None);
            self.probing.insert(key, app::spawn(move || measure(&args)));
        }
    }

    fn edit_jump(&mut self, cx: &mut Cx) {
        let key = self.menu.current().unwrap_or("").to_string();
        let Some(via) = key.strip_prefix("via:") else {
            cx.notify("先选中一台跳板");
            return;
        };
        let Some(jump) = self.fleet.host_by_name(via).cloned() else {
            cx.notify("先选中一台跳板");
            return;
        };
        match JumpPathMenu::new(&self.fleet, self.subject.clone(), &self.target, &jump) {
            Ok((menu, rx)) => {
                self.path = Some((key, rx));
                cx.push(menu);
            }
            Err(e) => cx.error(e),
        }
    }

    fn pick(&mut self, cx: &mut Cx) {
        let Some(key) = self.menu.current().map(str::to_string) else { return };
        cx.pop();
        if key == "cancel" {
            return;
        }
        if let Some(f) = self.on_pick.take() {
            f(key, cx);
        }
    }
}

impl Layer for RouteMenu {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let rect = ui::centered(area, 95, 110, 0, self.menu.height() + self.hints.len() as u16 + 4);
        let inner = ui::frame(buf, rect);
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        self.area = inner;
        self.menu.draw(buf, inner);
        for (i, line) in self.hints.iter().enumerate() {
            put(buf, inner.x, inner.y + self.menu.height() + i as u16, line, ui::dim(), inner.width as usize);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => cx.pop(),
            KeyCode::Enter => self.pick(cx),
            KeyCode::Char('p') => self.probe(false, cx),
            KeyCode::Char('P') => self.probe(true, cx),
            KeyCode::Char('e') => self.edit_jump(cx),
            _ => return self.menu.key(k),
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.menu.row_at(self.area, y) {
            self.menu.cursor = i;
            if double {
                self.pick(cx);
            }
        }
    }

    fn tick(&mut self, cx: &mut Cx) {
        let done: Vec<(String, String)> = self.probing.iter().filter_map(|(k, bg)| bg.poll().map(|r| (k.clone(), r))).collect();
        for (key, result) in done {
            self.probing.remove(&key);
            self.set_label(&key, &result);
        }
        self.start_probes();
        if let Some((key, rx)) = self.path.take() {
            match rx.try_recv() {
                Ok((entry, egress)) => {
                    // 逐段选路后整个菜单随之关闭，返回 via:<跳板>/<首跳>/<出站>。
                    cx.pop();
                    if let Some(f) = self.on_pick.take() {
                        f(format!("{key}/{entry}/{egress}"), cx);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.path = Some((key, rx)),
                Err(_) => {}
            }
        }
    }
}

fn probe_args(subject: &Subject, target: &Node, key: &str, entry: Option<&str>, egress: Option<&str>) -> Value {
    let service = match subject {
        Subject::Service(svc) => svc.key(),
        Subject::Target(_) => String::new(),
    };
    json!({"service": service, "target": target.name, "key": key, "entry": entry, "egress": egress})
}

/// 测量一条线路。
fn measure(args: &Value) -> String {
    let text = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
    let mut errors: Vec<String> = Vec::new();
    let measured = (|| -> Result<Option<crate::speedtest::SpeedResult>, String> {
        let fleet = crate::config::load_fleet()?;
        let service = text("service").filter(|s| !s.is_empty());
        let svc = match &service {
            Some(key) => Some(crate::services::find(&fleet, key)?),
            None => None,
        };
        let target_name = match &svc {
            Some(svc) => svc.node.clone(),
            None => text("target").unwrap_or_default(),
        };
        let target = fleet.host(&target_name).cloned().ok_or_else(|| format!("舰队中没有机器 {target_name}"))?;
        let key = text("key").unwrap_or_default();
        let route = if let Some(via) = key.strip_prefix("via:") {
            let (entry, egress) = (text("entry"), text("egress"));
            let policy = crate::ssh_access::runtime()?;
            match &svc {
                Some(svc) => crate::forward_cmd::service_jump_path(&fleet, svc, via, entry, egress, policy.as_ref())?,
                None => {
                    let selection = crate::sshconfig::Selection { via: Some(via.to_string()), local_route: None, entry, egress };
                    crate::connect::jump_path(&fleet, &target, &selection, policy.as_ref())?
                }
            }
        } else {
            let state = crate::routes::State::load();
            let found = connections::selectable_routes(&fleet, &target, svc.is_none(), &state).into_iter().find(|(n, _)| *n == key).map(|(_, r)| r);
            found.ok_or_else(|| format!("没有线路 {key}"))?
        };
        let via = key.starts_with("via:");
        let mut on_error = |e: String| {
            if via {
                errors.push(e);
            }
        };
        Ok(crate::route_probe::probe_route(&fleet, &target, &route, 12.0, crate::speedtest::SAMPLE_COUNT, true, &mut on_error))
    })();
    match measured {
        Ok(Some(result)) => result.summary(),
        Ok(None) => errors.into_iter().next().unwrap_or_else(|| "连接失败".into()),
        Err(e) => e,
    }
}

// ---- 逐段选路 ----

/// 可以选的出站方式及就绪说明（空串表示可用）；受限跳板经 SSH 查询实际能力并与登记地址核对。
pub fn egress_modes(fleet: &Fleet, target: &Node, jump: &Node, entry: &str) -> Result<Vec<(String, String)>, String> {
    let choices = jumps::egress_routes(fleet, target, jump);
    let managed = jump.jump.as_ref().is_some_and(|j| !j.relay_user.is_empty());
    if !managed {
        return Ok(choices.into_iter().map(|(m, _)| (m, String::new())).collect());
    }
    let policy = policy();
    let mut argv = jumps::entry_argv(fleet, jump, entry, policy.as_ref())?;
    argv.push(crate::devcall::shlex_join(&["capabilities".to_string(), target.name.clone()]));
    let answer = crate::hc::run(&argv, Duration::from_secs(12), None);
    let ok = answer.as_ref().is_some_and(|a| a.status.success());
    if !ok {
        let detail = answer.as_ref().map(|a| crate::forward_cmd::failure_detail(&String::from_utf8_lossy(&a.stderr))).unwrap_or_default();
        return Err(if detail.is_empty() { format!("无法查询 {} 的出站方式，请检查第一跳和转发账号", jump.display_name()) } else { detail });
    }
    let bad = || format!("{} 返回了不兼容的跳板能力信息", jump.display_name());
    let result: Value = serde_json::from_slice(&answer.unwrap().stdout).map_err(|_| bad())?;
    let modes = result.get("modes").ok_or_else(bad)?;
    let version = result.get("version").ok_or_else(bad)?;
    if version.as_u64() != Some(crate::jump_relay::PROTOCOL_VERSION) || !modes.is_object() {
        return Err(bad());
    }
    let mut available = Vec::new();
    for (mode, endpoint) in choices {
        let Some(status) = modes.get(&mode).filter(|s| !s.is_null()) else { continue };
        let host = status.get("host").ok_or_else(bad)?;
        let port = status.get("port").ok_or_else(bad)?;
        if host.as_str() != Some(endpoint.host.as_str()) || port.as_i64() != Some(endpoint.port as i64) {
            available.push((mode, "跳板与舰队登记的目标地址不一致".to_string()));
        } else {
            let error = status.get("error").ok_or_else(bad)?;
            available.push((mode, crate::pyos::py_str(error)));
        }
    }
    Ok(available)
}

fn label_of(table: &[(&str, &str)], key: &str) -> String {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()).unwrap_or_else(|| key.to_string())
}

/// 跳板的两段线路（JumpPathMenu）。
pub struct JumpPathMenu {
    fleet: Fleet,
    subject: Subject,
    target: Node,
    jump: Node,
    entry: String,
    egress: String,
    entries: Vec<String>,
    egresses: Vec<(String, String)>,
    status: String,
    menu: ui::Menu,
    loading: Option<Bg<Result<Vec<(String, String)>, String>>>,
    probing: Option<(String, String, Bg<String>)>,
    leg: Option<(bool, Receiver<String>)>,
    done: Option<std::sync::mpsc::Sender<(String, String)>>,
    area: Rect,
}

impl JumpPathMenu {
    pub fn new(fleet: &Fleet, subject: Subject, target: &Node, jump: &Node) -> Result<(JumpPathMenu, Receiver<(String, String)>), String> {
        let policy = jump.jump.as_ref().ok_or_else(|| format!("跳板 {} 的策略无效", jump.display_name()))?;
        let (entry, egress) = policy.select(&target.name, None, None);
        if !jumps::ENTRY_LABELS.iter().any(|(k, _)| *k == entry) || !jumps::EGRESS_LABELS.iter().any(|(k, _)| *k == egress) {
            return Err("首跳或出站方式无效".into());
        }
        let entries = jumps::entry_routes(fleet, jump, self::policy().as_ref())?.into_iter().map(|(k, _)| k).collect();
        let label = match &subject {
            Subject::Service(svc) => svc.display_key(),
            Subject::Target(_) => target.display_name().to_string(),
        };
        let items = vec![
            ui::Item::Header(format!("{label} · 经跳板 {}", jump.display_name())),
            ui::Item::Choice { key: "entry".into(), label: "第一跳".into(), enabled: true },
            ui::Item::Choice { key: "egress".into(), label: "第二跳".into(), enabled: true },
            ui::Item::Choice { key: "open".into(), label: "打开此路径".into(), enabled: true },
            ui::Item::Choice { key: "cancel".into(), label: "返回".into(), enabled: true },
        ];
        let (tx, rx) = channel();
        let mut menu = JumpPathMenu {
            fleet: fleet.clone(),
            subject,
            target: target.clone(),
            jump: jump.clone(),
            entry,
            egress,
            entries,
            egresses: Vec::new(),
            status: String::new(),
            menu: ui::Menu::new(items),
            loading: None,
            probing: None,
            leg: None,
            done: Some(tx),
            area: Rect::default(),
        };
        menu.load_egresses();
        Ok((menu, rx))
    }

    fn refresh_labels(&mut self) {
        let via = self.jump.display_name().to_string();
        let entry = format!("本机 → {via} · {}", label_of(&jumps::ENTRY_LABELS, &self.entry));
        let egress = format!("{via} → {} · {}", self.target.display_name(), label_of(&jumps::EGRESS_LABELS, &self.egress));
        if let ui::Item::Choice { label, .. } = &mut self.menu.items[1] {
            *label = entry;
        }
        if let ui::Item::Choice { label, .. } = &mut self.menu.items[2] {
            *label = egress;
        }
    }

    fn load_egresses(&mut self) {
        self.probing = None;
        self.egresses.clear();
        self.status = "正在读取第二跳的出站方式…".into();
        let (fleet, target, jump, entry) = (self.fleet.clone(), self.target.clone(), self.jump.clone(), self.entry.clone());
        self.loading = Some(app::spawn(move || egress_modes(&fleet, &target, &jump, &entry)));
    }

    fn egress_status(&self, mode: &str) -> Option<&str> {
        self.egresses.iter().find(|(m, _)| m == mode).map(|(_, s)| s.as_str())
    }

    fn path_ready(&self, cx: &mut Cx) -> bool {
        if self.entries.contains(&self.entry) && self.egress_status(&self.egress) == Some("") {
            return true;
        }
        cx.warn(if self.status.is_empty() { "请先选择可用的第一跳和第二跳".to_string() } else { self.status.clone() });
        false
    }

    fn choose_leg(&mut self, first: bool, cx: &mut Cx) {
        let table: &[(&str, &str)] = if first { &jumps::ENTRY_LABELS } else { &jumps::EGRESS_LABELS };
        let modes: Vec<(String, String)> = if first { self.entries.iter().map(|m| (m.clone(), String::new())).collect() } else { self.egresses.clone() };
        let mut items = vec![ui::Item::Header(if first { "选择第一跳" } else { "选择第二跳" }.into())];
        for (mode, reason) in modes {
            let base = label_of(table, &mode);
            let label = if reason.is_empty() { base } else { format!("{base} · {reason}") };
            items.push(ui::Item::Choice { key: mode, label, enabled: reason.is_empty() });
        }
        items.push(ui::Item::Choice { key: "cancel".into(), label: "返回".into(), enabled: true });
        let (tx, rx) = channel();
        self.leg = Some((first, rx));
        let chosen: Chosen = Box::new(move |key: String, _cx: &mut Cx| {
            let _ = tx.send(key);
        });
        cx.push(MenuLayer::new(items, "", chosen));
    }

    fn press(&mut self, cx: &mut Cx) {
        match self.menu.current() {
            Some("entry") => self.choose_leg(true, cx),
            Some("egress") => self.choose_leg(false, cx),
            Some("open") => {
                if self.path_ready(cx) {
                    cx.pop();
                    if let Some(tx) = self.done.take() {
                        let _ = tx.send((self.entry.clone(), self.egress.clone()));
                    }
                }
            }
            Some("cancel") => cx.pop(),
            _ => {}
        }
    }

    fn probe(&mut self, cx: &mut Cx) {
        if !self.path_ready(cx) || self.status == "正在测量整条路径…" {
            return;
        }
        self.status = "正在测量整条路径…".into();
        let args = probe_args(&self.subject, &self.target, &format!("via:{}", self.jump.name), Some(&self.entry), Some(&self.egress));
        self.probing = Some((self.entry.clone(), self.egress.clone(), app::spawn(move || measure(&args))));
    }
}

impl Layer for JumpPathMenu {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.refresh_labels();
        let rect = ui::centered(area, 95, 110, 0, self.menu.height() + 6);
        let inner = ui::frame(buf, rect);
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        self.area = inner;
        self.menu.draw(buf, inner);
        let y = inner.y + self.menu.height();
        put(buf, inner.x, y, &self.status, Style::default(), inner.width as usize);
        put(buf, inner.x, y + 1, "回车选择或打开 · p 测当前路径 · Esc 返回", ui::dim(), inner.width as usize);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => cx.pop(),
            KeyCode::Enter => self.press(cx),
            KeyCode::Char('p') => self.probe(cx),
            _ => return self.menu.key(k),
        }
        true
    }

    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.menu.row_at(self.area, y) {
            self.menu.cursor = i;
            if double {
                self.press(cx);
            }
        }
    }

    fn tick(&mut self, _cx: &mut Cx) {
        if let Some(result) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match result {
                Ok(modes) => {
                    self.egresses = modes;
                    self.status = self.egress_status(&self.egress).map(str::to_string).unwrap_or_else(|| "当前出站方式不可用，请选择另一项".into());
                }
                Err(e) => self.status = e,
            }
        }
        if let Some((entry, egress, bg)) = &self.probing {
            if let Some(result) = bg.poll() {
                // 测量期间改了路径时丢弃旧结果。
                if *entry == self.entry && *egress == self.egress {
                    self.status = result;
                }
                self.probing = None;
            }
        }
        if let Some((first, rx)) = self.leg.take() {
            match rx.try_recv() {
                Ok(mode) => {
                    if first {
                        self.entry = mode;
                        self.load_egresses();
                    } else {
                        self.probing = None;
                        self.egress = mode;
                        self.status.clear();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.leg = Some((first, rx)),
                Err(_) => {}
            }
        }
    }
}
