//! `hb internal clash-profile`：只读，找出设备上 Clash 客户端当前启用的 profile 名称，以及是否已导入
//! 设备专属订阅（路径含 /sub/d/）。
//!
//! 标准输出一行 JSON：`{"client": …, "current": …, "fleet": …}`，读到 Clash Verge 时另有 `current_fleet`
//! （非 ASCII 字符原样写出）。Clash Verge 的 profiles.yaml 不是 UTF-8 时报错退出 1。

use serde_json::{Map, Value, json};

use crate::clash_clients::{VERGE_DIR, data_dirs, flclash_folders, flclash_urls};
use crate::devcall::{splitlines as py_splitlines, strip as py_strip};

pub fn main(_args: &[String]) -> i32 {
    match profile() {
        Ok(out) => {
            println!("{}", crate::pyjson::dumps(&Value::Object(out)));
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// 解析 Clash Verge 的 profiles.yaml：只认 profile 这一层：顶层 current、条目首行「- uid:」和两格缩进的
/// name/url，跳过 selected 等嵌套列表里的同名字段。返回（当前名称，是否有舰队订阅，当前是否舰队订阅）。
pub(crate) fn verge(text: &str) -> (String, bool, bool) {
    let mut current = String::new();
    let mut uid = String::new();
    let mut names: Vec<(String, String)> = Vec::new();
    let mut urls: Vec<(String, String)> = Vec::new();
    let set = |list: &mut Vec<(String, String)>, k: &str, v: &str| match list.iter_mut().find(|(key, _)| key == k) {
        Some(item) => item.1 = v.to_string(),
        None => list.push((k.to_string(), v.to_string())),
    };
    for line in py_splitlines(text) {
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        let value = py_strip(value).trim_matches(['\'', '"']);
        match key {
            "current" => current = value.to_string(),
            "- uid" => uid = value.to_string(),
            "  name" if !uid.is_empty() => set(&mut names, &uid, value),
            "  url" if !uid.is_empty() => set(&mut urls, &uid, value),
            _ => {}
        }
    }
    let find = |list: &[(String, String)], k: &str| list.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let shown = find(&names, &current).unwrap_or_else(|| current.clone());
    let fleet = urls.iter().any(|(_, u)| u.contains("/sub/d/"));
    let current_fleet = find(&urls, &current).unwrap_or_default().contains("/sub/d/");
    (shown, fleet, current_fleet)
}

pub(crate) fn profile() -> Result<Map<String, Value>, String> {
    let (data, support) = data_dirs();
    let mut out = Map::new();
    out.insert("client".into(), json!(""));
    out.insert("current".into(), json!(""));
    out.insert("fleet".into(), json!(false));
    for base in [&data, &support] {
        let file = base.join(VERGE_DIR).join("profiles.yaml");
        if !file.is_file() {
            continue;
        }
        out.insert("client".into(), json!("Clash Verge"));
        let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let text = String::from_utf8(bytes).map_err(|_| format!("{}: UnicodeDecodeError", file.display()))?;
        let (current, fleet, current_fleet) = verge(&text);
        out.insert("current".into(), json!(current));
        out.insert("fleet".into(), json!(fleet));
        out.insert("current_fleet".into(), json!(current_fleet));
        return Ok(out);
    }
    for folder in flclash_folders(&data, &support) {
        let database = folder.join("database.sqlite");
        if database.is_file() {
            out.insert("client".into(), json!("FlClash"));
            out.insert("fleet".into(), json!(flclash_urls(&database).iter().any(|u| u.contains("/sub/d/"))));
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verge_profiles() {
        let text = "current: b2\nitems:\n- uid: a1\n  name: 旧\n  url: https://x/sub/AAA\n  selected:\n  - name: 节点\n- uid: b2\n  name: 'hb 舰队'\n  url: \"https://x/sub/d/BBB\"\n";
        assert_eq!(verge(text), ("hb 舰队".into(), true, true));
        assert_eq!(verge("current: zz\n- uid: a\n  url: https://x/sub/d/1\n"), ("zz".into(), true, false));
        assert_eq!(verge(""), (String::new(), false, false));
    }

    #[test]
    fn flclash_database() {
        let dir = std::env::temp_dir().join(format!("hf-clash-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("database.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE profiles (url TEXT); INSERT INTO profiles VALUES ('https://x/sub/d/A'), (NULL);").unwrap();
        drop(conn);
        assert_eq!(flclash_urls(&db), ["https://x/sub/d/A"]);
        assert!(flclash_urls(&dir.join("missing.sqlite")).is_empty());
        std::fs::write(dir.join("bad.sqlite"), "not sqlite").unwrap();
        assert!(flclash_urls(&dir.join("bad.sqlite")).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
