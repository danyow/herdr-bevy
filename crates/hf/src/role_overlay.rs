//! 角色目录的叠加文件：舰队配置仓库的 `roles.d/*.toml`，只能新增组件、角色、方案和无归属的命令。
//!
//! - 按文件名排序，只读普通文件，不跟随符号链接；与内置的或其他叠加文件重名时报错。
//! - 有错误时，`hb role …`、写舰队配置、残留盘点、SSH 授权推导和巡检调用 [`strict`] 中止；
//!   其余读取配置的地方忽略出错的文件并警告，不停止工作。
//! - 合并后的规则经 `roles::role`、`roles::all_roles`、`roles::all_profiles` 使用。

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use toml_edit::{Document, Item, TableLike};

use crate::role_catalog::{self, Component, RoleSpec};
use crate::roles::{self, Role};
use crate::{config, ext, fleetgit};

pub type Profile = (&'static str, &'static [&'static str]);

/// 一个叠加角色的规则，以及它要求登记的服务。
pub struct Extra {
    pub role: Role,
    /// 每一项都要登记。
    pub services: Vec<String>,
    /// 登记其中任意一项即可。
    pub services_any: Vec<String>,
    /// `services_any` 的统称；非空时，登记了服务却没有声明角色的设备报“与角色不符”。
    pub services_label: String,
    /// `services_any` 或 `services` 中属于桌面的服务：桌面使用方可以转发它们的端口。
    pub desktop_services: Vec<String>,
    /// 看板里的短名，空则显示完整角色名。
    pub short: String,
}

/// 合并时用到的全部叠加内容，只含没有错误的文件。
#[derive(Default)]
pub struct Overlay {
    pub roles: Vec<Extra>,
    pub specs: Vec<RoleSpec>,
    pub components: Vec<Component>,
    pub profiles: Vec<Profile>,
    pub shared: Vec<String>,
    /// 全部错误，`roles.d/a.toml 第 3 行：…`。
    pub errors: Vec<String>,
}

const LEVELS: [&str; 5] = ["auto", "confirm", "manual", "audit", "safe"];
const KINDS: [&str; 2] = ["hf", "ssh"];

/// 解析出的一个文件；位置留到交叉核对时报错用。
struct File {
    name: String,
    text: String,
    components: Vec<(Component, Range<usize>)>,
    roles: Vec<Parsed>,
    profiles: Vec<(String, Vec<String>, Range<usize>)>,
    shared: Vec<String>,
    shared_at: Range<usize>,
}

struct Parsed {
    spec: RoleSpec,
    group: String,
    summary: String,
    features: String,
    requires: Vec<String>,
    conflicts: Vec<String>,
    forms: Vec<String>,
    kinds: Vec<String>,
    level: String,
    step: String,
    services: Vec<String>,
    services_any: Vec<String>,
    services_label: String,
    desktop_services: Vec<String>,
    short: String,
    at: Range<usize>,
}

fn place(file: &str, text: &str, at: usize) -> String {
    let line = text.as_bytes().iter().take(at).filter(|b| **b == b'\n').count() + 1;
    format!("roles.d/{file} 第 {line} 行")
}

/// 读一张表的字段，收集错误。
struct Fields<'a> {
    table: &'a dyn TableLike,
    what: String,
    at: Range<usize>,
    errors: &'a mut Vec<(usize, String)>,
}

impl Fields<'_> {
    fn span(&self, key: &str) -> usize {
        self.table.get_key_value(key).and_then(|(k, i)| k.span().or(i.span())).unwrap_or(self.at.clone()).start
    }
    fn wrong(&mut self, key: &str, expect: &str) {
        self.errors.push((self.span(key), format!("{} 的 {key} 应为{expect}", self.what)));
    }
    fn known(&mut self, keys: &[&str]) {
        let unknown: Vec<String> = self.table.iter().map(|(k, _)| k.to_string()).filter(|k| !keys.contains(&k.as_str())).collect();
        for key in unknown {
            self.errors.push((self.span(&key), format!("{} 有未知字段 {key}", self.what)));
        }
    }
    fn text(&mut self, key: &str, default: &str) -> String {
        match self.table.get(key) {
            None => default.to_string(),
            Some(item) => item.as_str().map(str::to_string).unwrap_or_else(|| {
                self.wrong(key, "字符串");
                String::new()
            }),
        }
    }
    fn flag(&mut self, key: &str) -> bool {
        self.table.get(key).is_some_and(|item| {
            item.as_bool().unwrap_or_else(|| {
                self.wrong(key, "布尔值");
                false
            })
        })
    }
    fn list(&mut self, key: &str, default: &[&str]) -> Vec<String> {
        match self.table.get(key) {
            None => default.iter().map(|s| s.to_string()).collect(),
            Some(item) => item.as_array().and_then(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_else(|| {
                self.wrong(key, "字符串数组");
                Vec::new()
            }),
        }
    }
    fn choice(&mut self, key: &str, values: &[String], allowed: &[&str]) {
        if let Some(bad) = values.iter().find(|v| !allowed.contains(&v.as_str())) {
            self.errors.push((self.span(key), format!("{} 的 {key} 不能是 {bad}，应为 {}", self.what, allowed.join(" / "))));
        }
    }
}

fn parse(name: &str, text: String) -> Result<File, Vec<String>> {
    let doc = match Document::parse(text.clone()) {
        Ok(doc) => doc,
        Err(e) => return Err(vec![format!("{}：TOML 语法错误：{}", place(name, &text, e.span().map_or(0, |s| s.start)), e.message().replace('\n', " "))]),
    };
    let mut errors: Vec<(usize, String)> = Vec::new();
    let mut out = File { name: name.into(), text: String::new(), components: Vec::new(), roles: Vec::new(), profiles: Vec::new(), shared: Vec::new(), shared_at: 0..0 };
    let span = |table: &dyn TableLike, key: &str| table.get_key_value(key).and_then(|(k, i)| k.span().or(i.span())).unwrap_or(0..0);
    for (key, item) in doc.as_table().iter() {
        let at = span(doc.as_table(), key);
        // 数组表 `[[roles]]` 不是表；内联表和普通表都接受。
        let Some(table) = item.as_table_like() else {
            errors.push((at.start, if ["components", "roles", "profiles", "shared"].contains(&key) { format!("{key} 应为表") } else { format!("未知字段 {key}，只允许 components、roles、profiles、shared") }));
            continue;
        };
        // `[roles.x]` 里的 roles 没有自己的位置，用第一个子表的。
        match key {
            "shared" => {
                let mut f = Fields { table, what: "shared".into(), at: at.clone(), errors: &mut errors };
                f.known(&["commands"]);
                out.shared = f.list("commands", &[]);
                out.shared_at = at;
            }
            "components" | "roles" | "profiles" => {
                for (entry, item) in table.iter() {
                    let at = span(table, entry);
                    if !hf_ext_sdk::valid_item_name(entry) {
                        errors.push((at.start, format!("名字 {entry:?} 无效，只能用小写字母、数字、- 和 _")));
                        continue;
                    }
                    if key == "profiles" {
                        match item.as_array().and_then(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()) {
                            Some(roles) if !roles.is_empty() => out.profiles.push((entry.to_string(), roles, at)),
                            _ => errors.push((at.start, format!("方案 {entry} 应为非空的角色数组"))),
                        }
                        continue;
                    }
                    let label = if key == "roles" { "角色" } else { "组件" };
                    let Some(table) = item.as_table_like() else {
                        errors.push((at.start, format!("{label} {entry} 应为表")));
                        continue;
                    };
                    let f = Fields { table, what: format!("{label} {entry}"), at: at.clone(), errors: &mut errors };
                    if key == "roles" { out.roles.push(parse_role(entry, f, at)) } else { out.components.push((parse_component(entry, f), at)) }
                }
            }
            _ => errors.push((sub_start(item).unwrap_or(at.start), format!("未知字段 {key}，只允许 components、roles、profiles、shared"))),
        }
    }
    if errors.is_empty() {
        out.text = text;
        return Ok(out);
    }
    errors.sort();
    Err(errors.into_iter().map(|(at, why)| format!("{}：{why}", place(name, &text, at))).collect())
}

fn sub_start(item: &Item) -> Option<usize> {
    item.span().map(|s| s.start)
}

fn parse_component(name: &str, mut f: Fields) -> Component {
    f.known(&["label", "handler", "resources", "data", "keep_on_remove"]);
    let c = Component {
        name: name.into(),
        label: f.text("label", name),
        handler: f.text("handler", "manual"),
        resources: f.list("resources", &[]),
        data: f.list("data", &[]),
        keep_on_remove: f.flag("keep_on_remove"),
    };
    for (key, list) in [("resources", &c.resources), ("data", &c.data)] {
        for resource in list {
            if !role_catalog::valid_resource(resource) {
                f.errors.push((f.span(key), format!("组件 {name} 的资源 {resource} 格式无效")));
            }
        }
    }
    c
}

fn parse_role(name: &str, mut f: Fields, at: Range<usize>) -> Parsed {
    f.known(&[
        "commands", "board", "components", "install", "remove", "on_remove", "ssh", "group", "summary", "features", "requires", "conflicts", "forms", "kinds",
        "level", "step", "services", "services_any", "services_label", "desktop_services", "short",
    ]);
    let out = Parsed {
        spec: RoleSpec {
            name: name.into(),
            commands: f.list("commands", &[]),
            board: f.list("board", &[]),
            components: f.list("components", &[]),
            install: f.text("install", "missing"),
            remove: f.text("remove", "missing"),
            on_remove: f.text("on_remove", ""),
            ssh: f.list("ssh", &[]),
        },
        group: f.text("group", "其他"),
        summary: f.text("summary", ""),
        features: f.text("features", ""),
        requires: f.list("requires", &[]),
        conflicts: f.list("conflicts", &[]),
        forms: f.list("forms", &roles::FORMS),
        kinds: f.list("kinds", &["hf"]),
        level: f.text("level", "manual"),
        step: f.text("step", ""),
        services: f.list("services", &[]),
        services_any: f.list("services_any", &[]),
        services_label: f.text("services_label", ""),
        desktop_services: f.list("desktop_services", &[]),
        short: f.text("short", ""),
        at,
    };
    if out.summary.is_empty() && f.table.get("summary").is_none_or(|i| i.is_str()) {
        f.errors.push((out.at.start, format!("角色 {name} 缺少 summary")));
    }
    if !out.services_label.is_empty() && out.services_any.is_empty() {
        f.errors.push((f.span("services_label"), format!("角色 {name} 写了 services_label，但没有 services_any")));
    }
    f.choice("forms", &out.forms, &roles::FORMS);
    f.choice("kinds", &out.kinds, &KINDS);
    f.choice("level", std::slice::from_ref(&out.level), &LEVELS);
    let statuses: Vec<&str> = role_catalog::STATUS_LABELS.iter().map(|(k, _)| *k).collect();
    f.choice("install", std::slice::from_ref(&out.spec.install), &statuses);
    f.choice("remove", std::slice::from_ref(&out.spec.remove), &statuses);
    out
}

/// 内置（或舰队自己的 role-catalog.toml）已有的名字。
struct Known {
    components: Vec<String>,
    catalog_roles: Vec<String>,
}

/// 交叉核对：重名、引用的组件与角色是否存在、处理器是否登记。返回（文件序号, 说明）。
fn cross_check(files: &[File], known: &Known, exts: &[String]) -> Vec<(usize, String)> {
    let mut errors = Vec::new();
    let mut seen: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    let has_component = |n: &String| known.components.contains(n) || files.iter().any(|f| f.components.iter().any(|(c, _)| c.name == *n));
    let has_role = |n: &str| roles::builtin(n).is_some() || files.iter().any(|f| f.roles.iter().any(|r| r.spec.name == n));
    for (i, file) in files.iter().enumerate() {
        let mut fail = |at: &Range<usize>, why: String| errors.push((i, format!("{}：{why}", place(&file.name, &file.text, at.start))));
        let mut fresh = |kind: &'static str, name: &'static str| seen.insert((kind, name), Box::leak(file.name.clone().into_boxed_str()));
        for (c, at) in &file.components {
            if known.components.contains(&c.name) {
                fail(at, format!("组件 {} 是内置组件，不能覆盖", c.name));
            } else if let Some(other) = fresh("组件", c.name.clone().leak()) {
                fail(at, format!("组件 {} 已在 {other} 中定义", c.name));
            }
            if let Some(rest) = c.handler.strip_prefix("ext:") {
                match ext::split_handler(&c.handler) {
                    None => fail(at, format!("组件 {} 的处理器 ext:{rest} 应写作 ext:<扩展>/<处理器>", c.name)),
                    Some((ext, _)) if !exts.iter().any(|e| e == ext) => fail(at, format!("组件 {} 的处理器用到扩展 {ext}，但它没有登记", c.name)),
                    Some(_) => {}
                }
            } else if !role_catalog::is_handler(&c.handler) {
                fail(at, format!("组件 {} 的处理器 {} 未注册", c.name, c.handler));
            }
        }
        for r in &file.roles {
            let name = &r.spec.name;
            if roles::builtin(name).is_some() || known.catalog_roles.contains(name) {
                fail(&r.at, format!("角色 {name} 是内置角色，不能覆盖"));
            } else if let Some(other) = fresh("角色", name.clone().leak()) {
                fail(&r.at, format!("角色 {name} 已在 {other} 中定义"));
            }
            for c in r.spec.components.iter().filter(|c| !has_component(c)) {
                fail(&r.at, format!("角色 {name} 用到的组件 {c} 不存在"));
            }
            for (key, list) in [("requires", &r.requires), ("conflicts", &r.conflicts)] {
                for other in list.iter().filter(|o| !has_role(o)) {
                    fail(&r.at, format!("角色 {name} 的 {key} 里 {other} 不是角色"));
                }
            }
            for target in r.spec.ssh.iter().filter(|t| *t != "*" && *t != "@workspace-source" && !has_role(t)) {
                fail(&r.at, format!("角色 {name} 的 ssh 里 {target} 不是角色、* 或 @workspace-source"));
            }
        }
        for (name, list, at) in &file.profiles {
            if roles::PROFILES.iter().any(|(n, _)| n == name) {
                fail(at, format!("方案 {name} 是内置方案，不能覆盖"));
            } else if let Some(other) = fresh("方案", name.clone().leak()) {
                fail(at, format!("方案 {name} 已在 {other} 中定义"));
            }
            for role in list.iter().filter(|r| !has_role(r)) {
                fail(at, format!("方案 {name} 里 {role} 不是角色"));
            }
        }
        for command in &file.shared {
            if command.is_empty() {
                fail(&file.shared_at, "shared.commands 里有空命令".into());
            }
        }
    }
    errors
}

fn leak_all(list: Vec<String>) -> &'static [&'static str] {
    Vec::leak(list.into_iter().map(|s| &*String::leak(s)).collect())
}

/// 合并没有错误的文件。一个文件出错会让引用它的文件也出错，所以反复核对到不再有新错误。
fn build(texts: Vec<(String, String)>, known: &Known, exts: &[String]) -> Overlay {
    let mut out = Overlay::default();
    let mut files = Vec::new();
    for (name, text) in texts {
        match parse(&name, text) {
            Ok(file) => files.push(file),
            Err(errors) => out.errors.extend(errors),
        }
    }
    loop {
        let errors = cross_check(&files, known, exts);
        if errors.is_empty() {
            break;
        }
        let bad: Vec<usize> = errors.iter().map(|(i, _)| *i).collect();
        out.errors.extend(errors.into_iter().map(|(_, e)| e));
        let mut i = 0;
        files.retain(|_| {
            i += 1;
            !bad.contains(&(i - 1))
        });
    }
    for file in files {
        out.components.extend(file.components.into_iter().map(|(c, _)| c));
        out.shared.extend(file.shared);
        for (name, list, _) in file.profiles {
            out.profiles.push((name.leak(), leak_all(list)));
        }
        for r in file.roles {
            out.roles.push(Extra {
                role: Role {
                    name: r.spec.name.clone().leak(),
                    group: r.group.leak(),
                    summary: r.summary.leak(),
                    features: r.features.leak(),
                    requires: leak_all(r.requires),
                    conflicts: leak_all(r.conflicts),
                    forms: leak_all(r.forms),
                    kinds: leak_all(r.kinds),
                    level: r.level.leak(),
                    step: r.step.leak(),
                },
                services: r.services,
                services_any: r.services_any,
                services_label: r.services_label,
                desktop_services: r.desktop_services,
                short: r.short,
            });
            out.specs.push(r.spec);
        }
    }
    out
}

/// 读取 roles.d 的文件；目录不存在时为空。读不了的文件记为错误。
fn read_files() -> (Vec<(String, String)>, Vec<String>) {
    let dir = fleetgit::fleet_dir().join("roles.d");
    let (mut files, mut errors) = (Vec::new(), Vec::new());
    match std::fs::symlink_metadata(&dir) {
        Err(_) => return (files, errors),
        Ok(m) if !m.is_dir() => return (files, vec!["roles.d 不是目录（不跟随符号链接）".into()]),
        Ok(_) => {}
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => return (files, vec![format!("roles.d 无法读取：{e}")]),
    };
    let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".toml") && !n.starts_with('.')).collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            errors.push(format!("roles.d/{name} 不是普通文件（不跟随符号链接）"));
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => files.push((name, text)),
            Err(e) => errors.push(format!("roles.d/{name} 无法读取：{e}")),
        }
    }
    (files, errors)
}

struct Cache {
    at: Instant,
    /// 文件内容、读取错误、登记的扩展名与舰队自己的目录：任何一项变化都要重新合并。
    key: (Vec<(String, String)>, Vec<String>, Vec<String>, Option<String>),
    overlay: &'static Overlay,
    warned: bool,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// 两次检查文件之间的间隔；角色规则在一次命令里会查上千次。
const RECHECK: Duration = Duration::from_millis(500);

fn empty() -> &'static Overlay {
    static EMPTY: std::sync::OnceLock<Overlay> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Overlay::default)
}

fn registered_exts() -> Vec<String> {
    let raw = std::fs::read_to_string(crate::paths::fleet_file()).ok().and_then(|t| config::parse_text(&t).ok()).unwrap_or_default();
    ext_names(&raw)
}

fn ext_names(raw: &Map<String, Value>) -> Vec<String> {
    hf_ext_sdk::registry::Registry::parse(raw.get("ext")).entries.into_keys().collect()
}

fn known(own: Option<&str>) -> Known {
    let catalog = own.and_then(|t| config::parse_text(t).ok()).or_else(|| config::parse_text(role_catalog::BUILTIN).ok()).and_then(|raw| role_catalog::parse(&raw, "").ok());
    match catalog {
        Some(c) => Known { components: c.components.into_iter().map(|c| c.name).collect(), catalog_roles: c.roles.into_iter().map(|r| r.name).collect() },
        None => Known { components: Vec::new(), catalog_roles: Vec::new() },
    }
}

/// 当前的叠加内容（出错的文件已忽略）。内容变化时重新合并，长驻进程不必重启。
pub fn current() -> &'static Overlay {
    // 没有 roles.d 时只有一次 stat。
    if std::fs::symlink_metadata(fleetgit::fleet_dir().join("roles.d")).is_err() {
        return empty();
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = cache.as_ref().filter(|c| c.at.elapsed() < RECHECK) {
        return c.overlay;
    }
    let (files, read_errors) = read_files();
    let own = std::fs::read_to_string(fleetgit::fleet_dir().join("role-catalog.toml")).ok();
    let key = (files, read_errors, registered_exts(), own);
    if let Some(c) = cache.as_mut().filter(|c| c.key == key) {
        c.at = Instant::now();
        return c.overlay;
    }
    let mut overlay = build(key.0.clone(), &known(key.3.as_deref()), &key.2);
    overlay.errors.splice(0..0, key.1.iter().cloned());
    // 规则以 'static 引用散布在各处，合并结果只在内容变化时泄漏一份。
    let overlay: &'static Overlay = Box::leak(Box::new(overlay));
    *cache = Some(Cache { at: Instant::now(), key, overlay, warned: false });
    overlay
}

/// 有错误就中止的场合用。
pub fn strict() -> Result<(), String> {
    let errors = &current().errors;
    if errors.is_empty() { Ok(()) } else { Err(errors.join("；")) }
}

/// 写入舰队配置之前核对：叠加文件要与即将写入的扩展登记相容。
pub fn strict_with(raw: &Map<String, Value>) -> Result<(), String> {
    let (files, mut errors) = read_files();
    if files.is_empty() && errors.is_empty() {
        return Ok(());
    }
    let own = std::fs::read_to_string(fleetgit::fleet_dir().join("role-catalog.toml")).ok();
    errors.extend(build(files, &known(own.as_deref()), &ext_names(raw)).errors);
    if errors.is_empty() { Ok(()) } else { Err(errors.join("；")) }
}

/// 宽松的场合：每份内容在一个进程里只警告一次。返回要打印的文字。
pub fn warnings() -> Vec<String> {
    let overlay = current();
    if overlay.errors.is_empty() {
        return Vec::new();
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match cache.as_mut() {
        Some(c) if !c.warned => {
            c.warned = true;
            overlay.errors.clone()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(files: &[(&str, &str)]) -> Overlay {
        build(files.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect(), &known(None), &["hello".into()])
    }

    const GOOD: &str = r#"[components.greeter-unit]
label = "问候服务"
handler = "ext:hello/greeter"
resources = ["unit:greeter.service"]

[roles.greeter]
components = ["greeter-unit"]
summary = "运行问候服务"
requires = ["member"]
conflicts = ["backup"]

[profiles]
greeting = ["greeter"]

[shared]
commands = ["hello"]
"#;

    #[test]
    fn good_file_with_defaults() {
        let o = overlay(&[("a.toml", GOOD)]);
        assert_eq!(o.errors, Vec::<String>::new());
        let r = &o.roles[0].role;
        assert_eq!((r.group, r.level, r.kinds, r.forms), ("其他", "manual", ["hf"].as_slice(), roles::FORMS.as_slice()));
        assert_eq!(o.profiles, [("greeting", ["greeter"].as_slice())]);
        assert_eq!(o.shared, ["hello"]);
    }

    #[test]
    fn errors_name_file_and_line() {
        let one = |text: &str| overlay(&[("a.toml", text)]).errors.join("\n");
        assert_eq!(one("# 说明\n\n[roles.member]\nsummary = \"x\"\n"), "roles.d/a.toml 第 3 行：角色 member 是内置角色，不能覆盖");
        assert_eq!(one("[roles.x]\nsummary = \"x\"\noops = 1\n"), "roles.d/a.toml 第 3 行：角色 x 有未知字段 oops");
        assert_eq!(one("[roles.x]\nlevel = \"auto\"\n"), "roles.d/a.toml 第 1 行：角色 x 缺少 summary");
        assert_eq!(one("[roles.x]\nsummary = \"x\"\nforms = [\"moon\"]\n"), "roles.d/a.toml 第 3 行：角色 x 的 forms 不能是 moon，应为 pc / vps / container");
        assert_eq!(one("\n[other]\na = 1\n"), "roles.d/a.toml 第 2 行：未知字段 other，只允许 components、roles、profiles、shared");
        assert_eq!(one("[roles.x]\nsummary = \"x\"\ncomponents = [\"none\"]\n"), "roles.d/a.toml 第 1 行：角色 x 用到的组件 none 不存在");
        assert!(one("[roles.x\n").starts_with("roles.d/a.toml 第 1 行：TOML 语法错误"));
        assert!(one("[components.x]\nhandler = \"ext:other/y\"\n").contains("用到扩展 other，但它没有登记"));
        assert!(one("[components.x]\nhandler = \"rm\"\n").contains("处理器 rm 未注册"));
        assert!(one("[profiles]\ndesktop-sub-hc = [\"member\"]\n").contains("方案 desktop-sub-hc 是内置方案"));
    }

    #[test]
    fn service_fields() {
        let o = overlay(&[("a.toml", "[roles.x]\nsummary = \"x\"\nservices_any = [\"a\", \"b\"]\nservices_label = \"某桌面\"\ndesktop_services = [\"a\"]\nshort = \"短\"\n")]);
        assert_eq!(o.errors, Vec::<String>::new());
        let r = &o.roles[0];
        assert_eq!((r.services_any.len(), r.services_label.as_str(), r.desktop_services.as_slice(), r.short.as_str()), (2, "某桌面", ["a".to_string()].as_slice(), "短"));
        let bad = overlay(&[("a.toml", "[roles.x]\nsummary = \"x\"\nservices_label = \"某桌面\"\n")]);
        assert_eq!(bad.errors, ["roles.d/a.toml 第 3 行：角色 x 写了 services_label，但没有 services_any"]);
    }

    #[test]
    fn bad_file_is_dropped_with_its_dependents() {
        let o = overlay(&[("a.toml", GOOD), ("b.toml", "[roles.member]\nsummary = \"x\"\n[roles.base]\nsummary = \"x\"\n"), ("c.toml", "[roles.top]\nsummary = \"x\"\nrequires = [\"base\"]\n"), ("d.toml", "[roles.greeter]\nsummary = \"x\"\n")]);
        assert_eq!(o.roles.iter().map(|r| r.role.name).collect::<Vec<_>>(), ["greeter"]);
        assert_eq!(o.errors, [
            "roles.d/b.toml 第 1 行：角色 member 是内置角色，不能覆盖",
            "roles.d/d.toml 第 1 行：角色 greeter 已在 a.toml 中定义",
            "roles.d/c.toml 第 1 行：角色 top 的 requires 里 base 不是角色",
        ]);
    }
}
