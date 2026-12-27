//! 看板的两级页签：顶层用 Tab / Shift+Tab 切换，子页签用 [ ] 切换；更深一层用弹层。
//!
//! 内置的页签表由核心提供，看板启动时把扩展的页签合并进来，之后不再变化。
//! 子页签的 key 全局唯一（命令行 `--tab`、帮助和总览跳转都用它）。同一组件的多个视图用 mode 区分。

use std::collections::BTreeMap;

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
pub struct SubTab {
    pub key: &'static str,
    pub label: &'static str,
    pub pane: &'static str,
    pub mode: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct Group {
    pub key: &'static str,
    pub label: &'static str,
    pub subs: &'static [SubTab],
}

pub const fn sub(key: &'static str, label: &'static str, pane: &'static str, mode: &'static str) -> SubTab {
    SubTab { key, label, pane, mode }
}

/// 一份完整的页签表。
#[derive(Clone, Copy, Debug)]
pub struct Table {
    pub groups: &'static [Group],
    /// 旧的页签名对应的子页签。
    pub aliases: &'static [(&'static str, &'static str)],
    /// 默认打开的顶层页签。
    pub initial: &'static str,
}

/// 要插入的子页签（来自扩展的清单）。
#[derive(Clone, Debug, Default)]
pub struct Insert {
    pub key: String,
    pub label: String,
    pub pane: String,
    pub mode: String,
    pub group: String,
    pub group_label: String,
    pub after: String,
    pub aliases: Vec<String>,
    /// 帮助页里的按键说明。
    pub keys: String,
}

/// 页签表在进程里只建一两次，用泄漏换取 'static，页面代码不必处理生命周期。
pub fn leak(text: &str) -> &'static str {
    Box::leak(text.to_string().into_boxed_str())
}

impl Table {
    pub fn subs(&self) -> impl Iterator<Item = &'static SubTab> + use<> {
        self.groups.iter().flat_map(|g| g.subs.iter())
    }

    pub fn find(&self, key: &str) -> Option<&'static SubTab> {
        self.subs().find(|s| s.key == key)
    }

    /// 子页签或旧页签名统一成子页签 key；未知时返回空串。
    pub fn resolve(&self, key: &str) -> &'static str {
        let key = self.aliases.iter().find(|(a, _)| *a == key).map(|(_, k)| *k).unwrap_or(key);
        self.find(key).map(|s| s.key).unwrap_or("")
    }

    pub fn group_of(&self, key: &str) -> Option<(usize, &'static Group)> {
        self.groups.iter().enumerate().find(|(_, g)| g.subs.iter().any(|s| s.key == key))
    }

    pub fn group_index(&self, key: &str) -> usize {
        self.groups.iter().position(|g| g.key == key).unwrap_or(0)
    }

    /// 组件自己切换视图后，找回对应的子页签。
    pub fn sub_for(&self, pane: &str, mode: &str) -> &'static str {
        self.subs().find(|s| s.pane == pane && s.mode == mode).map(|s| s.key).unwrap_or("")
    }

    /// 帮助和提示中的“顶层 › 子页签”。
    pub fn title(&self, key: &str) -> String {
        let Some((_, group)) = self.group_of(key) else { return String::new() };
        let sub = self.find(key).unwrap();
        if group.subs.len() == 1 { group.label.to_string() } else { format!("{} › {}", group.label, sub.label) }
    }

    /// 合并扩展的子页签：key 或别名已被占用的跳过（内置优先），新分组排在现有分组之后。
    pub fn merge(&self, extra: &[Insert]) -> &'static Table {
        let mut groups: Vec<(&'static str, &'static str, Vec<SubTab>)> = self.groups.iter().map(|g| (g.key, g.label, g.subs.to_vec())).collect();
        let mut aliases = self.aliases.to_vec();
        for tab in extra {
            let taken = |key: &str, groups: &[(&'static str, &'static str, Vec<SubTab>)], aliases: &[(&'static str, &'static str)]| {
                groups.iter().any(|g| g.2.iter().any(|s| s.key == key)) || aliases.iter().any(|(a, _)| *a == key)
            };
            if taken(&tab.key, &groups, &aliases) {
                continue;
            }
            let new = SubTab { key: leak(&tab.key), label: leak(&tab.label), pane: leak(&tab.pane), mode: leak(&tab.mode) };
            match groups.iter_mut().find(|g| g.0 == tab.group) {
                Some(group) => {
                    let at = group.2.iter().position(|s| s.key == tab.after).map(|i| i + 1).unwrap_or(group.2.len());
                    group.2.insert(at, new);
                }
                None => {
                    let label = if tab.group_label.is_empty() { &tab.label } else { &tab.group_label };
                    groups.push((leak(&tab.group), leak(label), vec![new]));
                }
            }
            for alias in &tab.aliases {
                if !taken(alias, &groups, &aliases) {
                    aliases.push((leak(alias), new.key));
                }
            }
        }
        let groups: Vec<Group> = groups.into_iter().map(|(key, label, subs)| Group { key, label, subs: Box::leak(subs.into_boxed_slice()) }).collect();
        Box::leak(Box::new(Table { groups: Box::leak(groups.into_boxed_slice()), aliases: Box::leak(aliases.into_boxed_slice()), initial: self.initial }))
    }

    /// 控制通道里的页签表。
    pub fn to_json(&self) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|g| json!({"key": g.key, "label": g.label, "subs": g.subs.iter().map(|s| json!({"key": s.key, "label": s.label})).collect::<Vec<_>>()}))
            .collect();
        let aliases: BTreeMap<&str, &str> = self.aliases.iter().copied().collect();
        json!({"groups": groups, "aliases": aliases, "initial": self.initial})
    }

    /// 读取控制通道里的页签表；own 是本程序自己提供的子页签，其余子页签没有组件。
    pub fn from_json(value: &Value, own: &[SubTab]) -> &'static Table {
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        let mut groups = Vec::new();
        for g in value["groups"].as_array().into_iter().flatten() {
            let subs: Vec<SubTab> = g["subs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| {
                    let key = text(&s["key"]);
                    let mine = own.iter().find(|o| o.key == key);
                    SubTab { key: leak(&key), label: leak(&text(&s["label"])), pane: mine.map(|o| o.pane).unwrap_or(""), mode: mine.map(|o| o.mode).unwrap_or("") }
                })
                .collect();
            if !subs.is_empty() {
                groups.push(Group { key: leak(&text(&g["key"])), label: leak(&text(&g["label"])), subs: Box::leak(subs.into_boxed_slice()) });
            }
        }
        let aliases: Vec<(&'static str, &'static str)> =
            value["aliases"].as_object().into_iter().flatten().map(|(a, k)| (leak(a), leak(k.as_str().unwrap_or("")))).collect();
        Box::leak(Box::new(Table { groups: Box::leak(groups.into_boxed_slice()), aliases: Box::leak(aliases.into_boxed_slice()), initial: leak(&text(&value["initial"])) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUPS: &[Group] = &[
        Group { key: "tab-a", label: "甲", subs: &[sub("a1", "一", "pane-a", "1"), sub("a2", "二", "pane-a", "2")] },
        Group { key: "tab-b", label: "乙", subs: &[sub("b1", "乙一", "pane-b", "")] },
    ];
    const TABLE: Table = Table { groups: GROUPS, aliases: &[("old", "a2")], initial: "tab-b" };

    fn insert(key: &str, group: &str, after: &str) -> Insert {
        Insert { key: key.into(), label: key.to_uppercase(), pane: "ext:x".into(), mode: key.into(), group: group.into(), after: after.into(), ..Default::default() }
    }

    #[test]
    fn merge_inserts_and_keeps_builtin() {
        let table = TABLE.merge(&[insert("x1", "tab-a", "a1"), insert("x2", "tab-a", ""), insert("a1", "tab-b", ""), insert("old", "tab-b", ""), Insert { group_label: "新组".into(), ..insert("x3", "tab-x", "") }]);
        let keys: Vec<Vec<&str>> = table.groups.iter().map(|g| g.subs.iter().map(|s| s.key).collect()).collect();
        assert_eq!(keys, vec![vec!["a1", "x1", "a2", "x2"], vec!["b1"], vec!["x3"]]);
        assert_eq!(table.title("x3"), "新组");
        assert_eq!(table.title("x1"), "甲 › X1");
        assert_eq!(table.resolve("old"), "a2");
        assert_eq!(table.find("a1").unwrap().pane, "pane-a");
    }

    #[test]
    fn json_round_trip() {
        let own = [sub("a2", "二", "mine", "m")];
        let table = Table::from_json(&TABLE.to_json(), &own);
        assert_eq!(table.find("a2").unwrap().pane, "mine");
        assert_eq!(table.find("a1").unwrap().pane, "");
        assert_eq!(table.resolve("old"), "a2");
        assert_eq!(table.initial, "tab-b");
    }
}
