//! 桌面子页签：按运行位置分组的桌面服务，容器生命周期状态只在本页显示时定时查询。
//!
//! Enter 打开服务、f 选分辨率、v 选线路、s 启动、S/R 确认后停止/重启、y/Y 复制、L 日志、Esc 返回。
//! 打开服务经 `hb open`；启停与状态查询调用 services.rs。

use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use serde_json::Value;

use super::app::{self, Bg, Cx, Layer, Page};
use super::choices::Confirm;
use super::forms::{Field, Form};
use super::routemenu::{self, Subject};
use super::topo::Topo;
use super::tree::{Build, plain, seg};
use super::treepage::{self, Msg, Shell, Tx};
use super::ui;
use crate::config::{self, Fleet, truthy};
use crate::services::{self, Service, ServiceState};
use crate::sshconfig::Selection;

pub const KEYS: &str = "↑↓ 选择  Enter 打开  v 选线路  s 启动  S 停止  R 重启  f 分辨率";

/// 停在本页时的查询间隔。每次查询都会对各设备新建 SSH 登录，间隔不宜太短。
const STATUS_INTERVAL: Duration = Duration::from_secs(300);
/// 切回本页时，状态超过这个时间就立即查询。
const STATUS_STALE: Duration = Duration::from_secs(15);

type States = HashMap<String, ServiceState>;

/// 从未查询过，或距上次查询已满 limit。
fn due(last: Option<Instant>, now: Instant, limit: Duration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= limit)
}

/// 查询全部受管桌面的状态。
fn load_states() -> Result<States, String> {
    let fleet = config::load_fleet()?;
    let items: Vec<Service> = services::services(&fleet).into_iter().filter(|s| !s.lifecycle.is_empty()).collect();
    let states = services::status_many(&fleet, &items, 20);
    Ok(items.iter().map(Service::key).zip(states).collect())
}

#[derive(Clone, Default)]
pub struct Data {
    pub text: String,
    pub detail: String,
    pub service: Option<String>,
}

fn raw_service<'a>(fleet: &'a Fleet, svc: &Service) -> Option<&'a Value> {
    fleet.host(&svc.node).and_then(|n| n.raw.get("services")).and_then(|s| s.get(&svc.name))
}

/// 按所在容器或节点分组列出桌面服务及其状态。
pub fn build(fleet: &Fleet, me: &str, states: &HashMap<String, ServiceState>) -> Build<Data> {
    let topology = Topo::new(fleet, me);
    let items: Vec<Service> = services::services(fleet).into_iter().filter(|s| s.kind != "rdp" || s.node != topology.local).collect();
    let mut groups: Vec<(String, Vec<Service>)> = Vec::new();
    for svc in items {
        let container = topology.resolve(&svc.container);
        let owner = if !svc.container.is_empty() && topology.containers.contains(&container) { container } else { svc.node.clone() };
        match groups.iter_mut().find(|(k, _)| *k == owner) {
            Some(e) => e.1.push(svc),
            None => groups.push((owner, vec![svc])),
        }
    }
    let mut b = Build::new();
    let names: Vec<String> = groups.iter().map(|(k, _)| k.clone()).collect();
    for (name, parent) in topology.ordered(names.iter()) {
        let title = topology.title(&name, "");
        b.put(
            format!("host\0{name}"),
            parent.map(|p| format!("host\0{p}")).as_deref(),
            vec![vec![plain(title.clone())]],
            title.clone(),
            Data { text: title, ..Default::default() },
            true,
            true,
            None,
        );
    }
    for (name, list) in &groups {
        for svc in list {
            let port = format!("{}端口 {}{}", if svc.kind == "rdp" { "RDP " } else { "" }, svc.port, if svc.tailnet { "  tailnet" } else { "" });
            let state = states.get(&svc.key());
            let mut extra: Vec<String> = Vec::new();
            let status = if !svc.lifecycle.is_empty() {
                let policy = if svc.lifecycle == "always" { "常驻" } else { "按需" };
                let text = state.map(services::describe).unwrap_or_else(|| "查询中".into());
                if let Some(s) = state.filter(|s| !s.detail.is_empty()) {
                    extra.push(format!("状态说明：{}", s.detail));
                }
                format!("{text} · {policy}")
            } else {
                if svc.kind == "rdp" {
                    let unlock = raw_service(fleet, svc).and_then(|r| r.get("unlock")).is_some_and(truthy);
                    let client = crate::rdp::client_name();
                    extra.push(if unlock { format!("解锁目标机主桌面并用 {client} 连接") } else { format!("用 {client} 连接主桌面") });
                }
                String::new()
            };
            if services::desktop_tools(fleet, svc) {
                extra.push("f 选择分辨率后打开桌面".into());
            } else if svc.kind == "terminal" {
                extra.push("Enter 打开网页终端，需要此服务的终端授权".into());
            }
            let text = format!("{}  {}  {port}{}", svc.label, svc.display_key(), if status.is_empty() { String::new() } else { format!("  {status}") });
            let cells = vec![
                vec![plain(svc.label.clone())],
                vec![seg(svc.display_key(), ui::dim())],
                vec![seg(port.clone(), ui::dim())],
                if status.is_empty() { vec![] } else { vec![seg(status.clone(), ui::dim())] },
            ];
            let detail = std::iter::once(text.clone()).chain(extra).collect::<Vec<_>>().join("\n");
            b.put(
                format!("service\0{}", svc.key()),
                Some(&format!("host\0{name}")),
                cells,
                text.clone(),
                Data { text, detail, service: Some(svc.key()) },
                false,
                false,
                Some("service"),
            );
        }
    }
    b
}

/// 经 `hb open` 打开（输出即说明），失败时为“打开失败：…”。
fn open_service(key: &str, sel: &Selection, size: Option<&str>) -> String {
    let mut args = vec!["open".to_string(), key.to_string()];
    if let Some(size) = size {
        args.extend(["--resolution".into(), size.into()]);
    }
    if let Some(via) = &sel.via {
        args.extend(["--via".into(), via.clone()]);
    }
    if let Some(r) = &sel.local_route {
        args.extend(["--route".into(), r.clone()]);
    }
    if let Some(e) = &sel.entry {
        args.extend(["--entry".into(), e.clone()]);
    }
    if let Some(e) = &sel.egress {
        args.extend(["--egress".into(), e.clone()]);
    }
    let exe = match crate::paths::hf_exe() {
        Ok(e) => e,
        Err(e) => return format!("打开失败：{e}"),
    };
    match std::process::Command::new(exe).args(&args).stdin(std::process::Stdio::null()).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            let last = last.strip_prefix("hb: ").or_else(|| last.strip_prefix("hb open: ")).unwrap_or(last);
            format!("打开失败：{last}")
        }
        Err(e) => format!("打开失败：{e}"),
    }
}

fn route_suffix(sel: &Selection) -> String {
    let label = match (&sel.via, &sel.local_route) {
        (Some(via), _) => format!("经 {via}"),
        (None, Some(r)) => match r.as_str() {
            "direct" => "本机直连".into(),
            "clash" => "经本机 Clash".into(),
            "tailscale" => "经 Tailscale".into(),
            "parent" => "经宿主机".into(),
            other => other.to_string(),
        },
        _ => String::new(),
    };
    if label.is_empty() { String::new() } else { format!("（{label}）") }
}

fn start_open(key: &str, sel: Selection, size: Option<String>, tx: &Tx, cx: &mut Cx) {
    cx.notify(format!("正在打开 {key}{}…", route_suffix(&sel)));
    let (key, tx) = (key.to_string(), tx.clone());
    std::thread::spawn(move || {
        let msg = open_service(&key, &sel, size.as_deref());
        tx.info(msg.clone(), 10);
        tx.send(Msg::Log(msg));
    });
}

/// 自定义值校验失败时保留原输入，方便修正。
fn custom_resolution(key: String, tx: Tx, fixed: bool, value: &str, error: Option<String>, cx: &mut Cx) {
    let mut form = Form::new("自定义分辨率", "Enter 打开  Esc 返回", vec![Field::bare("size", value, "例如 1920x1080")]);
    if let Some(error) = error {
        form = form.lines(vec![error]);
    }
    cx.push(form.on_submit(move |_, fields, cx| {
        let value = fields[0].value();
        // 服务端固定尺寸的桌面不接受 auto。
        let size = services::resolution(&value)
            .and_then(|size| if fixed && size == "auto" { Err("此桌面由服务端固定尺寸，请填写宽x高".into()) } else { Ok(size) });
        match size {
            Ok(size) => start_open(&key, Selection::default(), Some(size), &tx, cx),
            Err(error) => custom_resolution(key, tx, fixed, &value, Some(error), cx),
        }
    }));
}

pub struct DesktopsPage {
    pub shell: Shell<Data>,
    tx: Tx,
    rx: Receiver<Msg>,
    states: States,
    querying: Option<Bg<Result<States, String>>>,
    last_query: Option<Instant>,
    /// 查询函数；测试换成不连接设备的桩。
    load: fn() -> Result<States, String>,
    cursor_seen: Option<String>,
    rendered: bool,
}

enum Done {
    State(String, ServiceState),
}

impl DesktopsPage {
    pub fn new() -> DesktopsPage {
        let (tx, rx) = treepage::bus();
        DesktopsPage { shell: Shell::new(KEYS), tx, rx, states: HashMap::new(), querying: None, last_query: None, load: load_states, cursor_seen: None, rendered: false }
    }

    fn render(&mut self) {
        let Ok(fleet) = config::load_fleet() else { return };
        let me = config::load_node().name;
        self.shell.tree.update(build(&fleet, &me, &self.states));
        self.rendered = true;
        self.cursor_moved(true);
    }

    fn cursor_moved(&mut self, force: bool) {
        let key = self.shell.tree.cursor.clone();
        if !force && key == self.cursor_seen {
            return;
        }
        self.cursor_seen = key;
        let data = self.current();
        self.shell.detail_text = if data.detail.is_empty() { data.text } else { data.detail };
    }

    fn current(&self) -> Data {
        self.shell.tree.current().map(|r| r.data.clone()).unwrap_or_default()
    }

    fn query(&mut self) {
        if self.querying.is_some() {
            return;
        }
        self.last_query = Some(Instant::now());
        self.querying = Some(app::spawn(self.load));
    }

    fn query_if_due(&mut self, limit: Duration) {
        if due(self.last_query, Instant::now(), limit) {
            self.query();
        }
    }

    fn need_service(&self, cx: &mut Cx) -> Option<Service> {
        let Some(key) = self.current().service else {
            cx.warn("请先把光标移到桌面服务行");
            return None;
        };
        let fleet = config::load_fleet().ok()?;
        match services::find(&fleet, &key) {
            Ok(s) => Some(s),
            Err(e) => {
                cx.error(e);
                None
            }
        }
    }

    /// 对选中的桌面服务执行一个操作；未启用生命周期管理时只提示。
    fn run_action(&mut self, svc: Service, action: &'static str, cx: &mut Cx) {
        if svc.lifecycle.is_empty() {
            cx.warn(format!("{} 未启用容器生命周期管理", svc.display_key()));
            return;
        }
        let label = match action {
            "start" => "启动",
            "stop" => "停止",
            _ => "重启",
        };
        cx.notify(format!("正在{label} {}…", svc.display_key()));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let fleet = match config::load_fleet() {
                Ok(f) => f,
                Err(e) => {
                    tx.error(format!("{label}失败：{e}"), 10);
                    return;
                }
            };
            let result = match action {
                "start" => services::start(&fleet, &svc),
                "stop" => services::stop(&fleet, &svc),
                _ => services::restart(&fleet, &svc),
            };
            let message = match result {
                Ok(state) => {
                    let message = format!("{}：{}", svc.display_key(), services::describe(&state));
                    tx.send(Msg::Custom(Box::new(Done::State(svc.key(), state))));
                    tx.info(message.clone(), 10);
                    message
                }
                Err(e) => {
                    let message = format!("{label}失败：{e}");
                    tx.error(message.clone(), 10);
                    message
                }
            };
            tx.send(Msg::Log(message));
            tx.send(Msg::Refresh);
        });
    }

    fn confirmed(&mut self, action: &'static str, cx: &mut Cx) {
        let Some(svc) = self.need_service(cx) else { return };
        if svc.kind == "terminal" {
            cx.warn("请选择所属的桌面行来管理容器");
            return;
        }
        let target = if svc.systemd_unit.is_empty() { " Docker 容器".to_string() } else { format!("服务 {}", svc.systemd_unit) };
        let (verb, step) = if action == "stop" {
            ("停止", format!("停止对应本地转发，再停止远端{target}"))
        } else {
            ("重启", format!("重启远端{target}，并等待桌面健康检查通过"))
        };
        let (tx, title) = (self.tx.clone(), format!("{verb} {}？", svc.display_key()));
        cx.push(Confirm::simple(
            title,
            vec![step],
            Box::new(move |_, _| {
                tx.send(Msg::Custom(Box::new((action, svc))));
            }),
        ));
    }

    fn routes(&mut self, cx: &mut Cx) {
        let Some(key) = self.current().service else { return };
        let Ok(fleet) = config::load_fleet() else { return };
        let svc = match services::find(&fleet, &key) {
            Ok(s) => s,
            Err(e) => {
                cx.error(e);
                return;
            }
        };
        let tx = self.tx.clone();
        let on_pick: routemenu::OnPick = Box::new(move |spec: String, cx: &mut Cx| match Selection::parse(&spec) {
            Ok(sel) => start_open(&key, sel, None, &tx, cx),
            Err(e) => cx.error(e),
        });
        match routemenu::RouteMenu::new(&fleet, Subject::Service(svc), "", "", "", "", on_pick) {
            Ok(menu) => cx.push(menu),
            Err(e) => cx.error(e),
        }
    }

    /// 预设和自定义值都走正常的打开路径，复用桌面的转发连接。
    fn choose_resolution(&self, cx: &mut Cx) {
        let Some(svc) = self.need_service(cx) else { return };
        let Ok(fleet) = config::load_fleet() else { return };
        if !services::desktop_tools(&fleet, &svc) {
            cx.warn("此服务未启用看板分辨率设置");
            return;
        }
        let fixed = services::server_resolution(&svc);
        let mut items = vec![ui::Item::Header(format!("桌面分辨率 · {}", svc.display_key()))];
        // 服务端固定尺寸的桌面没有“跟随窗口”。
        if !fixed {
            items.push(ui::Item::Choice { key: "auto".into(), label: "跟随窗口".into(), enabled: true });
        }
        items.extend([
            ("640x360", "640 × 360"),
            ("800x450", "800 × 450"),
            ("960x540", "960 × 540"),
            ("1024x576", "1024 × 576"),
            ("1280x720", "1280 × 720"),
            ("1600x900", "1600 × 900"),
            ("1920x1080", "1920 × 1080"),
            ("2560x1440", "2560 × 1440"),
            ("custom", "自定义"),
        ].map(|(key, label)| ui::Item::Choice { key: key.into(), label: label.into(), enabled: true }));
        let (key, tx) = (svc.key(), self.tx.clone());
        cx.push(app::MenuLayer::new(items, "↑↓ 选择  Enter 打开  Esc 返回", Box::new(move |size, cx| {
            if size == "custom" {
                custom_resolution(key, tx, fixed, "", None, cx);
            } else {
                start_open(&key, Selection::default(), Some(size), &tx, cx);
            }
        })));
    }

    fn drain(&mut self, cx: &mut Cx) {
        let mut pending: Vec<(&'static str, Service)> = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Note(t, l, s) => cx.note(t, l, s),
                Msg::Log(line) => self.shell.log_line(line),
                Msg::Refresh | Msg::Rescan => {
                    self.querying = None;
                    self.query();
                }
                Msg::Copy(text) => cx.copy(text),
                Msg::Offer(..) => {}
                Msg::Custom(any) => {
                    match any.downcast::<Done>() {
                        Ok(done) => {
                            // 先用动作返回的状态更新这一行，不必等全舰队状态查询。
                            let Done::State(key, state) = *done;
                            self.states.insert(key, state);
                            self.render();
                        }
                        // 确认弹层的回调经消息交回（需要 &mut self）：确认后的停止/重启。
                        Err(any) => {
                            if let Ok(b) = any.downcast::<(&'static str, Service)>() {
                                pending.push(*b);
                            }
                        }
                    }
                }
            }
        }
        for (action, svc) in pending {
            self.run_action(svc, action, cx);
        }
    }
}

impl Default for DesktopsPage {
    fn default() -> Self {
        Self::new()
    }
}

impl Layer for DesktopsPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.shell.draw(buf, area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.shell.tree.key(k) {
            self.cursor_moved(false);
            return true;
        }
        match k.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(key) = self.current().service {
                    start_open(&key, Selection::default(), None, &self.tx, cx);
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.shell.tree.to_parent();
                self.cursor_moved(false);
            }
            KeyCode::Esc => cx.acts.push(app::Act::PrevTab),
            KeyCode::Char('v') => self.routes(cx),
            KeyCode::Char('f') => self.choose_resolution(cx),
            KeyCode::Char('s') => {
                if let Some(svc) = self.need_service(cx) {
                    self.run_action(svc, "start", cx);
                }
            }
            KeyCode::Char('S') => self.confirmed("stop", cx),
            KeyCode::Char('R') => self.confirmed("restart", cx),
            KeyCode::Char('y') => {
                let text = self.current().text;
                if !text.is_empty() {
                    cx.copy(text);
                }
            }
            KeyCode::Char('Y') => cx.copy(self.shell.tree.copy_all()),
            KeyCode::Char('r') => {
                self.render();
                self.query();
            }
            KeyCode::Char('L') => self.shell.toggle_log(),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if self.shell.tree.click(x, y) {
            self.cursor_moved(false);
            if double {
                if let Some(key) = self.current().service {
                    start_open(&key, Selection::default(), None, &self.tx, cx);
                }
            }
        }
    }

    fn wheel(&mut self, down: bool) {
        self.shell.tree.wheel(down);
        self.cursor_moved(false);
    }

    /// 看板对打开过的页面都会调用 tick，包括切走的页面，所以这里只收取结果，不发起定时查询。
    fn tick(&mut self, cx: &mut Cx) {
        self.drain(cx);
        if let Some(r) = self.querying.as_ref().and_then(Bg::poll) {
            self.querying = None;
            match r {
                Ok(states) => {
                    self.states = states;
                    self.render();
                }
                Err(e) => cx.error(format!("桌面容器状态查询失败：{e}")),
            }
        }
    }
}

impl Page for DesktopsPage {
    fn focus(&mut self, _cx: &mut Cx) {
        if !self.rendered {
            self.render();
        }
        self.query_if_due(STATUS_STALE);
    }
    /// 只对当前页调用，定时查询放在这里，切走后自然停止。
    fn refresh(&mut self, _cx: &mut Cx) {
        self.render();
        self.query_if_due(STATUS_INTERVAL);
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(DesktopsPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 查询过的页面，上次查询在 ago 之前；查询函数不连接设备。
    fn page_queried(ago: Duration) -> (DesktopsPage, Instant) {
        let at = Instant::now().checked_sub(ago).expect("系统运行时间应长于查询间隔");
        let mut page = DesktopsPage::new();
        page.load = || Ok(HashMap::new());
        page.last_query = Some(at);
        (page, at)
    }

    #[test]
    fn due_at_interval_boundary() {
        let last = Instant::now();
        for limit in [STATUS_STALE, STATUS_INTERVAL] {
            assert!(due(None, last, limit));
            assert!(!due(Some(last), last + limit - Duration::from_millis(1), limit));
            assert!(due(Some(last), last + limit, limit));
        }
        // 时钟读数早于上次查询时不算过期。
        assert!(!due(Some(last + STATUS_STALE), last, STATUS_STALE));
    }

    /// 切走后看板只调用 tick：不论隔多久都不查询。
    #[test]
    fn hidden_page_never_queries() {
        let (mut page, at) = page_queried(STATUS_INTERVAL * 2);
        for _ in 0..3 {
            page.tick(&mut Cx::default());
        }
        assert!(page.querying.is_none());
        assert_eq!(page.last_query, Some(at));
    }

    #[test]
    fn focus_queries_only_stale_states() {
        let (mut page, at) = page_queried(Duration::from_secs(1));
        page.focus(&mut Cx::default());
        assert_eq!(page.last_query, Some(at));
        let (mut page, at) = page_queried(STATUS_STALE);
        page.focus(&mut Cx::default());
        assert!(page.querying.is_some() && page.last_query > Some(at));
    }

    #[test]
    fn first_focus_queries() {
        let (mut page, _) = page_queried(Duration::ZERO);
        page.last_query = None;
        page.focus(&mut Cx::default());
        assert!(page.querying.is_some());
    }

    #[test]
    fn visible_page_queries_at_interval() {
        let (mut page, at) = page_queried(STATUS_INTERVAL - Duration::from_secs(60));
        page.refresh(&mut Cx::default());
        assert_eq!(page.last_query, Some(at));
        let (mut page, at) = page_queried(STATUS_INTERVAL);
        page.refresh(&mut Cx::default());
        assert!(page.querying.is_some() && page.last_query > Some(at));
    }
}
