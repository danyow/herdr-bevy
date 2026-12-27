//! 机器 › 设备角色、功能对照、残留盘点。
//!
//! 三个子页签共用一个组件，用 mode 区分（matrix / map / residue）。数据只读本地：fleet.toml 的角色声明、
//! 角色目录与最近一次残留扫描（residue.json），不连接设备；s 只读扫描舰队后保存结果。
//! 矩阵按 Enter 打开角色变更弹层（role_change.rs）。本页不提供清理资源的操作。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::role_change::RoleChange;
use super::ui::{self, put, sw};
use crate::config;
use crate::residue::{self, DeviceScan};
use crate::role_catalog::{self, Catalog};
use crate::roles::{self, Device};

pub const GROUPS: [&str; 6] = ["控制", "工作", "Agent", "网络", "容器", "服务"];

/// 分组列：叠加角色自己的分组排在内置的之后。
pub fn groups() -> Vec<&'static str> {
    let mut out = GROUPS.to_vec();
    for extra in &crate::role_overlay::current().roles {
        if extra.role.group != "基础" && !out.contains(&extra.role.group) {
            out.push(extra.role.group);
        }
    }
    out
}

pub fn form_label(form: &str) -> String {
    match form {
        "pc" => "电脑".into(),
        "vps" => "VPS".into(),
        "container" => "容器".into(),
        other => other.into(),
    }
}

/// 只用于显示；配置、命令和详情仍使用完整角色 ID。
pub fn role_label(name: &str) -> String {
    let label = match name {
        "member" => "成员",
        "ssh-target" => "SSH",
        "controller" => "主控",
        "temp-controller" => "临控",
        "secrets" => "密钥",
        "backup" => "备份",
        "workstation" => "工作机",
        "mobile" => "手机",
        "workspace" => "工作区",
        "agent-sub" => "订阅",
        "agent-custom" => "自管",
        "agent-skills" => "技能",
        "agent-rules" => "入口规范",
        "github-cli" => "gh",
        "workspace-mount" => "挂载",
        "workspace-hc" => "经hc",
        "tailnet" => "TS",
        "tailnet-connector" => "TS连接器",
        "clash-client" => "Clash",
        "jump" => "跳板",
        "transit" => "中转",
        "latency-probe" => "测速",
        "docker-host" => "Docker",
        "disk-care" => "磁盘维护",
        "desktop" => "桌面",
        "desktop-client" => "开桌面",
        "desktop-tools" => "桌面工具",
        "desktop-terminal-client" => "开网页终端",
        "android" => "安卓",
        "tailnet-gateway" => "内网网关",
        "tailnet-derp" => "DERP",
        "easytier" => "EasyTier",
        "mesh-exit" => "内网出口",
        "wg-peer" => "WG",
        other => {
            let extra = crate::role_overlay::current().roles.iter().find(|r| r.role.name == other);
            return extra.map(|r| r.short.as_str()).filter(|s| !s.is_empty()).unwrap_or(other).to_string();
        }
    };
    label.into()
}

const MODES: [(&str, &str); 3] = [("matrix", "设备角色"), ("map", "功能对照"), ("residue", "残留盘点")];

/// 三个视图的操作键（roles_board.KEYS）。
pub fn keys_of(mode: &str) -> &'static str {
    match mode {
        "map" => "↑↓ 选择  s 只读扫描  y 复制行  Esc 返回",
        "residue" => "↑↓ 选择  f 筛选  s 只读扫描  y 复制行  Esc 返回",
        _ => "↑↓ 选择  Enter 变更角色  s 只读扫描  y 复制行  Esc 返回",
    }
}

const FILTERS: [&str; 5] = ["all", "residue", "reclaimable", "unknown", "ignored"];

fn filter_label(filter: &str) -> &'static str {
    if filter == "all" { "全部" } else { residue::category_label(filter) }
}

fn category_style(category: &str) -> Style {
    match category {
        "residue" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        "reclaimable" => Style::default().fg(Color::Yellow),
        _ => ui::dim(),
    }
}

const ACTIONS: &str = "操作：Enter 变更本设备角色（空格勾选，Enter 预览，再按 Enter 执行）  2 功能对照看各角色的组件和删除影响\n命令行：hb role show <设备>  hb role check <设备>  hb role plan <设备>";

fn form_order(form: &str) -> usize {
    match form {
        "pc" => 0,
        "vps" => 1,
        "container" => 2,
        _ => 9,
    }
}

/// 一次读取的页面数据（RolesData）。
#[derive(Clone, Default)]
pub struct RolesData {
    pub devices: Vec<Device>,
    pub labels: HashMap<String, String>,
    pub catalog: Option<Arc<Catalog>>,
    pub scans: Vec<DeviceScan>,
    pub scanned_at: f64,
    pub error: String,
    pub prefixes: HashMap<String, String>,
    pub inventory: HashMap<String, Vec<String>>,
}

impl RolesData {
    pub fn label(&self, name: &str) -> String {
        self.labels.get(name).cloned().unwrap_or_else(|| name.to_string())
    }
}

/// 读取声明、目录和最近一次扫描，不连接设备（load_data）。
pub fn load_data() -> RolesData {
    let attempt = || -> Result<RolesData, String> {
        let fleet = config::load_fleet()?;
        let (devices, errors) = roles::load_declared(&fleet)?;
        let (at, scans) = residue::load_state();
        let labels: HashMap<String, String> =
            devices.iter().map(|d| (d.name.clone(), fleet.host(&d.name).map(|h| h.display_name().to_string()).unwrap_or_else(|| d.name.clone()))).collect();
        // 同级按形态、再按显示名（不区分大小写）排序：先算出全序再交给 tree_rows。
        let mut rank: Vec<&Device> = devices.iter().collect();
        rank.sort_by_key(|d| (form_order(&d.form), labels[&d.name].to_lowercase()));
        let order: HashMap<String, usize> = rank.iter().enumerate().map(|(i, d)| (d.name.clone(), i)).collect();
        let names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
        let rows = crate::topology::tree_rows(&names, &crate::topology::parents(&fleet), |n| order.get(n).copied().unwrap_or(usize::MAX));
        let ordered: Vec<Device> = rows.iter().filter_map(|(n, _)| devices.iter().find(|d| d.name == *n).cloned()).collect();
        let prefixes = rows.into_iter().collect();
        let inventory = devices.iter().map(|d| (d.name.clone(), residue::inventory_sources(&fleet, &d.name))).collect();
        let catalog = role_catalog::load_lenient()?;
        Ok(RolesData { devices: ordered, labels, catalog: Some(Arc::new(catalog)), scans, scanned_at: at, error: errors.join("；"), prefixes, inventory })
    };
    attempt().unwrap_or_else(|e| RolesData { error: e, ..Default::default() })
}

fn unknown_roles(device: &Device) -> Vec<String> {
    device.roles.iter().filter(|n| roles::role(n).is_none()).cloned().collect()
}

/// 角色从哪来：自己声明、基础角色，或随哪个声明的角色带入（role_origin）。
pub fn role_origin(name: &str, device: &Device) -> String {
    if device.roles.iter().any(|r| r == name) {
        return "声明".into();
    }
    if name == "member" || name == "ssh-target" {
        return "基础".into();
    }
    let owners: Vec<String> = device.roles.iter().filter(|o| roles::role(o).is_some_and(|r| r.requires.contains(&name))).map(|o| role_label(o)).collect();
    if owners.is_empty() { "推导".into() } else { format!("随{}", owners.join("、")) }
}

// ---- 详情区：文字段与网格表 ----

#[derive(Clone, Debug)]
pub enum Part {
    Text(String, Style),
    /// 首行是表头（加粗），各列按内容宽度排开，列间留两格，太宽时折行（rich Table.grid）。
    Grid(Vec<Vec<(String, Style)>>),
}

/// 一台设备生效的角色：中文名、来源、作用、带来的命令和看板页、ID（device_roles_table）。
pub fn device_roles_table(device: &Device, catalog: Option<&Catalog>) -> Part {
    let mut rows = vec![["角色", "来源", "作用", "相关命令", "看板页", "ID"].map(|l| (l.to_string(), ui::bold())).to_vec()];
    let mut names: Vec<String> = device.effective.clone();
    names.extend(device.roles.iter().filter(|n| !device.effective.contains(n)).cloned());
    for name in names {
        let role = roles::role(&name);
        let spec = catalog.and_then(|c| c.role(&name));
        let commands = spec.filter(|s| !s.commands.is_empty()).map(|s| s.commands.join(" ")).unwrap_or_else(|| "—".into());
        let board = spec.filter(|s| !s.board.is_empty()).map(|s| s.board.join(" ")).unwrap_or_else(|| "—".into());
        let d = Style::default();
        rows.push(vec![
            (role_label(&name), d),
            (role_origin(&name, device), d),
            (role.map(|r| r.summary.to_string()).unwrap_or_else(|| "本机 hb 不认识这个角色".into()), d),
            (commands, d),
            (board, d),
            (name.clone(), ui::dim()),
        ]);
    }
    Part::Grid(rows)
}

/// 按空格换行；单词超出宽度时按字符折断（rich 的 fold）。
pub fn word_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        for word in raw.split(' ') {
            let candidate = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if sw(&candidate) <= width {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            // 单词本身太长：折断。
            let mut piece = String::new();
            for c in word.chars() {
                if sw(&piece) + ui::cw(c) > width {
                    out.push(std::mem::take(&mut piece));
                }
                piece.push(c);
            }
            line = piece;
        }
        out.push(line);
    }
    out
}

/// 网格列宽：按内容宽度，超出时反复缩窄最宽的列。
/// 算法移植自 rich 15.0.0 的 table.py（见 THIRD-PARTY-NOTICES.md）。
fn grid_widths(rows: &[Vec<(String, Style)>], width: usize) -> Vec<usize> {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths: Vec<usize> = (0..n)
        .map(|c| rows.iter().map(|r| r.get(c).map(|(t, _)| t.split('\n').map(sw).max().unwrap_or(0)).unwrap_or(0)).max().unwrap_or(0) + if c + 1 < n { 2 } else { 0 })
        .collect();
    loop {
        let total: usize = widths.iter().sum();
        if total <= width {
            break;
        }
        let excess = total - width;
        let max = *widths.iter().max().unwrap_or(&0);
        let second = widths.iter().copied().filter(|w| *w != max).max().unwrap_or(0);
        let diff = max - second;
        if diff == 0 {
            // 全部一样宽：平均缩窄。
            let count = widths.len().max(1);
            let cut = excess.div_ceil(count);
            for w in widths.iter_mut() {
                *w = w.saturating_sub(cut).max(3);
            }
            if widths.iter().all(|w| *w == 3) {
                break;
            }
            continue;
        }
        let count = widths.iter().filter(|w| **w == max).count();
        let cut = excess.min(diff).div_ceil(count).min(diff);
        for w in widths.iter_mut().filter(|w| **w == max) {
            *w -= cut;
        }
    }
    widths
}

/// 把详情段落排成屏幕行（每行若干带样式的片段）。
pub fn layout(parts: &[Part], width: usize) -> Vec<Vec<(String, Style)>> {
    let mut lines = Vec::new();
    for part in parts {
        match part {
            Part::Text(text, style) => {
                for l in word_wrap(text, width) {
                    lines.push(vec![(l, *style)]);
                }
            }
            Part::Grid(rows) => {
                let widths = grid_widths(rows, width);
                let n = widths.len();
                for row in rows {
                    let cells: Vec<Vec<String>> = (0..n)
                        .map(|c| {
                            let pad = if c + 1 < n { 2 } else { 0 };
                            row.get(c).map(|(t, _)| word_wrap(t, widths[c].saturating_sub(pad).max(1))).unwrap_or_default()
                        })
                        .collect();
                    let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
                    for h in 0..height {
                        let mut line = Vec::new();
                        for c in 0..n {
                            let text = cells[c].get(h).cloned().unwrap_or_default();
                            let style = row.get(c).map(|(_, s)| *s).unwrap_or_default();
                            let fill = widths[c].saturating_sub(sw(&text));
                            line.push((text, style));
                            if c + 1 < n {
                                line.push((" ".repeat(fill), Style::default()));
                            }
                        }
                        lines.push(line);
                    }
                }
            }
        }
    }
    lines
}

pub fn parts_text(parts: &[Part]) -> String {
    layout(parts, 10_000).iter().map(|l| l.iter().map(|(t, _)| t.as_str()).collect::<String>().trim_end().to_string()).collect::<Vec<_>>().join("\n")
}

/// 可滚动的详情区。
#[derive(Default)]
pub struct Detail {
    pub parts: Vec<Part>,
    pub top: usize,
    pub area: Rect,
}

impl Detail {
    pub fn set(&mut self, parts: Vec<Part>) {
        self.parts = parts;
        self.top = 0;
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        ui::clear(buf, area, Style::default());
        let lines = layout(&self.parts, area.width as usize);
        self.top = self.top.min(lines.len().saturating_sub(area.height as usize));
        for (i, line) in lines.iter().skip(self.top).take(area.height as usize).enumerate() {
            let mut x = area.x;
            for (text, style) in line {
                x = put(buf, x, area.y + i as u16, text, *style, area.right().saturating_sub(x) as usize);
            }
        }
    }

    pub fn wheel(&mut self, down: bool) {
        let total = layout(&self.parts, self.area.width as usize).len();
        let max = total.saturating_sub(self.area.height as usize);
        self.top = if down { (self.top + 3).min(max) } else { self.top.saturating_sub(3) };
    }
}

// ---- 页面 ----

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub struct RolesPage {
    pub mode: String,
    pub filter: &'static str,
    pub data: RolesData,
    pub table: ui::Table,
    pub details: Vec<Vec<Part>>,
    pub detail: Detail,
    pub scanning: bool,
    /// 临时覆盖状态行（Enter 时设备声明了不认识的角色），下次重排时清除。
    status_note: Option<String>,
    loading: Option<Bg<RolesData>>,
    scan: Option<Bg<(RolesData, String)>>,
    /// 角色变更弹层关闭时是否执行过变更。
    changed: Option<std::sync::mpsc::Receiver<bool>>,
    area: Rect,
}

impl RolesPage {
    pub fn new() -> RolesPage {
        let mut table = ui::Table::new(vec![]);
        table.zebra = true;
        table.fixed = 1;
        RolesPage {
            mode: "matrix".into(),
            filter: "all",
            data: RolesData::default(),
            table,
            details: Vec::new(),
            detail: Detail::default(),
            scanning: false,
            status_note: None,
            loading: None,
            scan: None,
            changed: None,
            area: Rect::default(),
        }
    }

    pub fn reload(&mut self) {
        if self.loading.is_none() {
            self.loading = Some(app::spawn(load_data));
        }
    }

    pub fn apply_data(&mut self, data: RolesData) {
        self.data = data;
        self.render_table();
    }

    fn status(&self) -> String {
        if self.scanning {
            return "正在只读扫描舰队，不会修改设备…".into();
        }
        if !self.data.error.is_empty() {
            return format!("读取失败：{}", self.data.error);
        }
        if self.data.scanned_at == 0.0 {
            return "还没有扫描结果，按 s 开始只读扫描".into();
        }
        let minutes = ((now() - self.data.scanned_at) / 60.0).max(0.0) as i64;
        let failed: Vec<String> = self.data.scans.iter().filter(|r| !r.error.is_empty()).map(|r| self.data.label(&r.device)).collect();
        let text = format!("最近扫描：{minutes} 分钟前");
        if failed.is_empty() { text } else { format!("{text}  未完成：{}", failed.join("、")) }
    }

    pub fn status_line(&self) -> String {
        if let Some(note) = &self.status_note {
            return note.clone();
        }
        let mode = MODES.iter().find(|(k, _)| *k == self.mode).map(|(_, v)| *v).unwrap_or("");
        let suffix = if self.mode == "residue" { format!("  筛选：{}", filter_label(self.filter)) } else { String::new() };
        format!("{mode}  {}{suffix}", self.status())
    }

    /// 按当前视图重建表格与每行的详情，光标留在同一行号。
    pub fn render_table(&mut self) {
        self.status_note = None;
        let row = self.table.cursor;
        self.details.clear();
        let (labels, rows) = match self.mode.as_str() {
            "map" => self.map_rows(),
            "residue" => self.residue_rows(),
            _ => self.matrix_rows(),
        };
        // 列宽按内容。
        let cols = labels
            .iter()
            .enumerate()
            .map(|(i, l)| ui::Column { label: l.clone(), width: rows.iter().map(|r| r.get(i).map(|c| sw(&c.text)).unwrap_or(0)).max().unwrap_or(0).max(sw(l)) })
            .collect();
        self.table.cols = cols;
        self.table.set_rows(rows);
        if !self.table.rows.is_empty() {
            self.table.cursor = row.min(self.table.rows.len() - 1);
        }
        self.show_detail();
    }

    fn matrix_rows(&mut self) -> (Vec<String>, Vec<Vec<ui::Cell>>) {
        // 舰队配置可能已声明本机 hb 不认识的角色：原样列出角色 ID，不让看板崩溃。
        let unknown: HashMap<String, Vec<String>> = self.data.devices.iter().map(|d| (d.name.clone(), unknown_roles(d))).collect();
        let extra = unknown.values().any(|v| !v.is_empty());
        let mut labels: Vec<String> = ["设备", "形态"].iter().chain(groups().iter()).map(|s| s.to_string()).collect();
        labels.push("残留".into());
        if extra {
            labels.push("未识别".into());
        }
        let mut rows = Vec::new();
        for device in &self.data.devices {
            let scan = self.data.scans.iter().find(|r| r.device == device.name);
            let spare = match scan {
                None => "未扫描".to_string(),
                Some(s) if !s.error.is_empty() && s.items.is_empty() => "未知".to_string(),
                Some(s) => s.items.iter().filter(|i| i.category == "residue" || i.category == "reclaimable").count().to_string(),
            };
            let label = self.data.label(&device.name);
            let mut cells = vec![
                ui::cell(format!("{}{label}", self.data.prefixes.get(&device.name).map(String::as_str).unwrap_or(""))),
                ui::cell(form_label(&device.form)),
            ];
            for group in groups() {
                let names: Vec<String> = device.roles.iter().filter(|n| roles::role(n).is_some_and(|r| r.group == group)).map(|n| role_label(n)).collect();
                cells.push(ui::cell(names.join(" ")));
            }
            cells.push(ui::cell(spare.clone()));
            if extra {
                cells.push(ui::cell(unknown[&device.name].join(" ")));
            }
            rows.push(cells);
            let heading = if label == device.name { label.clone() } else { format!("{label}（{}）", device.name) };
            let head = format!(
                "{heading}  {}  接入 {}  hc {}  残留/可回收 {spare}",
                form_label(&device.form),
                if device.kind == "hf" { "hb" } else { &device.kind },
                if device.hc.is_empty() { "—" } else { &device.hc }
            );
            let mut notes = Vec::new();
            let sources: Vec<(String, Option<Vec<i64>>)> = self
                .data
                .inventory
                .get(&device.name)
                .into_iter()
                .flatten()
                .map(|name| (name.clone(), scan.and_then(|s| s.container_summary.iter().find(|(k, _)| k == name)).and_then(|(_, v)| v.clone())))
                .collect();
            notes.extend(residue::inventory_lines(&sources));
            if !device.unconfirmed.is_empty() {
                notes.push(format!("待确认：{}", device.unconfirmed.iter().map(|n| role_label(n)).collect::<Vec<_>>().join("、")));
            }
            if !unknown[&device.name].is_empty() {
                notes.push(format!("未识别：{}（本机 hb 不认识这些角色，升级 hb 后再变更）", unknown[&device.name].join(", ")));
            }
            let mut parts = vec![Part::Text(head, Style::default()), device_roles_table(device, self.data.catalog.as_deref())];
            if !notes.is_empty() {
                parts.push(Part::Text(notes.join("\n"), Style::default()));
            }
            parts.push(Part::Text(ACTIONS.into(), ui::dim()));
            self.details.push(parts);
        }
        (labels, rows)
    }

    fn map_rows(&mut self) -> (Vec<String>, Vec<Vec<ui::Cell>>) {
        let labels = ["角色", "角色 ID", "装", "卸", "组件", "命令", "删除时"].map(String::from).to_vec();
        let mut rows = Vec::new();
        let Some(catalog) = self.data.catalog.clone() else { return (labels, rows) };
        for spec in &catalog.roles {
            let comps: Vec<&str> = spec.components.iter().filter_map(|n| catalog.component(n)).map(|c| c.label.as_str()).collect();
            rows.push(vec![
                ui::cell(role_label(&spec.name)),
                ui::cell(spec.name.clone()),
                ui::cell(role_catalog::status_label(&spec.install)),
                ui::cell(role_catalog::status_label(&spec.remove)),
                ui::cell(comps.join("、")),
                ui::cell(spec.commands.join(" ")),
                ui::cell(spec.on_remove.clone()),
            ]);
            let summary = match roles::role(&spec.name) {
                Some(r) => format!("{}：{}", role_label(&spec.name), r.summary),
                None => role_label(&spec.name),
            };
            self.details.push(vec![Part::Text(format!("{summary}\n{}", role_catalog::render(&catalog, &[spec])), Style::default())]);
        }
        (labels, rows)
    }

    fn residue_rows(&mut self) -> (Vec<String>, Vec<Vec<ui::Cell>>) {
        let labels = ["设备", "分类", "占用", "内存", "状态", "资源", "说明"].map(String::from).to_vec();
        let mut items: Vec<&residue::Item> = self
            .data
            .scans
            .iter()
            .flat_map(|s| s.items.iter())
            .filter(|i| i.category != "active" && (self.filter == "all" || i.category == self.filter))
            .collect();
        items.sort_by_key(|i| -(i.size + i.memory));
        let mut rows = Vec::new();
        let mut details = Vec::new();
        for item in items {
            let cat = residue::category_label(&item.category);
            rows.push(vec![
                ui::cell(self.data.label(&item.device)),
                ui::styled(cat, category_style(&item.category)),
                ui::cell(if item.size != 0 { residue::human(item.size) } else { String::new() }),
                ui::cell(if item.memory != 0 { residue::human(item.memory) } else { String::new() }),
                ui::cell(item.state.clone()),
                ui::cell(item.resource.clone()),
                ui::cell(item.note.clone()),
            ]);
            let mut text = format!("{}  {}\n分类：{cat}", item.device, item.resource);
            if !item.owner.is_empty() {
                text += &format!("  来自角色：{}", item.owner);
            }
            if !item.note.is_empty() {
                text += &format!("\n{}", item.note);
            }
            text += "\n这里只显示，不会删除。";
            details.push(vec![Part::Text(text, Style::default())]);
        }
        self.details.extend(details);
        (labels, rows)
    }

    fn show_detail(&mut self) {
        let parts = self.details.get(self.table.cursor).cloned().unwrap_or_default();
        self.detail.set(parts);
    }

    pub fn next_filter(&mut self) {
        if self.mode != "residue" {
            return;
        }
        let i = FILTERS.iter().position(|f| *f == self.filter).unwrap_or(0);
        self.filter = FILTERS[(i + 1) % FILTERS.len()];
        self.render_table();
    }

    pub fn start_scan(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.render_table();
        self.scan = Some(app::spawn(|| {
            let mut error = String::new();
            let run = || -> Result<(), String> {
                let fleet = config::load_fleet()?;
                let (devices, errors) = roles::load_declared(&fleet)?;
                if !errors.is_empty() {
                    return Err(errors.join("；"));
                }
                let catalog = role_catalog::load()?;
                residue::save_state(&residue::scan(&fleet, &devices, None, &catalog))
            };
            if let Err(e) = run() {
                error = e;
            }
            (load_data(), error)
        }));
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(row) = self.table.rows.get(self.table.cursor) else { return };
        let text: Vec<&str> = row.iter().map(|c| c.text.as_str()).filter(|t| !t.is_empty()).collect();
        cx.copy(text.join("  "));
        cx.notify("已复制当前行");
    }

    fn open_change(&mut self, cx: &mut Cx) {
        if self.mode != "matrix" {
            return;
        }
        let Some(device) = self.data.devices.get(self.table.cursor).cloned() else { return };
        let label = self.data.label(&device.name);
        let names = unknown_roles(&device);
        if !names.is_empty() {
            self.status_note = Some(format!("{label} 声明了本机 hb 不认识的角色：{}；请先升级 hb 再变更角色", names.join(", ")));
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.changed = Some(rx);
        cx.push(RoleChange::new(device, label, self.data.catalog.clone(), Box::new(move |changed| {
            let _ = tx.send(changed);
        })));
    }

    fn moved(&mut self, before: usize) {
        if self.table.cursor != before {
            self.show_detail();
        }
    }
}

impl Default for RolesPage {
    fn default() -> Self {
        RolesPage::new()
    }
}

impl Layer for RolesPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.area = area;
        ui::clear(buf, area, Style::default());
        let inner = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        if inner.height < 4 {
            return;
        }
        let mut y = inner.y;
        for line in ui::wrap(keys_of(&self.mode), inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        for line in ui::wrap(&self.status_line(), inner.width as usize) {
            put(buf, inner.x, y, &line, ui::dim(), inner.width as usize);
            y += 1;
        }
        // 详情框取 13 行（含分隔线），空间不足时最多占一半，其余留给表格。
        let detail_h = 13u16.min(inner.bottom().saturating_sub(y) / 2);
        let table_h = inner.bottom().saturating_sub(y).saturating_sub(detail_h);
        self.table.draw(buf, Rect { x: inner.x, y, width: inner.width, height: table_h });
        let dy = y + table_h;
        if detail_h > 1 {
            ui::rule(buf, inner.x, dy, inner.width);
            self.detail.draw(buf, Rect { x: inner.x, y: dy + 1, width: inner.width, height: detail_h - 1 });
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        let before = self.table.cursor;
        match k.code {
            KeyCode::Enter => self.open_change(cx),
            KeyCode::Char('f') => self.next_filter(),
            KeyCode::Char('s') => self.start_scan(),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => {
                if self.table.key(k) {
                    self.moved(before);
                    return true;
                }
                return false;
            }
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        // 单击（含双击）只定位、显示详情；变更角色只由键盘 Enter 打开，避免拖选时误开弹层。
        if let Some(row) = self.table.row_at(x, y) {
            let before = self.table.cursor;
            self.table.move_to(row);
            self.moved(before);
        }
    }

    fn wheel(&mut self, down: bool) {
        let before = self.table.cursor;
        self.table.wheel(down);
        self.moved(before);
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(data) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            self.apply_data(data);
        }
        if let Some((data, error)) = self.scan.as_ref().and_then(Bg::poll) {
            self.scan = None;
            self.scanning = false;
            self.data = data;
            if !error.is_empty() {
                cx.error(error);
            }
            self.render_table();
        }
        if let Some(rx) = &self.changed {
            match rx.try_recv() {
                Ok(changed) => {
                    self.changed = None;
                    if changed {
                        self.loading = None;
                        self.reload();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.changed = None,
                Err(_) => {}
            }
        }
    }
}

impl Page for RolesPage {
    fn set_mode(&mut self, mode: &str, _cx: &mut Cx) {
        if self.mode != mode {
            self.mode = mode.to_string();
        }
        self.table.cursor = 0;
        self.table.top = 0;
        self.table.hscroll = 0;
        self.render_table();
    }
    fn focus(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn keys(&self) -> String {
        keys_of(&self.mode).to_string()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(RolesPage::new())
}


#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    #[test]
    fn wrap_and_grid() {
        assert_eq!(word_wrap("hb role show", 7), vec!["hb role", "show"]);
        let parts = vec![Part::Grid(vec![vec![("角色".into(), Style::default()), ("ID".into(), Style::default())], vec![("主控".into(), Style::default()), ("controller".into(), Style::default())]])];
        assert_eq!(parts_text(&parts), "角色  ID\n主控  controller");
    }

    fn device(name: &str, form: &str, roles: &[&str]) -> Device {
        Device {
            name: name.into(),
            form: form.into(),
            kind: "hf".into(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            unconfirmed: vec![],
            hc: name.into(),
            workspace: Default::default(),
            effective: roles::expand(&roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(), "hf"),
        }
    }

    #[test]
    fn host_keyboard_and_drag() {
        use crate::board::app::Host;
        use crate::board::select::screen_text;
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};

        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-roles").then(|| {
                let mut page = RolesPage::new();
                let mut data = RolesData { devices: vec![device("ctl", "pc", &["controller", "workstation"]), device("box", "container", &["workspace", "bogus-role"])], ..Default::default() };
                data.labels.insert("ctl".into(), "主机".into());
                data.prefixes.insert("box".into(), "└─ ".into());
                // 已在加载中：不读真实配置。
                page.loading = Some(app::spawn(|| { std::thread::sleep(std::time::Duration::from_secs(3600)); RolesData::default() }));
                page.apply_data(data);
                Box::new(page) as Box<dyn Page>
            })
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-roles");
        let mut cx = Cx::default();
        board.start("roles-matrix", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 140, 40));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains("↑↓ 选择  Enter 变更角色  s 只读扫描  y 复制行  Esc 返回"), "{text}");
        assert!(text.contains("设备角色  还没有扫描结果，按 s 开始只读扫描"), "{text}");
        assert!(text.contains("未识别"), "{text}");
        assert!(text.contains("主机（ctl）  电脑  接入 hb  hc ctl  残留/可回收 未扫描"), "{text}");
        assert!(text.contains("随主控"), "{text}");
        // 声明了不认识的角色：Enter 只提示，不打开弹层
        host.key(KeyEvent::from(KeyCode::Down));
        host.key(KeyEvent::from(KeyCode::Enter));
        let text = draw(&mut host);
        assert!(text.contains("box 声明了本机 hb 不认识的角色：bogus-role；请先升级 hb 再变更角色"), "{text}");
        assert!(host.layers.is_empty());
        // 拖选表格两行：只选中，不打开弹层
        let y = text.lines().position(|l| l.contains("└─ box")).unwrap() as u16;
        host.mouse(MouseEventKind::Down(MouseButton::Left), 2, y - 1);
        host.mouse(MouseEventKind::Drag(MouseButton::Left), 8, y);
        host.mouse(MouseEventKind::Up(MouseButton::Left), 8, y);
        assert!(host.layers.is_empty());
        assert!(host.sel.active());
        // 回到第一行按 Enter：打开角色变更弹层，Esc 关闭
        host.key(KeyEvent::from(KeyCode::Up));
        host.key(KeyEvent::from(KeyCode::Enter));
        let text = draw(&mut host);
        assert!(text.contains("变更角色：主机"), "{text}");
        assert!(text.contains("没有变更。空格勾选或取消角色，这里会显示预览。"), "{text}");
        assert!(text.contains("[x]  控制   主控"), "{text}");
        host.key(KeyEvent::from(KeyCode::Esc));
        assert!(host.layers.is_empty());
        // 子页签：功能对照与残留盘点的状态行
        host.key(KeyEvent::from(KeyCode::Char(']')));
        assert!(draw(&mut host).contains("功能对照  还没有扫描结果"));
        host.key(KeyEvent::from(KeyCode::Char(']')));
        host.key(KeyEvent::from(KeyCode::Char('f')));
        assert!(draw(&mut host).contains("残留盘点  还没有扫描结果，按 s 开始只读扫描  筛选：残留"));
    }
}
