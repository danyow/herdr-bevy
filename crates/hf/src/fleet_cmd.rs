//! `hb fleet <操作>`、`hb join`、`hb promote`、`hb demote`。
//!
//! 本文件执行：status、inventory、sync、upgrade（全部节点）、install-herdr、rename（预览与 --apply，经 tomlkit.rs 改写）、trust、github-keys、
//! distribute、hostkey、promote/demote（本机与指定机器，含装有 Herdr 时的本机 demote）、join（含带 --repo 的克隆），以及各操作的用法错误。
//! provision、reinstall、add、upgrade <机器> 由 node_install.rs 执行：节点从发布仓库下载 hb 并校验后执行 hb upgrade。
//! 本机已接收 SSH 授权策略、要签名投递时的 trust、hostkey、promote/demote <机器>、provision --promote、reinstall、add
//! 在任何副作用之前报错（fleet_ops::signed_problem）；rename --apply 遇到 tomlkit.rs 不支持的写法时同样在写入之前报错。

use std::ffi::OsString;
use std::time::Duration;

use serde_json::{Map, Value, json};
use toml_edit::{Item, Table};

use crate::args::{Arg, Exit, Parser};
use crate::config;
use crate::role_catalog::py_str;
use crate::{apply, config_cmd, fleet_ops, node_install, fleet_sync, fleetgit, github_keys, hc, noderename, paths, provision, pyjson, roles, routes, util};

const ACTIONS: [&str; 15] = [
    "status", "sync", "upgrade", "distribute", "inventory", "provision", "install-herdr", "promote", "demote", "trust", "hostkey", "reinstall",
    "add", "github-keys", "rename",
];

fn parser() -> Parser {
    Parser {
        prog: "hb fleet",
        description: "",
        args: vec![
            Arg::positional("action", "").choices(&ACTIONS),
            Arg::option(&["--host"], "host", ""),
            Arg::option(&["--user"], "user", ""),
            Arg::option(&["--port"], "port", "").int(),
            Arg::option(&["--proxy"], "proxy", ""),
            Arg::positional("machine", "hc 机器名；省略表示本机。rename 时为旧登记名").optional(),
            Arg::positional("new_name", "rename 时的新登记名").optional(),
            Arg::flag(&["--json"], "json", ""),
            Arg::flag(&["--herdr"], "herdr", "provision 时一并安装 Herdr TUI"),
            Arg::flag(&["--promote"], "promote", "provision 后提权为控制端"),
            Arg::flag(&["--apply"], "apply", "github-keys / rename 时实际执行"),
            Arg::flag(&["--revoke"], "revoke", "github-keys 时同时吊销不属于任何节点的旧 key"),
            Arg::option(&["--tag"], "tag", "").append(),
        ],
    }
}

fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn print_notes(notes: Vec<String>) {
    config_cmd::print_notes(notes);
}

fn save_node(node: &config::LocalNode) -> Result<(), String> {
    let text = format!("name = \"{}\"\ncontroller = {}\n", node.name, if node.controller { "true" } else { "false" });
    util::atomic_write(&config::node_file(), text.as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

fn herdr_installed() -> bool {
    apply::herdr_bin().is_some()
}

// ---- status ----

fn status() -> Result<Value, String> {
    let fleet = config::load_fleet()?;
    let me = config::load_node();
    let machines: Map<String, Value> = crate::ssh_manage::hc_machines()
        .map(|rows| rows.into_iter().filter_map(|m| Some((py_str(m.get("name")?), m))).collect())
        .unwrap_or_default();
    let peers = fleet_sync::tailscale_peers();
    let mut rows = Vec::new();
    for node in &fleet.nodes {
        let own = node.name == me.name;
        let mut row = Map::new();
        row.insert("name".into(), json!(node.name));
        row.insert("hc".into(), json!(node.hc()));
        row.insert("self".into(), json!(own));
        if !node.alias.is_empty() {
            row.insert("alias".into(), json!(node.alias));
        }
        row.insert("tags".into(), json!(node.tags));
        row.insert("platform".into(), json!(node.platform));
        let peer = peers.iter().find(|(n, _)| *n == node.name).map(|(_, p)| p);
        let tailscale = if own {
            "self"
        } else if peer.is_some_and(|p| p.online) {
            "online"
        } else if peer.is_some() {
            "offline"
        } else {
            "-"
        };
        row.insert("tailscale".into(), json!(tailscale));
        let state = if own {
            json!("self")
        } else {
            match machines.get(node.hc()) {
                Some(m) => m.get("state").cloned().unwrap_or(Value::Null),
                None => json!("未加入"),
            }
        };
        row.insert("hc_state".into(), state);
        rows.push(Value::Object(row));
    }
    let head = if fleetgit::is_repo() { json!(fleetgit::head()) } else { Value::Null };
    let ssh_hosts: Vec<Value> = fleet.ssh_hosts.iter().map(|h| json!({"name": h.name, "alias": h.alias})).collect();
    Ok(json!({
        "node": me.name, "controller": me.controller, "repo": fleetgit::fleet_dir().to_string_lossy(),
        "head": head, "nodes": rows, "ssh_hosts": ssh_hosts,
    }))
}

fn print_status(data: &Value) {
    let head: String = data["head"].as_str().filter(|h| !h.is_empty()).unwrap_or("-").chars().take(8).collect();
    println!(
        "本机 {}（{}），配置 {} @ {head}",
        py_str(&data["node"]),
        if data["controller"] == json!(true) { "控制端" } else { "被控端" },
        py_str(&data["repo"])
    );
    for n in data["nodes"].as_array().into_iter().flatten() {
        let mark = if n["self"] == json!(true) { "*" } else { " " };
        let name = n.get("alias").filter(|a| config::truthy(a)).unwrap_or(&n["name"]);
        let tags: Vec<String> = n["tags"].as_array().into_iter().flatten().map(py_str).collect();
        println!(
            " {mark} {} hc={} tailscale={} hc状态={} {}",
            pad(&py_str(name), 18),
            pad(&py_str(&n["hc"]), 16),
            pad(&py_str(&n["tailscale"]), 8),
            pad(&py_str(&n["hc_state"]), 10),
            tags.join(",")
        );
    }
    for host in data["ssh_hosts"].as_array().into_iter().flatten() {
        let name = py_str(if config::truthy(&host["alias"]) { &host["alias"] } else { &host["name"] });
        println!("   {} SSH={name}.hf", pad(&name, 18));
    }
}

// ---- upgrade（全部节点）----

/// fleet 中除本机外、hc 已连接且未维护的节点（返回 hc 名）。
fn online_nodes(fleet: &config::Fleet) -> Vec<String> {
    let me = config::load_node().name;
    let Ok(rows) = crate::ssh_manage::hc_machines() else { return vec![] };
    let connected: Vec<String> = rows.iter().filter(|m| m.get("state").and_then(Value::as_str) == Some("connected")).filter_map(|m| m.get("name").map(py_str)).collect();
    fleet
        .nodes
        .iter()
        .filter(|n| n.name != me && connected.iter().any(|c| c == n.hc()) && !n.raw.get("maintenance").is_some_and(config::truthy))
        .map(|n| n.hc().to_string())
        .collect()
}

/// 在所有在线节点（含本机）升级 hb。已装 hb 的节点由它下载新版本；
/// 还没有的节点从发布仓库下载并校验后安装（node_install::install_script），任何一台失败时返回失败。
fn upgrade() -> Result<bool, String> {
    let fleet = config::load_fleet()?;
    let cmd = crate::node_install::install_script();
    let mut failed = Vec::new();
    let mut report = |name: &str, result: Result<std::process::Output, String>| {
        let (ok, text) = match result {
            Ok(out) => {
                let text = if out.stdout.is_empty() { &out.stderr } else { &out.stdout };
                (out.status.success(), String::from_utf8_lossy(text).trim().to_string())
            }
            Err(e) => (false, e),
        };
        println!("{}{name}: {text}", if ok { "" } else { "✘ " });
        if !ok {
            failed.push(name.to_string());
        }
    };
    report("本机", hc::run(&["sh".into(), "-c".into(), cmd.clone()], Duration::from_secs(300), None).ok_or_else(|| "超时".to_string()));
    for machine in online_nodes(&fleet) {
        report(&machine, roles::hc_exec(&machine, &cmd, 300));
    }
    if !failed.is_empty() {
        println!("没有升级成功：{}", failed.join("、"));
    }
    Ok(failed.is_empty())
}

// ---- promote / demote ----

fn promote() -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    let mut node = config::load_node();
    if fleet.node(&node.name).is_some_and(|n| !n.can_control) {
        return Err(format!("{} 在舰队配置中标记为 can_control = false", node.name));
    }
    let mut notes = Vec::new();
    if !herdr_installed() {
        notes.push("警告：未安装 Herdr，守护进程照常运行，但没有 TUI 集成".into());
    }
    node.controller = true;
    save_node(&node)?;
    let hf = routes::hf_bin();
    notes.extend(apply::ensure_controller_files(&hf));
    if std::env::var("HB_NO_SERVICE").is_ok_and(|v| !v.is_empty()) {
        notes.push("HB_NO_SERVICE：跳过服务与插件注册".into());
        notes.extend(fleet_sync::sync_machines(true)?);
        return Ok(notes);
    }
    notes.push(fleet_sync::install_service(&hf)?);
    if herdr_installed() {
        notes.extend(fleet_sync::ensure_plugin_registration(true)?);
    }
    notes.extend(fleet_sync::sync_machines(true)?);
    Ok(notes)
}

/// 装有 Herdr 时还要移除快捷键、注销插件，并拉起仅桥接的守护进程。
fn demote() -> Result<Vec<String>, String> {
    let mut node = config::load_node();
    node.controller = false;
    save_node(&node)?;
    let mut notes = vec![fleet_sync::uninstall_service()];
    if herdr_installed() {
        fleet_ops::demote_herdr(&mut notes)?;
    }
    Ok(notes)
}

// ---- join ----

fn template() -> String {
    r#"# herdr-bevy 舰队配置：所有节点共享，修改后用 hb config publish 分发。
# 开关按 [defaults] → [agents.X] → [nodes.N] → [nodes.N.agents.X] 逐层覆盖。

[defaults]
yolo = true      # 自动注入免审批参数（HB_NO_YOLO=1 可当次禁用）
restore = true   # 机器重启后自动恢复被中断的会话
hc_wrap = true   # 不在 hc 中启动 agent 时自动放进 hc 持久终端

[fleet]
# 节点只读配置来源；普通发布推送该仓库后，节点按通知自行快进拉取。用 hb config remote <Git 地址> 设置。
# config_source = "git@github.com:alice/fleet-config.git"

[app]
link = true   # hb 新建的终端带上 herdr.space/herdr.tab 标签，使其同时出现在 herdr-app 中

[backup]
# 备份目标：rclone 远端路径（例如 "r2:hf-backup"、"gdrive:hf-backup"），可以多个。
targets = []
keep = 30

# 覆盖或新增 agent，例如：
# [agents.codex]
# extra_args = ["--no-daemon"]

# 节点由 hb join 自动登记；常用字段：hc_name、user、host、platform、tags、can_control、via。
"#
        .to_string()
}

/// 表头的第一段键名（`[nodes.a]`、`[[nodes.a.routes]]` → nodes）。
fn header_root(line: &str) -> Option<&str> {
    let t = line.trim();
    let inner = t.strip_prefix("[[").or_else(|| t.strip_prefix('['))?;
    let inner = inner.split(']').next()?;
    Some(inner.split('.').next()?.trim())
}

/// 在 fleet.toml 中登记本机；已登记时返回 false。
///
/// 新表的位置与 tomlkit 一致：nodes 不存在或排在文件最后时追加到文件末尾（前面补一个换行，已有空行时不补）；
/// 否则插在 nodes 的最后一张表之后，按 place_new_table 的规则紧贴下一张表。
fn register_node(name: &str, tags: &[String], can_control: bool) -> Result<bool, String> {
    let _lock = fleetgit::config_lock()?;
    let original = std::fs::read_to_string(paths::fleet_file()).unwrap_or_default();
    let mut doc = config_cmd::load_doc()?;
    if doc.get("nodes").and_then(Item::as_table_like).is_some_and(|t| t.contains_key(name)) {
        return Ok(false);
    }
    let user = std::env::var("USER").unwrap_or_default();
    let platform = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    let last_root = original.lines().filter(|l| l.trim_start().starts_with('[')).filter_map(header_root).last();
    let text = if !doc.contains_key("nodes") || last_root == Some("nodes") {
        let quote = |s: &str| pyjson::dumps(&json!(s));
        let tag_list: Vec<String> = tags.iter().map(|t| quote(t)).collect();
        let mut block = format!("[nodes.{name}]\nuser = {}\nplatform = {}\ntags = [{}]\n", quote(&user), quote(platform), tag_list.join(", "));
        if !can_control {
            block += "can_control = false\n";
        }
        let gap = if original.is_empty() || original.ends_with("\n\n") { "" } else { "\n" };
        format!("{original}{gap}{block}")
    } else {
        let nodes = doc["nodes"].as_table_mut().ok_or("nodes 不是配置表")?;
        let mut t = Table::new();
        t["user"] = toml_edit::value(user);
        t["platform"] = toml_edit::value(platform);
        let mut list = toml_edit::Array::new();
        for tag in tags {
            list.push(tag.as_str());
        }
        t["tags"] = toml_edit::value(list);
        if !can_control {
            t["can_control"] = toml_edit::value(false);
        }
        nodes.insert(name, Item::Table(t));
        config_cmd::place_new_table(&doc.to_string(), &format!("[nodes.{name}]"))
    };
    config_cmd::save_doc(&text)?;
    Ok(true)
}

fn join(repo: Option<&str>, name: Option<&str>, tags: &[String], can_control: bool) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    match hc::run(&["tailscale".into(), "status".into(), "--self".into(), "--json".into()], Duration::from_secs(5), None) {
        None => notes.push("警告：未安装 tailscale，其他节点将无法通过 MagicDNS 访问本机".into()),
        Some(r) if !r.status.success() => notes.push("警告：tailscale 未登录，请先运行 tailscale up".into()),
        Some(_) => {}
    }
    let mut node = config::load_node();
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        node.name = name.to_string();
    }
    save_node(&node)?;
    if !fleetgit::is_repo() && repo.is_some_and(|r| !r.is_empty()) {
        fleet_ops::clone_repo(repo.unwrap_or(""), &mut notes)?;
    } else if !fleetgit::is_repo() {
        let dir = fleetgit::fleet_dir();
        std::fs::create_dir_all(&dir).map_err(|e| util::os_error(&e, Some(&dir)))?;
        fleetgit::git(&["init", "-q", "-b", "main"], true, 60)?;
        util::atomic_write(&paths::fleet_file(), template().as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
        notes.push(format!("已创建新的舰队配置 {}（未设置 remote，可用 hb config remote <url> 添加）", paths::fleet_file().display()));
    }
    if fleetgit::fleet_dir().join("age.key.age").exists() && !crate::secret::key_file().exists() {
        notes.push("配置仓库中有托管的私钥：运行 hb secret recover 输入口令即可在本机解密机密".into());
    }
    if register_node(&node.name, tags, can_control)? {
        notes.push(format!("已登记节点 {}", node.name));
    }
    notes.extend(config_cmd::publish(&format!("节点 {} 接入", node.name)));
    Ok(notes)
}

// ---- 入口 ----

fn log(line: &str) {
    println!("{line}");
}

fn fail(e: String) -> i32 {
    eprintln!("hb: {e}");
    1
}

fn done(result: Result<Vec<String>, String>) -> i32 {
    match result {
        Ok(notes) => {
            print_notes(notes);
            0
        }
        Err(e) => fail(e),
    }
}

/// `hb join`
pub fn join_main(args: &[OsString], all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb join",
        description: "",
        args: vec![
            Arg::option(&["--repo"], "repo", "舰队配置仓库的 git 地址"),
            Arg::option(&["--name"], "name", "节点名（默认 tailscale MagicDNS 名）"),
            Arg::option(&["--tag"], "tag", "").append(),
            Arg::flag(&["--no-control"], "no_control", "标记为不可提权（例如容器）"),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let _ = all;
    done(join(m.value("repo"), m.value("name"), &m.values("tag"), !m.flag("no_control")))
}

/// `hb promote`
pub fn promote_main(args: &[OsString]) -> i32 {
    match (Parser { prog: "hb promote", description: "", args: vec![] }).parse(args) {
        Ok(_) => done(promote()),
        Err(Exit::Code(code)) => code,
    }
}

/// `hb demote`
pub fn demote_main(args: &[OsString], all: &[OsString]) -> i32 {
    match (Parser { prog: "hb demote", description: "", args: vec![] }).parse(args) {
        Ok(_) => {
            let _ = all;
            done(demote())
        }
        Err(Exit::Code(code)) => code,
    }
}

/// 看板经环境变量请求“不带机器时按本机执行”（不对用户公开）。
fn local_op() -> bool {
    std::env::var("HB_FLEET_LOCAL").as_deref() == Ok("1")
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let m = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let action = m.value("action").unwrap_or("");
    let machine = m.value("machine").unwrap_or("");
    let ok = |r: Result<bool, String>| match r {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => fail(e),
    };
    match action {
        "rename" => {
            let new = m.value("new_name").unwrap_or("");
            if machine.is_empty() || new.is_empty() {
                eprintln!("用法：hb fleet rename <旧登记名> <新登记名> [--apply]");
                return 2;
            }
            let result = if m.flag("apply") {
                noderename::apply(machine, new)
            } else {
                noderename::preview(machine, new)
            };
            match result {
                Ok(lines) => {
                    for line in lines {
                        println!("{line}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "inventory" => {
            let targets = if machine.is_empty() { provision::machines() } else { vec![machine.to_string()] };
            for t in targets {
                let inv = match provision::inventory(&t) {
                    Ok(inv) => inv,
                    Err(e) => return fail(e),
                };
                let label = if t.is_empty() { "本机".to_string() } else { t.clone() };
                if m.flag("json") {
                    let mut row = Map::new();
                    row.insert("machine".into(), json!(label));
                    for (k, v) in inv.data.iter() {
                        row.insert(k.clone(), v.clone());
                    }
                    row.insert("error".into(), json!(inv.error));
                    println!("{}", pyjson::dumps(&Value::Object(row)));
                } else {
                    println!("{} {}", pad(&label, 18), inv.summary());
                }
            }
            0
        }
        "github-keys" if m.flag("revoke") && !m.flag("apply") => {
            eprintln!("--revoke 需要与 --apply 一起使用");
            2
        }
        "add" if machine.is_empty() || m.value("host").is_none_or(str::is_empty) => {
            eprintln!("用法：hb fleet add <名字> --host <IP> [--user root] [--port 22] [--proxy http://127.0.0.1:7897]");
            2
        }
        "trust" | "hostkey" if fleet_ops::defer_signed() => fail(fleet_ops::signed_problem()),
        "trust" => ok(fleet_ops::trust(None, &log)),
        "github-keys" => {
            let names = if machine.is_empty() { None } else { Some(vec![machine.to_string()]) };
            ok(github_keys::sync(&log, names.as_deref(), m.flag("apply"), m.flag("revoke"), None))
        }
        "distribute" => done(fleet_ops::distribute()),
        "hostkey" => match fleet_ops::hostkey(machine, &log) {
            Ok(code) => code,
            Err(e) => fail(e),
        },
        // 要签名投递时（同 hostkey、promote <机器>），在任何副作用之前报错（fleet_ops::signed_problem）。
        "provision" if m.flag("promote") && fleet_ops::defer_signed() => fail(fleet_ops::signed_problem()),
        "add" | "reinstall" if fleet_ops::defer_signed() => fail(fleet_ops::signed_problem()),
        "provision" => {
            let tags = m.values("tag");
            let opts = node_install::Provision { herdr: m.flag("herdr"), promote: m.flag("promote"), tags: &tags };
            ok(node_install::provision(machine, &opts))
        }
        "add" => {
            let user = m.value("user").unwrap_or("root");
            let port = m.value("port").and_then(|p| p.parse::<i64>().ok()).unwrap_or(22);
            if let Err(e) = node_install::add_node(machine, m.value("host").unwrap_or(""), user, port, m.value("proxy").unwrap_or(""), &m.values("tag")) {
                return fail(e);
            }
            match node_install::reinstall(machine) {
                Ok(code) => code,
                Err(e) => fail(e),
            }
        }
        "reinstall" => match node_install::reinstall(machine) {
            Ok(code) => code,
            Err(e) => fail(e),
        },
        "install-herdr" => ok(provision::install_herdr(machine)),
        // HB_FLEET_LOCAL=1（看板的本机提权/取消）：在本机执行 hb promote/demote 后更新互信与 Deploy Key。
        "promote" | "demote" if (!machine.is_empty() || local_op()) && fleet_ops::defer_signed() => fail(fleet_ops::signed_problem()),
        "promote" | "demote" if !machine.is_empty() || local_op() => ok(fleet_ops::promote_remote(machine, action == "promote", &log)),
        "promote" => done(promote()),
        "demote" => done(demote()),
        // HB_FLEET_LOCAL=1（看板的本机升级）：只升级本机的 hc 与 Herdr。
        "upgrade" if !machine.is_empty() || local_op() => ok(node_install::upgrade(machine)),
        "upgrade" => ok(upgrade()),
        "sync" => done(fleet_sync::sync_machines(true)),
        "status" => match status() {
            Ok(data) if m.flag("json") => {
                println!("{}", pyjson::dumps_indent(&data, 2));
                0
            }
            Ok(data) => {
                print_status(&data);
                0
            }
            Err(e) => fail(e),
        },
        // parser 只放行 ACTIONS 中的操作。
        _ => 2,
    }
}
