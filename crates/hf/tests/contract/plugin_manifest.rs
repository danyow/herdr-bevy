//! 约定：herdr-plugin.toml 中的插件 id、动作、窗格和它们调用的 hb 命令。
//!
//! Herdr 快捷键按 herdr.bevy.<动作 id> 引用插件动作，窗格入口按 id 打开，
//! 所以 id、placement 和命令行都必须保持不变；命令行引用的 hb 子命令必须存在、参数被接受。

use serde_json::{Map, Value, json};

use crate::harness::{Sandbox, SubTests, golden_json};

fn manifest() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../herdr-plugin.toml");
    let raw: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::to_value(raw).unwrap()
}

fn items(raw: &Value, group: &str) -> Vec<Value> {
    raw.get(group).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn pick(item: &Value, keys: &[&str]) -> Value {
    Value::Object(keys.iter().map(|k| (k.to_string(), item.get(*k).cloned().unwrap_or(Value::Null))).collect::<Map<_, _>>())
}

/// 去掉版本号等每次发布都会变的字段，只留约定部分。
fn surface(raw: &Value) -> Value {
    json!({
        "id": raw["id"],
        "platforms": raw.get("platforms").cloned().unwrap_or(Value::Null),
        "min_herdr_version": raw.get("min_herdr_version").cloned().unwrap_or(Value::Null),
        "startup": items(raw, "startup").iter().map(|i| i["command"].clone()).collect::<Vec<_>>(),
        "actions": items(raw, "actions").iter().map(|i| pick(i, &["id", "contexts", "command"])).collect::<Vec<_>>(),
        "panes": items(raw, "panes").iter().map(|i| pick(i, &["id", "placement", "command"])).collect::<Vec<_>>(),
    })
}

#[test]
fn manifest_surface() {
    let actual = surface(&manifest());
    assert_eq!(actual, golden_json("plugin/manifest.json", &actual));
}

#[test]
fn hf_commands_accepted() {
    let raw = manifest();
    let b = Sandbox::new();
    let mut t = SubTests::default();
    let mut count = 0;
    for group in ["startup", "actions", "panes"] {
        for item in items(&raw, group) {
            let command: Vec<String> = item["command"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
            if command[0] != "hb" {
                continue;
            }
            count += 1;
            t.run(&command.join(" "), || {
                let mut argv: Vec<&str> = command[1..].iter().map(String::as_str).collect();
                argv.push("--help");
                let out = b.hf(&argv);
                let tail: String = out.stderr.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
                assert_eq!(out.code, 0, "{tail}");
            });
        }
    }
    t.finish();
    assert!(count > 0, "插件清单里没有 hb 命令");
}
