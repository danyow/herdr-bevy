//! 登记：舰队配置里的 `[ext.<名字>]`，或没有舰队配置的设备上扩展目录里的 `registry.toml`（格式相同）。

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::{valid_ext_name, valid_item_name};

/// 一个扩展的登记。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub name: String,
    pub sha256: Vec<String>,
    pub version: String,
    pub commands: Vec<String>,
    pub agents: Vec<String>,
    pub internal: Vec<String>,
    /// 哪些角色的设备要装；`*` 表示所有节点。
    pub roles: Vec<String>,
    pub node_fields: Vec<String>,
    /// 值为设备名数组的配置路径，按 `.` 分段。
    pub node_refs: Vec<String>,
    pub node_secrets: Vec<String>,
    /// 登记本身有错时的说明；这样的扩展不能执行，但仍占着它声明的命令。
    pub error: String,
}

impl Entry {
    /// 本机是否应当安装：控制端总要装，其余看角色。
    pub fn wanted(&self, controller: bool, roles: &[String]) -> bool {
        controller || self.roles.iter().any(|r| r == "*" || roles.contains(r))
    }
}

/// 全部登记与其中的问题。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Registry {
    pub entries: BTreeMap<String, Entry>,
    pub problems: Vec<String>,
}

const LISTS: &[&str] = &["commands", "agents", "internal", "roles", "node_fields", "node_refs", "node_secrets"];

fn valid_path(text: &str) -> bool {
    !text.is_empty() && text.split('.').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
}

impl Registry {
    /// 解析 `ext` 段；None 或空表表示没有扩展。
    pub fn parse(section: Option<&Value>) -> Registry {
        let mut out = Registry::default();
        let table = match section {
            None => return out,
            Some(Value::Object(table)) => table,
            Some(_) => {
                out.problems.push("[ext] 应为表".into());
                return out;
            }
        };
        for (name, value) in table {
            if !valid_ext_name(name) {
                out.problems.push(format!("[ext] 的扩展名 {name:?} 无效，只能用小写字母、数字和 -，以字母开头，不超过 32 个字符"));
                continue;
            }
            let Some(fields) = value.as_object() else {
                out.problems.push(format!("[ext.{name}] 应为表"));
                out.entries.insert(name.clone(), Entry { name: name.clone(), error: "登记不是表".into(), ..Default::default() });
                continue;
            };
            let entry = parse_entry(name, fields, &mut out.problems);
            out.entries.insert(name.clone(), entry);
        }
        out
    }

    /// 解析 `registry.toml`。
    pub fn parse_toml(text: &str) -> Result<Registry, String> {
        let doc: Value = toml::from_str(text).map_err(|e| e.message().to_string())?;
        Ok(Registry::parse(doc.get("ext")))
    }
}

fn parse_entry(name: &str, fields: &Map<String, Value>, problems: &mut Vec<String>) -> Entry {
    let mut entry = Entry { name: name.to_string(), ..Default::default() };
    for key in fields.keys() {
        if key != "sha256" && key != "version" && !LISTS.contains(&key.as_str()) {
            problems.push(format!("[ext.{name}] 有未知字段 {key}"));
        }
    }
    let hashes: Option<Vec<String>> = match fields.get("sha256") {
        Some(Value::String(s)) => Some(vec![s.clone()]),
        Some(Value::Array(items)) => items.iter().map(|i| i.as_str().map(str::to_string)).collect(),
        _ => None,
    };
    let is_hash = |h: &String| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit());
    match hashes {
        Some(list) if !list.is_empty() && list.iter().all(is_hash) => entry.sha256 = list.iter().map(|h| h.to_ascii_lowercase()).collect(),
        _ => entry.error = "sha256 应为 64 位十六进制字符串或它们的数组".into(),
    }
    match fields.get("version") {
        None => {}
        Some(Value::String(v)) => entry.version = v.clone(),
        Some(_) => problems.push(format!("[ext.{name}].version 应为字符串")),
    }
    let mut list = |key: &str, ok: &dyn Fn(&str) -> bool| -> Vec<String> {
        let Some(value) = fields.get(key) else { return Vec::new() };
        let items: Option<Vec<String>> = value.as_array().and_then(|a| a.iter().map(|i| i.as_str().map(str::to_string)).collect());
        let Some(items) = items else {
            problems.push(format!("[ext.{name}].{key} 应为字符串数组"));
            return Vec::new();
        };
        let (good, bad): (Vec<String>, Vec<String>) = items.into_iter().partition(|i| ok(i));
        for item in bad {
            problems.push(format!("[ext.{name}].{key} 的 {item:?} 无效"));
        }
        good
    };
    entry.commands = list("commands", &valid_item_name);
    entry.agents = list("agents", &valid_item_name);
    entry.internal = list("internal", &valid_item_name);
    entry.roles = list("roles", &|r| r == "*" || valid_item_name(r));
    entry.node_fields = list("node_fields", &|f| valid_path(f) && !f.contains('.'));
    entry.node_refs = list("node_refs", &valid_path);
    entry.node_secrets = list("node_secrets", &|f| valid_path(f) && !f.contains('.'));
    if !entry.error.is_empty() {
        problems.push(format!("[ext.{name}] 的 {}", entry.error));
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_entries_and_problems() {
        let hash = "a".repeat(64);
        let reg = Registry::parse(Some(&json!({
            "hello": {"sha256": hash.to_uppercase(), "commands": ["hello"], "roles": ["*"], "node_refs": ["hello.targets"]},
            "bad": {"sha256": "x", "commands": ["bad"], "oops": 1},
            "../x": {"sha256": hash},
        })));
        assert_eq!(reg.entries["hello"].sha256, [hash]);
        assert!(reg.entries["hello"].wanted(false, &[]));
        assert!(!reg.entries["bad"].error.is_empty() && reg.entries["bad"].commands == ["bad"]);
        assert!(!reg.entries.contains_key("../x"));
        assert_eq!(reg.problems.len(), 3, "{:?}", reg.problems);
        assert_eq!(Registry::parse(None), Registry::default());
        assert!(Registry::parse_toml("[ext.hello").is_err());
    }
}
