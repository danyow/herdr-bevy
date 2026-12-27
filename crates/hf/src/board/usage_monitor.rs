//! 资源页签：各设备的 CPU、内存、磁盘一览，容器缩进在宿主机下；
//! Enter 重新采样当前设备，s 采样全部（monitor_sample，经节点选路读取），y 复制行，Esc 返回。

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use serde_json::{Map, Value};

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::ui::{self, cell};
use super::usage::{self, Sheet, c, level_style, sty, usage_style};
use crate::config::{self, Fleet};
use crate::monitor::{self, Sample, ago, human};

pub const KEYS: &str = "↑↓ 选择  Enter 重新采样当前设备  s 采样全部  y 复制行  Esc 返回";
const COLS: [(&str, usize); 8] =
    [("设备", 26), ("CPU 已用", 8), ("趋势", 13), ("负载", 16), ("内存已用", 18), ("磁盘已用", 16), ("剩余", 9), ("更新", 12)];

struct Data {
    fleet: Option<Fleet>,
    config: Map<String, Value>,
    at: f64,
    rows: Vec<(String, Sample)>,
    error: String,
}

fn load() -> Data {
    match config::load_fleet() {
        Ok(fleet) => {
            let (at, rows) = monitor::load_state_at();
            let config = monitor::settings(&fleet);
            Data { fleet: Some(fleet), config, at, rows, error: String::new() }
        }
        Err(e) => Data { fleet: None, config: Map::new(), at: 0.0, rows: vec![], error: e },
    }
}

/// 机器的可见名称：别名优先，容器加“（容器）”，没有宿主机时再加“  宿主机未知”。
pub fn title(fleet: &Fleet, parents: &crate::topology::Parents, name: &str) -> String {
    let host = fleet.host(name);
    let mut title = host.map(|h| h.alias.as_str()).filter(|a| !a.is_empty()).unwrap_or(name).to_string();
    let has_parent = parents.iter().any(|(k, _)| k == name);
    let container = has_parent
        || fleet.hosts().any(|h| {
            h.name == name
                && (h.raw.get("parent").is_some_and(config::truthy)
                    || h.raw.get("container").is_some_and(config::truthy)
                    || h.tags.iter().any(|t| t == "container"))
        });
    if container {
        title.push_str("（容器）");
        if !has_parent {
            title.push_str("  宿主机未知");
        }
    }
    title
}

/// node_alias：别名优先，否则登记名。
pub fn alias(fleet: &Fleet, name: &str) -> String {
    fleet.host(name).map(|h| h.alias.as_str()).filter(|a| !a.is_empty()).unwrap_or(name).to_string()
}

fn level(value: f64, warn: i64, error: Option<i64>) -> &'static str {
    if let Some(error) = error
        && value >= error as f64
    {
        return "error";
    }
    if value >= warn as f64 { "warn" } else { "" }
}

fn cfg(config: &Map<String, Value>, key: &str) -> i64 {
    config.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn py_g(value: f64) -> String {
    crate::pyformat::format_g(value)
}

pub struct MonitorPage {
    sheet: Sheet,
    names: Vec<String>,
    data: Data,
    busy: BTreeSet<String>,
    loading: Option<Bg<Data>>,
    again: bool,
    jobs: Vec<Bg<(Vec<String>, String)>>,
}

impl MonitorPage {
    pub fn new() -> MonitorPage {
        let mut config: Map<String, Value> = Map::new();
        config.insert("enabled".into(), Value::Bool(true));
        MonitorPage {
            sheet: Sheet::new(KEYS, &COLS, 9),
            names: vec![],
            data: Data { fleet: None, config, at: 0.0, rows: vec![], error: String::new() },
            busy: BTreeSet::new(),
            loading: None,
            again: false,
            jobs: vec![],
        }
    }

    /// 后台读取状态文件，不连接设备。
    fn reload(&mut self) {
        if self.loading.is_some() {
            self.again = true;
            return;
        }
        self.loading = Some(app::spawn(load));
    }

    fn status(&mut self) {
        let d = &self.data;
        let mut text = if !d.error.is_empty() {
            format!("读取失败：{}", d.error)
        } else if d.config.get("enabled") == Some(&Value::Bool(false)) {
            "定时采样已关闭（fleet.toml [monitor] enabled = false），仍可按 s 手动采样".to_string()
        } else if d.at == 0.0 {
            "还没有采样结果，控制端守护进程会定时采样，也可按 s 立即采样".to_string()
        } else {
            format!("最近采样：{}  每 {} 秒一次", ago(usage::now() - d.at), cfg(&d.config, "interval"))
        };
        if !self.busy.is_empty() {
            text.push_str("  正在采样…");
        }
        let mut spans = vec![(text, ui::dim())];
        if d.at != 0.0 && d.error.is_empty() {
            spans.extend(usage::legend(
                "    百分比为已用量：",
                [("green", "正常".into()), ("yellow", "偏高".into()), ("bold red", "过高".into())],
            ));
        }
        self.sheet.status = spans;
    }

    fn render(&mut self) {
        self.status();
        self.names.clear();
        let Some(fleet) = self.data.fleet.as_ref() else {
            self.sheet.set_rows(vec![], vec![]);
            return;
        };
        let now = usage::now();
        let config = &self.data.config;
        let parents = crate::topology::parents(fleet);
        let order: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).collect();
        let key = |name: &str| order.iter().position(|n| n == name).unwrap_or(usize::MAX);
        let mut rows = Vec::new();
        let mut details = Vec::new();
        for (name, prefix) in crate::topology::tree_rows(&order, &parents, key) {
            let title = title(fleet, &parents, &name);
            let heading = if alias(fleet, &name) == name { title.clone() } else { format!("{title}（{name}）") };
            let row = self.data.rows.iter().find(|(k, _)| *k == name).map(|(_, s)| s);
            self.names.push(name.clone());
            let style = match row {
                Some(r) => level_style(usage::level_of(monitor::findings(r, config).iter().map(|(l, _)| *l))),
                None => Default::default(),
            };
            let label = ui::styled(format!("{prefix}{title}"), style);
            let Some(row) = row.filter(|r| r.truthy("at")) else {
                let note = if self.busy.contains(&name) {
                    "采样中…".to_string()
                } else {
                    row.map(|r| crate::secret::py_str(r.get("error"))).unwrap_or_else(|| "还没有采样".into())
                };
                let mut cells = vec![label];
                cells.extend((0..6).map(|_| cell("")));
                cells.push(c(note.clone(), "dim"));
                rows.push(cells);
                details.push(format!("{heading}\n{note}"));
                continue;
            };
            let cpu = row.get("cpu");
            let cpu_cell = if cpu.is_null() {
                cell("—")
            } else {
                let v = monitor::num(cpu);
                ui::styled(format!("{v:.0}%"), usage_style(level(v, cfg(config, "cpu_warn"), None)))
            };
            let load = if !row.truthy("container") {
                cell(row.numbers("load").iter().map(|x| format!("{x:.2}")).collect::<Vec<_>>().join(" "))
            } else {
                c("同宿主机", "dim")
            };
            let memory = if row.truthy("memory_total") {
                let p = row.memory_percent();
                ui::styled(
                    format!("{p}% {}", human(monitor::num(row.get("memory_total")))),
                    usage_style(level(p as f64, cfg(config, "memory_warn"), Some(cfg(config, "memory_error")))),
                )
            } else {
                cell("—")
            };
            // 占用率最高的磁盘；相同时取剩余空间小的，再相同取第一个。
            let disks = row.disks();
            let mut worst: Option<&monitor::Disk> = None;
            for d in &disks {
                if worst.is_none_or(|w| (d.percent(), -d.free) > (w.percent(), -w.free)) {
                    worst = Some(d);
                }
            }
            let (disk_cell, free_cell) = match worst {
                Some(d) => {
                    let low = d.free < cfg(config, "disk_free_gb") as f64 * monitor::GB;
                    let mut lv = level(d.percent() as f64, cfg(config, "disk_warn"), Some(cfg(config, "disk_error")));
                    if lv.is_empty() && low {
                        lv = "warn";
                    }
                    (
                        ui::styled(format!("{}% {}", d.percent(), d.mount), usage_style(lv)),
                        ui::styled(human(d.free), usage_style(lv)),
                    )
                }
                None => (cell("—"), cell("—")),
            };
            let when = if self.busy.contains(&name) {
                c("采样中…", "dim")
            } else if row.truthy("error") {
                c(format!("失败 {}", ago(now - monitor::num(row.get("checked")))), "yellow")
            } else {
                c(ago(now - monitor::num(row.get("at"))), "dim")
            };
            rows.push(vec![
                label,
                cpu_cell,
                ui::styled(usage::sparkline(&row.numbers("history"), 12), sty("cyan")),
                load,
                memory,
                disk_cell,
                free_cell,
                when,
            ]);
            details.push(self.detail(&heading, row, now));
        }
        self.sheet.set_rows(rows, details);
    }

    fn detail(&self, heading: &str, row: &Sample, now: f64) -> String {
        let config = &self.data.config;
        let cores = monitor::num(row.get("cores"));
        let mut lines = vec![format!(
            "{heading}  采样于 {}{}",
            ago(now - monitor::num(row.get("at"))),
            if cores != 0.0 { format!("  CPU {} 核", crate::secret::py_str(row.get("cores"))) } else { String::new() }
        )];
        if row.truthy("error") {
            lines.push(format!(
                "最近一次采样失败（{}）：{}，以下是上次成功的数据",
                ago(now - monitor::num(row.get("checked"))),
                crate::secret::py_str(row.get("error"))
            ));
        }
        for (level, text) in monitor::findings(row, config) {
            lines.push(format!("[{}] {text}", usage::level_word(level)));
        }
        if row.truthy("container") {
            let cpu = if row.truthy("cpu_limit") {
                format!("限额 {} 核，百分比按限额算", py_g(monitor::num(row.get("cpu_limit"))))
            } else {
                "不限额，百分比按整机核数算".to_string()
            };
            let memory = if row.truthy("memory_limited") { "有限额" } else { "不限额，总量是宿主机内存" };
            lines.push(format!(
                "容器：CPU 和内存取自容器 cgroup，CPU {cpu}，内存{memory}。负载和磁盘与宿主机共用，磁盘告警由宿主机报告，没有限额时也不单独报 CPU 和内存"
            ));
        }
        if row.truthy("memory_total") {
            lines.push(format!(
                "内存 {}%  已用 {} / 共 {}",
                row.memory_percent(),
                human(monitor::num(row.get("memory_used"))),
                human(monitor::num(row.get("memory_total")))
            ));
        }
        for d in row.disks() {
            lines.push(format!(
                "磁盘 {}  {}%  已用 {} / 共 {}  剩余 {}",
                d.mount,
                d.percent(),
                human(d.used),
                human(d.total),
                human(d.free)
            ));
        }
        let top: Vec<String> = row.get("top").as_array().into_iter().flatten().map(crate::secret::py_str).collect();
        if !top.is_empty() {
            lines.push("占用较高的进程（ps 统计）：".into());
            lines.extend(top.iter().map(|t| format!("  {t}")));
        }
        lines.join("\n")
    }

    fn sample(&mut self, names: Vec<String>) {
        let names: Vec<String> = names.into_iter().filter(|n| !self.busy.contains(n)).collect();
        if names.is_empty() {
            return;
        }
        self.busy.extend(names.iter().cloned());
        self.render();
        let wanted = names.clone();
        self.jobs.push(app::spawn(move || {
            let error = match config::load_fleet() {
                Ok(fleet) => crate::monitor_sample::sample_names(&fleet, &wanted).err().unwrap_or_default(),
                Err(e) => e,
            };
            (wanted, error)
        }));
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(mut cells) = self.sheet.row_cells() else { return };
        // 复制时去掉树形缩进
        cells[0] = cells[0].trim_start_matches(['│', '├', '└', '─', ' ']).to_string();
        cx.copy(cells.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  "));
        cx.notify("已复制当前行");
    }
}

impl Layer for MonitorPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.sheet.draw(buf, area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.sheet.table.key(k) {
            self.sheet.show_detail();
            return true;
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Enter => {
                if let Some(name) = self.names.get(self.sheet.table.cursor).cloned() {
                    self.sample(vec![name]);
                }
            }
            KeyCode::Char('s') => self.sample(self.names.clone()),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        self.sheet.click(x, y);
    }

    fn wheel(&mut self, down: bool) {
        self.sheet.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(data) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            self.data = data;
            self.render();
            if std::mem::take(&mut self.again) {
                self.reload();
            }
        }
        let mut done = Vec::new();
        self.jobs.retain(|job| match job.poll() {
            Some(result) => {
                done.push(result);
                false
            }
            None => true,
        });
        for (names, error) in done {
            for n in &names {
                self.busy.remove(n);
            }
            if !error.is_empty() {
                cx.error(error);
            }
            self.reload();
        }
    }
}

impl Page for MonitorPage {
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
    Box::new(MonitorPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::app::Host;
    use crate::board::select::screen_text;
    use ratatui::crossterm::event::{MouseButton, MouseEventKind};
    use serde_json::json;

    fn fixture() -> MonitorPage {
        let raw = config::parse_text(
            "[nodes.ctl-linux]\nuser = \"a\"\n[nodes.box]\nuser = \"a\"\n[node_aliases]\nctl-linux = \"ctl\"\n[container_hosts]\nbox = \"ctl-linux\"\n",
        )
        .unwrap();
        let fleet = config::parse_fleet(raw, false).unwrap();
        let mut page = MonitorPage::new();
        let now = usage::now();
        let row = |v: Value| Sample(v.as_object().unwrap().clone());
        page.data = Data {
            config: monitor::settings(&fleet),
            fleet: Some(fleet),
            at: now - 5.0,
            rows: vec![(
                "ctl-linux".into(),
                row(json!({"device": "ctl-linux", "at": now - 5.0, "checked": now - 5.0, "error": "", "cpu": 12.0, "cores": 4,
                    "load": [0.5, 0.25, 0.0], "memory_total": 8000000000u64, "memory_used": 2000000000u64,
                    "disks": [{"mount": "/", "total": 100, "used": 96, "free": 4}], "top": [], "history": [12.0],
                    "container": false, "cpu_limit": 0, "memory_limited": false})),
            )],
            error: String::new(),
        };
        page.render();
        page
    }

    #[test]
    fn host_keyboard_and_drag() {
        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-monitor").then(|| Box::new(fixture()) as Box<dyn Page>)
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-monitor");
        let mut cx = Cx::default();
        board.start("monitor", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 140, 30));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains(KEYS), "{text}");
        assert!(text.contains("百分比为已用量：正常 偏高 过高"), "{text}");
        assert!(text.contains("ctl                         12%"), "{text}");
        assert!(text.contains("└─ box（容器）"), "{text}");
        assert!(text.contains("[错误] 磁盘 / 已用 96%，剩余 4B"), "{text}");
        host.key(KeyEvent::from(KeyCode::Down));
        let text = draw(&mut host);
        assert!(text.contains("box（容器）\n") || text.contains(" box（容器）  "), "{text}");
        assert!(text.contains("还没有采样"), "{text}");
        // 拖选不触发采样
        let y = text.lines().position(|l| l.contains("ctl   ")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 10, y + 1);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 10, y + 1);
        assert!(host.sel.active());
        assert!(host.sel.text(&host.screen).starts_with("ctl"));
        assert!(!draw(&mut host).contains("采样中"));
        host.key(KeyEvent::from(KeyCode::Esc));
        assert!(!draw(&mut host).contains("百分比为已用量"));
    }
}
