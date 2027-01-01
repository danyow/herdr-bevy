//! 只对盘点结果做分组和筛选，不把组名或筛选条件用于清理。
use super::{Part, RolesData, Style, category_style, ui};
use crate::residue::{self, Item};
use std::collections::{BTreeMap, BTreeSet};

type Group = (String, &'static str);

/// 体积为零也可能是探测不到大小，不能据此断言卷为空。
fn kind(item: &Item) -> &'static str {
    let (prefix, name) = item.resource.split_once(':').unwrap_or_default();
    match prefix {
        "volume" if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) => {
            if item.size == 0 {
                "匿名卷样式（报零）"
            } else {
                "匿名卷样式（有占用）"
            }
        }
        "volume" => "命名卷",
        "cache" => "构建缓存",
        "image" if item.state == "悬空" => "悬空镜像",
        "image" => "镜像",
        "container" if matches!(item.state.as_str(), "exited" | "dead" | "created") => "未运行容器",
        "container" => "容器",
        "unit" => "服务与定时器",
        "path" if item.category == "unknown" && name.starts_with("/opt/") => "软件目录 /opt",
        "path" => "其他目录与文件",
        _ => "其他",
    }
}

/// 展示风险只用于帮助复核，不替代命令行执行时的安全检查。
fn risk(item: &Item) -> &'static str {
    match item.state.as_str() {
        "在用" | "running" | "active" | "activating" | "paused" | "restarting" => "在用",
        _ if item.resource.starts_with("volume:") => "可能含数据",
        _ if item.category == "reclaimable" && matches!(kind(item), "构建缓存" | "悬空镜像") => "可重建候选",
        _ => "需核实",
    }
}

fn size(item: &Item) -> &'static str {
    if item.size > 0 { "有磁盘占用" } else { "报零或未知" }
}

/// 保存登记名，别名只用于渲染。切换筛选时按当前数据动态列出可选值。
#[derive(Default)]
pub(super) struct Inventory {
    device: String,
    kind: String,
    size: String,
    risk: String,
    open: BTreeSet<Group>,
    headers: BTreeMap<usize, Group>,
    summary: String,
}

impl Inventory {
    pub(super) fn toggle(&mut self, row: usize) -> bool {
        let Some(group) = self.headers.get(&row) else { return false };
        if !self.open.remove(group) {
            self.open.insert(group.clone());
        }
        true
    }

    pub(super) fn cycle(&mut self, key: char, data: &RolesData) {
        if key == '0' {
            *self = Self::default();
            return;
        }
        let values: BTreeSet<&str> = data
            .scans
            .iter()
            .flat_map(|s| &s.items)
            .filter(|i| i.category != "active")
            .map(|i| match key {
                'd' => i.device.as_str(),
                't' => kind(i),
                'b' => size(i),
                _ => risk(i),
            })
            .collect();
        let field = match key {
            'd' => &mut self.device,
            't' => &mut self.kind,
            'b' => &mut self.size,
            _ => &mut self.risk,
        };
        *field = values.into_iter().find(|v| *v > field.as_str()).unwrap_or_default().to_string();
    }

    pub(super) fn status(&self, data: &RolesData) -> String {
        let mut text = String::new();
        for value in [data.label(&self.device), self.kind.clone(), self.size.clone(), self.risk.clone()] {
            if !value.is_empty() {
                text.push_str(&format!(" · {value}"));
            }
        }
        if !self.summary.is_empty() {
            text.push_str(&format!("  {}", self.summary));
        }
        text
    }

    /// 同分类同类型的多条记录合并，单条直接显示。组内和组间都按占用降序。
    pub(super) fn rows(&mut self, data: &RolesData, filter: &str, details: &mut Vec<Vec<Part>>) -> (Vec<String>, Vec<Vec<ui::Cell>>) {
        let labels = ["设备", "分类", "占用", "内存", "状态", "资源", "说明"].map(String::from).to_vec();
        let mut buckets = BTreeMap::<Group, Vec<&Item>>::new();
        let mut counts = BTreeMap::<&str, (usize, i64)>::new();
        self.headers.clear();
        for item in data.scans.iter().flat_map(|s| &s.items) {
            if item.category == "active"
                || (filter != "all" && item.category != filter)
                || (!self.device.is_empty() && self.device != item.device)
                || (!self.kind.is_empty() && self.kind != kind(item))
                || (!self.risk.is_empty() && self.risk != risk(item))
                || (!self.size.is_empty() && self.size != size(item))
            {
                continue;
            }
            let entry = counts.entry(&item.category).or_default();
            entry.0 += 1;
            entry.1 += item.size;
            buckets.entry((item.category.clone(), kind(item))).or_default().push(item);
        }
        self.summary = ["residue", "reclaimable", "unknown", "ignored"]
            .into_iter()
            .filter_map(|c| {
                let &(count, bytes) = counts.get(c)?;
                let label = match c {
                    "residue" => "需处理",
                    "unknown" => "未纳管",
                    "ignored" => "已保留",
                    _ => "可回收",
                };
                let total = if c == "reclaimable" { format!(" / {}", residue::human(bytes)) } else { String::new() };
                Some(format!("{label} {count}{total}"))
            })
            .collect::<Vec<_>>()
            .join("  ");
        if self.summary.is_empty() && data.scanned_at > 0.0 {
            self.summary = "无匹配项".into();
        }
        let mut groups: Vec<_> = buckets.into_iter().collect();
        groups.sort_by_key(|(_, items)| std::cmp::Reverse(items.iter().map(|i| i.size + i.memory).sum::<i64>()));
        let mut rows = Vec::new();
        let human = |n| if n == 0 { String::new() } else { residue::human(n) };
        for (group, mut items) in groups {
            let cat = residue::category_label(&group.0);
            let grouped = items.len() > 1;
            if grouped {
                let expanded = self.open.contains(&group);
                let arrow = if expanded { "▾" } else { "▸" };
                let title = format!("{arrow} {} · {} 项", group.1, items.len());
                let devices: BTreeSet<_> = items.iter().map(|i| data.label(&i.device)).collect();
                let label = if devices.len() == 1 { devices.first().unwrap().clone() } else { format!("{} 台", devices.len()) };
                self.headers.insert(rows.len(), group.clone());
                rows.push(vec![
                    ui::cell(label),
                    ui::styled(cat, category_style(&group.0)),
                    ui::cell(human(items.iter().map(|i| i.size).sum())),
                    ui::cell(human(items.iter().map(|i| i.memory).sum())),
                    ui::cell(""),
                    ui::cell(&title),
                    ui::cell(if expanded { "Enter 收起" } else { "Enter 展开" }),
                ]);
                let names = devices.into_iter().collect::<Vec<_>>().join("、");
                details.push(vec![Part::Text(
                    format!("{title}  分类：{cat}\n设备：{names}\nEnter 展开或收起。报零不代表内容为空。这里只显示，不会删除。"),
                    Style::default(),
                )]);
                if !expanded {
                    continue;
                }
            }
            items.sort_by_key(|i| std::cmp::Reverse(i.size + i.memory));
            for item in items {
                let label = data.label(&item.device);
                rows.push(vec![
                    ui::cell(if grouped { format!("  {label}") } else { label.clone() }),
                    ui::styled(cat, category_style(&item.category)),
                    ui::cell(human(item.size)),
                    ui::cell(human(item.memory)),
                    ui::cell(&item.state),
                    ui::cell(&item.resource),
                    ui::cell(&item.note),
                ]);
                let mut text = format!("{label}  {}\n分类：{cat}", item.resource);
                if !item.owner.is_empty() {
                    text += &format!("  来自角色：{}", item.owner);
                }
                text += &format!("\n{} · {}", kind(item), risk(item));
                if !item.note.is_empty() {
                    text += &format!("\n{}", item.note);
                }
                text += "\n这里只显示，不会删除。";
                details.push(vec![Part::Text(text, Style::default())]);
            }
        }
        (labels, rows)
    }
}
