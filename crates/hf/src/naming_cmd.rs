//! `hb naming takeover|undo`：TUI 命名由 hb 接管。
//!
//! 接管：Herdr 侧栏改用 hb 的令牌（$hf_title / $hf_repo），并让 herdr-workbench（`hb work` 的前身）关闭自己的命名；
//! 舰队配置还没有 [naming.aliases] 时，从 workbench 配置导入仓库别名并发布。undo 反向操作。

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::args::{Arg, Exit, Parser};
use crate::{apply, config, config_cmd, hc, paths, pyjson, pyos};

fn workbench_config() -> PathBuf {
    paths::home().join(".local/share/herdr-workbench/config.json")
}

fn takeover(undo: bool) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let cfg = apply::herdr_config_path();
    if cfg.exists() {
        let text = std::fs::read_to_string(&cfg).map_err(|e| crate::util::os_error(&e, Some(&cfg)))?;
        let mut new = text.clone();
        for (old, mine) in [("$workbench_title", "$hf_title"), ("$workbench_repo", "$hf_repo")] {
            new = if undo { new.replace(mine, old) } else { new.replace(old, mine) };
        }
        if new != text {
            apply::write(&cfg, &new, apply::mode_of(&cfg, 0o600))?;
            apply::reload_config();
            notes.push(format!("Herdr 侧栏改用 {} 的令牌", if undo { "workbench" } else { "hb" }));
        }
    }
    let workbench = paths::home().join(".local/bin/herdr-workbench");
    if workbench.exists() {
        // 交给 workbench 自己关闭：它会还原改过的标签页名、清除显示名与令牌。
        let argv = vec![workbench.to_string_lossy().into_owned(), "panes".into(), if undo { "--on" } else { "--off" }.into()];
        match hc::run(&argv, Duration::from_secs(120), None) {
            Some(r) if r.status.success() => notes.push(format!("herdr-workbench 命名{}", if undo { "已恢复" } else { "已关闭" })),
            Some(r) => notes.push(format!("调用 herdr-workbench panes 失败：{}", String::from_utf8_lossy(&r.stderr).trim())),
            None => notes.push("调用 herdr-workbench panes 失败：超时".into()),
        }
    }
    if notes.is_empty() {
        notes.push("无需改动".into());
    }
    Ok(notes)
}

/// 从 workbench 配置读取仓库的短标记与目录别名，用于初始化 [naming.aliases]。
fn import_workbench_aliases() -> Result<serde_json::Map<String, Value>, String> {
    let Ok(text) = std::fs::read_to_string(workbench_config()) else { return Ok(Default::default()) };
    let Ok(data) = serde_json::from_str::<Value>(&text) else { return Ok(Default::default()) };
    let mut out = serde_json::Map::new();
    for (k, v) in data.get("directory_aliases").and_then(Value::as_object).into_iter().flatten() {
        out.insert(k.clone(), Value::String(pyos::py_str(v)));
    }
    for project in data.get("projects").and_then(Value::as_array).into_iter().flatten() {
        let role = project.get("role").filter(|r| config::truthy(r));
        if let Some(role) = role.filter(|r| r.as_str() != Some("仓")) {
            let repo = match project.get("repo") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => pyos::py_str(v),
                None => return Err("workbench 配置的项目缺少 repo".into()),
            };
            out.insert(repo, role.clone());
        }
    }
    Ok(out)
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser { prog: "hb naming", description: "", args: vec![Arg::positional("action", "").choices(&["takeover", "undo"])] };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let undo = m.value("action") == Some("undo");
    let result = (|| -> Result<Vec<String>, String> {
        let mut notes = takeover(undo)?;
        if !undo {
            let aliases = import_workbench_aliases()?;
            let fleet = config::load_fleet()?;
            let current = fleet.raw.get("naming").filter(|n| config::truthy(n)).and_then(|n| n.get("aliases")).is_some_and(config::truthy);
            if !aliases.is_empty() && !current {
                config_cmd::set_value("naming.aliases", Some(&pyjson::dumps(&Value::Object(aliases.clone()))))?;
                let pairs: Vec<String> = aliases.iter().map(|(k, v)| format!("{}={}", pyos::path_name(k), pyos::py_str(v))).collect();
                notes.push(format!("已从 workbench 导入仓库别名：{}", pairs.join("、")));
                notes.extend(config_cmd::publish("导入仓库别名"));
            }
        }
        Ok(notes)
    })();
    match result {
        Ok(notes) => {
            config_cmd::print_notes(notes);
            0
        }
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
