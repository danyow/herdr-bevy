//! `hb role <操作>`。
//!
//! 本文件执行：ls、show、map、catalog、check、plan、audit、residue、set、add、rm（有 SSH 授权策略时写入后签名同步）、
//! hooks、patrol（只读巡检），change、sync、init 的预览与执行（change 的处理器见 role_apply.rs），
//! clean、retire、revoke 的预览与执行，以及 ignore（增加或取消保留标记）。
//! SSH 回执日志结构异常、读不出已接收的 SSH 授权策略，
//! 或 fleet.toml 的写法超出 tomlkit.rs 的改写范围时，在任何副作用之前以一行 `hb: 说明` 退出 1（role_apply::preflight、init_preflight）。

use std::ffi::OsString;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::roles::{self, Device, Devices, Finding};
use crate::{apply, config_cmd, pyjson, residue, role_catalog};

const ACTIONS: [&str; 21] = [
    "ls", "show", "check", "plan", "audit", "patrol", "set", "add", "rm", "map", "catalog", "residue", "change", "sync", "clean", "ignore",
    "hooks", "init", "retire", "revoke", "temp",
];
const HELPS: [&str; 21] = [
    "列出角色和 profile", "查看设备的声明角色和推导依赖", "只读核对声明与实际状态", "列出需要处理的步骤，不执行", "诊断超出角色的权限，不执行回收",
    "执行一次巡检并记录新增问题，不回收权限", "替换设备的角色", "增加角色", "移除角色声明，不卸载实际环境", "查看角色、功能、组件和资源的对照",
    "校验角色目录", "只读盘点多余资源和占用，不执行清理", "预览增删角色；加 --apply --confirm 才安装或停用服务",
    "按角色目录列出全舰队差异；加 --apply 补齐缺失项，绝不删除", "预览或清理指定的残留资源，默认只预览", "标记资源为保留，不再告警",
    "（内部）安装或移除本机 agent hook", "预览或执行设备初始化，默认只预览", "预览或退役控制端角色", "预览或收回超出角色的控制端权限",
    "查看、打开或关闭临时控制端，默认只预览",
];

const DRAFT_HELP: &str = "角色草案文件；省略时读取 fleet.toml";

fn sub_parser(action: &str) -> Parser {
    let prog: &'static str = match action {
        "ls" => "hb role ls",
        "show" => "hb role show",
        "check" => "hb role check",
        "plan" => "hb role plan",
        "audit" => "hb role audit",
        "patrol" => "hb role patrol",
        "set" => "hb role set",
        "add" => "hb role add",
        "rm" => "hb role rm",
        "map" => "hb role map",
        "catalog" => "hb role catalog",
        "residue" => "hb role residue",
        "change" => "hb role change",
        "sync" => "hb role sync",
        "clean" => "hb role clean",
        "ignore" => "hb role ignore",
        "hooks" => "hb role hooks",
        "init" => "hb role init",
        "retire" => "hb role retire",
        _ => "hb role revoke",
    };
    let device = Arg::positional("device", "");
    let draft = Arg::option(&["--draft"], "draft", DRAFT_HELP);
    let bare_draft = Arg::option(&["--draft"], "draft", "");
    let json = Arg::flag(&["--json"], "json", "");
    let stat = Arg::flag(&["--static"], "static", "只核对配置，不连接设备");
    let form = Arg::option(&["--form"], "form", "").choices(&roles::FORMS);
    let args = match action {
        "ls" => vec![json],
        "show" => vec![device, draft, json],
        "check" => vec![device.optional(), draft, json, stat, Arg::flag(&["--all"], "all", "核对全部设备（默认）")],
        "plan" => vec![device, draft, json, stat],
        "audit" | "patrol" => vec![device.optional(), draft, json, stat],
        "set" => vec![device, Arg::positional("roles", "").zero_or_more(), form],
        "add" | "rm" => vec![device, Arg::positional("roles", "").one_or_more(), form],
        "map" => vec![Arg::positional("term", "角色、命令、组件或资源").optional(), json],
        "catalog" => vec![Arg::positional("catalog_action", "").choices(&["check"])],
        "residue" => vec![device.optional(), bare_draft, json, Arg::flag(&["--all"], "all", "同时显示在用资源")],
        "change" => vec![
            device,
            Arg::option(&["--add"], "add", "").one_or_more().metavar("角色"),
            Arg::option(&["--remove"], "remove", "").one_or_more().metavar("角色"),
            bare_draft,
            json,
            Arg::option(&["--workspace"], "workspace", "合并工作区接入参数，例如 {\"source\":\"a\",\"via\":\"b\",\"paths\":[\"/p\"]}").metavar("JSON"),
            Arg::flag(&["--apply"], "apply", "执行变更，需同时加 --confirm"),
            Arg::flag(&["--confirm"], "confirm", "确认会改动设备上的服务"),
        ],
        "sync" => vec![device.optional(), bare_draft, Arg::flag(&["--apply"], "apply", "执行自动步骤"), Arg::flag(&["--confirm"], "confirm", "同时执行需要确认的步骤")],
        "clean" => vec![
            device,
            Arg::positional("resources", "").one_or_more().metavar("资源ID"),
            bare_draft,
            Arg::flag(&["--apply"], "apply", ""),
            Arg::flag(&["--purge"], "purge", "允许删除可能含数据的卷"),
            Arg::option(&["--confirm-device"], "confirm_device", "使用 --purge 时输入设备名确认"),
        ],
        "ignore" => vec![
            device,
            Arg::positional("resource", "").metavar("资源ID"),
            Arg::option(&["--reason"], "reason", ""),
            Arg::option(&["--until"], "until", "到期日期 YYYY-MM-DD"),
            Arg::flag(&["--off"], "off", "取消保留标记"),
        ],
        "hooks" => vec![Arg::positional("hook_action", "").choices(&["install", "uninstall"])],
        "init" => vec![device, bare_draft, Arg::flag(&["--apply"], "apply", "执行自动步骤"), Arg::flag(&["--confirm"], "confirm", "同时执行需要确认的步骤")],
        "retire" => vec![device, Arg::positional("role", "").choices(&roles::CONTROL_ROLES), bare_draft, Arg::flag(&["--apply"], "apply", "")],
        "temp" => vec![
            Arg::positional("switch", "查看、打开或关闭").choices(&["ls", "on", "off"]),
            device.optional(),
            Arg::option(&["--reason"], "reason", "打开的原因"),
            Arg::option(&["--until"], "until", "撤除条件：什么时候关闭"),
            Arg::flag(&["--apply"], "apply", "执行；省略时只预览"),
            Arg::flag(&["--json"], "json", "ls 输出 JSON"),
        ],
        _ => vec![device, bare_draft, Arg::flag(&["--apply"], "apply", "")],
    };
    Parser { prog, description: "", args }
}

enum Outcome {
    Code(i32),
}

/// 可以直接展示的错误。
struct Fail(String);

impl From<String> for Fail {
    fn from(text: String) -> Self {
        Fail(text)
    }
}

type Run = Result<Outcome, Fail>;

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let action = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    if !ACTIONS.contains(&action.as_str()) {
        let top = Parser { prog: "hb role", description: "", args: vec![Arg::subcommand("action", &ACTIONS).metavar("<操作>").subhelp(&HELPS)] };
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(code)) => code,
        };
    }
    let m = match sub_parser(&action).parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let applying = m.flag("apply") && (action != "change" || m.flag("confirm"));
    // retire/revoke 的执行（取消控制端并更新互信）：运维端的互信要签名投递，回执日志结构异常或读不出策略时
    // 在任何副作用之前报错。
    if applying && matches!(action.as_str(), "retire" | "revoke") && crate::fleet_ops::defer_signed() {
        eprintln!("hb: {}", crate::fleet_ops::signed_problem());
        return 1;
    }
    if matches!(action.as_str(), "set" | "add" | "rm") && crate::ssh_access::policy_path().is_file() && crate::ssh_ops::may_defer() {
        // 写入角色后要同步 SSH 授权；回执日志结构异常时在写入之前报错。
        eprintln!("hb: {}", crate::ssh_ops::LEDGER_UNUSUAL);
        return 1;
    }
    config::hold_warnings();
    let result = run(&action, &m);
    match result {
        Ok(Outcome::Code(code)) => {
            config::release_warnings(true);
            code
        }
        Err(Fail(text)) => {
            config::release_warnings(true);
            eprintln!("hb: {text}");
            1
        }
    }
}

/// 开始输出前先把读取配置时暂存的警告打印出来。
fn proceed() {
    config::release_warnings(true);
}

fn run(action: &str, m: &crate::args::Matches) -> Run {
    // 叠加的角色不全时不能核对或写入；hooks 由安装流程调用，与角色无关。
    if action != "hooks" {
        crate::role_overlay::strict()?;
    }
    match action {
        "ls" => {
            proceed();
            Ok(Outcome::Code(list(m.flag("json"))))
        }
        "map" | "catalog" => {
            proceed();
            catalog_command(action, m)
        }
        "hooks" => {
            let fleet = config::load_fleet()?;
            proceed();
            let mut kinds: Vec<String> = fleet.agents.iter().filter(|a| !a.hook.is_empty()).map(|a| a.hook.clone()).collect();
            kinds.sort();
            kinds.dedup();
            let hf = crate::routes::hf_bin();
            for kind in kinds {
                println!("{}", if m.value("hook_action") == Some("install") { apply::install_hook(&kind, &hf) } else { apply::uninstall_hook(&kind) });
            }
            Ok(Outcome::Code(0))
        }
        "ignore" => {
            let fleet = config::load_fleet()?;
            proceed();
            let name = resolve(&fleet, m.value("device").unwrap_or(""))?;
            let resource = m.value("resource").unwrap_or("");
            let (reason, until) = (m.value("reason"), m.value("until"));
            residue::check_ignore(resource, until)?;
            let edit = match m.flag("off") {
                true if reason.is_some() || until.is_some() => return Err(Fail("--off 不能与 --reason、--until 同时使用".into())),
                true => residue::IgnoreEdit::Remove,
                false => residue::IgnoreEdit::Keep { reason, until },
            };
            {
                let _lock = crate::fleetgit::config_lock()?;
                let text = config_cmd::read_fleet_text().map_err(|e| crate::util::os_error(&e, None))?;
                config_cmd::save_doc(&residue::edit_ignored(&text, &name, resource, &edit)?)?;
            }
            let what = if m.flag("off") { "取消保留标记" } else { "标记保留" };
            for line in config_cmd::publish(&format!("{what}：{name} 的 {resource}")) {
                println!("{line}");
            }
            Ok(Outcome::Code(0))
        }
        "set" | "add" | "rm" => {
            let fleet = config::load_fleet()?;
            proceed();
            let name = resolve(&fleet, m.value("device").unwrap_or(""))?;
            let current = roles::declared_roles(&fleet.host(&name).unwrap().raw);
            let given = m.values("roles");
            let wanted: Vec<String> = match action {
                "set" => dedup(given),
                "add" => dedup(current.iter().cloned().chain(given)),
                _ => current.iter().filter(|r| !given.contains(r)).cloned().collect(),
            };
            guard_grant(&fleet, wanted.iter().filter(|r| !current.contains(r)))?;
            for line in write_roles(&fleet, &name, &wanted, m.value("form").unwrap_or(""))? {
                println!("{line}");
            }
            Ok(Outcome::Code(0))
        }
        "temp" if m.value("switch") == Some("ls") => {
            let fleet = config::load_fleet()?;
            proceed();
            Ok(Outcome::Code(crate::temp_control::list(&fleet, m.flag("json"))?))
        }
        _ => with_devices(action, m),
    }
}

/// 临时控制端不能授予控制端角色（给自己续期或打开别的机器）。
fn guard_grant<'a>(fleet: &Fleet, mut added: impl Iterator<Item = &'a String>) -> Result<(), Fail> {
    if added.any(|r| roles::CONTROL_ROLES.contains(&r.as_str())) && crate::temp_control::local_is_temporary(fleet) {
        return Err(Fail(crate::temp_control::TEMPORARY.into()));
    }
    Ok(())
}

fn dedup(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn resolve(fleet: &Fleet, name: &str) -> Result<String, Fail> {
    fleet.host_by_name(name).map(|h| h.name.clone()).ok_or_else(|| Fail(format!("舰队中没有设备 {name}")))
}

fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn list(as_json: bool) -> i32 {
    if as_json {
        let roles: Vec<Value> = roles::all_roles()
            .map(|r| {
                json!({"name": r.name, "group": r.group, "summary": r.summary, "features": r.features, "requires": r.requires, "conflicts": r.conflicts,
                       "forms": r.forms, "kinds": r.kinds, "level": r.level, "step": r.step})
            })
            .collect();
        let profiles: Map<String, Value> = roles::all_profiles().map(|(n, r)| (n.to_string(), json!(r))).collect();
        println!("{}", pyjson::dumps_indent(&json!({"roles": roles, "profiles": profiles}), 2));
        return 0;
    }
    let mut group = "";
    for r in roles::all_roles() {
        if r.group != group {
            group = r.group;
            println!("{group}");
        }
        let needs = if r.requires.is_empty() { String::new() } else { format!("  依赖 {}", r.requires.join(", ")) };
        println!("  {} {}{needs}", pad(r.name, 18), r.summary);
    }
    println!("Profile");
    for (name, r) in roles::all_profiles() {
        println!("  {} {}", pad(name, 18), r.join(", "));
    }
    0
}

fn catalog_command(action: &str, m: &crate::args::Matches) -> Run {
    let catalog = role_catalog::load()?;
    if action == "catalog" {
        let errors = role_catalog::check(&catalog, &roles::role_names(), &crate::ext::extend_commands(role_catalog::command_tree(), &catalog));
        for text in &errors {
            eprintln!("hb role catalog：{text}");
        }
        if errors.is_empty() {
            println!("角色目录有效：{} 个角色，{} 个组件（{}）", catalog.roles.len(), catalog.components.len(), catalog.source);
        }
        return Ok(Outcome::Code(if errors.is_empty() { 0 } else { 2 }));
    }
    let term = m.value("term").unwrap_or("");
    let found = role_catalog::query(&catalog, term);
    if found.is_empty() {
        eprintln!("目录中没有匹配 {term} 的角色");
        return Ok(Outcome::Code(1));
    }
    if m.flag("json") {
        let rows: Vec<Value> = found.iter().map(|r| role_catalog::describe(&catalog, r)).collect();
        println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
    } else {
        println!("{}", role_catalog::render(&catalog, &found));
    }
    Ok(Outcome::Code(0))
}

/// 校验后写入角色声明并发布（SSH 授权同步由调用方决定）。
fn write_roles(fleet: &Fleet, device: &str, wanted: &[String], form: &str) -> Result<Vec<String>, Fail> {
    write_roles_with(fleet, device, wanted, form, None)
}

/// 校验后写入角色声明；带 workspace 时以它为基础推导新的工作区参数。
fn write_roles_with(fleet: &Fleet, device: &str, wanted: &[String], form: &str, workspace: Option<&Map<String, Value>>) -> Result<Vec<String>, Fail> {
    let host = fleet.host(device).ok_or_else(|| Fail(format!("舰队中没有设备 {device}")))?;
    let section = if fleet.node(device).is_some() { "nodes" } else { "ssh_hosts" };
    let resolved = if form.is_empty() { host.raw.get("form").map(role_catalog::py_str).unwrap_or_default() } else { form.to_string() };
    let fields = ["form", "roles", "profile", "unconfirmed", "workspace"];
    let mut entries: Vec<(String, Value)> = fleet
        .hosts()
        .filter(|h| h.raw.contains_key("roles") || h.raw.contains_key("profile"))
        .map(|h| (h.name.clone(), Value::Object(fields.iter().filter_map(|k| h.raw.get(*k).map(|v| (k.to_string(), v.clone()))).collect())))
        .collect();
    let mut entry: Map<String, Value> = entries.iter().find(|(n, _)| n == device).and_then(|(_, v)| v.as_object().cloned()).unwrap_or_default();
    entry.insert("form".into(), json!(resolved));
    entry.insert("roles".into(), json!(wanted));
    entry.shift_remove("profile");
    let empty = Value::Object(Map::new());
    let old_workspace = host.raw.get("workspace").unwrap_or(&empty);
    let given = workspace.map(|w| Value::Object(w.clone()));
    let new_workspace = match given.as_ref().unwrap_or(old_workspace) {
        Value::Object(w) => Value::Object(roles::workspace_after(w, wanted)),
        other => other.clone(),
    };
    entry.insert("workspace".into(), new_workspace.clone());
    match entries.iter_mut().find(|(n, _)| n == device) {
        Some(slot) => slot.1 = Value::Object(entry),
        None => entries.push((device.to_string(), Value::Object(entry))),
    }
    let (_, errors) = roles::build_devices(&entries, fleet);
    let mine: Vec<String> = errors.into_iter().filter(|t| t.starts_with(&format!("{device}："))).collect();
    if !mine.is_empty() {
        return Err(Fail(mine.join("；")));
    }
    // 先校验并编码工作区改动，避免遇到无效值时只写入一部分配置。
    let mut updates: Vec<(String, Option<String>)> = Vec::new();
    if host.raw.get("form").and_then(Value::as_str) != Some(resolved.as_str()) {
        updates.push(("form".into(), Some(resolved.clone())));
    }
    if &new_workspace != old_workspace {
        let new_map = new_workspace.as_object();
        if !config::truthy(&new_workspace) {
            updates.push(("workspace".into(), None));
        } else if !old_workspace.is_object() {
            updates.push(("workspace".into(), Some(pyjson::dumps(&new_workspace))));
        } else {
            let old_map = old_workspace.as_object().unwrap();
            let new_map = new_map.unwrap();
            for key in old_map.keys().filter(|k| !new_map.contains_key(*k)) {
                updates.push((format!("workspace.{key}"), None));
            }
            for (key, value) in new_map {
                if old_map.get(key) == Some(value) {
                    continue;
                }
                let encoded = match value {
                    Value::String(s) => {
                        let parsed = config_cmd::parse_value(s).ok();
                        if parsed.as_ref().and_then(|i| i.as_str()) != Some(s.as_str()) {
                            return Err(Fail(format!("workspace.{key} 的值 {s} 不能写入")));
                        }
                        s.clone()
                    }
                    other => pyjson::dumps(other),
                };
                updates.push((format!("workspace.{key}"), Some(encoded)));
            }
        }
    }
    // 角色名已校验为 ASCII，不需要转义。
    updates.push(("roles".into(), Some(pyjson::dumps(&json!(wanted)))));
    if host.raw.contains_key("profile") {
        // 显式角色写入后清除 profile，避免已删除的角色重新出现。
        updates.push(("profile".into(), None));
    }
    for (key, value) in &updates {
        config_cmd::set_value(&format!("{section}.{device}.{key}"), value.as_deref())?;
    }
    let mut lines = config_cmd::publish(&format!("设置 {device} 的角色：{}", wanted.join(", ")));
    // 舰队角色决定 SSH 角色：运维端只同步这台设备，避免把配置仓库里的其他改动一并签名。
    lines.extend(crate::ssh_ops::sync_after_roles(device)?);
    Ok(lines)
}

fn print_findings(findings: &[Finding]) {
    let mut names: Vec<&str> = Vec::new();
    for f in findings {
        if !names.contains(&f.device.as_str()) {
            names.push(&f.device);
        }
    }
    for name in names {
        let rows: Vec<&Finding> = findings.iter().filter(|f| f.device == name).collect();
        let counts: Vec<String> = roles::STATES
            .iter()
            .map(|s| (s, rows.iter().filter(|f| f.state == *s).count()))
            .filter(|(_, n)| *n > 0)
            .map(|(s, n)| format!("{} {n}", roles::state_label(s)))
            .collect();
        println!("{name}  {}", counts.join("  "));
        for item in rows {
            if item.state == "ok" && !(item.check == "temporary" || (item.role == "android" && item.check == "unit")) {
                continue;
            }
            println!("  [{}] {}/{}：{}", roles::state_label(&item.state), item.role, item.check, item.detail);
        }
    }
}

fn totals(findings: &[Finding]) -> String {
    let summary = roles::summary(findings);
    roles::STATES.iter().map(|s| format!("{} {}", roles::state_label(s), summary[*s])).collect::<Vec<_>>().join("  ")
}

fn findings_json(findings: &[Finding]) -> Value {
    Value::Array(findings.iter().map(Finding::to_json).collect())
}

/// 需要设备声明的操作：先读声明并校验，再按操作处理。
fn with_devices(action: &str, m: &crate::args::Matches) -> Run {
    let fleet = config::load_fleet()?;
    let (devices, errors) = match m.value("draft") {
        Some(path) => roles::load_draft(path, &fleet)?,
        None => roles::load_declared(&fleet)?,
    };
    if !errors.is_empty() {
        proceed();
        for text in errors {
            eprintln!("hb role：{text}");
        }
        return Ok(Outcome::Code(2));
    }
    let names: Option<Vec<String>> = match m.value("device").filter(|d| !d.is_empty()) {
        Some(d) => Some(vec![resolve(&fleet, d)?]),
        None => None,
    };
    let first = names.as_ref().map(|n| n[0].clone()).unwrap_or_default();
    match action {
        "show" => {
            proceed();
            show(&devices, &first, m.flag("json"))
        }
        "change" => change(&fleet, &devices, &first, m),
        "residue" => {
            proceed();
            let catalog = role_catalog::load()?;
            let rows = residue::scan(&fleet, &devices, names.as_deref(), &catalog);
            // 草稿仅用于比较，不把模拟归属写回正式看板。
            if m.value("draft").is_none() {
                residue::save_state(&fleet, &rows, names.is_none())?;
            }
            if m.flag("json") {
                println!("{}", pyjson::dumps_indent(&residue::to_json(&rows), 2));
            } else {
                println!("{}", residue::render(&rows, m.flag("all")));
            }
            Ok(Outcome::Code(if rows.iter().any(|r| !r.error.is_empty()) { 1 } else { 0 }))
        }
        "clean" => {
            proceed();
            if roles::find(&devices, &first).is_none() {
                return Err(Fail("list index out of range".into()));
            }
            let catalog = role_catalog::load()?;
            let ok = residue::clean(&fleet, &devices, &first, &m.values("resources"), m.flag("apply"), m.flag("purge"), m.value("confirm_device").unwrap_or(""), &catalog);
            Ok(Outcome::Code(if ok { 0 } else { 1 }))
        }
        "sync" => {
            let targets: Vec<String> = names.clone().unwrap_or_else(|| devices.iter().map(|d| d.name.clone()).collect());
            let declared: Vec<String> = targets.iter().filter(|n| roles::find(&devices, n).is_some()).cloned().collect();
            let findings = roles::evaluate(&fleet, &devices, Some(&declared), true)?;
            sync_run(&fleet, &devices, &targets, &findings, m)
        }
        "patrol" => {
            let selected: Devices = match &names {
                Some(n) => devices.iter().filter(|d| n.contains(&d.name)).cloned().collect(),
                None => devices.clone(),
            };
            proceed();
            patrol(&fleet, &selected, m.flag("json"))
        }
        "temp" => {
            proceed();
            if first.is_empty() {
                eprintln!("请指定设备");
                return Ok(Outcome::Code(2));
            }
            let Some(device) = roles::find(&devices, &first) else {
                return Err(Fail(format!("{first} 还没有声明角色")));
            };
            let write = |fleet: &Fleet, device: &str, wanted: &[String]| write_roles(fleet, device, wanted, "").map_err(|Fail(e)| e);
            let switch = crate::temp_control::Switch { fleet: &fleet, devices: &devices, device, apply: m.flag("apply"), write: &write };
            Ok(Outcome::Code(match m.value("switch") {
                Some("on") => switch.on(m.value("reason").unwrap_or(""), m.value("until").unwrap_or(""))?,
                _ => switch.off()?,
            }))
        }
        "init" | "retire" | "revoke" => {
            let Some(device) = roles::find(&devices, &first) else {
                proceed();
                eprintln!("{first} 还没有声明角色");
                return Ok(Outcome::Code(1));
            };
            if action == "init" {
                let findings = roles::evaluate(&fleet, &devices, Some(&[first.clone()]), true)?;
                init_run(&fleet, &devices, device, &findings, m)
            } else {
                proceed();
                operate_preview(action, &fleet, &devices, device, m)
            }
        }
        _ => {
            let live = !m.flag("static");
            proceed();
            let findings = roles::evaluate(&fleet, &devices, names.as_deref(), live)?;
            Ok(Outcome::Code(report(action, &findings, m.flag("json"))))
        }
    }
}

/// `hb role patrol`：执行一次只读巡检，打印新增问题、配置异常和越权。
fn patrol(fleet: &Fleet, devices: &Devices, as_json: bool) -> Run {
    let result = crate::patrol::run_once(fleet, devices)?;
    let rows = |k: &str| result.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    if as_json {
        println!("{}", pyjson::dumps_indent(&Value::Object(result.clone()), 2));
    } else {
        let text = |r: &Value, k: &str| r.get(k).map(role_catalog::py_str).unwrap_or_default();
        let counts: Vec<String> = result["summary"].as_object().into_iter().flatten().map(|(s, c)| format!("{} {c}", roles::state_label(s))).collect();
        println!("合计  {}", counts.join("  "));
        for row in rows("new") {
            println!("[新增·{}] {} {}/{}：{}", roles::state_label(&text(&row, "state")), text(&row, "device"), text(&row, "role"), text(&row, "check"), text(&row, "detail"));
        }
        for row in rows("config") {
            println!("[配置异常] {}：{} → {}", text(&row, "device"), text(&row, "detail"), text(&row, "step"));
        }
        for row in rows("excess") {
            println!("[越权·{}风险] {}：{} → {}", text(&row, "risk"), text(&row, "device"), text(&row, "finding"), text(&row, "action"));
        }
        // 以下两项只有扩展才有，不计入新增和阻断。
        for row in rows("alerts") {
            let tail: String = [("detail", "："), ("step", " → ")].iter().map(|(k, sep)| (sep, text(&row, k))).filter(|(_, t)| !t.is_empty()).map(|(sep, t)| format!("{sep}{t}")).collect();
            println!("[告警] {}{tail}", text(&row, "title"));
        }
        for row in rows("maintained") {
            println!("[已维护] {}", role_catalog::py_str(&row));
        }
    }
    let bad = !rows("excess").is_empty() || !rows("blocked").is_empty() || !rows("config").is_empty();
    Ok(Outcome::Code(if bad { 1 } else { 0 }))
}

fn show(devices: &Devices, name: &str, as_json: bool) -> Run {
    let Some(device) = roles::find(devices, name) else {
        eprintln!("{name} 未写入角色草案");
        return Ok(Outcome::Code(1));
    };
    if as_json {
        println!("{}", pyjson::dumps_indent(&device.to_json(), 2));
        return Ok(Outcome::Code(0));
    }
    let list = |items: &[String]| items.join(", ");
    println!("{}  形态 {}  接入 {}  hc {}", device.name, device.form, if device.kind == "hf" { "hb" } else { &device.kind }, device.hc);
    println!("声明：{}", if device.roles.is_empty() { "无".into() } else { list(&device.roles) });
    println!("生效：{}", list(&device.effective));
    if !device.unconfirmed.is_empty() {
        println!("待确认：{}", list(&device.unconfirmed));
    }
    if !device.workspace.is_empty() {
        println!("工作区：{}", pyjson::dumps(&Value::Object(device.workspace.clone())));
    }
    Ok(Outcome::Code(0))
}

fn report(action: &str, findings: &[Finding], as_json: bool) -> i32 {
    match action {
        "audit" => {
            let rows = roles::audit(findings);
            let mut unknown: Vec<String> = findings.iter().filter(|f| f.state == "unknown" && f.check == "reachable").map(|f| f.device.clone()).collect();
            unknown.sort();
            unknown.dedup();
            if as_json {
                let value = json!({"excess": rows.iter().cloned().map(Value::Object).collect::<Vec<_>>(), "unreachable": unknown});
                println!("{}", pyjson::dumps_indent(&value, 2));
            } else {
                let text = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                for row in &rows {
                    println!("[{}风险 · {}] {}：{}", text(row, "risk"), text(row, "handling"), text(row, "device"), text(row, "finding"));
                    println!("  影响：{}", text(row, "impact"));
                    println!("  处理：{}", text(row, "action"));
                }
                if rows.is_empty() {
                    println!("已核对的设备没有发现超出角色的权限");
                }
                if !unknown.is_empty() {
                    println!("未能核对：{}", unknown.join("、"));
                }
            }
            if rows.is_empty() && unknown.is_empty() { 0 } else { 1 }
        }
        "plan" => {
            let steps = roles::plan_steps(findings);
            if as_json {
                println!("{}", pyjson::dumps_indent(&findings_json(&steps), 2));
                return 0;
            }
            if steps.is_empty() {
                println!("没有需要处理的项");
            }
            for item in &steps {
                let next = if item.step.is_empty() { "先恢复连接或补充探测，再重新核对" } else { &item.step };
                let level = roles::level_label(&item.level).unwrap_or("待核对");
                println!("[{level}] {} {}/{}：{} → {next}", item.device, item.role, item.check, item.detail);
            }
            0
        }
        _ => {
            if as_json {
                let value = json!({"summary": Value::Object(roles::summary(findings)), "findings": findings_json(findings)});
                println!("{}", pyjson::dumps_indent(&value, 2));
            } else {
                print_findings(findings);
                println!("合计  {}", totals(findings));
            }
            if findings.iter().all(|f| f.state == "ok") { 0 } else { 1 }
        }
    }
}

fn change(fleet: &Fleet, devices: &Devices, name: &str, m: &crate::args::Matches) -> Run {
    if !(m.flag("apply") && m.flag("confirm")) {
        proceed();
    }
    if roles::find(devices, name).is_none() {
        proceed();
        eprintln!("{name} 还没有声明角色");
        return Ok(Outcome::Code(1));
    }
    let (add, remove) = (m.values("add"), m.values("remove"));
    if add.is_empty() && remove.is_empty() {
        proceed();
        eprintln!("请用 --add 或 --remove 指定角色");
        return Ok(Outcome::Code(2));
    }
    guard_grant(fleet, add.iter())?;
    let catalog = role_catalog::load()?;
    let mut workspace: Option<Map<String, Value>> = None;
    if let Some(text) = m.value("workspace").filter(|t| !t.is_empty()) {
        let value: Value = serde_json::from_str(text).map_err(|e| Fail(format!("--workspace 不是有效的 JSON：{}", pyjson::loads_error(text, &e))))?;
        let Value::Object(value) = value else { return Err(Fail("--workspace 应为 JSON 对象".into())) };
        let mut merged = roles::find(devices, name).unwrap().workspace.clone();
        for (k, v) in value {
            merged.insert(k, v);
        }
        workspace = Some(merged);
    }
    let mut plan = roles::preview(&catalog, fleet, devices, name, &add, &remove, workspace.as_ref())?;
    let apply = m.flag("apply") && m.flag("confirm");
    let more = crate::ext::role_preflight(if apply { "apply" } else { "preview" }, &catalog, &plan);
    plan.blockers.extend(more);
    if apply && !plan.blockers.is_empty() {
        proceed();
        println!("已停止，声明未更新：{}", plan.blockers.join("；"));
        return Ok(Outcome::Code(1));
    }
    if apply {
        crate::role_apply::preflight(&catalog, fleet, devices, name, &plan, workspace.as_ref())?;
    }
    proceed();
    if !m.flag("apply") {
        if m.flag("json") {
            println!("{}", pyjson::dumps_indent(&plan.to_json(), 2));
        } else {
            println!("{}", plan.render());
        }
        return Ok(Outcome::Code(if plan.blockers.is_empty() { 0 } else { 1 }));
    }
    if !m.flag("confirm") {
        eprintln!("会改动设备上的服务，请同时加 --confirm");
        return Ok(Outcome::Code(2));
    }
    let write = |fleet: &Fleet, device: &str, wanted: &[String], form: &str, workspace: Option<&Map<String, Value>>| {
        write_roles_with(fleet, device, wanted, form, workspace).map_err(|Fail(e)| e)
    };
    let result = crate::role_apply::execute(&catalog, fleet, devices, name, &add, &remove, workspace.as_ref(), &write)?;
    for text in &result.manual {
        println!("[人工] {text}");
    }
    println!("{}", if result.ok { "完成，声明已更新".to_string() } else { format!("已停止，声明未更新：{}", result.error) });
    Ok(Outcome::Code(if result.ok { 0 } else { 1 }))
}

/// 执行 init/sync 的步骤之前的核对（在任何副作用之前）：promote 的互信要签名投递，回执日志可能结构异常、策略可能读不出；
/// tailscale 改写线路时，fleet.toml 的写法可能超出 tomlkit.rs 的范围。两者都报错退出。
fn init_preflight(steps: &[&str], device: &Device) -> Result<(), Fail> {
    for step in steps {
        match *step {
            "promote" if crate::fleet_ops::defer_signed() => return Err(Fail(crate::fleet_ops::signed_problem())),
            "tailscale" if !crate::tailscale::up_supported(&device.name) => {
                let text = config_cmd::toml_unsupported("Tailscale 线路或 [tailscale]");
                return Err(Fail(text.trim_start_matches("hb: ").to_string()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// 调用现有安装流程执行一步。
fn run_init_step(step: &str, device: &Device, local: &str) -> Result<bool, Fail> {
    let machine = if device.name == local { "" } else { device.hc.as_str() };
    let log = |line: &str| crate::provision::log(line);
    match step {
        "path" | "daemon" => {
            let (script, timeout) = if step == "path" { ("\"$(hf_find hb)\" shell-path", 30) } else { ("\"$(hf_find hb)\" daemon ensure", 40) };
            let (code, out) = crate::provision::sh(machine, &format!("{}{script}", crate::provision::FIND), timeout)?;
            log(&if out.is_empty() { format!("{}完成", roles::init_label(step)) } else { out });
            Ok(code == 0)
        }
        "agent-cli" => {
            let script = roles::agent_cli_script(&roles::AGENT_CLIS);
            let (code, out) = crate::provision::sh(machine, &format!("{}{script}", crate::provision::FIND), 900)?;
            log(&if out.is_empty() { format!("{}完成", roles::init_label(step)) } else { out });
            Ok(code == 0)
        }
        "disk-care" | "android-on-demand" | "clash-verge-runtime" => {
            let fleet = config::load_fleet().map_err(|e| Fail(e.to_string()))?;
            let run = match step {
                "disk-care" => crate::role_handlers::disk_care,
                "android-on-demand" => crate::role_handlers::android_on_demand,
                _ => crate::role_handlers::clash_verge_runtime,
            };
            Ok(run(true, &fleet, &device.name, &log)?)
        }
        "herdr" => Ok(crate::provision::install_herdr(machine)?),
        "provision" => Ok(crate::node_install::provision(machine, &crate::node_install::Provision { herdr: false, promote: false, tags: &[] })?),
        "upgrade" => Ok(crate::node_install::install_hf(machine)?),
        "promote" => Ok(crate::fleet_ops::promote_remote(machine, true, &log)?),
        "tailscale" => Ok(crate::tailscale::install(machine, &device.name)?),
        _ if step.starts_with("ext:") => {
            crate::ext::run_handler(step, true, &device.name, "").or_else(|e| {
                log(&e);
                Ok(false)
            })
        }
        _ => Err(Fail(format!("{step} 不能由本程序执行"))),
    }
}

/// 列出声明和实际的差异；带 --apply 时只补齐缺失项，多余资源留给 role clean。
fn sync_run(fleet: &Fleet, devices: &Devices, targets: &[String], findings: &[Finding], m: &crate::args::Matches) -> Run {
    let _ = fleet;
    let (apply, confirm) = (m.flag("apply"), m.flag("confirm"));
    let (_, scans) = residue::load_state(fleet);
    let mut plans = Vec::new();
    for name in targets {
        let Some(device) = roles::find(devices, name) else { continue };
        let mine: Vec<Finding> = findings.iter().filter(|f| f.device == *name).cloned().collect();
        let (steps, manual) = roles::init_steps(&mine);
        let allowed: Vec<&str> = steps.iter().copied().filter(|s| roles::init_level(s) == "auto" || confirm).collect();
        if apply {
            init_preflight(&allowed, device)?;
        }
        // 残留扫描结果按设备名建表，同名时后者覆盖前者。
        let leftovers: Vec<residue::Item> = scans
            .iter()
            .rev()
            .find(|row| row.device == *name)
            .map(|row| row.items.iter().filter(|i| i.category == "residue").cloned().collect())
            .unwrap_or_default();
        plans.push((device, steps, allowed, manual, leftovers));
    }
    proceed();
    let local = config::load_node().name;
    let mut failed = false;
    for (device, steps, allowed, manual, leftovers) in plans {
        let name = &device.name;
        if steps.is_empty() && manual.is_empty() && leftovers.is_empty() {
            println!("{name}  已同步");
            continue;
        }
        println!("{name}");
        for step in &steps {
            let mark = if apply && allowed.contains(step) { "将执行" } else { roles::level_label(roles::init_level(step)).unwrap_or("") };
            println!("  [{mark}] {}", roles::init_label(step));
        }
        for item in &manual {
            println!("  [人工] {}/{}：{}", item.role, item.check, item.detail);
        }
        for item in &leftovers {
            println!("  [残留] {}  来自 {}，只报告，不会自动删除", item.resource, item.owner);
        }
        if apply {
            for step in &allowed {
                if !run_init_step(step, device, &local)? {
                    eprintln!("  已停止：{}失败", roles::init_label(step));
                    failed = true;
                    break;
                }
            }
        }
    }
    if !apply {
        println!("当前只是预览，没有修改设备");
    }
    Ok(Outcome::Code(if failed { 1 } else { 0 }))
}

/// `hb role init`：预览或执行设备初始化，执行后复查。
fn init_run(fleet: &Fleet, devices: &Devices, device: &Device, findings: &[Finding], m: &crate::args::Matches) -> Run {
    let (apply, confirm) = (m.flag("apply"), m.flag("confirm"));
    let name = &device.name;
    if findings.iter().any(|f| f.check == "reachable") {
        proceed();
        eprintln!("{name} 无法连接，请先确认它已加入 hc");
        return Ok(Outcome::Code(1));
    }
    let (steps, manual) = roles::init_steps(findings);
    let allowed: Vec<&str> = steps.iter().copied().filter(|s| roles::init_level(s) == "auto" || confirm).collect();
    if apply {
        init_preflight(&allowed, device)?;
    }
    proceed();
    for step in &steps {
        let mark = if apply && allowed.contains(step) { "将执行" } else { roles::level_label(roles::init_level(step)).unwrap_or("") };
        println!("[{mark}] {}", roles::init_label(step));
    }
    for item in &manual {
        let tail = if item.step.is_empty() { String::new() } else { format!(" → {}", item.step) };
        println!("[人工] {}/{}：{}{tail}", item.role, item.check, item.detail);
    }
    if steps.is_empty() && manual.is_empty() {
        println!("{name} 已符合角色定义");
    }
    if !apply {
        return Ok(Outcome::Code(if steps.is_empty() && manual.is_empty() { 0 } else { 1 }));
    }
    let local = config::load_node().name;
    for step in &allowed {
        if !run_init_step(step, device, &local)? {
            eprintln!("已停止：{}失败", roles::init_label(step));
            return Ok(Outcome::Code(1));
        }
    }
    let remaining = roles::evaluate(fleet, devices, Some(&[name.clone()]), true)?.into_iter().filter(|f| f.state != "ok").count();
    println!("{}", if remaining > 0 { format!("复查：还有 {remaining} 项未通过") } else { "复查通过".to_string() });
    Ok(Outcome::Code(if remaining > 0 { 1 } else { 0 }))
}

fn operate_preview(action: &str, fleet: &Fleet, devices: &Devices, device: &Device, m: &crate::args::Matches) -> Run {
    let name = &device.name;
    let findings = roles::evaluate(fleet, devices, None, true)?;
    if action == "retire" {
        let wanted = m.value("role").unwrap_or("");
        if !device.roles.iter().any(|r| r == wanted) {
            eprintln!("{name} 没有声明 {wanted}");
            return Ok(Outcome::Code(2));
        }
    } else {
        let rows: Vec<Map<String, Value>> = roles::audit(&findings).into_iter().filter(|r| r.get("device").and_then(Value::as_str) == Some(name.as_str())).collect();
        let text = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        for row in &rows {
            println!("[{}风险 · {}] {} → {}", text(row, "risk"), text(row, "handling"), text(row, "finding"), text(row, "action"));
        }
        if !rows.iter().any(|r| text(r, "handling") == "确认后回收") {
            println!("{}", if rows.is_empty() { "没有可由 hb 直接收回的权限" } else { "以上项需要人工处理" });
            return Ok(Outcome::Code(if rows.is_empty() { 0 } else { 1 }));
        }
    }
    let blockers = roles::control_blockers(devices, &findings, device);
    for text in &blockers {
        println!("[阻止] {text}");
    }
    if !blockers.is_empty() {
        return Ok(Outcome::Code(1));
    }
    println!("将取消 {name} 的控制端身份，并更新控制端互信");
    if !m.flag("apply") {
        println!("当前只是预览，加 --apply 执行");
        return Ok(Outcome::Code(0));
    }
    let local = config::load_node().name;
    let machine = if *name == local { String::new() } else { device.hc.clone() };
    let ok = crate::fleet_ops::promote_remote(&machine, false, &|line: &str| println!("{line}"))?;
    if ok && action == "retire" {
        println!("请再运行 hb role rm {name} {} 更新声明", m.value("role").unwrap_or(""));
    }
    Ok(Outcome::Code(if ok { 0 } else { 1 }))
}
