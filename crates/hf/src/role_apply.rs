//! 执行角色变更：先安装、再停用，回读通过后才写入声明。
//!
//! 处理器：控制端提权与取消、Herdr、agent CLI、agent hook、工作区挂载与 hc 登记、Tailscale、Docker、
//! 备份、跳板、GitHub Deploy Key、agent skill 与项目规则、gh、provision（节点从发布仓库下载 hb），
//! 以及 role_handlers.rs（Clash、测速授权、Chromium、Tailnet 网关）、
//! derp.rs（DERP）、easytier.rs（EasyTier）、desktop_access.rs（桌面授权）。
//! SSH 回执日志结构异常，或 fleet.toml 的写法超出 tomlkit.rs 的改写范围时，
//! 由 [`preflight`] 在任何副作用之前报错。

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet};
use crate::desktop_access::{self, Access};
use crate::role_catalog::{Catalog, py_str};
use crate::roles::{self, ChangePlan, Device, Devices};
use crate::work::shell_quote as q;
use crate::{config_cmd, paths, provision, pyjson, role_handlers};

/// 能自动执行的全部处理器（决定哪些组件可执行、哪些要人工）。
const INSTALLERS: &[&str] = &[
    "provision", "controller", "herdr", "agent_cli", "agent_hooks", "workspace_mount", "workspace_hc", "tailscale", "clash",
    "latency", "docker", "chromium", "tailnet_gateway", "backup", "jump", "tailnet_derp",
    "easytier", "desktop_client", "desktop_terminal_client", "github_keys", "agent_skills", "agent_rules", "gh_cli",
    "disk_care", "android_on_demand", "clash_verge_runtime", "mesh_exit",
];
const REMOVERS: &[&str] = &[
    "controller", "agent_hooks", "workspace_mount", "workspace_hc", "tailscale", "clash", "latency", "chromium",
    "tailnet_gateway", "backup", "herdr", "jump", "tailnet_derp", "easytier", "desktop_client",
    "desktop_terminal_client", "github_keys", "agent_skills", "disk_care", "android_on_demand", "clash_verge_runtime", "mesh_exit",
];

fn in_table(table: &[&str], handler: &str) -> bool {
    table.contains(&handler)
}

/// 能由程序执行：内置处理器，或扩展的处理器（能不能执行这个动作已在预览时核对）。
fn automatic(table: &[&str], handler: &str) -> bool {
    in_table(table, handler) || crate::ext::split_handler(handler).is_some()
}

pub struct ApplyResult {
    pub ok: bool,
    pub manual: Vec<String>,
    pub error: String,
}

/// 把计划转成可执行步骤和人工事项。
pub fn steps(catalog: &Catalog, plan: &ChangePlan) -> (Vec<(&'static str, String)>, Vec<String>) {
    let mut runnable = Vec::new();
    let mut manual: Vec<String> = plan.manual_notes.clone();
    for (action, names, table) in [("install", &plan.install_ids, INSTALLERS), ("remove", &plan.remove_ids, REMOVERS)] {
        for name in names {
            let Some(spec) = catalog.component(name) else { continue };
            if automatic(table, &spec.handler) {
                runnable.push((action, name.clone()));
            } else if action == "install" || !spec.keep_on_remove {
                manual.push(format!("{} {} 需要人工处理", if action == "install" { "安装" } else { "移除" }, spec.label));
            }
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for item in manual {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    (runnable, seen)
}

/// 回读用的候选设备（声明替换为变更后的角色）。
fn candidate(device: &Device, plan: &ChangePlan) -> Device {
    let effective = roles::expand(&plan.after, &device.kind);
    Device {
        name: device.name.clone(),
        form: device.form.clone(),
        kind: device.kind.clone(),
        roles: plan.after.clone(),
        unconfirmed: vec![],
        hc: device.hc.clone(),
        workspace: roles::workspace_after(&device.workspace, &effective),
        effective,
    }
}

fn replaced(devices: &Devices, device: Device) -> Devices {
    let mut out = devices.clone();
    if let Some(slot) = out.iter_mut().find(|d| d.name == device.name) {
        *slot = device;
    }
    out
}

/// fleet.toml 的写法超出 tomlkit.rs 的改写范围时的说明（去掉 `hb: ` 前缀，由调用方统一加上）。
fn toml_problem(reason: &str) -> String {
    config_cmd::toml_unsupported(reason).trim_start_matches("hb: ").to_string()
}

/// 执行前的核对（在任何副作用之前）：执行中途会失败的情形，这时就整体报错退出。
/// Err 是要以 `hb: 说明` 打印的说明。
pub fn preflight(catalog: &Catalog, fleet: &Fleet, devices: &Devices, name: &str, plan: &ChangePlan, workspace: Option<&Map<String, Value>>) -> Result<(), String> {
    if !plan.blockers.is_empty() {
        return Ok(());
    }
    let device = roles::find(devices, name).unwrap();
    let proposed = proposed(device, workspace);
    let (runnable, _) = steps(catalog, plan);
    for (action, component) in &runnable {
        let handler = catalog.component(component).unwrap().handler.as_str();
        let target = if *action == "install" { &proposed } else { device };
        match (*action, handler) {
            (_, "controller") if crate::fleet_ops::defer_signed() => return Err(crate::fleet_ops::signed_problem()),
            ("install", "tailscale") if !crate::tailscale::up_supported(&target.name) => return Err(toml_problem("Tailscale 线路或 [tailscale]")),
            (_, "latency") if !crate::latency_prepare::keys_editable(&crate::latency_prepare::selected(fleet, &[name.to_string()])) => {
                return Err(toml_problem("延迟探测公钥"));
            }
            (_, "clash") if fleet.clash.is_none() => return Err("fleet.toml 的 [clash] 无效，请先修正".into()),
            _ => {}
        }
    }
    if crate::ssh_access::policy_path().is_file() && crate::ssh_ops::may_defer() {
        return Err(crate::ssh_ops::LEDGER_UNUSUAL.into());
    }
    Ok(())
}

fn proposed(device: &Device, workspace: Option<&Map<String, Value>>) -> Device {
    let mut out = device.clone();
    if let Some(w) = workspace {
        out.workspace = w.clone();
    }
    out
}

struct Ctx<'a> {
    fleet: &'a Fleet,
    device: &'a Device,
    machine: &'a str,
    dirty: &'a mut bool,
    /// 本次变更完成后设备是否为控制端。
    controller: bool,
}

fn log(line: &str) {
    provision::log(line);
}

fn sh(ctx: &Ctx, script: &str, timeout: u64) -> Result<bool, String> {
    let (code, out) = provision::sh(ctx.machine, &format!("{}{script}", provision::FIND), timeout)?;
    if !out.is_empty() {
        log(&out);
    }
    Ok(code == 0)
}

/// [role_params.<设备>.<角色>]。
fn role_params(ctx: &Ctx, role: &str) -> Map<String, Value> {
    ctx.fleet
        .raw
        .get("role_params")
        .and_then(Value::as_object)
        .and_then(|r| r.get(&ctx.device.name))
        .and_then(Value::as_object)
        .and_then(|d| d.get(role))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

const GH_INSTALL: &str = r#"
g=$(hf_find gh) && [ -n "$g" ] && { echo "gh 已安装：$("$g" --version | head -1)"; exit 0; }
if [ "$(uname -s)" = Darwin ] && b=$(hf_find brew) && [ -n "$b" ]; then "$b" install gh; exit $?; fi
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) a=linux_amd64; e=tar.gz ;;
  Linux-aarch64|Linux-arm64) a=linux_arm64; e=tar.gz ;;
  Linux-armv6l|Linux-armv7l) a=linux_armv6; e=tar.gz ;;
  Darwin-arm64) a=macOS_arm64; e=zip ;;
  Darwin-x86_64) a=macOS_amd64; e=zip ;;
  *) echo "gh 没有 $(uname -sm) 的官方包"; exit 3 ;;
esac
v=$(curl -fsSL https://api.github.com/repos/cli/cli/releases/latest | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p' | head -1)
[ -n "$v" ] || { echo "读不到 gh 的最新版本"; exit 1; }
f="gh_${v}_${a}.${e}"; u="https://github.com/cli/cli/releases/download/v$v"
t=$(mktemp -d) || exit 1
trap 'rm -rf "$t"' EXIT
curl -fsSL "$u/$f" -o "$t/$f" && curl -fsSL "$u/gh_${v}_checksums.txt" -o "$t/sums" || { echo "下载 gh $v 失败"; exit 1; }
want=$(awk -v f="$f" '$2 == f { print $1 }' "$t/sums")
if command -v sha256sum >/dev/null; then got=$(sha256sum "$t/$f"); else got=$(shasum -a 256 "$t/$f"); fi
[ -n "$want" ] && [ "${got%% *}" = "$want" ] || { echo "gh $v 校验和不符"; exit 1; }
cd "$t" || exit 1
if [ "$e" = zip ]; then unzip -q "$f"; else tar -xzf "$f"; fi || exit 1
mkdir -p "$HOME/.local/bin" && install -m 755 "gh_${v}_${a}/bin/gh" "$HOME/.local/bin/gh" || exit 1
echo "已安装 gh $v 到 ~/.local/bin/gh；登录请由人在设备上运行 gh auth login"
"#;

/// zlib.crc32 的 8 位十六进制。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn mount_name(path: &str) -> String {
    format!("hf-workspace-{:08x}", crc32(path.as_bytes()))
}

/// 用 hb keep 保持 sshfs 常驻，已挂载时不重复操作。
fn mount_script(source: &str, remote: &str, path: &str) -> String {
    let (p, target, keep) = (q(path), q(&format!("{source}.hf:{remote}")), q(&mount_name(path)));
    format!(
        "grep -qs \" {path} fuse.sshfs \" /proc/mounts && exit 0\n\
         command -v sshfs >/dev/null || {{ echo \"缺少 sshfs\"; exit 3; }}\n\
         mkdir -p {p} && \"$(hf_find hb)\" keep {keep} -- sshfs -f -o reconnect,ServerAliveInterval=15 {target} {p} || exit 1\n\
         i=0; while [ $i -lt 15 ]; do grep -qs \" {path} fuse.sshfs \" /proc/mounts && exit 0; i=$((i+1)); sleep 1; done\n\
         echo \"挂载没有生效\"; exit 1"
    )
}

/// 先结束常驻终端，再卸载挂载点；不删除目录内容。
fn unmount_script(path: &str) -> String {
    let (p, keep) = (q(path), q(&format!("{}={}", crate::hc::L_KEEP, mount_name(path))));
    // 挂载由 hb keep 常驻，设备上必有 hb；找不到时跳过结束终端这一步。
    format!(
        "for a in $(\"$(hf_find hc)\" ls --label {keep} --json 2>/dev/null | \"$(hf_find hb)\" internal hc-addresses 2>/dev/null); do \
         \"$(hf_find hc)\" kill \"$a\" >/dev/null 2>&1; \"$(hf_find hc)\" rm \"$a\" >/dev/null 2>&1; done\n\
         grep -qs \" {path} fuse.sshfs \" /proc/mounts || exit 0\n\
         fusermount3 -u {p} 2>/dev/null || fusermount -u {p}"
    )
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default()
}

fn mount_install(ctx: &Ctx) -> Result<bool, String> {
    for item in roles::workspace_sources(&ctx.device.workspace) {
        if item.get("mount").and_then(Value::as_str) != Some("sshfs") {
            return Err("bind 挂载要在创建容器时配置，请手动处理".into());
        }
        let remote = item.get("remote_paths").and_then(Value::as_object).cloned().unwrap_or_default();
        let source = item.get("source").map(py_str).unwrap_or_default();
        let provided = strings(ctx.fleet.host(&source).and_then(|h| h.raw.get("workspace")).and_then(|w| w.get("provides")));
        for path in strings(item.get("paths")) {
            let origin = remote.get(&path).map(py_str).unwrap_or_else(|| path.clone());
            if !provided.contains(&origin) && !provided.iter().any(|e| origin.starts_with(&format!("{}/", e.trim_end_matches('/')))) {
                return Err(format!("{path} 的来源 {origin} 不在工作区提供范围内，请设置 remote_paths"));
            }
            if !sh(ctx, &mount_script(&source, &origin, &path), 60)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn mount_remove(ctx: &Ctx) -> Result<bool, String> {
    let sources = roles::workspace_sources(&ctx.device.workspace);
    if sources.iter().any(|i| i.get("mount").and_then(Value::as_str) != Some("sshfs")) {
        return Err("bind 挂载要在容器配置中移除".into());
    }
    for item in &sources {
        for path in strings(item.get("paths")) {
            if !sh(ctx, &unmount_script(&path), 40)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn hc_install(ctx: &Ctx) -> Result<bool, String> {
    for item in roles::workspace_sources(&ctx.device.workspace) {
        let via = q(&item.get("via").map(py_str).unwrap_or_default());
        let source = q(&format!("{}.hf", item.get("source").map(py_str).unwrap_or_default()));
        let script = format!(
            "h=$(hf_find hc); \"$h\" exec --on {via} --timeout 8 true >/dev/null 2>&1 && exit 0\n\"$h\" machine add --install --name {via} {source}"
        );
        if !sh(ctx, &script, 120)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn hc_remove(ctx: &Ctx) -> Result<bool, String> {
    for item in roles::workspace_sources(&ctx.device.workspace) {
        if !sh(ctx, &format!("\"$(hf_find hc)\" machine rm {}", q(&item.get("via").map(py_str).unwrap_or_default())), 30)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn agent_skills(ctx: &Ctx, action: &str) -> Result<bool, String> {
    let only = role_params(ctx, "agent-skills").get("agents").filter(|v| config::truthy(v)).cloned();
    let flags: String = match only {
        Some(Value::Array(items)) => items.iter().map(|a| format!(" --agent {}", q(&py_str(a)))).collect(),
        Some(Value::String(s)) => s.chars().map(|c| format!(" --agent {}", q(&c.to_string()))).collect(),
        Some(Value::Object(m)) => m.keys().map(|k| format!(" --agent {}", q(k))).collect(),
        _ => String::new(),
    };
    sh(ctx, &format!("\"$(hf_find hb)\" skill {action}{flags}"), 120)
}

fn jump_forwards(data: &Value, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(targets) = data.get("forwarding").and_then(|f| f.get(name)).and_then(Value::as_object) {
        for (target, routes) in targets {
            for route in routes.as_array().into_iter().flatten() {
                let host = route.get(0).map(py_str).unwrap_or_default();
                let port = route.get(1).map(py_str).unwrap_or_default();
                out.push(format!("{target} 经 {name} 转发到 {host}:{port}：从 fleet.toml 移除这条跳板线路后运行 hb ssh sync --apply"));
            }
        }
    }
    out
}

fn text(fail: crate::devcall::Fail) -> String {
    fail.text().to_string()
}

fn run_handler(action: &str, handler: &str, component: &str, ctx: &mut Ctx) -> Result<bool, String> {
    let name = ctx.device.name.clone();
    let install = action == "install";
    match (action, handler) {
        (_, h) if h.starts_with("ext:") => {
            // 扩展可能改过舰队配置，回读前重新读取。
            *ctx.dirty = true;
            crate::ext::run_handler(h, install, &name, component)
        }
        ("install", "controller") => crate::fleet_ops::promote_remote(ctx.machine, true, &log),
        ("remove", "controller") => crate::fleet_ops::promote_remote(ctx.machine, false, &log),
        ("install", "herdr") => provision::install_herdr(ctx.machine),
        ("install", "provision") => {
            crate::node_install::provision(ctx.machine, &crate::node_install::Provision { herdr: false, promote: false, tags: &[] })
        }
        ("remove", "herdr") => {
            log("Herdr 程序和会话数据保留");
            Ok(true)
        }
        (_, "agent_hooks") => sh(ctx, &format!("\"$(hf_find hb)\" role hooks {}", if action == "install" { "install" } else { "uninstall" }), 60),
        ("install", "workspace_mount") => mount_install(ctx),
        ("remove", "workspace_mount") => mount_remove(ctx),
        ("install", "workspace_hc") => hc_install(ctx),
        ("remove", "workspace_hc") => hc_remove(ctx),
        ("install", "tailscale") => crate::tailscale::install(ctx.machine, &name),
        ("remove", "tailscale") => {
            let node = ctx.fleet.host(&name).ok_or_else(|| format!("'{name}'"))?;
            if !crate::routes::routes_for(ctx.fleet, node).iter().any(|r| r.kind != "tailscale") {
                return Err("Tailscale 是这台设备唯一的管理路径，不能退出".into());
            }
            sh(ctx, "t=$(hf_find tailscale) || { echo \"未安装 Tailscale\"; exit 0; }\n\"$t\" logout", 40)
        }
        ("install", "docker") => sh(
            ctx,
            &format!(
                "command -v docker >/dev/null && {{ echo \"Docker 已安装\"; exit 0; }}\n[ \"$(id -u)\" = 0 ] || {{ echo \"安装 Docker 需要 root\"; exit 3; }}\n{}",
                provision::fetch_run("https://get.docker.com", "")
            ),
            900,
        ),
        ("install", "backup") => {
            let targets = ctx.fleet.raw.get("backup").filter(|v| config::truthy(v)).and_then(|b| b.get("targets")).is_some_and(config::truthy);
            if !targets {
                return Err("[backup].targets 为空，请先配置备份目标".into());
            }
            sh(ctx, "\"$(hf_find hb)\" backup push", 600)
        }
        ("remove", "backup") => {
            log("已有备份和 [backup].targets 都保留；备份目标是舰队级配置，需要停用时请手动修改");
            Ok(true)
        }
        ("install", "jump") => {
            if ctx.fleet.host(&name).is_some_and(|h| h.jump.is_none()) {
                return Err("跳板策略无效，请先修正 fleet.toml 的 jump 配置".into());
            }
            log("跳板策略有效；转发目标从经它的跳板线路推导，hb ssh sync 签名后生效");
            Ok(true)
        }
        ("remove", "jump") => {
            let pending = match crate::ssh_access::desired()? {
                Some((policy, _)) => jump_forwards(&policy.data, &name),
                None => vec![],
            };
            if !pending.is_empty() {
                return Err(format!("请先撤销转发授权：{}", pending.join("；")));
            }
            Ok(true)
        }
        (_, "github_keys") => Ok(crate::github_keys::sync_quietly(&[name], Some(ctx.controller), &log)),
        (_, "agent_skills") => agent_skills(ctx, if action == "install" { "install" } else { "uninstall" }),
        ("install", "agent_rules") => sh(ctx, "\"$(hf_find hb)\" rules sync", 180),
        ("install", "gh_cli") => sh(ctx, GH_INSTALL, 300),
        (_, "clash") => role_handlers::clash(install, &name, &log),
        (_, "latency") => role_handlers::latency(install, ctx.fleet, &name),
        ("install", "chromium") => role_handlers::chromium_install(ctx.fleet, &name, &log),
        ("remove", "chromium") => role_handlers::chromium_remove(ctx.fleet, &name, &log),
        (_, "tailnet_gateway") => {
            let ok = if install {
                role_handlers::tailnet_gateway_install(ctx.fleet, &name)?
            } else {
                role_handlers::tailnet_gateway_remove(ctx.fleet, &name, &log)?
            };
            *ctx.dirty = true;
            Ok(ok)
        }
        (_, "disk_care") => role_handlers::disk_care(install, ctx.fleet, &name, &log),
        (_, "android_on_demand") => role_handlers::android_on_demand(install, ctx.fleet, &name, &log),
        (_, "clash_verge_runtime") => role_handlers::clash_verge_runtime(install, ctx.fleet, &name, &log),
        ("install", "tailnet_derp") => crate::derp::install(ctx.fleet, &name, &log).map_err(text),
        ("remove", "tailnet_derp") => crate::derp::remove(ctx.fleet, &name, &log).map_err(text),
        ("install", "mesh_exit") => crate::mesh_exit::install(ctx.fleet, &name).map_err(text),
        ("remove", "mesh_exit") => crate::mesh_exit::remove(ctx.fleet, &name).map_err(text),
        ("install", "easytier") => crate::easytier::install(ctx.fleet, &name).map_err(text),
        ("remove", "easytier") => crate::easytier::remove(ctx.fleet, &name).map_err(text),
        (_, "desktop_client" | "desktop_terminal_client") => {
            // 两种访问共用授权流程，各自维护一把密钥和宿主机授权行。
            let access = if handler == "desktop_client" { Access::Desktop } else { Access::Terminal };
            if install {
                desktop_access::install(ctx.fleet, &name, ctx.machine, &log, access)
            } else {
                desktop_access::remove(ctx.fleet, &name, ctx.machine, &log, access)
            }
        }
        _ => Err(format!("{handler} 不能由本程序执行")),
    }
}

/// 没装或装在不能写的位置时，把 CLI 装到 ~/.local，之后由它自己更新（脚本见 agent-cli.sh）。
fn agent_cli(ctx: &Ctx, component: &str) -> Result<bool, String> {
    let tool = match component {
        "claude-cli" => "claude",
        "codex-cli" => "codex",
        "agy-cli" => "agy",
        "dsh-cli" => "dsh",
        other => return Err(format!("{other} 不是 agent CLI 组件")),
    };
    sh(ctx, &crate::roles::agent_cli_script(&[tool]), 600)
}

/// 追加一行审计记录。
fn audit(entry: Vec<(&str, Value)>) -> Result<(), String> {
    let path = paths::state_dir().join("role-audit.jsonl");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| crate::util::os_error(&e, None))?;
    }
    let mut row = Map::new();
    row.insert("at".into(), json!(crate::pyos::now()));
    for (k, v) in entry {
        row.insert(k.into(), v);
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| crate::util::os_error(&e, Some(&path)))?;
    file.write_all(format!("{}\n", pyjson::dumps(&Value::Object(row))).as_bytes()).map_err(|e| crate::util::os_error(&e, Some(&path)))
}

/// 按计划执行；任一步失败立即停止，且不写入声明。write 是写入角色声明并返回要打印的行。
#[allow(clippy::too_many_arguments)]
pub fn execute(
    catalog: &Catalog,
    fleet: &Fleet,
    devices: &Devices,
    name: &str,
    add: &[String],
    remove: &[String],
    workspace: Option<&Map<String, Value>>,
    write: &dyn Fn(&Fleet, &str, &[String], &str, Option<&Map<String, Value>>) -> Result<Vec<String>, String>,
) -> Result<ApplyResult, String> {
    let plan = roles::preview(catalog, fleet, devices, name, add, remove, workspace)?;
    if !plan.blockers.is_empty() {
        return Ok(ApplyResult { ok: false, manual: vec![], error: plan.blockers.join("；") });
    }
    let here = config::load_node().name;
    let device = roles::find(devices, name).unwrap();
    let proposed = proposed(device, workspace);
    let machine = if name == here { String::new() } else { device.hc.clone() };
    let (runnable, manual) = steps(catalog, &plan);
    let mut done: Vec<String> = Vec::new();
    let mut dirty = false;
    let controller = plan.after.iter().any(|r| crate::github_keys::CONTROL_ROLES.contains(&r.as_str()));
    let base = |done: &[String]| vec![("device", json!(name)), ("add", json!(add)), ("remove", json!(remove)), ("done", json!(done))];
    for (action, component) in &runnable {
        let spec = catalog.component(component).unwrap();
        let text = format!("{} {}", if *action == "install" { "安装" } else { "移除" }, spec.label);
        log(&format!("▶ {text}"));
        let target = if *action == "install" { &proposed } else { device };
        let mut ctx = Ctx { fleet, device: target, machine: &machine, dirty: &mut dirty, controller };
        let outcome = if *action == "install" && spec.handler == "agent_cli" { agent_cli(&ctx, component) } else { run_handler(action, &spec.handler, component, &mut ctx) };
        let error = match outcome {
            Ok(true) => {
                done.push(text);
                continue;
            }
            Ok(false) => format!("{text}失败"),
            Err(e) => format!("{text}失败：{}", e.strip_prefix(crate::ssh_ops::TRACEBACK).unwrap_or(&e)),
        };
        let mut entry = base(&done);
        entry.push(("error", json!(error)));
        audit(entry)?;
        return Ok(ApplyResult { ok: false, manual, error });
    }
    let reloaded;
    let fleet = if dirty {
        reloaded = config::load_fleet()?;
        &reloaded
    } else {
        fleet
    };
    // 回读：只核对新增角色中带自动处理器的组件；只由人工完成的组件不阻止写入声明。
    let candidate = candidate(&proposed, &plan);
    let automatic: Vec<&String> = add
        .iter()
        .filter(|role| {
            catalog.role(role).is_some_and(|r| r.components.iter().any(|c| catalog.component(c).is_some_and(|s| automatic(INSTALLERS, &s.handler))))
        })
        .collect();
    let with_candidate = replaced(&replaced(devices, proposed.clone()), candidate);
    let found = roles::evaluate(fleet, &with_candidate, Some(&[name.to_string()]), true)?;
    let problems: Vec<String> = found
        .iter()
        .filter(|f| automatic.iter().any(|r| **r == f.role) && (f.state == "missing" || f.state == "blocked"))
        .map(|f| format!("{}/{}：{}", f.role, f.check, f.detail))
        .collect();
    if !problems.is_empty() {
        let error = format!("回读未通过：{}", problems.join("；"));
        let mut entry = base(&done);
        entry.push(("error", json!(error)));
        audit(entry)?;
        return Ok(ApplyResult { ok: false, manual, error });
    }
    for line in write(fleet, name, &plan.after, &device.form, workspace)? {
        log(&line);
    }
    let mut entry = base(&done);
    entry.push(("manual", json!(manual)));
    audit(entry)?;
    Ok(ApplyResult { ok: true, manual, error: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_zlib() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_eq!(mount_name("/home/a/work"), "hf-workspace-256af889");
    }
}
