//! `hb config <操作>`。receive 由本程序处理；rollback 由 backup.rs 实现。

use std::ffi::OsString;
use std::fs;

use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table};

use crate::args::{Arg, Exit, Parser};
use crate::{apply, config, fleetgit, paths, pyjson, util};

const ACTIONS: [&str; 12] = ["apply", "pull", "status", "receive", "publish", "show", "edit", "set", "unset", "remote", "rollback", "log"];

fn parser() -> Parser {
    Parser {
        prog: "hb config",
        description: "",
        args: vec![
            Arg::positional("action", "").choices(&ACTIONS),
            Arg::positional("path", "").optional(),
            Arg::positional("value", "").optional(),
            Arg::flag(&["--if-stale"], "if_stale", ""),
            Arg::option(&["--expected"], "expected", "只接受指定配置提交"),
            Arg::flag(&["--json"], "json", ""),
            Arg::option(&["-m", "--message"], "message", ""),
        ],
    }
}

// ---- 改写 fleet.toml（保留注释与格式，新建表的位置与 tomlkit 一致）----

pub fn load_doc() -> Result<DocumentMut, String> {
    match fs::read_to_string(paths::fleet_file()) {
        Ok(text) => text.parse::<DocumentMut>().map_err(|e| e.message().to_string()),
        Err(_) => Ok(DocumentMut::new()),
    }
}

fn check(text: &str) -> Result<(), String> {
    let raw = config::parse_text(text)?;
    config::parse_fleet(raw.clone(), true)?;
    crate::role_overlay::strict_with(&raw)?;
    crate::ext::config_check(&raw)
}

/// 直接改过文件之后、提交之前的校验：有问题的配置不能发给其他节点。
fn check_file() -> Result<(), String> {
    match fs::read_to_string(paths::fleet_file()) {
        Ok(text) => check(&text).map_err(|e| format!("{e}\n没有发布；修好 {} 后执行 hb config publish", paths::fleet_file().display())),
        Err(_) => Ok(()),
    }
}

/// 写入前严格校验（拼写错误直接拒绝）。
pub fn save_doc(text: &str) -> Result<(), String> {
    check(text)?;
    util::atomic_write(&paths::fleet_file(), text.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))
}

/// 读 fleet.toml：通用换行（\r\n 与单独的 \r 都读成 \n），
/// 经 tomlkit 改写后写回时因此都是 \n。
pub fn read_fleet_text() -> std::io::Result<String> {
    fs::read_to_string(paths::fleet_file()).map(|t| if t.contains('\r') { t.replace("\r\n", "\n").replace('\r', "\n") } else { t })
}

/// fleet.toml 的写法超出 tomlkit.rs 的改写范围时的报错（在任何写入之前报错）。
/// 不带 `hb: ` 前缀，由调用方按各自的报错方式输出。
pub fn toml_unsupported(reason: &str) -> String {
    format!("fleet.toml 的写法超出本程序支持的改写范围（{reason}），未做任何修改")
}

/// 命令行取值（parse_value）：on/off/true/false、数字、JSON 数组或对象，其余按字符串。
pub fn parse_value(text: &str) -> Result<Item, String> {
    let low = text.to_lowercase();
    if matches!(low.as_str(), "on" | "true" | "yes") {
        return Ok(toml_edit::value(true));
    }
    if matches!(low.as_str(), "off" | "false" | "no") {
        return Ok(toml_edit::value(false));
    }
    if text.starts_with('[') || text.starts_with('{') {
        let parsed: Value = serde_json::from_str(text).map_err(|e| pyjson::loads_error(text, &e))?;
        return json_item(&parsed);
    }
    if let Ok(n) = text.trim().parse::<i64>() {
        return Ok(toml_edit::value(n));
    }
    Ok(toml_edit::value(text))
}

fn json_value(v: &Value) -> Result<toml_edit::Value, String> {
    Ok(match v {
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.into(),
            None => n.as_f64().unwrap_or(0.0).into(),
        },
        Value::String(s) => s.as_str().into(),
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_value(item)?);
            }
            array.into()
        }
        Value::Object(map) => {
            let mut table = toml_edit::InlineTable::new();
            for (k, v) in map {
                table.insert(k, json_value(v)?);
            }
            table.into()
        }
        Value::Null => return Err("TOML 不支持 null".into()),
    })
}

/// JSON → TOML 条目：对象写成标准表，元素全是对象的数组写成表数组（与 tomlkit 一致）。
fn json_item(v: &Value) -> Result<Item, String> {
    match v {
        Value::Object(map) => {
            let mut table = Table::new();
            for (k, v) in map {
                table.insert(k, json_item(v)?);
            }
            Ok(Item::Table(table))
        }
        Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_object) => {
            let mut aot = toml_edit::ArrayOfTables::new();
            for item in items {
                if let Item::Table(t) = json_item(item)? {
                    aot.push(t);
                }
            }
            Ok(Item::ArrayOfTables(aot))
        }
        other => Ok(Item::Value(json_value(other)?)),
    }
}

/// tomlkit 把新表放在下一张表前导的空行和注释之后，并紧贴下一张表的表头。
pub fn place_new_table(text: &str, header: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let is_header = |l: &str| l.trim_start().starts_with('[');
    let Some(start) = lines.iter().position(|l| l.trim_end() == header) else { return text.to_string() };
    // 新表自身的前导（空行）
    let mut prefix_start = start;
    while prefix_start > 0 && lines[prefix_start - 1].trim().is_empty() {
        prefix_start -= 1;
    }
    let body_end = lines[start + 1..].iter().position(|l| is_header(l) || l.trim().is_empty() || l.trim_start().starts_with('#')).map(|i| start + 1 + i).unwrap_or(lines.len());
    let Some(next) = lines[body_end..].iter().position(|l| is_header(l)).map(|i| body_end + i) else { return text.to_string() };
    let moved: String = lines[body_end..next].concat();
    let mut out: String = lines[..prefix_start].concat();
    out += &moved;
    let ends_blank = moved.is_empty() || moved.split_inclusive('\n').last().is_some_and(|l| l.trim().is_empty()) || out.ends_with("\n\n");
    if !ends_blank {
        out.push('\n');
    }
    out += &lines[start..body_end].concat();
    out += &lines[next..].concat();
    out
}

/// 解析整数：两端空白、可选正负号、数字之间的单个下划线（只处理 64 位以内的 ASCII 数字）。
fn py_int(text: &str) -> Option<i64> {
    let t = text.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c));
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    if !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    format!("{sign}{}", digits.replace('_', "")).parse().ok()
}

/// 命令行取值换算成写入文档的值；JSON 里有 null、超出 64 位的整数等时返回 None（改由 toml_edit 处理或报错）。
fn py_value(text: &str) -> Option<crate::tomlkit::PyVal> {
    use crate::tomlkit::PyVal;
    fn conv(v: &Value) -> Option<PyVal> {
        Some(match v {
            Value::Bool(b) => PyVal::Bool(*b),
            Value::Number(n) => match n.as_i64() {
                Some(i) => PyVal::Int(i),
                None if n.is_f64() => PyVal::Float(n.as_f64()?),
                None => return None,
            },
            Value::String(s) => PyVal::Str(s.clone()),
            Value::Array(items) => PyVal::List(items.iter().map(conv).collect::<Option<_>>()?),
            Value::Object(map) => PyVal::Dict(map.iter().map(|(k, v)| Some((k.clone(), conv(v)?))).collect::<Option<_>>()?),
            Value::Null => return None,
        })
    }
    let low = text.to_lowercase();
    if matches!(low.as_str(), "on" | "true" | "yes") {
        return Some(PyVal::Bool(true));
    }
    if matches!(low.as_str(), "off" | "false" | "no") {
        return Some(PyVal::Bool(false));
    }
    if text.starts_with('[') || text.starts_with('{') {
        return conv(&serde_json::from_str::<Value>(text).ok()?);
    }
    Some(match py_int(text) {
        Some(i) => PyVal::Int(i),
        None => PyVal::Str(text.to_string()),
    })
}

/// 在 tomlkit 文档上改写一项；None 表示 tomlkit.rs 不支持（改用 toml_edit）。
fn set_value_tomlkit(path: &str, value: Option<&str>) -> Option<String> {
    use crate::tomlkit::{self as tk, Document};
    let doc_text = match read_fleet_text() {
        Ok(text) => Some(text),
        Err(_) => None,
    };
    let mut doc = match &doc_text {
        Some(text) => Document::parse(text).ok()?,
        None => Document::empty(),
    };
    let parts: Vec<&str> = path.split('.').collect();
    let new = match value {
        Some(text) => Some(py_value(text)?),
        None => None,
    };
    let result = (|| -> tk::Res<()> {
        let mut table = doc.root_view();
        for part in &parts[..parts.len() - 1] {
            if !doc.is_dict(&table) {
                return Err(tk::Unsupported("不是配置表".into()));
            }
            if !doc.contains(&table, part) {
                doc.set(&mut table, part, tk::new_table(None))?;
            }
            table = doc.get(&table, part)?.ok_or_else(|| tk::Unsupported("internal".into()))?;
        }
        if !doc.is_dict(&table) {
            return Err(tk::Unsupported("不是配置表".into()));
        }
        let key = parts[parts.len() - 1];
        match new {
            None => doc.pop(&mut table, key),
            Some(v) => doc.set(&mut table, key, v),
        }
    })();
    result.ok()?;
    Some(doc.dumps())
}

/// set_value 能否经 tomlkit.rs 执行。
pub fn set_value_exact(path: &str, value: Option<&str>) -> bool {
    set_value_tomlkit(path, value).is_some()
}

/// 按点分路径修改 fleet.toml；value 为 None 表示删除。
/// 先经 tomlkit.rs 改写；它不支持的写法与取值再用 toml_edit。
pub fn set_value(path: &str, value: Option<&str>) -> Result<(), String> {
    let _lock = fleetgit::config_lock()?;
    if let Some(text) = set_value_tomlkit(path, value) {
        return save_doc(&text);
    }
    let mut doc = load_doc()?;
    let parts: Vec<&str> = path.split('.').collect();
    let mut created: Vec<String> = Vec::new();
    let mut table: &mut Table = doc.as_table_mut();
    for (i, part) in parts[..parts.len() - 1].iter().enumerate() {
        if !table.contains_key(part) {
            let mut new = Table::new();
            new.set_implicit(true);
            table.insert(part, Item::Table(new));
            created.push(parts[..=i].join("."));
        }
        table = match table.get_mut(part).and_then(Item::as_table_mut) {
            Some(t) => t,
            None => return Err(format!("{} 不是配置表", parts[..=i].join("."))),
        };
    }
    let key = parts[parts.len() - 1];
    match value {
        None => {
            table.remove(key);
        }
        Some(text) => {
            let item = parse_value(text)?;
            match (table.get_mut(key), &item) {
                (Some(existing), Item::Value(new)) if existing.is_value() => {
                    // 保留原有的空白和行尾注释。
                    let old = existing.as_value_mut().unwrap();
                    let decor = old.decor().clone();
                    *old = new.clone();
                    *old.decor_mut() = decor;
                }
                _ => {
                    if matches!(item, Item::Table(_)) {
                        created.push(path.to_string());
                    }
                    table.insert(key, item);
                }
            }
        }
    }
    // 新建表：最深的一级才有表头；中间层保持隐式。
    if let Some(last) = created.last() {
        let mut t: &mut Table = doc.as_table_mut();
        let segs: Vec<&str> = last.split('.').collect();
        for seg in &segs {
            t = t.get_mut(seg).and_then(Item::as_table_mut).unwrap();
        }
        if t.iter().any(|(_, v)| v.is_value()) {
            t.set_implicit(false);
        }
    }
    let mut text = doc.to_string();
    for table_path in &created {
        text = place_new_table(&text, &format!("[{table_path}]"));
    }
    save_doc(&text)
}

// ---- 发布与通知 ----

fn commit(message: &str) -> Result<bool, String> {
    fleetgit::git(&["add", "-A"], true, 60)?;
    if fleetgit::git(&["status", "--porcelain"], true, 60)?.stdout.trim().is_empty() {
        return Ok(false);
    }
    let me = config::load_node().name;
    fleetgit::git(&["-c", &format!("user.name=hb@{me}"), "-c", "user.email=hb@localhost", "commit", "-q", "-m", message], true, 60)?;
    Ok(true)
}

pub(crate) fn push_origin_main(version: &str) -> Result<String, String> {
    if !fleetgit::is_repo() {
        return Err("没有舰队配置仓库".into());
    }
    if fleetgit::branch_ref() != "refs/heads/main" {
        return Err("普通配置发布只允许从 main 分支进行".into());
    }
    let origin = fleetgit::git(&["remote", "get-url", "--push", "origin"], false, 60)?.stdout.trim().to_string();
    if origin.is_empty() {
        return Err("没有 origin 远端，无法发布配置".into());
    }
    let pushed = fleetgit::git(&["push", "--porcelain", "origin", &format!("{version}:refs/heads/main")], false, 60)?;
    if pushed.code != 0 {
        let detail = if pushed.stderr.trim().is_empty() { pushed.stdout.trim() } else { pushed.stderr.trim() };
        return Err(if detail.is_empty() { "git push 失败".into() } else { detail.to_string() });
    }
    let remote = fleetgit::git(&["ls-remote", "--heads", "origin", "refs/heads/main"], false, 30)?;
    let fields: Vec<&str> = if remote.code == 0 { remote.stdout.split_whitespace().collect() } else { vec![] };
    if fields.len() < 2 || fields[0] != version || fields[1] != "refs/heads/main" {
        let actual = fields.first().map(|f| f[..8.min(f.len())].to_string()).unwrap_or_else(|| "缺失".into());
        return Err(format!("远端 main 回读为 {actual}，预期 {}", &version[..8]));
    }
    let _ = fleetgit::git(&["fetch", "-q", "--no-tags", "origin", "+refs/heads/main:refs/remotes/origin/main"], false, 30);
    let _lock = fleetgit::config_lock()?;
    fleetgit::git(&["config", "branch.main.remote", "origin"], true, 60)?;
    fleetgit::git(&["config", "branch.main.merge", "refs/heads/main"], true, 60)?;
    Ok("已推送".into())
}

fn notifications_path() -> std::path::PathBuf {
    paths::state_dir().join("config-notifications.json")
}

fn load_queue() -> Map<String, Value> {
    fs::read_to_string(notifications_path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// 记录最新目标提交；相同提交不重置已有节点进度。
pub(crate) fn queue(version: &str, reference: &str, message: &str) -> Result<Vec<String>, String> {
    if !fleetgit::commit_hash(version) {
        return Err("配置通知版本不是完整的 Git 提交哈希".into());
    }
    let text = fleetgit::git(&["show", &format!("{version}:fleet.toml")], true, 60)?.stdout;
    let snapshot = config::parse_fleet(config::parse_text(&text)?, false)?;
    let me = config::load_node().name;
    let mut rows = Map::new();
    for node in snapshot.nodes.iter().filter(|n| n.name != me) {
        rows.insert(
            node.name.clone(),
            json!({"machine": node.hc(), "display": node.display_name(), "state": "pending", "attempts": 0, "retry_at": 0, "last_error": "", "head": ""}),
        );
    }
    let _lock = util::lock_exclusive(&paths::state_dir().join("config-notifications.lock"), false).map_err(|e| util::os_error(&e, None))?;
    if load_queue().get("target").and_then(Value::as_str) == Some(version) {
        return Ok(vec![format!("配置通知已在队列：{}", &version[..8])]);
    }
    let count = rows.len();
    let state = json!({"version": 1, "target": version, "ref": reference, "message": message, "queued_at": now(), "updated_at": now(), "last_error": "", "nodes": rows});
    util::atomic_write(&notifications_path(), pyjson::dumps(&state).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    if count > 0 {
        Ok(vec![format!("已排队配置通知：{}（{count} 个节点）", &version[..8])])
    } else {
        Ok(vec![format!("配置通知 {} 没有其他节点需要拉取", &version[..8])])
    }
}

/// 提交并推送配置；节点只收到一条轻量拉取通知（publish）。
pub fn publish(message: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let committed = (|| -> Result<(String, String), String> {
        let _lock = fleetgit::config_lock()?;
        if commit(message)? {
            notes.push(format!("已提交：{message}"));
        }
        Ok((fleetgit::head(), fleetgit::branch_ref()))
    })();
    let (version, reference) = match committed {
        Ok(v) => v,
        Err(e) => {
            notes.push(format!("提交失败：{e}"));
            match apply::apply(false, "") {
                Ok(n) => notes.extend(n),
                Err(e) => notes.push(format!("本机配置应用失败：{e}")),
            }
            return notes;
        }
    };
    let pushed = match push_origin_main(&version) {
        Ok(n) => {
            notes.push(n);
            true
        }
        Err(e) => {
            notes.push(format!("推送失败：{e}"));
            false
        }
    };
    if pushed {
        match queue(&version, &reference, message) {
            Ok(n) => notes.extend(n),
            Err(e) => notes.push(format!("通知排队失败：{e}")),
        }
    }
    match apply::apply(false, if pushed { &version } else { "" }) {
        Ok(n) => {
            notes.extend(n);
            fleetgit::record_pull_status(if pushed { &version } else { "" }, "");
        }
        Err(e) => notes.push(format!("本机配置应用失败：{e}")),
    }
    notes
}

/// 修改一项配置并发布（hb set 等命令共用），说明逐行输出。
pub fn set_and_publish(path: &str, value: Option<&str>, message: &str) -> Result<(), String> {
    set_value(path, value)?;
    print_notes(publish(message));
    Ok(())
}

// ---- 状态 ----

fn queue_status() -> Value {
    let state = load_queue();
    let target = state.get("target").and_then(Value::as_str).unwrap_or("");
    if target.is_empty() {
        return Value::Null;
    }
    let truthy_or_null = |v: Option<&Value>| v.filter(|x| config::truthy(x)).cloned().unwrap_or(Value::Null);
    let rows: Vec<Value> = state
        .get("nodes")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, r)| r.is_object())
        .map(|(name, r)| {
            json!({
                "node": name,
                "machine": truthy_or_null(r.get("machine")).as_str().map(str::to_string).unwrap_or_else(|| name.clone()),
                "display": truthy_or_null(r.get("display")).as_str().map(str::to_string).unwrap_or_else(|| name.clone()),
                "state": truthy_or_null(r.get("state")).as_str().map(str::to_string).unwrap_or_else(|| "pending".into()),
                "attempts": r.get("attempts").and_then(Value::as_i64).unwrap_or(0),
                "retry_at": truthy_or_null(r.get("retry_at")),
                "head": truthy_or_null(r.get("head")),
                "error": truthy_or_null(r.get("last_error")),
            })
        })
        .collect();
    json!({
        "target": target, "ref": state.get("ref").cloned().unwrap_or(Value::Null),
        "message": state.get("message").filter(|m| config::truthy(m)).cloned().unwrap_or(json!("")),
        "queued_at": state.get("queued_at").cloned().unwrap_or(Value::Null),
        "last_error": truthy_or_null(state.get("last_error")), "nodes": rows,
    })
}

fn or_null(text: String) -> Value {
    if text.is_empty() { Value::Null } else { json!(text) }
}

/// fleet.toml 与提交不同。
fn fleet_toml_changed(version: &str) -> Result<bool, String> {
    Ok(fleetgit::git(&["diff", "--quiet", version, "--", "fleet.toml"], false, 60)?.code != 0)
}

pub fn config_status() -> Result<Value, String> {
    let repo = fleetgit::is_repo();
    let version = if repo { fleetgit::head() } else { String::new() };
    let reference = if repo { fleetgit::branch_ref() } else { String::new() };
    let source = if repo {
        config::load_fleet().map(|f| fleetgit::config_source(&f)).unwrap_or_default()
    } else {
        String::new()
    };
    let origin = if repo { fleetgit::git(&["remote", "get-url", "origin"], false, 60)?.stdout.trim().to_string() } else { String::new() };
    let remote_head = if repo { fleetgit::git(&["rev-parse", "--verify", "refs/remotes/origin/main"], false, 60)?.stdout.trim().to_string() } else { String::new() };
    let dirty = repo && !version.is_empty() && (fleetgit::git(&["diff", "--quiet", &version, "--", ".", ":(exclude)fleet.toml"], false, 60)?.code != 0 || fleet_toml_changed(&version)?);
    let read = |p: std::path::PathBuf| fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(json!({}));
    let applied = read(paths::state_dir().join("applied.json"));
    let pulled = read(paths::state_dir().join("config-pull.json"));
    let text_of = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v if !config::truthy(v) => String::new(),
        v => v.to_string(),
    };
    Ok(json!({
        "head": or_null(version), "branch": or_null(reference.trim_start_matches("refs/heads/").to_string()),
        "config_source": or_null(source), "origin": or_null(origin), "remote_head": or_null(remote_head),
        "applied_head": or_null(text_of(&applied["head"])), "applied_at": applied.get("pulled").cloned().unwrap_or(Value::Null),
        "dirty": dirty, "last_error": or_null(text_of(&pulled["error"])), "last_attempt": pulled.get("at").cloned().unwrap_or(Value::Null),
        "notification": queue_status(),
    }))
}

fn short(v: &Value) -> String {
    v.as_str().map(|s| s.chars().take(8).collect()).unwrap_or_default()
}

fn print_status(data: &Value) {
    let head = data["head"].as_str().map(|_| short(&data["head"])).unwrap_or_else(|| "未接入".into());
    let branch = data["branch"].as_str().map(|b| format!("（{b}）")).unwrap_or_default();
    println!("本机版本　{head}{branch}");
    println!("配置来源　{}", data["config_source"].as_str().unwrap_or("未配置"));
    println!("远端版本　{}", if data["remote_head"].is_string() { short(&data["remote_head"]) } else { "未获取".into() });
    println!("已应用　　{}", if data["applied_head"].is_string() { short(&data["applied_head"]) } else { "未应用".into() });
    if data["dirty"] == Value::Bool(true) {
        println!("本机状态　有未提交修改");
    }
    if let Some(e) = data["last_error"].as_str() {
        println!("最近错误　{e}");
    }
    match data["notification"].as_object() {
        Some(n) => {
            let message = n.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("更新配置");
            println!("发布待办　{} · {message}", short(&n["target"]));
            for node in n["nodes"].as_array().into_iter().flatten() {
                let state = if node["state"] == "applied" { "已应用" } else { "待拉取" };
                let details = if node["head"].is_string() {
                    format!("本机 {}", short(&node["head"]))
                } else {
                    node["error"].as_str().map(str::to_string).unwrap_or_else(|| "等待通知".into())
                };
                let display = node["display"].as_str().filter(|d| !d.is_empty()).or(node["node"].as_str()).unwrap_or("");
                println!("  {display}　{state}　{details}");
            }
        }
        None => println!("发布待办　无"),
    }
}

/// base64.b64decode（非严格模式）：先丢掉字母表以外的字符再解码，末尾多余比特忽略。
fn b64decode(data: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    if !data.is_ascii() {
        return Err("string argument should contain only ASCII characters".into());
    }
    let kept: String = data.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')).collect();
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireCanonical),
    );
    engine.decode(&kept).map_err(|_| "Incorrect padding".to_string())
}

/// 应急分发的接收端：stdin 为 base64 git bundle，快进合并后应用。
pub fn receive(data: &str, expected: &str) -> Result<Vec<String>, String> {
    let raw = b64decode(data)?;
    let tmp = std::env::temp_dir().join(format!("hf-receive-{}-{}", std::process::id(), crate::work::now_nanos()));
    std::fs::create_dir(&tmp).map_err(|e| util::os_error(&e, Some(&tmp)))?;
    let result = receive_bundle(&tmp.join("in.bundle"), &raw, expected);
    let _ = std::fs::remove_dir_all(&tmp);
    if let Some(early) = result? {
        return Ok(early);
    }
    let notes = apply::apply(false, expected)?;
    fleetgit::record_pull_status(expected, "");
    Ok(notes)
}

/// 合并 bundle；冲突且未指定版本时返回提示（不再应用）。
fn receive_bundle(path: &std::path::Path, raw: &[u8], expected: &str) -> Result<Option<Vec<String>>, String> {
    std::fs::write(path, raw).map_err(|e| util::os_error(&e, Some(path)))?;
    let bundle = path.to_string_lossy().into_owned();
    let _lock = fleetgit::config_lock()?;
    let repo = fleetgit::is_repo();
    let reference = if repo {
        let b = fleetgit::branch_ref();
        if b.is_empty() { "HEAD".to_string() } else { b }
    } else {
        "HEAD".to_string()
    };
    if !expected.is_empty() {
        let argv: Vec<String> = ["git", "bundle", "list-heads", &bundle, &reference].iter().map(|s| s.to_string()).collect();
        let listed = crate::hc::run(&argv, std::time::Duration::from_secs(10), None);
        let ok = listed.is_some_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == format!("{expected} {reference}"));
        if !ok {
            return Err(format!("bundle 中没有预期的配置版本 {expected}"));
        }
    }
    if !repo {
        let dir = fleetgit::fleet_dir().to_string_lossy().into_owned();
        let argv: Vec<String> = ["git", "clone", "-q", &bundle, &dir].iter().map(|s| s.to_string()).collect();
        match crate::hc::run(&argv, std::time::Duration::from_secs(60), None) {
            Some(o) if o.status.success() => {}
            other => {
                let detail = other.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_else(|| "超时".into());
                return Err(format!("无法从 bundle 克隆：{detail}"));
            }
        }
        fleetgit::git(&["remote", "remove", "origin"], false, 60)?;
    } else {
        fleetgit::git(&["fetch", "-q", &bundle, &format!("+{reference}:refs/hf/incoming")], true, 60)?;
        let merged = fleetgit::git(&["merge", "--ff-only", "-q", "refs/hf/incoming"], false, 60)?;
        if merged.code != 0 {
            if !expected.is_empty() {
                let detail = if merged.stderr.is_empty() { &merged.stdout } else { &merged.stderr };
                return Err(format!("与本机配置冲突，未合并：{}", detail.trim()));
            }
            let m = fleetgit::git(&["-c", "user.name=hb", "-c", "user.email=hb@localhost", "merge", "--no-edit", "-q", "refs/hf/incoming"], false, 60)?;
            if m.code != 0 {
                fleetgit::git(&["merge", "--abort"], false, 60)?;
                return Ok(Some(vec!["与本机配置冲突，未合并；请在本机解决后执行 hb config publish".into()]));
            }
        }
    }
    Ok(None)
}

pub fn print_notes(notes: Vec<String>) {
    for note in notes.into_iter().filter(|n| !n.is_empty()) {
        println!("{note}");
    }
}

fn run(action: &str, m: &crate::args::Matches) -> Result<i32, String> {
    match action {
        "apply" => print_notes(apply::apply(m.flag("if_stale"), "")?),
        "pull" => {
            let expected = m.value("expected").unwrap_or("");
            let result = fleetgit::fetch_main(expected).and_then(|version| {
                let notes = apply::apply(false, &version)?;
                Ok((version, notes))
            });
            match result {
                Ok((version, notes)) => {
                    fleetgit::record_pull_status(expected, "");
                    println!("已拉取配置 {}", &version[..8]);
                    print_notes(notes);
                }
                Err(e) => {
                    fleetgit::record_pull_status(expected, &e);
                    return Err(e);
                }
            }
        }
        "status" => {
            let data = config_status()?;
            if m.flag("json") {
                println!("{}", pyjson::dumps_indent(&data, 2));
            } else {
                print_status(&data);
            }
        }
        "publish" => {
            check_file()?;
            print_notes(publish(m.value("message").unwrap_or("更新配置")));
        }
        "show" => match fs::read_to_string(paths::fleet_file()) {
            Ok(text) => println!("{text}"),
            Err(_) => println!("（尚无舰队配置，先运行 hb join）"),
        },
        "edit" => {
            let editor = ["VISUAL", "EDITOR"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_else(|| "vi".into());
            let status = std::process::Command::new(&editor).arg(paths::fleet_file()).status().map_err(|e| format!("无法启动编辑器 {editor}：{e}"))?;
            if !status.success() {
                return Err(format!("编辑器 {editor} 没有正常退出，没有发布"));
            }
            check_file()?;
            print_notes(publish(m.value("message").unwrap_or("编辑配置")));
        }
        "set" | "unset" => {
            let path = m.value("path").ok_or("缺少配置路径")?;
            if action == "set" {
                let value = m.value("value").unwrap_or("");
                set_value(path, Some(value))?;
                print_notes(publish(&format!("设置 {path} = {value}")));
            } else {
                set_value(path, None)?;
                print_notes(publish(&format!("删除 {path}")));
            }
        }
        "remote" => {
            let url = m.value("path").ok_or("用法：hb config remote <Git 地址>")?;
            {
                let _lock = fleetgit::config_lock()?;
                fleetgit::git(&["remote", "remove", "origin"], false, 60)?;
                fleetgit::git(&["remote", "add", "origin", url], true, 60)?;
                let mut doc = load_doc()?;
                if !doc.contains_key("fleet") {
                    doc.insert("fleet", Item::Table(Table::new()));
                }
                doc["fleet"]["config_source"] = toml_edit::value(url);
                save_doc(&doc.to_string())?;
            }
            print_notes(publish(&format!("设置配置远端 {url}")));
        }
        "rollback" => print_notes(crate::backup::rollback(m.value("path").unwrap_or("None"))?),
        "log" => println!("{}", fleetgit::git(&["log", "--oneline", "-20"], true, 60)?.stdout),
        _ => unreachable!(),
    }
    Ok(0)
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let matches = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let action = matches.value("action").unwrap_or("").to_string();
    let result = if action == "receive" {
        let mut data = String::new();
        match std::io::Read::read_to_string(&mut std::io::stdin(), &mut data) {
            Ok(_) => receive(&data, &std::env::var("HB_RECEIVE_HEAD").unwrap_or_default()).map(|notes| {
                print_notes(notes);
                0
            }),
            Err(e) => Err(e.to_string()),
        }
    } else {
        run(&action, &matches)
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_table_placement() {
        let text = "[a]\nx = 1\n\n[a.n]\ny = 2\n\n# 注释\n[b]\nz = 3\n";
        assert_eq!(place_new_table(text, "[a.n]"), "[a]\nx = 1\n\n# 注释\n\n[a.n]\ny = 2\n[b]\nz = 3\n");
    }
}
