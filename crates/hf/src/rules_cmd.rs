//! `hb rules status|sync`：agent-rules 角色，按工作区建出项目入口目录并放入定制的 AGENTS.md。
//!
//! 入口目录按 <来源别名>/<来源目录名>/<项目> 分层；只覆盖带生成标记的文件，手写的 AGENTS.md 只报告。
//! 模板用 pyformat 渲染（`{名字}` 写法，含格式说明、转换、属性与下标）；
//! 不支持的写法（见 pyformat::FmtError::Unsupported）在写入之前报错。

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::{agents, fleetgit, hc, pyjson, pyos, role_catalog, roles};

const ROLE: &str = "agent-rules";
const MARK: &str = "<!-- 由 hb rules 生成";
const TEMPLATE_DIR: &str = "agent-rules";
const DEFAULT_EXCLUDE: [&str; 3] = [".*", "*-verify-*", "*-superseded-*"];
const ORPHAN_DETAIL: &str = "源端或布局已没有这个入口，只列出不删除；hb rules sync --prune 删除";

const DEFAULT_ENTRY: &str = "# {project} 工作入口

## 代码位置

- 本目录（{device_alias} 的 `{entry}`）只是工作入口，不放源码，不克隆仓库，也不在这里提交。
- {project} 的开发仓库在 `{via}:{repo}`。阅读、修改、提交和测试都通过 `hc` 在那台机器上进行，例如 `hc exec --on {via} --cwd {repo} -- …`。
- 推送、合并和发布由用户执行，或先经用户确认。

## 工具手册

- 需要 hb、hc、herdr 的用法时，先看已安装的 skill；没有 skill 的 agent 运行 `hb --skill`、`hc --skill`、`herdr --skill` 读取手册。
- 需要开一个用户看得见的 agent 或 shell 会话时，用 `hb spawn`，不要用 `hc run --bg`。
";

const TEMP_CONTROLLER_WARNING: &str = "## 警告：{alias} 是临时控制端（待办）

- {alias} 当前带 `temp-controller` 角色，进入了控制端互信，能免密登录全舰队。经它工作时，工作区容器的隔离不生效。{detail}
- 只在项目目录内工作。除非用户明确要求，不要经它登录其他机器，不要改舰队配置、角色或 SSH 授权，也不要依赖它的控制端身份写新流程。
- 用户执行 `hb role retire {name} temp-controller` 撤掉角色、再运行 `hb rules sync` 后，本段会消失。";

#[derive(Clone, Debug)]
struct Item {
    project: String,
    path: String,
    /// ok / write / stale / move / manual / orphan / unreadable
    state: String,
    detail: String,
    links: Vec<String>,
    /// move：要迁移过来的旧入口目录。
    source: String,
}

impl Item {
    fn new(project: &str, path: &str, state: &str, detail: &str) -> Item {
        Item { project: project.into(), path: path.into(), state: state.into(), detail: detail.into(), links: vec![], source: String::new() }
    }
    fn to_json(&self) -> Value {
        json!({"project": self.project, "path": self.path, "state": self.state, "detail": self.detail, "links": self.links, "source": self.source})
    }
}

struct Report {
    device: String,
    root: String,
    source: String,
    items: Vec<Item>,
    error: String,
}

impl Report {
    fn ok(&self) -> bool {
        self.error.is_empty() && self.items.iter().all(|i| matches!(i.state.as_str(), "ok" | "manual" | "orphan"))
    }
}

// ---- 文件与路径（pathlib 语义）----

/// 读取文本并统一换行（\r\n 与 \r 读作 \n）。
fn read_text(path: &Path) -> std::io::Result<String> {
    let text = fs::read_to_string(path)?;
    Ok(if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n") } else { text })
}

/// 拼接路径并规整。
fn join(base: &str, rest: &str) -> String {
    if rest.starts_with('/') {
        return pyos::pure_path(rest);
    }
    let base = pyos::pure_path(base);
    if base == "." { pyos::pure_path(rest) } else { pyos::pure_path(&format!("{base}/{rest}")) }
}

/// 上级目录。
fn parent(path: &str) -> String {
    let p = pyos::pure_path(path);
    match p.rfind('/') {
        None => ".".into(),
        Some(0) => "/".into(),
        Some(i) if p.starts_with("//") && i == 1 => "//".into(),
        Some(i) => p[..i].to_string(),
    }
}

/// root in Path(p).parents
fn under(path: &str, root: &str) -> bool {
    let root = pyos::pure_path(root);
    let mut cur = pyos::pure_path(path);
    loop {
        let up = parent(&cur);
        if up == cur {
            return false;
        }
        if up == root {
            return true;
        }
        cur = up;
    }
}

fn managed(path: &Path) -> bool {
    read_text(path).is_ok_and(|t| t.starts_with(MARK))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

// ---- 模板（`{名称}` 占位）----

/// 渲染失败：UNSUPPORTED 开头为不支持的写法（其后是说明）；PY_ERROR 开头为模板本身有误（其后是错误类型与说明）。
const UNSUPPORTED: &str = "\u{0}unsupported:";
const PY_ERROR: &str = "\u{0}py:";

/// text.format_map(_Vars(values))：未知的名字原样保留为 `{名字}`。
fn format_map(text: &str, values: &[(&str, String)]) -> Result<String, String> {
    let lookup = |key: &str| values.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
    crate::pyformat::format_map(text, &lookup).map_err(|e| match e {
        crate::pyformat::FmtError::Unsupported(reason) => format!("{UNSUPPORTED}{reason}"),
        crate::pyformat::FmtError::Py(kind, msg) => format!("{PY_ERROR}{kind}: {msg}"),
    })
}

/// 去掉末尾空白（包括 \x1c–\x1f）。
fn py_rstrip(text: &str) -> &str {
    text.trim_end_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

struct Templates {
    entry: String,
    common: String,
    projects: Vec<(String, String)>,
}

/// 读取舰队配置 agent-rules/ 下的模板；读不出时为 Err。
fn templates(base: &Path) -> Result<Templates, String> {
    let folder = base.join(TEMPLATE_DIR);
    let read = |name: &str| read_text(&folder.join(name)).unwrap_or_default();
    let mut projects = Vec::new();
    if folder.is_dir() {
        let mut names: Vec<String> = fs::read_dir(&folder).map_err(|e| e.to_string())?.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for name in names.into_iter().filter(|n| n.ends_with(".md") && n.len() > 3 && !n.starts_with('_')) {
            let text = read_text(&folder.join(&name)).map_err(|e| e.to_string())?;
            projects.push((name[..name.len() - 3].to_string(), text));
        }
    }
    let entry = read("_entry.md");
    Ok(Templates { entry: if entry.is_empty() { DEFAULT_ENTRY.into() } else { entry }, common: read("_common.md"), projects })
}

fn render(project: &str, t: &Templates, special: &str, variables: &[(&str, String)], warning: &str) -> Result<String, String> {
    let mut values: Vec<(&str, String)> = variables.to_vec();
    values.push(("project", project.to_string()));
    let mut body = vec![py_rstrip(&format_map(&t.entry, &values)?).to_string()];
    if !warning.is_empty() {
        body.push(py_rstrip(warning).to_string());
    }
    for extra in [t.common.as_str(), special] {
        if !py_rstrip(extra).trim_start_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)).is_empty() {
            body.push(py_rstrip(&format_map(extra, &values)?).to_string());
        }
    }
    let head = format!("{MARK}；修改请编辑舰队配置的 {TEMPLATE_DIR}/，本文件会被覆盖。 -->");
    Ok(format!("{head}\n\n{}\n", body.join("\n\n")))
}

// ---- 计划 ----

fn params(fleet: &Fleet, device: &str) -> serde_json::Map<String, Value> {
    fleet.raw.get("role_params").and_then(|r| r.get(device)).and_then(|e| e.get(ROLE)).and_then(Value::as_object).cloned().unwrap_or_default()
}

fn text(value: Option<&Value>) -> String {
    value.filter(|v| config::truthy(v)).map(pyos::py_str).unwrap_or_default()
}

/// 读取路径模式列表；没有配置时用 default。
fn patterns(cfg: &serde_json::Map<String, Value>, key: &str, default: &[&str]) -> Vec<String> {
    match cfg.get(key).filter(|v| config::truthy(v)) {
        Some(Value::Array(items)) => items.iter().map(pyos::py_str).collect(),
        Some(Value::String(s)) => s.chars().map(String::from).collect(),
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        _ => default.iter().map(|s| s.to_string()).collect(),
    }
}

fn wanted(name: &str, include: &[String], exclude: &[String]) -> bool {
    include.iter().any(|p| role_catalog::fnmatch(p, name)) && !exclude.iter().any(|p| role_catalog::fnmatch(p, name))
}

/// 来源目录在入口下的分组名：取路径最后一段，根目录记为 root。
fn entry_group(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or("");
    if last.is_empty() { "root".into() } else { last.to_string() }
}

/// 经 hc 列出源端目录下的项目（默认只取带 .git 的顶层目录）。
fn list_projects(via: &str, path: &str, git_only: bool) -> Result<Vec<String>, String> {
    let test = if git_only { "[ -e \"$d/.git\" ] || continue; " } else { "" };
    let script = format!("cd {} || exit 3; for d in */; do d=${{d%/}}; {test}printf \"%s\\n\" \"$d\"; done", crate::work::shell_quote(path));
    let result = roles::hc_exec(via, &script, 60)?;
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        let detail: String = (if stderr.is_empty() { &stdout } else { &stderr }).trim().chars().take(200).collect();
        return Err(format!("无法经 hc 读取 {via}:{path}：{detail}"));
    }
    let mut names: Vec<String> = roles::splitlines(&stdout).into_iter().filter(|l| !l.is_empty() && !l.contains('/')).map(str::to_string).collect();
    names.sort();
    Ok(names)
}

/// 工作区来源或 via 节点是临时控制端时，入口 AGENTS.md 的警告段。
fn temp_controller_warning(fleet: &Fleet, names: &[&str]) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for name in names.iter().copied().filter(|n| !n.is_empty()) {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name);
        let host = fleet.host_by_name(name);
        let node = host.map_or(name, |h| h.name.as_str());
        // 只看 [nodes]，声明了 temp-controller 才提醒。
        let Some(declared) = fleet.node(node) else { continue };
        if !roles::declared_roles(&declared.raw).iter().any(|r| r == "temp-controller") {
            continue;
        }
        let cfg = fleet.raw.get("role_params").and_then(|r| r.get(node)).and_then(|e| e.get("temp-controller")).and_then(Value::as_object).cloned().unwrap_or_default();
        let note = |key: &str| text(cfg.get(key)).trim().to_string();
        let detail: String = [("reason", "原因"), ("retire_when", "撤掉条件")]
            .iter()
            .filter(|(k, _)| !note(k).is_empty())
            .map(|(k, label)| format!("{label}：{}。", note(k)))
            .collect();
        let alias = host.map_or(node.to_string(), |h| h.display_name().to_string());
        return TEMP_CONTROLLER_WARNING
            .replace("{alias}", &alias)
            .replace("{name}", node)
            .replace("{detail}", &if detail.is_empty() { String::new() } else { format!("\n- {detail}") });
    }
    String::new()
}

/// 入口根目录下的子目录：跳过隐藏目录和链接，按名字排序。
fn dirs(folder: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(folder) else { return vec![] };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .filter(|n| {
            let p = Path::new(folder).join(n);
            p.is_dir() && !is_symlink(&p)
        })
        .collect();
    names.sort();
    names
}

/// 入口根目录下所有带生成标记的 AGENTS.md：分层布局三级，旧的平铺布局一级。返回 (相对路径, AGENTS.md 路径)。
fn managed_entries(root: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut check = |rel: String| {
        let target = join(root, &format!("{rel}/AGENTS.md"));
        let p = Path::new(&target);
        if p.is_file() && !is_symlink(p) && managed(p) {
            found.push((rel, target));
        }
    };
    for first in dirs(root) {
        check(first.clone());
        for second in dirs(&join(root, &first)) {
            for third in dirs(&join(root, &format!("{first}/{second}"))) {
                check(format!("{first}/{second}/{third}"));
            }
        }
    }
    found
}

/// 残留入口与某个待创建入口只差来源别名（第一级目录）时，返回那个待创建入口的项目名。
fn renamed(rel: &str, pending: &[String]) -> Option<String> {
    let old: Vec<&str> = rel.split('/').collect();
    if old.len() != 3 {
        return None;
    }
    pending.iter().find(|name| {
        let new: Vec<&str> = name.split('/').collect();
        new.len() >= 1 && new[1..] == old[1..] && new[0] != old[0]
    }).cloned()
}

/// 设备上已装 agent 需要、但不叫 AGENTS.md 的规范文件名。
fn extra_files(fleet: &Fleet) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for agent in fleet.agents.iter().filter(|a| a.commands.iter().any(|c| hc::which(c).is_some())) {
        for f in &agent.rules_files {
            if f != "AGENTS.md" && !out.contains(f) {
                out.push(f.clone());
            }
        }
    }
    out
}

fn plan(fleet: &Fleet, device_name: &str) -> Result<(Report, Vec<(String, String)>), String> {
    let (devices, _) = roles::load_declared(fleet)?;
    let device = roles::find(&devices, device_name);
    let cfg = params(fleet, device_name);
    let root_tpl = match cfg.get("root").filter(|v| config::truthy(v)) {
        Some(v) => pyos::py_str(v),
        None => "~".into(),
    };
    let root = agents::expand_path(&root_tpl);
    let mut report = Report { device: device_name.into(), root: root.clone(), source: String::new(), items: vec![], error: String::new() };
    let Some(device) = device else {
        report.error = format!("舰队中没有设备 {device_name}");
        return Ok((report, vec![]));
    };
    if !device.has("workspace-hc") {
        report.error = if device.has("workspace-mount") {
            "agent-rules 目前只支持 workspace-hc 设备；workspace-mount 设备的项目目录已在本地".into()
        } else {
            "agent-rules 需要 workspace-hc 或 workspace-mount".into()
        };
        return Ok((report, vec![]));
    }
    let sources = roles::workspace_sources(&device.workspace);
    let vias: Vec<String> = sources.iter().map(|s| text(s.get("via"))).collect();
    report.source = vias.iter().filter(|v| !v.is_empty()).cloned().collect::<Vec<_>>().join("、");
    let include = patterns(&cfg, "include", &["*"]);
    let exclude = patterns(&cfg, "exclude", &DEFAULT_EXCLUDE);
    let git_only = cfg.get("git_only").is_none_or(config::truthy);
    let t = templates(&fleetgit::fleet_dir())?;
    let host = fleet.host(device_name);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut aliases: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for (item, via) in sources.iter().zip(&vias) {
        let source_name = text(item.get("source"));
        let source_alias = match fleet.host_by_name(&source_name) {
            Some(h) => h.display_name().to_string(),
            None if !source_name.is_empty() => source_name.clone(),
            None => via.clone(),
        };
        aliases.push(source_alias.clone());
        let paths: Vec<String> = item.get("paths").and_then(Value::as_array).map(|a| a.iter().map(pyos::py_str).collect()).unwrap_or_default();
        // 某个来源读不到时只跳过它，其他来源照常生成；它名下的入口也不当残留处理。
        let mut listed: Vec<(String, Vec<String>)> = Vec::new();
        let mut error = None;
        for path in &paths {
            match list_projects(via, path, git_only) {
                Ok(names) => listed.push((path.clone(), names)),
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = error {
            if sources.len() == 1 {
                return Err(e);
            }
            failed.push(source_alias.clone());
            report.error = [report.error.as_str(), e.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("；");
            continue;
        }
        let via_host = fleet.host_by_name(via);
        let warning = temp_controller_warning(fleet, &[&source_name, via]);
        for path in &paths {
            let names = listed.iter().find(|(p, _)| p == path).map(|(_, n)| n.clone()).unwrap_or_default();
            for name in names {
                if !wanted(&name, &include, &exclude) {
                    continue;
                }
                let rel = format!("{source_alias}/{}/{name}", entry_group(path));
                if let Some((_, first)) = seen.iter().find(|(r, _)| *r == rel) {
                    report.items.push(Item::new(&rel, &join(&root, &rel), "unreadable", &format!("与 {first} 落在同一入口，已跳过 {via}:{path}/{name}")));
                    continue;
                }
                seen.push((rel.clone(), format!("{via}:{path}")));
                let entry = format!("{}/{rel}", root_tpl.trim_end_matches('/'));
                let special = t.projects.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str()).unwrap_or("");
                let variables: Vec<(&str, String)> = vec![
                    ("via", via.clone()),
                    ("via_alias", via_host.map_or(via.clone(), |h| h.display_name().to_string())),
                    ("path", path.clone()),
                    ("repo", format!("{}/{name}", path.trim_end_matches('/'))),
                    ("device", device_name.to_string()),
                    ("device_alias", host.map_or(device_name.to_string(), |h| h.display_name().to_string())),
                    ("entry", entry),
                ];
                let content = render(&name, &t, special, &variables, &warning)?;
                match out.iter_mut().find(|(k, _)| *k == rel) {
                    Some(slot) => slot.1 = content,
                    None => out.push((rel, content)),
                }
            }
        }
    }
    let links = extra_files(fleet);
    for (name, content) in &out {
        let target = join(&root, &format!("{name}/AGENTS.md"));
        let tp = Path::new(&target);
        let mut state = if !tp.exists() {
            "write"
        } else if !managed(tp) {
            "manual"
        } else if read_text(tp).map_err(|e| e.to_string())? != *content {
            "stale"
        } else {
            "ok"
        };
        let dir = parent(&target);
        let missing: Vec<String> = links.iter().filter(|f| {
            let p = Path::new(&dir).join(f);
            !p.exists() && !is_symlink(&p)
        }).cloned().collect();
        if state == "ok" && !missing.is_empty() {
            state = "stale";
        }
        let mut item = Item::new(name, &target, state, "");
        item.links = missing;
        report.items.push(item);
    }
    let mut pending: Vec<String> = report.items.iter().filter(|i| i.state == "write").map(|i| i.project.clone()).collect();
    for (rel, target) in managed_entries(&root) {
        let first = rel.split('/').next().unwrap_or("").to_string();
        if out.iter().any(|(k, _)| *k == rel) || failed.contains(&first) {
            continue;
        }
        // 第一级目录仍是当前某个来源的别名时，它只是那个来源下消失的项目，不当作改名迁移。
        let moved = if aliases.contains(&first) { None } else { renamed(&rel, &pending) };
        if let Some(project) = moved {
            if let Some(item) = report.items.iter_mut().find(|i| i.project == project && i.state == "write") {
                item.state = "move".into();
                item.source = parent(&target);
                item.detail = format!("从 {rel} 迁移");
            }
            pending.retain(|p| *p != project);
            continue;
        }
        report.items.push(Item::new(&rel, &target, "orphan", ORPHAN_DETAIL));
    }
    Ok((report, out))
}

// ---- 执行 ----

/// 入口目录只含 AGENTS.md 及指向它的链接时才可删除。
fn generated_only(folder: &str) -> Result<bool, String> {
    for entry in fs::read_dir(folder).map_err(|e| crate::util::os_error(&e, Some(Path::new(folder))))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let link = is_symlink(&path);
        if entry.file_name() == "AGENTS.md" && path.is_file() && !link {
            continue;
        }
        if link && fs::read_link(&path).is_ok_and(|t| t == Path::new("AGENTS.md")) {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

/// 移走或删除入口后，顺手移除清空的分组目录，不越过入口根目录。
fn drop_empty_parents(folder: &str, root: &str) {
    let up = parent(folder);
    for dir in [up.clone(), parent(&up)] {
        if dir != pyos::pure_path(root) && under(&dir, root) && Path::new(&dir).is_dir() && fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_none()) {
            let _ = fs::remove_dir(&dir);
        }
    }
}

fn os_err(e: std::io::Error, path: &str) -> String {
    crate::util::os_error(&e, Some(Path::new(path)))
}

fn sync(fleet: &Fleet, device_name: &str, prune: bool) -> Result<Report, String> {
    let (mut report, contents) = plan(fleet, device_name)?;
    let root = report.root.clone();
    for item in report.items.iter_mut() {
        if item.state == "orphan" && prune {
            let folder = parent(&item.path);
            if generated_only(&folder)? {
                for entry in fs::read_dir(&folder).map_err(|e| os_err(e, &folder))?.filter_map(Result::ok) {
                    fs::remove_file(entry.path()).map_err(|e| os_err(e, &entry.path().to_string_lossy()))?;
                }
                fs::remove_dir(&folder).map_err(|e| os_err(e, &folder))?;
                drop_empty_parents(&folder, &root);
                item.detail = "已删除".into();
            } else {
                item.detail = "目录里还有其他文件，保留".into();
            }
            continue;
        }
        let done = match item.state.as_str() {
            "write" => "已创建".to_string(),
            "stale" => "已更新".to_string(),
            "move" => format!("已{}", item.detail),
            _ => continue,
        };
        let target = item.path.clone();
        let dir = parent(&target);
        if item.state == "move" {
            let old = item.source.clone();
            let grand = parent(&dir);
            fs::create_dir_all(&grand).map_err(|e| os_err(e, &grand))?;
            fs::rename(&old, &dir).map_err(|e| format!("{}: '{old}' -> '{dir}'", crate::util::os_error(&e, None)))?;
            drop_empty_parents(&old, &root);
        }
        fs::create_dir_all(&dir).map_err(|e| os_err(e, &dir))?;
        let tp = Path::new(&target);
        if !tp.exists() || managed(tp) {
            let tmp = format!("{dir}/AGENTS.md.tmp");
            let content = contents.iter().find(|(k, _)| *k == item.project).map(|(_, v)| v.as_str()).unwrap_or("");
            fs::write(&tmp, content).map_err(|e| os_err(e, &tmp))?;
            fs::rename(&tmp, &target).map_err(|e| os_err(e, &tmp))?;
        }
        for link in &item.links {
            let path = Path::new(&dir).join(link);
            if !path.exists() && !is_symlink(&path) {
                std::os::unix::fs::symlink("AGENTS.md", &path).map_err(|e| os_err(e, &path.to_string_lossy()))?;
            }
        }
        item.detail = done;
        item.state = "ok".into();
    }
    Ok(report)
}

fn state_label(state: &str) -> &str {
    match state {
        "ok" => "正常",
        "write" => "待创建",
        "stale" => "待更新",
        "move" => "改名迁移",
        "manual" => "手写，未接管",
        "orphan" => "残留",
        "unreadable" => "跳过",
        other => other,
    }
}

fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

fn print_report(report: &Report) {
    println!("{}：入口根目录 {}，源端 {}", report.device, report.root, if report.source.is_empty() { "未知" } else { &report.source });
    if !report.error.is_empty() {
        println!("  {}", report.error);
    }
    for item in &report.items {
        let extra = if item.detail.is_empty() { String::new() } else { format!("（{}）", item.detail) };
        let links = if item.links.is_empty() { String::new() } else { format!(" 另需 {}", item.links.join("、")) };
        println!("  {} {} {}{links}{extra}", pad(state_label(&item.state), 6), pad(&item.project, 28), item.path);
    }
}

// ---- 看板 ----

/// 看板用的入口目录条目与报告（只带看板需要的字段）。
#[derive(Clone, Debug, PartialEq)]
pub struct BoardItem {
    pub project: String,
    pub path: String,
    pub state: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoardReport {
    pub items: Vec<BoardItem>,
    pub error: String,
}


fn board_report(report: Report) -> BoardReport {
    BoardReport {
        items: report.items.into_iter().map(|i| BoardItem { project: i.project, path: i.path, state: i.state, detail: i.detail }).collect(),
        error: report.error,
    }
}

/// 模板写法无法复现时的说明（命令行与看板共用）。
fn unsupported_text(e: &str) -> Option<String> {
    e.strip_prefix(UNSUPPORTED).map(|reason| format!("agent-rules 模板用到了本程序无法复现的写法：{reason}；未做任何修改"))
}

fn board_error(e: String) -> String {
    if let Some(text) = unsupported_text(&e) {
        return text;
    }
    // 模板有误：去掉错误类型，只留说明。
    e.strip_prefix(PY_ERROR).map(|t| t.split_once(": ").map(|(_, m)| m).unwrap_or(t).to_string()).unwrap_or(e)
}

/// 核对本机的规则文件：本机不是 agent-rules + workspace-hc 时返回 Ok(None)；读取失败写进 error。
pub fn board_check(fleet: &Fleet, device_name: &str) -> Result<Option<BoardReport>, String> {
    let Ok((devices, _)) = roles::load_declared(fleet) else { return Ok(None) };
    let Some(device) = roles::find(&devices, device_name) else { return Ok(None) };
    if !(device.has(ROLE) && device.has("workspace-hc")) {
        return Ok(None);
    }
    match plan(fleet, device_name) {
        Ok((report, _)) => Ok(Some(board_report(report))),
        Err(e) => Ok(Some(BoardReport { items: vec![], error: board_error(e) })),
    }
}

/// rules.sync（不删除残留）。Err 为异常说明。
pub fn board_sync(fleet: &Fleet, device_name: &str) -> Result<BoardReport, String> {
    sync(fleet, device_name, false).map(board_report).map_err(board_error)
}

const ACTIONS: [&str; 2] = ["status", "sync"];
const HELPS: [&str; 2] = ["只读查看入口目录与 AGENTS.md 的差异", "创建或更新入口目录和 AGENTS.md，来源改名时迁移旧入口；不覆盖手写文件、不删除残留"];

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    // 操作名之前的选项在本级处理：-h 打印本级帮助，无法识别的暂存到子命令解析结束后一并报错。
    let top = Parser { prog: "hb rules", description: "", args: vec![Arg::subcommand("action", &ACTIONS).subhelp(&HELPS)] };
    let args = match top.split_subcommand(args) {
        Ok(i) => &args[i..],
        Err(Exit::Code(code)) => return code,
    };
    let action = args[0].to_string_lossy().into_owned();
    let mut options = vec![Arg::option(&["--device"], "device", "设备名，默认本机；不是本机时经 hc 在该设备上执行"), Arg::flag(&["--json"], "json", "")];
    if action == "sync" {
        options.push(Arg::flag(&["--prune"], "prune", "同时删除只含生成文件的残留入口目录"));
    }
    let sub = Parser { prog: if action == "sync" { "hb rules sync" } else { "hb rules status" }, description: "", args: options };
    let m = match sub.parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let local = config::load_node().name;
    let mut name = local.clone();
    if let Some(device) = m.value("device").filter(|d| !d.is_empty()) {
        let Some(host) = fleet.host_by_name(device) else {
            eprintln!("hb rules：舰队中没有设备 {device}");
            return 2;
        };
        name = host.name.clone();
    }
    let (json_out, prune) = (m.flag("json"), m.flag("prune"));
    if name != local {
        let flags = format!("{}{}", if json_out { " --json" } else { "" }, if prune { " --prune" } else { "" });
        let machine = fleet.host(&name).map(|h| h.hc().to_string()).unwrap_or_default();
        // 远端执行前重新读取一次配置，以最新内容为准（读取时的“忽略”警告因此会再打印一次）。
        let fresh = if machine.is_empty() { Ok(fleet.clone()) } else { config::load_fleet() };
        let (code, out) = match fresh {
            Ok(f) => roles::sh(&f, &machine, &format!("{}\"$(hf_find hb)\" rules {action}{flags}", roles::FIND), 180),
            Err(e) => {
                eprintln!("hb: {e}");
                return 1;
            }
        };
        println!("{out}");
        return code;
    }
    let report = if action == "sync" { sync(&fleet, &name, prune) } else { plan(&fleet, &name).map(|(r, _)| r) };
    let report = match report {
        Ok(r) => r,
        // 模板用到不支持的写法：此前只经 hc 读取过项目列表，没有写入，报错退出。
        Err(e) if e.starts_with(UNSUPPORTED) => {
            eprintln!("hb: {}", unsupported_text(&e).unwrap_or_default());
            return 1;
        }
        // 模板有误：退出 1。
        Err(e) if e.starts_with(PY_ERROR) => {
            eprintln!("hb: {}", &e[PY_ERROR.len()..]);
            return 1;
        }
        Err(e) => {
            eprintln!("hb rules：{e}");
            return 1;
        }
    };
    if json_out {
        let data = json!({
            "device": report.device, "root": report.root, "source": report.source,
            "items": report.items.iter().map(Item::to_json).collect::<Vec<_>>(), "error": report.error, "ok": report.ok(),
        });
        println!("{}", pyjson::dumps_indent(&data, 2));
    } else {
        print_report(&report);
    }
    if report.ok() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_and_paths() {
        let v = vec![("a", "1".to_string())];
        assert_eq!(format_map("{a}{{a}}{b}${HOME}", &v).unwrap(), "1{a}{b}${HOME}");
        assert!(format_map("{a.upper}", &v).unwrap_err().starts_with(UNSUPPORTED));
        assert_eq!(join("/h/", "a/b"), "/h/a/b");
        assert_eq!(parent("/h/a"), "/h");
        assert!(under("/h/a/b", "/h"));
        assert!(!under("/h", "/h"));
        assert_eq!(entry_group("/"), "root");
        assert_eq!(entry_group("/mnt/x/"), "x");
    }
}
