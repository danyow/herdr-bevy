//! 桌面使用方角色：
//! 专用密钥只能转发已授权的服务端口，不能登录 shell。

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

use crate::config::{self, Fleet};
use crate::paths;
use crate::services::{self, Service};

pub const ROLE: &str = "desktop-client";
pub const KEY_NAME: &str = "hf-desktop-client";
const TERMINAL_ROLE: &str = "desktop-terminal-client";
const TERMINAL_KEY: &str = "hf-desktop-terminal-client";
const DESKTOP_SERVICES: [&str; 2] = ["chromium", "android"];
const ADMIN_ROLES: [&str; 2] = ["controller", "temp-controller"];

/// 桌面和网页终端分别使用专用密钥。同一设备可以同时持有两把密钥。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Desktop,
    Terminal,
}

impl Access {
    fn for_service(svc: &Service) -> Self {
        if svc.kind == "terminal" { Self::Terminal } else { Self::Desktop }
    }

    fn role(self) -> &'static str {
        match self { Self::Desktop => ROLE, Self::Terminal => TERMINAL_ROLE }
    }

    fn key_name(self) -> &'static str {
        match self { Self::Desktop => KEY_NAME, Self::Terminal => TERMINAL_KEY }
    }

    fn key_path(self) -> PathBuf {
        paths::home().join(".ssh").join(self.key_name())
    }
}

/// 桌面服务：内置的两项，加上 roles.d 的角色声明的（desktop_services）。
fn is_desktop(service: &str) -> bool {
    DESKTOP_SERVICES.contains(&service) || crate::role_overlay::current().roles.iter().any(|r| r.desktop_services.iter().any(|s| s == service))
}

/// 节点声明的角色。
fn declared(fleet: &Fleet, name: &str) -> BTreeSet<String> {
    let roles = fleet.host(name).and_then(|h| h.raw.get("roles"));
    match roles {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => BTreeSet::new(),
    }
}

fn client(fleet: &Fleet, name: &str, access: Access) -> bool {
    let roles = declared(fleet, name);
    roles.contains(access.role()) && !roles.contains("controller")
        && (access == Access::Terminal || !ADMIN_ROLES.iter().any(|r| roles.contains(*r)))
}

/// [role_params.<设备>.desktop-client].services；未登记时为 None，格式不对时报错（listed）。
fn listed(fleet: &Fleet, device: &str, access: Access) -> Result<Option<Vec<String>>, String> {
    let role = access.role();
    let params = fleet.raw.get("role_params").filter(|v| config::truthy(v)).and_then(|v| v.get(device)).filter(|v| config::truthy(v)).and_then(|v| v.get(role));
    let Some(Value::Object(params)) = params else { return Ok(None) };
    let Some(value) = params.get("services") else { return Ok(None) };
    match value {
        Value::Array(items) if items.iter().all(|i| i.as_str().is_some_and(|s| !s.is_empty())) => {
            Ok(Some(items.iter().filter_map(Value::as_str).map(str::to_string).collect()))
        }
        _ => {
            let sample = if access == Access::Terminal { "vps-east/chromium-terminal" } else { "ctl-a/web" };
            Err(format!("role_params.{device}.{role}.services 须为服务键列表，例如 [\"{sample}\"]"))
        }
    }
}

/// 设备可以转发的服务（granted，非严格：登记了不存在的服务时忽略）。
/// granted(strict=…)：strict 为真时，登记了不存在的服务直接报错。
fn granted_with(fleet: &Fleet, device: &str, access: Access, strict: bool) -> Result<Vec<Service>, String> {
    let Some(names) = listed(fleet, device, access)? else {
        // 可执行 shell 的权限必须逐项显式登记。
        if access == Access::Terminal {
            return Ok(vec![]);
        }
        return Ok(services::services(fleet).into_iter().filter(|s| is_desktop(&s.name)).collect());
    };
    let mut result: Vec<Service> = Vec::new();
    for name in names {
        match services::find(fleet, &name) {
            Ok(svc) if Access::for_service(&svc) == access => {
                if !result.iter().any(|s| s.key() == svc.key()) {
                    result.push(svc);
                }
            }
            Ok(_) if strict => return Err(format!("role_params.{device}.{}.services 中的 {name} 不适用此角色", access.role())),
            Err(_) if strict => return Err(format!("role_params.{device}.{}.services 中的 {name} 不是已登记的服务", access.role())),
            _ => {}
        }
    }
    Ok(result)
}

/// 普通使用方只做端口转发时，目标上是否有授权给它的这个服务端口（permits）。
pub fn permits(fleet: &Fleet, source: &str, target: &str, port: i64) -> bool {
    [Access::Desktop, Access::Terminal].into_iter().any(|access| {
        client(fleet, source, access) && granted_with(fleet, source, access, false)
            .is_ok_and(|list| list.iter().any(|s| s.node == target && s.port == port))
    })
}

/// 这次转发是否改用专用密钥：服务在本机的授权名单里（restricted）。
pub fn restricted(fleet: &Fleet, svc: &Service) -> bool {
    let access = Access::for_service(svc);
    let source = config::load_node().name;
    client(fleet, &source, access) && access.key_path().is_file()
        && granted_with(fleet, &source, access, false).is_ok_and(|list| list.iter().any(|s| s.key() == svc.key()))
}

/// 非长期控制端打开独立终端时，必须使用已下发的专用密钥。
pub fn require_terminal(fleet: &Fleet, svc: &Service) -> Result<(), String> {
    if svc.kind == "terminal" {
        let node = config::load_node();
        if !(node.controller && declared(fleet, &node.name).contains("controller")) && !restricted(fleet, svc) {
            return Err(format!("{} 需要已应用的 {TERMINAL_ROLE} 角色及该服务的授权", svc.display_key()));
        }
    }
    Ok(())
}

pub fn ssh_options(svc: &Service) -> Vec<String> {
    vec![
        "-i".into(),
        Access::for_service(svc).key_path().to_string_lossy().into_owned(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "IdentityAgent=none".into(),
        "-o".into(),
        "ControlPath=none".into(),
    ]
}

/// 仅网页终端用自己的身份替换常规 SSH 密钥。
pub(crate) fn terminal_identity(fleet: &Fleet, svc: &Service) -> Option<PathBuf> {
    (svc.kind == "terminal" && restricted(fleet, svc)).then(|| Access::Terminal.key_path())
}

// ---- 授权与撤销 ----

fn keygen(access: Access) -> String {
    let key = access.key_name();
    format!("k=\"$HOME/.ssh/{key}\"; umask 077; mkdir -p \"$HOME/.ssh\"; \
[ -f \"$k\" ] || ssh-keygen -q -t ed25519 -N \"\" -C {key} -f \"$k\" || exit 1; cut -d\" \" -f1,2 \"$k.pub\"")
}

fn public_key_ok(text: &str) -> bool {
    regex::Regex::new(r"^ssh-ed25519 [A-Za-z0-9+/]+={0,2}$").unwrap().is_match(text)
}

/// 按宿主机列出这台设备可转发的端口（targets，严格）；按宿主机名排序，端口去重后升序。
fn targets(fleet: &Fleet, device: &str, access: Access) -> Result<Vec<(String, Vec<i64>)>, String> {
    let mut hosts: std::collections::BTreeMap<String, BTreeSet<i64>> = std::collections::BTreeMap::new();
    for svc in granted_with(fleet, device, access, true)? {
        hosts.entry(svc.node.clone()).or_default().insert(svc.port);
    }
    Ok(hosts.into_iter().map(|(h, p)| (h, p.into_iter().collect())).collect())
}

/// 清理时包含所有对应端口的已登记宿主机，旧名单里的主机仍可找到。
fn cleanup_hosts(fleet: &Fleet, device: &str, access: Access) -> Result<Vec<String>, String> {
    let mut hosts: BTreeSet<String> =
        services::services(fleet).into_iter().filter(|s| {
            if access == Access::Terminal { services::configured_terminal_port(fleet, s).is_some() } else { is_desktop(&s.name) }
        }).map(|s| s.node).collect();
    hosts.extend(granted_with(fleet, device, access, false)?.into_iter().map(|s| s.node));
    Ok(hosts.into_iter().collect())
}

/// 去掉首尾空白。
fn strip(text: &str) -> &str {
    crate::devcall::strip(text)
}

fn public_key(output: &str) -> Result<String, String> {
    for line in crate::devcall::splitlines(output).into_iter().rev() {
        if public_key_ok(strip(line)) {
            return Ok(strip(line).to_string());
        }
    }
    Err("没有读到桌面专用公钥".into())
}

fn authorized_line(public: &str, device: &str, ports: &[i64], access: Access) -> Result<String, String> {
    if !public_key_ok(public) {
        return Err("桌面专用公钥无效".into());
    }
    if !regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").unwrap().is_match(device) || ports.is_empty() {
        return Err("设备名或桌面端口无效".into());
    }
    let opens: Vec<String> = ports.iter().map(|p| format!("permitopen=\"127.0.0.1:{p}\"")).collect();
    // restrict 不阻止执行命令，必须用强制命令让任何会话立即结束；ssh -N 不开会话，不受影响。
    Ok(format!("restrict,port-forwarding,command=\"/bin/false\",{} {public} {}:{device}", opens.join(","), access.key_name()))
}

/// 转义正则里的特殊字符。
fn re_escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// 原子替换 authorized_keys，只改这台设备的受管行。
fn update_script(device: &str, line: Option<&str>, access: Access) -> String {
    let q = crate::work::shell_quote;
    let pattern = q(&format!(" {}:{}$", access.key_name(), re_escape(device)));
    let append = match line.filter(|l| !l.is_empty()) {
        Some(l) => format!("printf \"%s\\n\" {} >> \"$t\"; ", q(l)),
        None => String::new(),
    };
    format!(
        "set -eu; umask 077; mkdir -p \"$HOME/.ssh\"; f=\"$HOME/.ssh/authorized_keys\"; \
         [ ! -L \"$f\" ] || {{ echo \"authorized_keys 是符号链接，未修改\" >&2; exit 3; }}; touch \"$f\"; \
         t=$(mktemp \"$HOME/.ssh/.hf-desktop.XXXXXX\"); trap 'rm -f \"$t\"' EXIT; cp -p \"$f\" \"$t\"; \
         grep -v -- {pattern} \"$f\" > \"$t\" || [ $? -eq 1 ]; {append}mv -f \"$t\" \"$f\"; trap - EXIT"
    )
}

type Log<'a> = &'a dyn Fn(&str);

fn run(fleet: &Fleet, host: &str, script: &str, log: Log) -> Result<bool, String> {
    crate::role_handlers::run_on_node(fleet, host, script, None, 30, log).map_err(|e| e.text().to_string())
}

/// 在使用方生成专用密钥，到各宿主机写入只能转发授权端口的公钥行。
pub(crate) fn install(fleet: &Fleet, device: &str, machine: &str, log: Log, access: Access) -> Result<bool, String> {
    let role = access.role();
    let wanted = targets(fleet, device, access)?;
    if wanted.is_empty() {
        return Err(format!("{device} 没有可授权的服务，请核对 role_params.{device}.{role}.services"));
    }
    let (code, output) = crate::provision::sh(machine, &keygen(access), 30)?;
    if code != 0 {
        log(&output);
        return Ok(false);
    }
    let public = public_key(&output)?;
    let mut done: Vec<&str> = Vec::new();
    let result = (|| -> Result<(), String> {
        for (host, ports) in &wanted {
            let script = update_script(device, Some(&authorized_line(&public, device, ports, access)?), access);
            if !run(fleet, host, &script, log)? {
                return Err(format!("无法在 {host} 写入桌面授权"));
            }
            done.push(host);
            let shown: Vec<String> = ports.iter().map(|p| p.to_string()).collect();
            log(&format!("已授权 {host}：只能转发端口 {}", shown.join(", ")));
        }
        Ok(())
    })();
    if let Err(e) = result {
        // 部分宿主机失败时撤回已写入的授权，避免留下声明之外的权限。
        for host in &done {
            run(fleet, host, &update_script(device, None, access), log)?;
        }
        return Err(e);
    }
    // 名单收窄后，撤下其余宿主机上这台设备的旧授权。
    for host in cleanup_hosts(fleet, device, access)? {
        if !wanted.iter().any(|(h, _)| *h == host) && !run(fleet, &host, &update_script(device, None, access), log)? {
            log(&format!("警告：没能确认 {host} 上没有这台设备的旧桌面授权，恢复连接后请重新应用 {role}"));
        }
    }
    Ok(true)
}

/// 先撤下各宿主机上的授权，全部成功后再删除专用密钥。
pub(crate) fn remove(fleet: &Fleet, device: &str, machine: &str, log: Log, access: Access) -> Result<bool, String> {
    let mut ok = true;
    for host in cleanup_hosts(fleet, device, access)? {
        ok = run(fleet, &host, &update_script(device, None, access), log)? && ok;
    }
    if !ok {
        return Ok(false); // 授权未撤销完时保留声明和密钥，便于重试。
    }
    let key = access.key_name();
    let cmd = format!("rm -f \"$HOME/.ssh/{key}\" \"$HOME/.ssh/{key}.pub\"");
    let (code, output) = crate::provision::sh(machine, &cmd, 30)?;
    if !output.is_empty() {
        log(&output);
    }
    Ok(code == 0)
}
