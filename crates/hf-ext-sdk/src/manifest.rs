//! 扩展的清单：`hb-x-<名字> --hb-manifest` 输出的 JSON 对象。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{valid_ext_name, valid_item_name};

/// 清单的大小上限与读取时限。
pub const MAX_SIZE: usize = 256 * 1024;
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 命令行里另有用途的词，不能用作扩展的子命令名。
pub const RESERVED: &[&str] = &["agent", "internal", "role", "hook", "board", "bundle", "tick", "service"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Command {
    pub name: String,
    /// 为空时不在 `hb --help` 里列出。
    pub help: String,
    /// 供角色目录核对命令归属。
    pub subcommands: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Handler {
    pub name: String,
    pub install: bool,
    pub remove: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tab {
    pub key: String,
    pub label: String,
    /// 现有分组的键，或新分组的键。
    pub group: String,
    pub group_label: String,
    /// 排在哪个子页签之后，留空排在最后。
    pub after: String,
    pub aliases: Vec<String>,
    /// 这一页的操作键，列在看板帮助页里；留空不列。
    pub keys: String,
}

/// 看板帮助页“常用命令”里的一行。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardHelp {
    pub command: String,
    pub text: String,
    /// 排在哪条命令之后（与那一行的命令写法完全相同），留空或找不到时排在最后。
    pub after: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum On {
    #[default]
    Controller,
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tick {
    pub name: String,
    /// 间隔秒数，不小于 30。
    pub every: u64,
    pub on: On,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Service {
    pub name: String,
    pub on: On,
}

/// 清单。除 name、version、interface 外都可省略，未知字段忽略。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    /// 扩展要求的最低核心接口版本。
    pub interface: u32,
    #[serde(default)]
    pub commands: Vec<Command>,
    #[serde(default)]
    pub agents: Vec<String>,
    /// 接管 agent 后 `hb <agent>` 在帮助与手册里的说明。
    #[serde(default)]
    pub agent_help: BTreeMap<String, String>,
    #[serde(default)]
    pub internal: Vec<String>,
    #[serde(default)]
    pub internal_aliases: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub handlers: Vec<Handler>,
    #[serde(default)]
    pub tabs: Vec<Tab>,
    #[serde(default)]
    pub board_help: Vec<BoardHelp>,
    #[serde(default)]
    pub bundles: Vec<String>,
    #[serde(default)]
    pub patrol: Vec<String>,
    #[serde(default)]
    pub ticks: Vec<Tick>,
    #[serde(default)]
    pub services: Vec<Service>,
    #[serde(default)]
    pub hooks: Vec<String>,
}

/// 任务间隔的下限（秒）。
pub const MIN_EVERY: u64 = 30;

impl Manifest {
    /// 读取并核对；expected 是文件名里的扩展名。名字不合法的单项去掉，不影响其余项。
    /// 接口版本由调用方另行核对，这样能报出“升级核心”还是“升级扩展”。
    pub fn parse(bytes: &[u8], expected: &str) -> Result<Manifest, String> {
        if bytes.len() > MAX_SIZE {
            return Err(format!("清单超过 {} KB", MAX_SIZE / 1024));
        }
        let mut m: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("清单不是有效的 JSON 对象：{e}"))?;
        if m.name != expected || !valid_ext_name(&m.name) {
            return Err(format!("清单里的名字是 {:?}，与文件名不一致", m.name));
        }
        m.commands.retain(|c| valid_item_name(&c.name) && !RESERVED.contains(&c.name.as_str()));
        for c in &mut m.commands {
            c.subcommands.retain(|s| valid_item_name(s));
        }
        for list in [&mut m.agents, &mut m.internal, &mut m.bundles, &mut m.patrol, &mut m.hooks] {
            list.retain(|n| valid_item_name(n));
        }
        m.agent_help.retain(|n, _| valid_item_name(n));
        m.internal_aliases.retain(|n, _| valid_item_name(n));
        for old in m.internal_aliases.values_mut() {
            old.retain(|n| valid_item_name(n));
        }
        m.handlers.retain(|h| valid_item_name(&h.name));
        m.tabs.retain(|t| valid_item_name(&t.key) && valid_item_name(&t.group) && !t.label.is_empty());
        for t in &mut m.tabs {
            t.aliases.retain(|a| valid_item_name(a));
        }
        m.board_help.retain(|h| !h.command.is_empty() && !h.text.is_empty());
        m.ticks.retain(|t| valid_item_name(&t.name));
        for t in &mut m.ticks {
            t.every = t.every.max(MIN_EVERY);
        }
        m.services.retain(|s| valid_item_name(&s.name));
        Ok(m)
    }

    /// 接口版本是否在核心支持的区间内。
    pub fn check_interface(&self) -> Result<(), String> {
        if self.interface > crate::INTERFACE {
            return Err(format!("要求接口版本 {}，本机的 hb 只支持到 {}，请升级 hb", self.interface, crate::INTERFACE));
        }
        if self.interface < crate::MIN_INTERFACE {
            return Err(format!("接口版本 {} 过旧，本机的 hb 至少要求 {}，请升级扩展", self.interface, crate::MIN_INTERFACE));
        }
        Ok(())
    }

    pub fn has_hook(&self, point: &str) -> bool {
        self.hooks.iter().any(|h| h == point) || (point == "patrol" && !self.patrol.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_drops_invalid_items() {
        let text = r#"{"name":"hello","version":"1","interface":1,"以后的字段":1,
            "commands":[{"name":"hello"},{"name":"hook"},{"name":"../x"}],"internal":["a","B"],
            "ticks":[{"name":"t","every":1,"on":"all"}],"patrol":["p"]}"#;
        let m = Manifest::parse(text.as_bytes(), "hello").unwrap();
        assert_eq!(m.commands.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["hello"]);
        assert_eq!(m.internal, ["a"]);
        assert_eq!((m.ticks[0].every, m.ticks[0].on), (30, On::All));
        assert!(m.has_hook("patrol") && !m.has_hook("skill"));
        assert!(Manifest::parse(text.as_bytes(), "other").unwrap_err().contains("与文件名不一致"));
        assert!(Manifest::parse(b"[]", "hello").is_err());
    }

    #[test]
    fn interface_range() {
        let m = |interface| Manifest { interface, ..Default::default() };
        assert!(m(1).check_interface().is_ok());
        assert!(m(2).check_interface().unwrap_err().contains("升级 hb"));
        assert!(m(0).check_interface().unwrap_err().contains("升级扩展"));
    }
}
