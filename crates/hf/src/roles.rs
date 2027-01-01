//! 舰队角色规则：角色定义、声明校验与核对。
//!
//! 核对只读。订阅、DERP、EasyTier 与桌面服务状态的在线核对在 role_live.rs。

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet, Node};
use crate::role_catalog::{Catalog, py_str};
use crate::{hc, role_overlay, routes};

pub const FORMS: [&str; 3] = ["pc", "vps", "container"];
pub const STATES: [&str; 5] = ["ok", "drift", "missing", "unknown", "blocked"];
const MOUNT_TYPES: [&str; 2] = ["bind", "sshfs"];
const SOURCE_FIELDS: [&str; 5] = ["source", "paths", "mount", "via", "remote_paths"];
const CONSUMER_FIELDS: [&str; 6] = ["source", "paths", "mount", "via", "remote_paths", "sources"];
pub const CONTROL_ROLES: [&str; 2] = ["controller", "temp-controller"];
const BASE_ROLES: [&str; 2] = ["member", "ssh-target"];

pub fn state_label(state: &str) -> &'static str {
    match state {
        "ok" => "正常",
        "drift" => "偏差",
        "missing" => "缺失",
        "unknown" => "未知",
        "blocked" => "阻断",
        _ => "",
    }
}

pub fn level_label(level: &str) -> Option<&'static str> {
    Some(match level {
        "auto" => "自动",
        "confirm" => "逐项确认",
        "manual" => "人工",
        "audit" => "只审计",
        _ => return None,
    })
}

/// 一个角色的职责、约束和修复方式。
pub struct Role {
    pub name: &'static str,
    pub group: &'static str,
    pub summary: &'static str,
    pub features: &'static str,
    pub requires: &'static [&'static str],
    pub conflicts: &'static [&'static str],
    pub forms: &'static [&'static str],
    pub kinds: &'static [&'static str],
    pub level: &'static str,
    pub step: &'static str,
}

const HF: &[&str] = &["hf"];
const BOTH: &[&str] = &["hf", "ssh"];
const PC_VPS: &[&str] = &["pc", "vps"];

macro_rules! role {
    ($name:expr, $group:expr, $summary:expr, $features:expr, $requires:expr, $conflicts:expr, $forms:expr, $kinds:expr, $level:expr, $step:expr) => {
        Role { name: $name, group: $group, summary: $summary, features: $features, requires: $requires, conflicts: $conflicts, forms: $forms, kinds: $kinds, level: $level, step: $step }
    };
}

pub const ROLES: &[Role] = &[
    role!("member", "基础", "HB 受管节点", "join node config set status doctor shell hook", &[], &[], &[], HF, "auto", "hb fleet provision <机器>"),
    role!("ssh-target", "基础", "纯 SSH 主机", "ssh_hosts route open", &[], &[], &[], &["ssh"], "manual", "核对并登记主机公钥"),
    role!("controller", "控制", "长期控制端", "promote demote fleet board daemon mirror trust", &["member", "secrets"], &["temp-controller"], &[], HF, "confirm", "hb fleet promote <机器>"),
    role!("temp-controller", "控制", "临时控制端，计划退役，不持有机密", "promote demote fleet board daemon mirror trust", &["member"], &["controller"], &[], HF, "confirm", "hb fleet promote <机器>"),
    role!("secrets", "控制", "持有 age 私钥，可自动获得 SSH 运维私钥", "secret", &["member"], &[], &[], HF, "manual", "从可信位置人工复制 age 私钥"),
    role!("backup", "控制", "执行异地备份", "backup", &["controller"], &[], &[], HF, "confirm", "配置 [backup].targets 后运行 hb backup push"),
    role!("workstation", "工作", "人使用的工作机", "herdr session naming restore keep", &["member"], &[], &[], HF, "confirm", "hb fleet install-herdr <机器>"),
    role!("workspace", "工作", "提供项目目录", "workspace", &[], &[], &[], BOTH, "manual", "恢复项目目录或挂载"),
    role!("mobile", "工作", "手机等外部发起端，只能 SSH 登录工作站", "ssh external", &[], &[], &[], &[], "manual", "hb ssh external add <名称> --role mobile --public-key <文件>"),
    role!("agent-sub", "Agent", "直接登录订阅的 agent", "claude codex launch hooks", &["member"], &["agent-custom"], &[], HF, "manual", "安装 CLI 后由人完成登录"),
    role!("agent-custom", "Agent", "自带认证的 agent，临时身份，不由舰队管理 Key", "claude codex launch hooks", &["member"], &["agent-sub"], &[], HF, "manual", "CLI 的接入配置由人自行维护"),
    role!("agent-skills", "Agent", "为各 agent 安装 hb、hc、herdr 技能手册", "skill spawn", &["member"], &[], &[], HF, "auto", "hb skill install"),
    role!("agent-rules", "Agent", "按工作区建出项目入口目录并下发定制 AGENTS.md", "rules", &["member"], &[], &[], HF, "confirm", "hb rules status 预览后 hb rules sync"),
    role!("github-cli", "Agent", "GitHub CLI（gh），供人和 agent 登记 Issue、处理 PR", "gh", &["member"], &[], &[], HF, "auto", "hb role init <设备> 安装 gh，再由人在设备上运行 gh auth login"),
    role!("workspace-mount", "Agent", "工作区挂载到本地", "sshfs bind", &[], &["workspace-hc"], &[], HF, "confirm", "恢复工作区挂载"),
    role!("workspace-hc", "Agent", "工作区只能经 hc 访问", "hc exec file run", &[], &["workspace-mount"], &[], HF, "confirm", "在本设备配置到工作区的 hc machine"),
    role!("tailnet", "网络", "接入 Tailscale", "tailscale expose", &[], &[], &[], BOTH, "confirm", "hb tailscale up <机器>"),
    role!("tailnet-derp", "网络", "自建 DERP，提供可达的 STUN 与稳定中转", "derp", &[], &[], PC_VPS, BOTH, "confirm", "hb role change <设备> --add tailnet-derp"),
    role!("easytier", "网络", "EasyTier 备用组网，Tailscale 打洞失效时的 P2P 通道", "easytier", &[], &[], PC_VPS, BOTH, "confirm", "hb role change <设备> --add easytier"),
    role!("mesh-exit", "网络", "内网出口：没有公网地址的设备经 EasyTier 给舰队电脑当代理出口", "clash publish", &["member", "easytier"], &[], &["pc"], HF, "confirm", "hb role change <设备> --add mesh-exit"),
    role!("tailnet-connector", "网络", "内网 App Connector", "clash.networks", &["tailnet"], &[], &[], BOTH, "manual", "在 Tailscale 后台核对 Connector"),
    role!("clash-client", "网络", "受管 Clash", "clash", &[], &[], &[], BOTH, "confirm", "hb clash verify <设备>，确认后 apply"),
    // 线路的 requires_role = "wg-peer" 以它为条件：没有这个角色的设备不会把那条线路当候选，也不会白等超时。
    role!("wg-peer", "网络", "持有到中转 VPS 的 WireGuard 隧道，能走声明了 requires_role = \"wg-peer\" 的线路", "route", &[], &[], &[], BOTH, "manual", "在隧道另一端的 VPS 上签发这台设备的 WireGuard 配置，再在设备上启用 wg-quick"),
    role!("jump", "网络", "固定保底跳板，只负责 SSH 转发", "jump-relay via ssh-forward", &[], &[], PC_VPS, BOTH, "confirm", "核对跳板策略和转发授权"),
    role!("transit", "网络", "允许参与线路优化的中转设备", "via latency", &[], &[], PC_VPS, BOTH, "confirm", "核对跳板策略和转发授权"),
    role!("latency-probe", "网络", "参与延迟矩阵", "latency", &[], &[], &[], BOTH, "confirm", "hb latency prepare"),
    role!("docker-host", "容器", "承载容器", "service container_hosts", &[], &[], &[], BOTH, "manual", "安装或恢复 Docker"),
    // 小盘 VPS 的磁盘维护：日志上限、每周清理缓存与旧镜像。参数在 [role_params.<设备>.disk-care]。
    role!("disk-care", "基础", "磁盘维护：限制日志总量，每周清理缓存和旧镜像", "role", &[], &[], PC_VPS, HF, "auto", "hb role init <设备>"),
    role!("desktop-client", "工作", "可打开舰队桌面，只能转发桌面端口", "open", &["member"], &[], &[], HF, "confirm", "hb role change <设备> --add desktop-client"),
    // 已登记的网页桌面可以直接声明扩展能力，沿用宿主机的现有部署方式。
    role!("desktop-tools", "工作", "提供网页终端和桌面分辨率设置", "open", &[], &[], &[], BOTH, "safe", "hb role change <设备> --add desktop-tools"),
    role!("desktop-terminal-client", "工作", "可打开显式授权的网页终端", "open", &["member"], &[], &[], HF, "confirm", "hb role change <设备> --add desktop-terminal-client"),
    role!("desktop", "服务", "Chromium 工作桌面", "service open deploy/chromium", &[], &[], &[], BOTH, "confirm", "hb service start <节点>/chromium"),
    role!("android", "服务", "Waydroid 桌面", "open services", &["docker-host"], &[], &[], BOTH, "manual", "按重装手册恢复 Waydroid"),
    role!("tailnet-gateway", "网络", "局域网 Tailnet 网关，手机同网时经它直连", "clash publish", &["member"], &[], &["pc"], HF, "confirm", "hb role change <设备> --add tailnet-gateway"),
];

pub const PROFILES: [(&str, &[&str]); 2] = [
    ("desktop-sub-hc", &["desktop", "agent-sub", "workspace-hc"]),
    ("desktop-sub-mount", &["desktop", "agent-sub", "workspace-mount"]),
];

/// 内置角色。
pub fn builtin(name: &str) -> Option<&'static Role> {
    ROLES.iter().find(|r| r.name == name)
}

/// 内置角色与 roles.d 叠加的角色。
pub fn role(name: &str) -> Option<&'static Role> {
    builtin(name).or_else(|| role_overlay::current().roles.iter().map(|r| &r.role).find(|r| r.name == name))
}

/// 全部角色，叠加的排在内置之后。
pub fn all_roles() -> impl Iterator<Item = &'static Role> {
    ROLES.iter().chain(role_overlay::current().roles.iter().map(|r| &r.role))
}

/// 全部方案，叠加的排在内置之后。
pub fn all_profiles() -> impl Iterator<Item = role_overlay::Profile> {
    PROFILES.iter().copied().chain(role_overlay::current().profiles.iter().copied())
}

/// 与某个角色互斥的角色。叠加角色声明的冲突按双向处理，从内置角色一侧看也冲突。
pub fn conflicts(role: &Role) -> Vec<&'static str> {
    let mut out = role.conflicts.to_vec();
    for other in &role_overlay::current().roles {
        if other.role.conflicts.contains(&role.name) && !out.contains(&other.role.name) {
            out.push(other.role.name);
        }
    }
    out
}

/// 草案中的一台设备及其推导结果。
#[derive(Clone, Debug)]
pub struct Device {
    pub name: String,
    pub form: String,
    pub kind: String,
    pub roles: Vec<String>,
    pub unconfirmed: Vec<String>,
    pub hc: String,
    pub workspace: Map<String, Value>,
    pub effective: Vec<String>,
}

impl Device {
    pub fn has(&self, role: &str) -> bool {
        self.effective.iter().any(|r| r == role)
    }
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name, "form": self.form, "kind": self.kind, "roles": self.roles, "unconfirmed": self.unconfirmed,
            "hc": self.hc, "workspace": Value::Object(self.workspace.clone()), "effective": self.effective,
        })
    }
}

/// 扩展的核对项附带的初始化步骤，由 `hb role init` 执行。
#[derive(Clone, Copy, Debug)]
pub struct InitStep {
    /// `ext:<扩展>/<id>`
    pub step: &'static str,
    pub label: &'static str,
    /// auto 或 confirm
    pub level: &'static str,
}

/// 出现过的扩展步骤：步骤名在各处以 'static 引用传递，同一步只登记一次。
static EXT_STEPS: std::sync::Mutex<Vec<InitStep>> = std::sync::Mutex::new(Vec::new());

impl InitStep {
    pub fn extension(step: &str, label: &str, level: &str) -> InitStep {
        let level = if level == "auto" { "auto" } else { "confirm" };
        let mut known = EXT_STEPS.lock().unwrap_or_else(|e| e.into_inner());
        let leak = |text: &str| -> &'static str { Box::leak(text.to_string().into_boxed_str()) };
        if let Some(old) = known.iter_mut().find(|s| s.step == step) {
            if old.label != label {
                old.label = leak(label);
            }
            old.level = level;
            return *old;
        }
        let new = InitStep { step: leak(step), label: leak(label), level };
        known.push(new);
        new
    }
    fn known(step: &str) -> Option<InitStep> {
        EXT_STEPS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|s| s.step == step).copied()
    }
}

/// 一条核对结果。
#[derive(Clone, Debug)]
pub struct Finding {
    pub device: String,
    pub role: String,
    pub check: String,
    pub state: String,
    pub detail: String,
    pub level: String,
    pub step: String,
    /// 以下两项只有扩展的核对项才有。
    pub init: Option<InitStep>,
    pub excess: Option<Excess>,
}

impl Finding {
    pub fn new(device: &str, role: &str, check: &str, state: &str, detail: &str, level: &str, step: &str) -> Finding {
        Finding { device: device.into(), role: role.into(), check: check.into(), state: state.into(), detail: detail.into(), level: level.into(), step: step.into(), init: None, excess: None }
    }
    pub fn to_json(&self) -> Value {
        let mut row = json!({"device": self.device, "role": self.role, "check": self.check, "state": self.state, "detail": self.detail, "level": self.level, "step": self.step});
        if let Some(init) = &self.init {
            row["init"] = json!({"id": init.step, "label": init.label, "level": init.level});
        }
        row
    }
}

pub type Devices = Vec<Device>;

pub fn find<'a>(devices: &'a Devices, name: &str) -> Option<&'a Device> {
    devices.iter().find(|d| d.name == name)
}

pub fn declared_roles(raw: &Map<String, Value>) -> Vec<String> {
    crate::apply::declared_roles(raw)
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

/// 消费方接入的全部工作区来源（新写法 workspace.sources；旧写法把唯一来源写在顶层）。
pub fn workspace_sources(workspace: &Map<String, Value>) -> Vec<Map<String, Value>> {
    if let Some(Value::Array(items)) = workspace.get("sources") {
        return items.iter().filter_map(|i| i.as_object().cloned()).collect();
    }
    let legacy: Map<String, Value> = SOURCE_FIELDS.iter().filter_map(|k| workspace.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
    if legacy.is_empty() { vec![] } else { vec![legacy] }
}

/// 设备不再接入工作区时，仅移除消费方参数。
pub fn workspace_after(workspace: &Map<String, Value>, roles: &[String]) -> Map<String, Value> {
    if roles.iter().any(|r| r == "workspace-mount" || r == "workspace-hc") {
        return workspace.clone();
    }
    workspace.iter().filter(|(k, _)| !CONSUMER_FIELDS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// 补全基础角色和依赖。
pub fn expand(roles: &[String], kind: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![if kind == "hf" { "member" } else { "ssh-target" }.to_string()];
    let mut pending: std::collections::VecDeque<String> = roles.iter().cloned().collect();
    while let Some(name) = pending.pop_front() {
        if out.contains(&name) {
            continue;
        }
        if let Some(spec) = role(&name) {
            pending.extend(spec.requires.iter().map(|r| r.to_string()));
        }
        out.push(name);
    }
    out
}

fn strings(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => Ok(items.iter().map(|v| v.as_str().unwrap().to_string()).collect()),
        _ => Err("应为字符串数组".into()),
    }
}

fn str_list(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// 读取并校验角色草案，返回设备表和全部错误。
pub fn load_draft(path: &str, fleet: &Fleet) -> Result<(Devices, Vec<String>), String> {
    let shown = python_path(path);
    let text = std::fs::read_to_string(path).map_err(|e| format!("无法读取角色草案 {shown}：{}", crate::util::os_error(&e, Some(Path::new(&shown)))))?;
    let raw = config::parse_text(&text).map_err(|e| format!("无法读取角色草案 {shown}：{e}"))?;
    let Some(Value::Object(entries)) = raw.get("devices") else { return Err("角色草案缺少 [devices]".into()) };
    Ok(build_devices(&entries.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>(), fleet))
}

/// pathlib.Path 的规范写法：合并重复的斜杠，去掉末尾斜杠和 “.” 段。
fn python_path(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let lead = if path.starts_with("//") && !path.starts_with("///") { "//" } else if absolute { "/" } else { "" };
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    let body = parts.join("/");
    if body.is_empty() && lead.is_empty() { ".".into() } else { format!("{lead}{body}") }
}

/// 读取 fleet.toml 中已声明角色的设备。
pub fn load_declared(fleet: &Fleet) -> Result<(Devices, Vec<String>), String> {
    let entries = declared_entries(fleet);
    if entries.is_empty() {
        return Err("fleet.toml 还没有声明角色；请用 --draft 指定角色草案".into());
    }
    Ok(build_devices(&entries, fleet))
}

fn declared_entries(fleet: &Fleet) -> Vec<(String, Value)> {
    let fields = ["form", "roles", "profile", "unconfirmed", "workspace"];
    fleet
        .hosts()
        .filter(|h| h.raw.contains_key("roles") || h.raw.contains_key("profile"))
        .map(|h| {
            let entry: Map<String, Value> = fields.iter().filter_map(|k| h.raw.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
            (h.name.clone(), Value::Object(entry))
        })
        .collect()
}

/// 把声明解析成设备表，并返回全部校验错误。
pub fn build_devices(entries: &[(String, Value)], fleet: &Fleet) -> (Devices, Vec<String>) {
    let mut devices: Devices = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (name, entry) in entries {
        let Some(host) = fleet.host(name) else {
            errors.push(format!("{name}：不是舰队中已登记的设备"));
            continue;
        };
        let Some(entry) = entry.as_object() else {
            errors.push(format!("{name}：应为配置表"));
            continue;
        };
        let allowed = ["form", "roles", "profile", "unconfirmed", "hc", "workspace"];
        let mut unknown: Vec<&String> = entry.keys().filter(|k| !allowed.contains(&k.as_str())).collect();
        if !unknown.is_empty() {
            unknown.sort();
            errors.push(format!("{name}：未知字段 {}", unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
        let unconfirmed = match strings(entry.get("roles")).and_then(|_| strings(entry.get("unconfirmed"))) {
            Ok(u) => u,
            Err(e) => {
                errors.push(format!("{name}：角色字段{e}"));
                continue;
            }
        };
        if let Some(profile) = entry.get("profile") {
            let known = profile.as_str().is_some_and(|p| all_profiles().any(|(n, _)| n == p));
            if !known {
                errors.push(format!("{name}：未知 profile {}", py_str(profile)));
            }
        }
        let roles = declared_roles(entry);
        let kind = if fleet.node(name).is_some() { "hf" } else { "ssh" };
        let workspace = match entry.get("workspace") {
            None => Map::new(),
            Some(Value::Object(w)) => w.clone(),
            Some(_) => {
                errors.push(format!("{name}：workspace 应为配置表"));
                Map::new()
            }
        };
        let hc = entry.get("hc").filter(|v| config::truthy(v)).map(py_str).unwrap_or_else(|| host.hc().to_string());
        devices.push(Device {
            name: name.clone(),
            form: entry.get("form").map(py_str).unwrap_or_default(),
            kind: kind.into(),
            effective: expand(&roles, kind),
            roles,
            unconfirmed,
            hc,
            workspace,
        });
    }
    for device in &devices {
        errors.extend(validate(device, &devices, fleet).into_iter().map(|t| format!("{}：{t}", device.name)));
    }
    (devices, errors)
}

/// 使用 agent CLI 的角色，按判断先后排列；roles.d 里带 CLI 组件的角色也算。
pub fn agent_roles() -> Vec<&'static str> {
    let cli = |spec: &crate::role_catalog::RoleSpec| spec.components.iter().any(|c| AGENT_CLIS.iter().any(|t| *c == format!("{t}-cli")));
    let overlay = role_overlay::current();
    let extra = overlay.roles.iter().zip(&overlay.specs).filter(|(_, spec)| cli(spec)).map(|(extra, _)| extra.role.name);
    ["agent-sub"].into_iter().chain(extra).chain(["agent-custom"]).collect()
}

/// 校验单台设备的声明，不访问网络。
pub fn validate(device: &Device, devices: &Devices, fleet: &Fleet) -> Vec<String> {
    let mut errors = Vec::new();
    if !FORMS.contains(&device.form.as_str()) {
        errors.push(format!("form 应为 {}", FORMS.join(" / ")));
    }
    let unknown: Vec<&str> = device.roles.iter().filter(|r| role(r).is_none()).map(String::as_str).collect();
    if !unknown.is_empty() {
        errors.push(format!("未知角色 {}", unknown.join(", ")));
    }
    let extra: Vec<&str> = device.unconfirmed.iter().filter(|r| !device.roles.contains(r)).map(String::as_str).collect();
    if !extra.is_empty() {
        errors.push(format!("unconfirmed 不在 roles 中：{}", extra.join(", ")));
    }
    for name in &device.effective {
        let Some(spec) = role(name) else { continue };
        if !spec.kinds.contains(&device.kind.as_str()) {
            errors.push(format!("{name} 不适用于 {} 接入", device.kind));
        }
        if !spec.forms.is_empty() && !spec.forms.contains(&device.form.as_str()) {
            errors.push(format!("{name} 不适用于 {} 形态", device.form));
        }
        for other in conflicts(spec) {
            if device.has(other) && name.as_str() < other {
                errors.push(format!("{name} 与 {other} 互斥"));
            }
        }
    }
    if device.has("desktop") && device.form != "container" && !device.has("docker-host") {
        errors.push("desktop 需要容器形态或 docker-host".into());
    }
    if device.form == "container" && device.roles.iter().any(|r| r == "docker-host") {
        errors.push("容器不能声明 docker-host".into());
    }
    let agents = agent_roles();
    if device.has("agent-skills") && !agents.iter().any(|r| device.has(r)) {
        let (last, rest) = agents.split_last().unwrap();
        errors.push(format!("agent-skills 需要 {} 或 {last}", rest.join("、")));
    }
    if device.has("agent-rules") && !device.has("workspace-hc") {
        errors.push("agent-rules 目前需要 workspace-hc（workspace-mount 设备的项目目录已在本地）".into());
    }
    errors.extend(validate_workspace(device, devices, fleet));
    errors
}

fn validate_workspace(device: &Device, devices: &Devices, fleet: &Fleet) -> Vec<String> {
    let mut errors = Vec::new();
    let workspace = &device.workspace;
    let consumer: Vec<&str> = ["workspace-mount", "workspace-hc"].into_iter().filter(|r| device.has(r)).collect();
    if device.has("workspace") && !workspace.get("provides").is_some_and(config::truthy) {
        errors.push("workspace 角色需要 workspace.provides".into());
    }
    if consumer.is_empty() {
        if ["source", "paths", "mount", "via", "sources"].iter().any(|k| workspace.contains_key(*k)) {
            errors.push("声明了工作区接入参数，但没有 workspace-mount 或 workspace-hc".into());
        }
        return errors;
    }
    if let Some(items) = workspace.get("sources") {
        if SOURCE_FIELDS.iter().any(|k| workspace.contains_key(*k)) {
            errors.push("workspace.sources 与顶层 source/via/paths 不能同时使用".into());
        }
        let ok = items.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_object));
        if !ok {
            errors.push("workspace.sources 应为非空的来源表数组".into());
            return errors;
        }
    }
    let mut sources = workspace_sources(workspace);
    if sources.is_empty() {
        sources.push(Map::new());
    }
    for (index, item) in sources.iter().enumerate() {
        let label = if workspace.contains_key("sources") { format!("workspace.sources[{index}]") } else { "workspace".into() };
        errors.extend(validate_source(item, &consumer, device, devices, fleet).into_iter().map(|e| format!("{label}.{e}")));
    }
    for key in ["source", "via"] {
        let values: Vec<&str> = sources.iter().filter_map(|i| i.get(key).and_then(Value::as_str)).collect();
        let unique: std::collections::BTreeSet<&str> = values.iter().copied().collect();
        if values.len() != unique.len() {
            errors.push(format!("workspace.sources 中的 {key} 不能重复"));
        }
    }
    if consumer.contains(&"workspace-mount") {
        let paths: Vec<String> = sources.iter().flat_map(|i| str_list(i.get("paths"))).collect();
        let unique: std::collections::BTreeSet<&String> = paths.iter().collect();
        if paths.len() != unique.len() {
            errors.push("workspace.sources 中的挂载路径不能重复".into());
        }
    }
    errors
}

fn validate_source(item: &Map<String, Value>, consumer: &[&str], device: &Device, devices: &Devices, fleet: &Fleet) -> Vec<String> {
    let mut errors = Vec::new();
    let target = item.get("source").and_then(Value::as_str).and_then(|s| find(devices, s));
    if !target.is_some_and(|t| t.has("workspace")) {
        errors.push("source 应指向带 workspace 角色的设备".into());
    }
    let paths_ok = item
        .get("paths")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty() && a.iter().all(|p| p.as_str().is_some_and(|p| p.starts_with('/'))));
    if !paths_ok {
        errors.push("paths 应为绝对路径数组".into());
    }
    if consumer.contains(&"workspace-mount") {
        let mount = item.get("mount").and_then(Value::as_str);
        if !mount.is_some_and(|m| MOUNT_TYPES.contains(&m)) {
            errors.push(format!("mount 应为 {}", MOUNT_TYPES.join(" / ")));
        } else if mount == Some("bind") {
            if let Some(t) = target {
                if physical_host(fleet, &device.name) != physical_host(fleet, &t.name) {
                    errors.push("mount：bind 挂载要求与工作区来源在同一宿主机".into());
                }
            }
        }
    }
    if consumer.contains(&"workspace-hc") && !item.get("via").is_some_and(Value::is_string) {
        errors.push("via 未设置（workspace-hc 需要本设备上的 hc 机器名）".into());
    }
    errors
}

/// 沿容器归属找到实际宿主机。
pub fn physical_host(fleet: &Fleet, name: &str) -> String {
    let mut seen = vec![name.to_string()];
    let mut name = name.to_string();
    loop {
        let placed = fleet.container_hosts.iter().find(|(c, _)| *c == name).map(|(_, h)| h.clone()).filter(|h| !h.is_empty());
        let parent = placed.or_else(|| fleet.host(&name).and_then(|h| h.raw.get("parent")).filter(|v| config::truthy(v)).map(py_str)).unwrap_or_default();
        if parent.is_empty() || seen.contains(&parent) {
            return name;
        }
        seen.push(parent.clone());
        name = parent;
    }
}

// ---- 在线探测 ----

pub const FIND: &str = r#"
hf_find() {
  for p in "$HOME/.local/bin/$1" "$HOME/.cargo/bin/$1" /opt/homebrew/bin/$1 /usr/local/bin/$1 /usr/bin/$1; do
    if [ -x "$p" ]; then echo "$p"; return 0; fi
  done
  command -v "$1" 2>/dev/null
}
hf_ver() { p=$(hf_find "$1") && [ -n "$p" ] && "$p" --version 2>/dev/null | head -1 | tr -d '"\\'; }
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
"#;

/// agent 角色必装的 CLI；安装与“能否自更新”的判定在 agent-cli.sh。
pub const AGENT_CLIS: [&str; 4] = ["claude", "codex", "agy", "dsh"];
/// 只能用 npm 安装的 CLI。
const NPM_CLIS: [&str; 1] = ["dsh"];
pub const AGENT_CLI: &str = include_str!("../assets/agent-cli.sh");

/// 逐个安装 CLI，一个失败不影响其他，最后按是否全部成功退出。
pub fn agent_cli_script(tools: &[&str]) -> String {
    let mut out = format!("{AGENT_CLI}rc=0\n");
    for tool in tools {
        // 退出码 3 表示缺少前置条件（例如没有 npm），记为人工项，不挡住其他 CLI 和后续步骤。
        out.push_str(&format!("hf_cli_install {tool} || {{ [ $? = 3 ] || rc=1; }}\n"));
    }
    out.push_str("exit $rc\n");
    out
}

/// disk-care 清理脚本的版本，与 deploy/disk-care/clean.sh 第二行的 “# hf-disk-care <版本>” 一致。
pub const DISK_CARE_VERSION: &str = "1";
pub const DISK_CARE_JOURNAL: &str = "300M";

/// [role_params.<设备>.disk-care]：journal_max（日志上限，默认 300M）、images（只清理这些仓库的旧镜像，默认不清理镜像）。
pub fn disk_care_params(fleet: &Fleet, device: &str) -> Result<(String, Vec<String>), String> {
    let params = fleet.raw.get("role_params").and_then(Value::as_object).and_then(|r| r.get(device)).and_then(Value::as_object)
        .and_then(|d| d.get("disk-care")).and_then(Value::as_object);
    let journal = params.and_then(|p| p.get("journal_max")).filter(|v| config::truthy(v)).map(py_str)
        .unwrap_or_else(|| DISK_CARE_JOURNAL.to_string());
    let images = match params.and_then(|p| p.get("images")) {
        None => vec![],
        Some(Value::Array(items)) if items.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())) => {
            items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
        }
        Some(_) => return Err("role_params 的 disk-care.images 必须是镜像仓库名列表".into()),
    };
    Ok((journal, images))
}

/// 按需启动的安卓服务的 systemd 单元名；没有按需启动的安卓服务时返回空。
pub fn android_on_demand_unit(fleet: &Fleet, device: &str) -> String {
    let item = fleet.host(device).and_then(|n| n.raw.get("services")).and_then(Value::as_object)
        .and_then(|s| s.get("android")).and_then(Value::as_object);
    match item {
        Some(i) if i.get("lifecycle").and_then(Value::as_str) == Some("on_demand") && i.get("systemd_unit").is_some_and(config::truthy) => {
            py_str(&i["systemd_unit"])
        }
        _ => String::new(),
    }
}

const PROBE: &str = r#"
has() { if "$@" >/dev/null 2>&1; then echo yes; else echo no; fi; }
kv() { printf '%s=%s\n' "$1" "$2"; }
cfg="${XDG_CONFIG_HOME:-$HOME/.config}"
kv os "$(uname -s)"
kv hf "$(hf_ver hb)"
kv login_hf "$(env -i HOME="$HOME" USER="$(id -un)" PATH=/usr/bin:/bin "${SHELL:-/bin/sh}" -lc 'command -v hb' </dev/null 2>/dev/null | tail -1)"
kv hc "$(hf_ver hc)"
kv herdr "$(hf_ver herdr)"
kv uv "$(hf_ver uv)"
kv git "$(hf_ver git)"
kv node "$(sed -n 's/^name = "\(.*\)"$/\1/p' "$cfg/hb/node.toml" 2>/dev/null)"
kv controller "$(sed -n 's/^controller = \(.*\)$/\1/p' "$cfg/hb/node.toml" 2>/dev/null)"
kv docker "$(has docker version --format x)"
kv claude "$(has hf_find claude)"
kv codex "$(has hf_find codex)"
for t in claude codex agy dsh; do kv "cli_$t" "$(hf_cli_state "$t")"; done
kv npm "$(hf_cli_path npm >/dev/null && echo yes || echo no)"
kv claude_login "$([ -s "$HOME/.claude/.credentials.json" ] && echo yes || echo no)"
kv codex_login "$([ -s "$HOME/.codex/auth.json" ] && echo yes || echo no)"
kv claude_custom "$(grep -qE '"ANTHROPIC_(BASE_URL|AUTH_TOKEN|API_KEY)"' "$HOME/.claude/settings.json" 2>/dev/null && echo yes || echo no)"
kv codex_custom "$(grep -qE '^[[:space:]]*(model_provider|base_url)[[:space:]]*=' "$HOME/.codex/config.toml" 2>/dev/null && echo yes || echo no)"
kv age "$([ -f "$cfg/hb/age.key" ] && echo yes || echo no)"
if [ -f "$cfg/hb/age.key" ] && k=$(hf_find age-keygen); then kv age_pub "$("$k" -y "$cfg/hb/age.key" 2>/dev/null)"; fi
# 只认本账户安装目录里的程序：宿主机能看到容器里的同名进程，不能算进来。hf 是旧名字的链接。
kv daemon "$(has pgrep -f "^$HOME/\.local/bin/h[bf] daemon")"
kv herdr_shell "$(grep -q hf-pane-shell "$cfg/herdr/config.toml" 2>/dev/null && echo yes || echo no)"
ts=$(hf_find tailscale); [ -n "$ts" ] || { [ -x /Applications/Tailscale.app/Contents/MacOS/Tailscale ] && ts=/Applications/Tailscale.app/Contents/MacOS/Tailscale; }
if [ -n "$ts" ]; then kv tailscale "$(has "$ts" status --self)"; else kv tailscale none; fi
for p in $HB_ROLE_PATHS; do
  fs=$(awk -v p="$p" '$2==p || $2=="/" || index(p,$2"/")==1 { if (length($2)>=l) { l=length($2); f=$3 } } END { print f }' /proc/mounts 2>/dev/null)
  printf 'path\t%s\t%s\t%s\t%s\n' "$p" "$([ -d "$p" ] && echo yes || echo no)" "$([ -w "$p" ] && echo yes || echo no)" "$fs"
done
for pair in $HB_ROLE_VIA_PAIRS; do
  v=${pair%%=*}; p=${pair#*=}
  printf 'via\t%s\t%s\t%s\n' "$v" "$p" "$(has "$(hf_find hc)" exec --on "$v" --timeout 8 test -d "$p")"
done
if [ "$HB_ROLE_JUMP" = 1 ]; then kv jump "$(has "$(hf_find hb)" jump-relay --check)"; fi
if [ "$HB_ROLE_SKILLS" = 1 ]; then kv skills "$(has "$(hf_find hb)" skill status)"; fi
if [ "$HB_ROLE_RULES" = 1 ]; then kv rules "$(has "$(hf_find hb)" rules status)"; fi
if [ "$HB_ROLE_DISK" = 1 ]; then
  kv disk_journal "$(sed -n 's/^SystemMaxUse=//p' /etc/systemd/journald.conf.d/hf-size.conf 2>/dev/null)"
  kv disk_timer "$(systemctl is-enabled hf-disk-care.timer 2>/dev/null)"
  kv disk_clean "$(sed -n 's/^# hf-disk-care //p' /opt/hf-disk-care/clean.sh 2>/dev/null)"
fi
if [ -n "$HB_ROLE_ANDROID_UNIT" ]; then
  u=$HB_ROLE_ANDROID_UNIT d=/etc/systemd/system
  kv android_dropins "$(grep -qx "PartOf=$u" "$d/waydroid-container.service.d/hf-on-demand.conf" 2>/dev/null &&
    grep -qx 'SuccessExitStatus=143' "$d/$u.d/hf-on-demand.conf" 2>/dev/null && echo yes || echo no)"
fi
# Clash Verge 服务开机恢复内核所需的运行目录规则；没装服务的设备不报告。
if [ "$HB_ROLE_CLASH" = 1 ] && systemctl cat clash-verge-service.service >/dev/null 2>&1; then
  kv clash_verge_runtime "$(grep -qx "d /run/clash-verge-service/users/$(id -u) 0700 $(id -un) $(id -gn) -" \
    /etc/tmpfiles.d/hf-clash-verge.conf 2>/dev/null && echo yes || echo no)"
fi
if [ "$HB_ROLE_GH" = 1 ]; then
  g=$(hf_find gh)
  kv gh "$([ -n "$g" ] && echo yes || echo no)"
  # gh auth token 只读本地凭据，不联网，网络不通时也不会误报未登录。
  [ -n "$g" ] && kv gh_login "$(has "$g" auth token --hostname github.com)"
fi
# WireGuard 隧道：逐个目标读 SSH banner，比只看接口准确（隧道接口在不代表服务端已放行，TUN 也会在本机替对端完成握手）。
# 没有 timeout 命令时不探测：connect 可能挂满整个探测时限。
if [ -n "$HB_ROLE_WG_TARGETS" ]; then
  if command -v timeout >/dev/null 2>&1 && command -v bash >/dev/null 2>&1; then
    bad=
    for t in $HB_ROLE_WG_TARGETS; do
      timeout 8 bash -c 'exec 3<>/dev/tcp/${1%:*}/${1##*:} && read -t 6 -u 3 l && case $l in SSH-*) exit 0;; *) exit 1;; esac' _ "$t" 2>/dev/null || bad="$bad $t"
    done
    kv wg_ssh "$([ -z "$bad" ] && echo yes || echo "no$bad")"
  else
    kv wg_ssh unknown
  fi
fi
"#;

/// 探测结果：键值、路径（存在、可写、文件系统）和经 hc 的可达性。
#[derive(Default, Debug)]
pub struct Probe {
    pub values: std::collections::HashMap<String, String>,
    pub paths: std::collections::HashMap<String, (bool, bool, String)>,
    pub via: std::collections::HashMap<(String, String), bool>,
}

impl Probe {
    fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
    fn is(&self, key: &str, value: &str) -> bool {
        self.get(key) == Some(value)
    }
    fn truthy(&self, key: &str) -> bool {
        self.get(key).is_some_and(|v| !v.is_empty())
    }
}

/// 按行切分（\n、\r\n、\r）。
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find(['\n', '\r']) {
            Some(i) => {
                out.push(&rest[..i]);
                let skip = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[i + skip..];
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }
    out
}

pub fn parse_probe(text: &str) -> Probe {
    let mut out = Probe::default();
    for line in splitlines(text) {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts[0] == "path" && parts.len() == 5 {
            out.paths.insert(parts[1].into(), (parts[2] == "yes", parts[3] == "yes", parts[4].into()));
        } else if parts[0] == "via" && parts.len() == 4 {
            out.via.insert((parts[1].into(), parts[2].into()), parts[3] == "yes");
        } else if let Some((key, value)) = line.split_once('=') {
            out.values.insert(key.into(), value.into());
        }
    }
    out
}

pub fn exit_code(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// hc 中各机器的连接状态（一次性快照）；读不到时为空。
fn machine_states() -> Vec<(String, String)> {
    static CACHE: std::sync::Mutex<Option<Vec<(String, String)>>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    if let Some(states) = cache.as_ref() {
        return states.clone();
    }
    let states: Vec<(String, String)> = match hc::call(&["machine", "ls"], Duration::from_secs(20)) {
        Ok(data) => {
            let list = match &data {
                Value::Object(m) => m.get("machines").cloned().unwrap_or(Value::Array(vec![])),
                Value::Array(_) => data.clone(),
                _ => Value::Array(vec![]),
            };
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| Some((m.get("name")?.as_str()?.to_string(), m.get("state").map(py_str).unwrap_or_default())))
                .collect()
        }
        Err(_) => vec![],
    };
    if !states.is_empty() {
        *cache = Some(states.clone());
    }
    states
}

pub fn connected_machines() -> Vec<String> {
    machine_states().into_iter().filter(|(_, s)| s == "connected").map(|(n, _)| n).collect()
}

/// 在远程机器上用 sh 执行命令行；Err 为 HcError 的说明。
pub fn hc_exec(machine: &str, command: &str, timeout: u64) -> Result<std::process::Output, String> {
    let hc = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let argv: Vec<String> = vec![
        hc.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(), timeout.min(600).to_string(),
        "sh".into(), "-c".into(), command.into(),
    ];
    hc::run(&argv, Duration::from_secs(timeout + 15), None).ok_or_else(|| format!("hc exec --on {machine} 超时"))
}

/// hc 中机器的连接状态，缓存 5 秒；不在缓存里的机器每次都重新读取。
type StateCache = std::sync::Mutex<Option<std::collections::HashMap<String, (std::time::Instant, String)>>>;
static MACHINE_STATES: StateCache = std::sync::Mutex::new(None);

/// 清空 machine_state 的缓存。
pub fn clear_machine_states() {
    *MACHINE_STATES.lock().unwrap() = None;
}

pub fn machine_state(machine: &str) -> String {
    use std::collections::HashMap;
    use std::time::Instant;
    static STATES: &StateCache = &MACHINE_STATES;
    if machine.is_empty() {
        return "connected".into();
    }
    let mut guard = STATES.lock().unwrap();
    let cache = guard.get_or_insert_with(HashMap::new);
    if let Some((at, state)) = cache.get(machine) {
        if at.elapsed().as_secs_f64() < 5.0 {
            return state.clone();
        }
    }
    let rows = crate::ssh_manage::hc_machines().unwrap_or_default();
    let now = Instant::now();
    let mut found = None;
    for row in rows {
        let Some(name) = row.get("name").map(py_str) else { continue };
        let state = row.get("state").map(py_str).unwrap_or_default();
        if name == machine {
            found = Some(state.clone());
        }
        cache.insert(name, (now, state));
    }
    found.unwrap_or_else(|| "unknown".into())
}

/// 不可操作时返回原因：维护中、未加入 hc、或 hc 显示未连接。
pub fn offline_reason(fleet: &Fleet, machine: &str) -> Option<String> {
    if machine.is_empty() {
        return None;
    }
    if fleet.node_by_hc(machine).is_some_and(|n| n.raw.get("maintenance").is_some_and(config::truthy)) {
        return Some("维护中（重装或停机），已暂停对它的操作；结束后在机器设置中取消“维护中”".into());
    }
    let state = machine_state(machine);
    if state == "connected" {
        return None;
    }
    Some(if state == "unknown" { "不在本机的 hc 机器列表中".into() } else { format!("离线（hc 状态：{state}）") })
}

/// provision.sh：machine 为空表示本机。返回（退出码，合并输出）。
pub fn sh(fleet: &Fleet, machine: &str, script: &str, timeout: u64) -> (i32, String) {
    if !machine.is_empty() {
        // 判断离线原因时每次都重新读取舰队配置（配置警告随之再打印一遍）。
        let _ = config::load_fleet();
    }
    if let Some(why) = offline_reason(fleet, machine) {
        return (255, why);
    }
    let output = if machine.is_empty() {
        match hc::run(&["sh".into(), "-c".into(), script.into()], Duration::from_secs(timeout), None) {
            Some(o) => o,
            None => return (255, "超时".into()),
        }
    } else {
        match hc_exec(machine, script, timeout) {
            Ok(o) => o,
            Err(e) => return (255, e),
        }
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    (exit_code(&output.status), text.trim().to_string())
}

fn truncate(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// 在设备上运行只读探测；不可达时返回原因。
fn probe_device(fleet: &Fleet, device: &Device, local: &str) -> Result<Probe, String> {
    let node = fleet.host(&device.name).unwrap();
    if node.raw.get("maintenance").is_some_and(config::truthy) {
        return Err("维护中".into());
    }
    let workspace = &device.workspace;
    let sources = workspace_sources(workspace);
    let mut paths = str_list(workspace.get("provides"));
    paths.extend(sources.iter().flat_map(|i| str_list(i.get("paths"))));
    let mut pairs = Vec::new();
    if device.has("workspace-hc") {
        for item in &sources {
            if let Some(via) = item.get("via").filter(|v| config::truthy(v)) {
                for p in str_list(item.get("paths")) {
                    pairs.push(format!("{}={p}", py_str(via)));
                }
            }
        }
    }
    let flag = |r: &str| if device.has(r) { "1" } else { "0" }.to_string();
    let env = [
        ("HB_ROLE_PATHS", paths.join(" ")),
        ("HB_ROLE_VIA_PAIRS", pairs.join(" ")),
        ("HB_ROLE_JUMP", flag("jump")),
        ("HB_ROLE_SKILLS", flag("agent-skills")),
        ("HB_ROLE_RULES", flag("agent-rules")),
        ("HB_ROLE_GH", flag("github-cli")),
        ("HB_ROLE_WG_TARGETS", if device.has("wg-peer") { wg_peer_targets(fleet).join(" ") } else { String::new() }),
        ("HB_ROLE_DISK", flag("disk-care")),
        ("HB_ROLE_ANDROID_UNIT", if device.has("android") { android_on_demand_unit(fleet, &device.name) } else { String::new() }),
        ("HB_ROLE_CLASH", flag("clash-client")),
    ];
    let prefix: String = env.iter().map(|(k, v)| format!("{k}={}\n", crate::work::shell_quote(v))).collect();
    let machine = if device.name == local { "" } else { device.hc.as_str() };
    let (code, out) = sh(fleet, machine, &format!("{FIND}{prefix}{AGENT_CLI}{PROBE}"), 45);
    if code != 0 {
        let line = if out.is_empty() { format!("退出码 {code}") } else { splitlines(&out).last().unwrap_or(&"").to_string() };
        return Err(truncate(&line, 120));
    }
    Ok(parse_probe(&out))
}

/// 只做密钥交换，核对服务器出示的主机公钥，不尝试登录。
fn host_key_state(fleet: &Fleet, node: &Node) -> (String, String) {
    let mut configured: Vec<String> = Vec::new();
    for key in node.raw.get("host_keys").and_then(Value::as_array).into_iter().flatten() {
        let joined = py_str(key).split_whitespace().take(2).collect::<Vec<_>>().join(" ");
        if !configured.contains(&joined) {
            configured.push(joined);
        }
    }
    if configured.is_empty() {
        return ("unknown".into(), "未登记主机公钥".into());
    }
    let route = crate::ssh_access::runtime().and_then(|policy| routes::pick(fleet, node, &routes::State::load(), policy.as_ref()));
    let route = match route {
        Ok(r) => r,
        Err(e) => return ("unknown".into(), format!("没有可用线路：{e}")),
    };
    if route.kind != "ssh" && route.kind != "tailscale" {
        return ("unknown".into(), format!("{} 线路没有可核对的主机公钥", route.kind));
    }
    let mut algorithms: Vec<String> = Vec::new();
    for key in &configured {
        let kind = key.split_whitespace().next().unwrap_or("");
        let names: Vec<&str> = if kind == "ssh-rsa" { vec!["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"] } else { vec![kind] };
        for n in names {
            if !algorithms.iter().any(|a| a == n) {
                algorithms.push(n.into());
            }
        }
    }
    let dir = std::env::temp_dir().join(format!("hf-hostkey-{}-{}", std::process::id(), crate::work::now_nanos()));
    let _ = std::fs::create_dir_all(&dir);
    let known = dir.join("known_hosts");
    let presented: Vec<String> = match routes::ssh_base(&route, None, None, None, "", None) {
        Ok(mut argv) => {
            let options = [
                format!("UserKnownHostsFile={}", known.display()), format!("HostKeyAlias={}", node.name), "GlobalKnownHostsFile=/dev/null".into(),
                "PreferredAuthentications=none".into(), "ControlPath=none".into(), "UpdateHostKeys=no".into(), format!("HostKeyAlgorithms={}", algorithms.join(",")),
            ];
            let mut extra = Vec::new();
            for o in options {
                extra.push("-o".to_string());
                extra.push(o);
            }
            argv.splice(1..1, extra);
            argv.push("true".into());
            hc::run(&argv, Duration::from_secs(25), None);
            std::fs::read_to_string(&known)
                .map(|t| {
                    let mut out: Vec<String> = Vec::new();
                    for line in splitlines(&t).into_iter().filter(|l| !l.trim().is_empty()) {
                        let key = line.split_whitespace().skip(1).take(2).collect::<Vec<_>>().join(" ");
                        if !out.contains(&key) {
                            out.push(key);
                        }
                    }
                    out
                })
                .unwrap_or_default()
        }
        Err(_) => vec![],
    };
    let _ = std::fs::remove_dir_all(&dir);
    if presented.is_empty() {
        return ("unknown".into(), format!("经 {} 未取得主机公钥", route.name));
    }
    if presented.iter().all(|k| configured.contains(k)) {
        return ("ok".into(), format!("经 {} 核对一致", route.name));
    }
    ("blocked".into(), format!("经 {} 取得的主机公钥与登记不符，请从服务商控制台核对，不要直接接受", route.name))
}

// ---- 核对 ----

/// 一台设备的核对结果；处理办法与级别缺省时取角色的定义。
pub struct Report<'a> {
    pub device: &'a Device,
    pub items: Vec<Finding>,
}

impl Report<'_> {
    pub fn add(&mut self, role_name: &str, check: &str, state: &str, detail: &str, step: &str, level: &str) {
        let spec = role(role_name);
        let (mut step, mut level) = (step.to_string(), level.to_string());
        if state == "ok" {
            step.clear();
            level.clear();
        } else if state != "unknown" {
            if step.is_empty() {
                step = spec.map(|s| s.step).unwrap_or("").into();
            }
            if level.is_empty() {
                level = spec.map(|s| s.level).unwrap_or("manual").into();
            }
        }
        self.items.push(Finding::new(&self.device.name, role_name, check, state, detail, &level, &step));
    }

    pub fn expect(&mut self, role_name: &str, check: &str, good: bool, detail: &str, state: &str, step: &str, level: &str) {
        self.add(role_name, check, if good { "ok" } else { state }, if good { "" } else { detail }, step, level);
    }
}

fn raw_table<'a>(value: Option<&'a Value>) -> Option<&'a Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// 声明了 `requires_role = "wg-peer"` 的线路地址（host:port，去重、按配置顺序）：持有这个角色的设备要能连到它们。
fn wg_peer_targets(fleet: &Fleet) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for node in fleet.hosts() {
        for route in crate::routes::routes_for(fleet, node) {
            if route.requires_role == "wg-peer" && !route.host.is_empty() {
                let target = format!("{}:{}", route.host, route.port);
                if !out.contains(&target) {
                    out.push(target);
                }
            }
        }
    }
    out
}

/// 核对声明和 fleet.toml 是否一致。
fn check_static(report: &mut Report, fleet: &Fleet) {
    let device = report.device;
    let node = fleet.host(&device.name).unwrap();
    let base = if device.kind == "hf" { "member" } else { "ssh-target" };
    let is_container = node.raw.get("parent").is_some_and(config::truthy)
        || node.raw.get("container").is_some_and(config::truthy)
        || fleet.container_hosts.iter().any(|(c, _)| *c == device.name);
    report.expect(base, "form", (device.form == "container") == is_container,
        &format!("声明为 {}，配置中{}容器", device.form, if is_container { "是" } else { "不是" }), "drift", "修正 form 或容器归属", "manual");
    report.expect(base, "platform", !node.platform.is_empty(), "fleet.toml 未登记 platform", "drift", "在 fleet.toml 补 platform", "manual");
    if device.kind == "hf" {
        report.expect("member", "hc_name", device.hc == node.hc(), &format!("hc 中名为 {}，配置解析为 {}", device.hc, node.hc()), "drift",
            &format!("设置 nodes.{}.hc_name = \"{}\"", device.name, device.hc), "manual");
    }
    for r in ["controller", "temp-controller"] {
        if device.has(r) {
            report.expect(r, "can_control", node.can_control, "fleet.toml 设置了 can_control = false", "drift", &format!("修正 can_control 或移除 {r}"), "manual");
        }
    }
    if device.has("backup") {
        let targets = raw_table(fleet.raw.get("backup")).and_then(|b| b.get("targets")).is_some_and(config::truthy);
        report.expect("backup", "targets", targets, "[backup].targets 为空", "missing", "", "");
    }
    let clash = fleet.clash.as_ref();
    if device.has("clash-client") {
        let ok = clash.is_some_and(|c| c.device(&device.name).is_some());
        report.expect("clash-client", "device", ok, "未登记为 Clash 设备", "missing", "", "");
    }
    if device.has("tailnet-connector") {
        let ok = clash.is_some_and(|c| c.networks.iter().any(|n| n.provider_name == device.name));
        report.expect("tailnet-connector", "provider", ok, "没有网络绑定到此 Connector", "missing", "", "");
    }
    if device.has("latency-probe") {
        report.expect("latency-probe", "auth", node.latency_probe.is_some(), "未准备探测授权", "missing", "", "");
    }
    if device.has("jump") {
        report.expect("jump", "policy", node.jump.is_some(), "跳板策略无效", "drift", "", "");
    }
    if device.has("transit") {
        report.expect("transit", "policy", node.jump.is_some(), "跳板策略无效", "drift", "", "");
    }
    let services = raw_table(node.raw.get("services"));
    let has_service = |name: &str| services.is_some_and(|s| s.contains_key(name));
    if device.has("android") {
        report.expect("android", "service", has_service("android"), "未登记 android 服务", "missing", "", "");
    }
    // roles.d 的角色声明了需要登记的服务。
    for extra in &role_overlay::current().roles {
        let any = extra.services_any.iter().any(|s| has_service(s));
        if !device.has(extra.role.name) {
            if any && !extra.services_label.is_empty() {
                report.add(extra.role.name, "declared", "drift", &format!("已登记{}，缺少 {} 角色", extra.services_label, extra.role.name), "", "");
            }
            continue;
        }
        if !extra.services_any.is_empty() {
            let detail = match extra.services_any.as_slice() {
                [one] => format!("未登记 {one} 服务"),
                many => format!("未登记 {} 中任何服务", many.join("、")),
            };
            report.expect(extra.role.name, "service", any, &detail, "missing", "", "");
        }
        for service in &extra.services {
            let there = has_service(service);
            let step = format!("在 fleet.toml 登记 {}.services.{service}", device.name);
            report.expect(extra.role.name, &format!("service:{service}"), there, &format!("没有登记服务 {service}"), "missing", &step, "manual");
        }
    }
}

/// 用探测结果核对角色的实际状态。
fn check_live(report: &mut Report, fleet: &Fleet, probe: &Probe) {
    let device = report.device;
    if device.kind != "hf" {
        return;
    }
    let has = |r: &str| device.has(r);
    report.expect("member", "hf", probe.truthy("hf"), "未安装 hb", "missing", "", "");
    let version = probe.get("hf").unwrap_or("").split_whitespace().last().unwrap_or("").to_string();
    if probe.truthy("hf") {
        let want = crate::VERSION;
        report.expect("member", "version", version == want, &format!("hb {version}，当前 {want}"), "drift",
            &format!("hb fleet upgrade {}", device.hc), "confirm");
    }
    if let Some(login) = probe.get("login_hf") {
        report.expect("member", "login_path", !login.is_empty(), "登录 shell 找不到 hb", "drift", "把 ~/.local/bin 写入登录环境", "confirm");
    }
    for tool in ["hc", "git"] {
        report.expect("member", tool, probe.truthy(tool), &format!("未安装 {tool}"), "missing", "", "");
    }
    let node_name = probe.get("node").unwrap_or("");
    report.expect("member", "node", node_name == device.name, &format!("node.toml 名称为 {}", if node_name.is_empty() { "空" } else { node_name }),
        "missing", &format!("hb fleet provision {}", device.hc), "");
    let is_controller = probe.is("controller", "true");
    let control = if has("temp-controller") { "temp-controller" } else if has("controller") { "controller" } else { "" };
    if !control.is_empty() {
        report.expect(control, "promoted", is_controller, "本机未提权", "missing", "", "");
        report.expect(control, "daemon", probe.is("daemon", "yes"), "守护进程未运行", "missing", "hb daemon ensure", "confirm");
        report.expect(control, "herdr_shell", probe.is("herdr_shell", "yes"), "Herdr default_shell 未指向 hb", "drift", "", "");
        if control == "temp-controller" {
            report.add(control, "temporary", "ok", "临时控制端，计划退役", "", "");
        }
    } else if is_controller {
        report.add("member", "controller", "drift", "实际是控制端，但未声明 controller", "声明 controller，或确认后 hb fleet demote", "manual");
    }
    let has_key = probe.is("age", "yes");
    let age_pub = probe.get("age_pub");
    if has("secrets") {
        let recipients: Vec<String> = raw_table(fleet.raw.get("secrets")).map(|s| str_list(s.get("recipients"))).unwrap_or_default();
        report.expect("secrets", "age", has_key, "没有 age 私钥", "missing", "", "");
        if has_key {
            report.expect("secrets", "recipient", age_pub.is_some_and(|p| recipients.iter().any(|r| r == p)), "私钥不匹配 recipients", "drift", "", "");
        }
    } else if has_key
        && age_pub.is_some_and(|p| !p.is_empty())
        && fleet.host(&device.name).and_then(|h| h.raw.get("secret_recipient")).and_then(Value::as_str) == age_pub
    {
        report.add("member", "secrets", "ok", "节点专用机密身份", "", "");
    } else if has_key {
        report.add("member", "secrets", "drift", "未声明 secrets 却持有 age 私钥", "确认用途后移除私钥或声明 secrets", "manual");
    }
    if has("workstation") {
        report.expect("workstation", "herdr", probe.truthy("herdr"), "未安装 Herdr", "missing", "", "");
    }
    if has("tailnet") {
        if probe.is("tailscale", "none") {
            report.add("tailnet", "login", "unknown", "未找到 Tailscale 命令行", "", "");
        } else {
            report.expect("tailnet", "login", probe.is("tailscale", "yes"), "Tailscale 未运行或未登录", "missing", "", "");
        }
    }
    if has("docker-host") {
        report.expect("docker-host", "docker", probe.is("docker", "yes"), "Docker 不可用", "missing", "", "");
    }
    // 普通 SSH 跳板不需要 jump-relay，只有登记了受限转发账户时才核对。
    let jump = fleet.host(&device.name).and_then(|h| h.jump.as_ref());
    if has("jump") && jump.is_some_and(|j| !j.relay_user.is_empty()) {
        report.expect("jump", "relay", probe.is("jump", "yes"), "jump-relay 配置检查未通过", "missing", "", "");
    }
    if let Some(agent) = agent_roles().into_iter().find(|r| has(r)) {
        let tools: Vec<&str> = ["claude", "codex"].into_iter().filter(|t| probe.is(t, "yes")).collect();
        let step = format!("hb role init {}", device.name);
        for tool in AGENT_CLIS {
            let state = probe.get(&format!("cli_{tool}")).unwrap_or("no");
            let mut detail = if state == "no" { format!("没有 {tool}") } else { format!("{tool} 装在不能写的位置，不能自动更新") };
            let kind = if state == "no" { "missing" } else { "drift" };
            let (mut level, mut fix) = ("auto", step.clone());
            if NPM_CLIS.contains(&tool) && state == "no" && probe.is("npm", "no") {
                detail = format!("没有 {tool}（设备上没有 npm）");
                level = "manual";
                fix = format!("先在 {} 上安装 Node.js 与 npm，再 hb role init {}", device.name, device.name);
            }
            report.expect(agent, &format!("cli:{tool}"), state == "yes", &detail, kind, &fix, level);
        }
        let logins: Vec<&str> = tools.iter().copied().filter(|t| probe.is(&format!("{t}_login"), "yes")).collect();
        if has("agent-sub") {
            if !logins.is_empty() {
                report.add("agent-sub", "login", "ok", &logins.join("、"), "", "");
            } else if probe.is("os", "Darwin") && tools.contains(&"claude") {
                report.add("agent-sub", "login", "unknown", "macOS 的 Claude 登录态在钥匙串中，未读取", "", "");
            } else {
                report.add("agent-sub", "login", "unknown", "未发现常见登录文件，可能使用其他登录方式", "", "");
            }
        } else if has("agent-custom") {
            let custom: Vec<&str> = tools.iter().copied().filter(|t| probe.is(&format!("{t}_custom"), "yes")).collect();
            if !custom.is_empty() {
                report.add("agent-custom", "auth", "ok", &format!("自管接入：{}（临时身份，不由舰队管理）", custom.join("、")), "", "");
            } else {
                report.add("agent-custom", "auth", "unknown", "未发现自定义接入配置，可能改用了订阅登录", "", "");
            }
        }
    }
    if has("agent-skills") {
        report.expect("agent-skills", "installed", probe.is("skills", "yes"), "skill 缺失或过期", "drift",
            &format!("hb role init {}（或在设备上 hb skill install）", device.name), "auto");
    }
    if has("agent-rules") {
        report.expect("agent-rules", "entries", probe.is("rules", "yes"), "入口目录或 AGENTS.md 待创建或待更新", "drift",
            &format!("hb rules status --device {0} 预览后 hb rules sync --device {0}", device.name), "confirm");
    }
    if has("github-cli") {
        report.expect("github-cli", "gh", probe.is("gh", "yes"), "没有 gh", "missing", &format!("hb role init {}", device.name), "auto");
        if probe.is("gh", "yes") {
            report.expect("github-cli", "gh-login", probe.is("gh_login", "yes"), "gh 未登录 github.com", "drift",
                &format!("在 {} 上运行 gh auth login（由人完成）", device.name), "manual");
        }
    }
    if has("wg-peer") {
        let targets = wg_peer_targets(fleet);
        if targets.is_empty() {
            report.add("wg-peer", "targets", "drift", "舰队里没有线路声明 requires_role = \"wg-peer\"，这个角色没有用处", "给走隧道的线路加上 requires_role，或移除角色", "manual");
        } else {
            match probe.get("wg_ssh") {
                Some("yes") => report.add("wg-peer", "tunnel", "ok", "", "", ""),
                Some("unknown") => report.add("wg-peer", "tunnel", "unknown", "设备上没有 timeout 或 bash，没法核对隧道", "", ""),
                other => {
                    let failed = other.and_then(|v| v.strip_prefix("no")).map(str::trim).filter(|v| !v.is_empty()).unwrap_or(&targets.join(" ")).to_string();
                    report.expect("wg-peer", "tunnel", false, &format!("隧道内读不到 SSH banner：{failed}"), "missing",
                        "确认 wg-quick 已启用、握手正常，且隧道地址在 VPS 的 ssh-peers 中", "manual");
                }
            }
        }
    }
    if has("disk-care") {
        let step = format!("hb role init {}", device.name);
        let journal = match disk_care_params(fleet, &device.name) {
            Ok((journal, _)) => journal,
            Err(e) => {
                report.add("disk-care", "params", "drift", &e, "修正 role_params 后重试", "manual");
                DISK_CARE_JOURNAL.to_string()
            }
        };
        let got = probe.get("disk_journal").unwrap_or("");
        report.expect("disk-care", "journal", got == journal,
            &format!("日志上限为 {}，应为 {journal}", if got.is_empty() { "未设置" } else { got }), "drift", &step, "auto");
        report.expect("disk-care", "timer", probe.is("disk_timer", "enabled"), "每周清理定时器未启用", "drift", &step, "auto");
        let clean = probe.get("disk_clean").unwrap_or("");
        report.expect("disk-care", "cleaner", clean == DISK_CARE_VERSION,
            &format!("清理脚本版本为 {}，应为 {DISK_CARE_VERSION}", if clean.is_empty() { "未安装" } else { clean }), "drift", &step, "auto");
    }
    if let Some(state) = probe.get("android_dropins") {
        report.expect("android", "on-demand", state == "yes", "缺少按需启动的 Waydroid drop-in", "drift",
            &format!("hb role init {}", device.name), "auto");
    }
    if let Some(state) = probe.get("clash_verge_runtime") {
        report.expect("clash-client", "verge-runtime", state == "yes", "缺少 Clash Verge 服务的开机运行目录规则，重启后内核可能起不来",
            "drift", &format!("hb role init {}", device.name), "auto");
    }
    let workspace = &device.workspace;
    if has("workspace") {
        for path in str_list(workspace.get("provides")) {
            let exists = probe.paths.get(&path).is_some_and(|p| p.0);
            report.expect("workspace", &format!("provides:{path}"), exists, "目录不存在", "missing", "", "");
        }
    }
    let sources = workspace_sources(workspace);
    if has("workspace-mount") {
        for item in &sources {
            let wanted = if item.get("mount").and_then(Value::as_str) == Some("sshfs") { "fuse.sshfs" } else { "" };
            for path in str_list(item.get("paths")) {
                let info = probe.paths.get(&path);
                let exists = info.is_some_and(|p| p.0);
                report.expect("workspace-mount", &format!("mount:{path}"), exists, "挂载路径不存在", "missing", "", "");
                if exists {
                    let (_, writable, fstype) = info.unwrap();
                    report.expect("workspace-mount", &format!("fstype:{path}"), wanted.is_empty() || fstype == wanted,
                        &format!("文件系统为 {}，应为 {wanted}", if fstype.is_empty() { "未知" } else { fstype }), "drift", "", "");
                    report.expect("workspace-mount", &format!("write:{path}"), *writable, "路径不可写", "drift", "", "");
                }
            }
        }
    }
    if has("workspace-hc") {
        for item in &sources {
            let via = item.get("via").filter(|v| config::truthy(v)).map(py_str).unwrap_or_default();
            for path in str_list(item.get("paths")) {
                let check = if sources.len() == 1 { format!("hc:{path}") } else { format!("hc:{via}:{path}") };
                let ok = probe.via.get(&(via.clone(), path.clone())).copied().unwrap_or(false);
                report.expect("workspace-hc", &check, ok, &format!("无法经 hc 机器 {via} 访问"), "missing", "", "");
            }
        }
    }
}

/// 核对指定设备。names 为 None 时包含舰队中未写入草案的设备。
/// Err 是没有就地处理的错误（DERP、EasyTier 参数里出现的取值错误等）。
pub fn evaluate(fleet: &Fleet, devices: &Devices, names: Option<&[String]>, live: bool) -> Result<Vec<Finding>, String> {
    let local = config::load_node().name;
    let targets: Vec<String> = match names {
        Some(n) => n.to_vec(),
        None => devices.iter().map(|d| d.name.clone()).chain(fleet.hosts().filter(|h| find(devices, &h.name).is_none()).map(|h| h.name.clone())).collect(),
    };
    let chosen: Vec<&Device> = targets.iter().filter_map(|n| find(devices, n)).collect();
    let mut findings: Vec<Finding> = targets
        .iter()
        .filter(|n| find(devices, n).is_none())
        .map(|n| Finding::new(n, "-", "declared", "missing", "未声明角色", "manual", "在角色草案中声明"))
        .collect();
    let states = if live { Some(crate::role_live::service_states(fleet, &chosen)) } else { None };
    let probes = std::sync::Mutex::new(Map::new());
    let one = |device: &Device| -> Result<Vec<Finding>, String> {
        let mut report = Report { device, items: vec![] };
        check_static(&mut report, fleet);
        let Some(states) = states.as_ref() else { return Ok(report.items) };
        let node = fleet.host(&device.name).unwrap();
        if node.raw.get("host_keys").is_some_and(config::truthy) && device.name != local {
            let (state, detail) = host_key_state(fleet, node);
            let base = if device.kind == "hf" { "member" } else { "ssh-target" };
            report.add(base, "host_key", &state, &detail, "从服务商控制台核对后再更新 host_keys", "manual");
        }
        if device.kind == "hf" {
            match probe_device(fleet, device, &local) {
                Err(reason) => report.add("member", "reachable", "unknown", &reason, "", ""),
                Ok(probe) => {
                    check_live(&mut report, fleet, &probe);
                    let values: Map<String, Value> = probe.values.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
                    probes.lock().unwrap_or_else(|e| e.into_inner()).insert(device.name.clone(), Value::Object(values));
                }
            }
        }
        let mut rows = crate::role_live::desktop(fleet, device, states);
        rows.extend(crate::role_live::android(fleet, device, states)?);
        for (role_name, check, state, detail, step, level) in rows {
            report.add(role_name, check, &state, &detail, &step, &level);
        }
        Ok(report.items)
    };
    // 最多 6 台并发。
    let mut results: Vec<Result<Vec<Finding>, String>> = Vec::new();
    for batch in chosen.chunks(6) {
        let batch_results: Vec<Result<Vec<Finding>, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch.iter().map(|d| scope.spawn(|| one(d))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Ok(vec![]))).collect()
        });
        results.extend(batch_results);
    }
    for items in results {
        findings.extend(items?);
    }
    if live {
        findings.extend(crate::role_live::derp_findings(fleet, &chosen)?);
        findings.extend(crate::role_live::easytier_findings(fleet, &chosen)?);
        findings.extend(crate::role_live::mesh_exit_findings(fleet, &chosen)?);
    }
    findings.extend(crate::ext::role_findings(&chosen, names, live, &local, &probes.into_inner().unwrap_or_else(|e| e.into_inner())));
    Ok(findings)
}

pub fn summary(findings: &[Finding]) -> Map<String, Value> {
    STATES.iter().map(|s| (s.to_string(), json!(findings.iter().filter(|f| f.state == *s).count()))).collect()
}

/// 提取需要处理的项，按风险排序；只生成计划，不执行。
pub fn plan_steps(findings: &[Finding]) -> Vec<Finding> {
    let order = |s: &str| match s {
        "blocked" => 0,
        "missing" => 1,
        "drift" => 2,
        _ => 3,
    };
    let mut steps: Vec<Finding> = findings.iter().filter(|f| f.state != "ok").cloned().collect();
    steps.sort_by(|a, b| (a.device.as_str(), order(&a.state)).cmp(&(b.device.as_str(), order(&b.state))));
    steps
}

/// 超出角色定义的权限：（角色，检查）→（风险，处理方式，影响，处理）。
const EXCESS: [((&str, &str), (&str, &str, &str, &str)); 2] = [
    (("member", "controller"), ("高", "确认后回收", "该设备能管理整个舰队", "确认仍有其他控制端后运行 hb fleet demote <机器>")),
    (("member", "secrets"), ("高", "只报告", "该设备能解密全部舰队机密", "移除私钥并轮换 age 身份，只删文件不算收回")),
];

/// 扩展的核对项自带的越权说明，含义与 [`EXCESS`] 的四列相同。
#[derive(Clone, Debug, PartialEq)]
pub struct Excess {
    pub risk: String,
    pub handling: String,
    pub impact: String,
    pub action: String,
}

/// 从核对结果中提取超出角色的权限，高风险在前。
pub fn audit(findings: &[Finding]) -> Vec<Map<String, Value>> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for item in findings {
        let known = EXCESS.iter().find(|(k, _)| *k == (item.role.as_str(), item.check.as_str())).map(|(_, v)| *v);
        let own = item.excess.as_ref().map(|e| (e.risk.as_str(), e.handling.as_str(), e.impact.as_str(), e.action.as_str()));
        let Some((risk, handling, impact, action)) = known.or(own) else { continue };
        if item.state == "ok" {
            continue;
        }
        let row = json!({"device": item.device, "risk": risk, "handling": handling, "finding": item.detail, "impact": impact, "action": action});
        rows.push(row.as_object().unwrap().clone());
    }
    rows.sort_by(|a, b| {
        let key = |r: &Map<String, Value>| (r["risk"] != "高", r["device"].as_str().unwrap_or("").to_string());
        key(a).cmp(&key(b))
    });
    rows
}

// ---- 初始化步骤（只生成计划）----

const INIT_ACTIONS: [((&str, &str), &str); 15] = [
    (("member", "hf"), "provision"), (("member", "node"), "provision"), (("member", "version"), "upgrade"),
    (("member", "login_path"), "path"), (("controller", "daemon"), "daemon"), (("temp-controller", "daemon"), "daemon"),
    (("workstation", "herdr"), "herdr"), (("controller", "promoted"), "promote"), (("temp-controller", "promoted"), "promote"),
    (("tailnet", "login"), "tailscale"),
    (("disk-care", "journal"), "disk-care"), (("disk-care", "timer"), "disk-care"), (("disk-care", "cleaner"), "disk-care"),
    (("android", "on-demand"), "android-on-demand"), (("clash-client", "verge-runtime"), "clash-verge-runtime"),
];
const INIT_ORDER: [&str; 11] = ["provision", "upgrade", "path", "agent-cli", "disk-care", "android-on-demand", "clash-verge-runtime", "daemon", "herdr", "promote", "tailscale"];

pub fn init_level(step: &str) -> &'static str {
    if let Some(ext) = InitStep::known(step) {
        return ext.level;
    }
    if matches!(step, "provision" | "upgrade" | "path" | "agent-cli" | "disk-care" | "android-on-demand" | "clash-verge-runtime" | "daemon") { "auto" } else { "confirm" }
}

pub fn init_label(step: &str) -> &'static str {
    if let Some(ext) = InitStep::known(step) {
        return ext.label;
    }
    match step {
        "provision" => "安装 hb 并接入舰队",
        "upgrade" => "升级 hb",
        "path" => "写入登录环境",
        "agent-cli" => "安装 agent CLI",
        "disk-care" => "部署磁盘维护",
        "android-on-demand" => "写入安卓按需启动 drop-in",
        "clash-verge-runtime" => "写入 Clash Verge 开机运行目录规则",
        "daemon" => "启动守护进程",
        "herdr" => "安装 Herdr",
        "promote" => "提权为控制端",
        _ => "接入 Tailscale",
    }
}

/// 把未通过项分成可执行步骤和只能人工处理的项。
pub fn init_steps(findings: &[Finding]) -> (Vec<&'static str>, Vec<Finding>) {
    let mut actions: Vec<&str> = Vec::new();
    let mut extra: Vec<&'static str> = Vec::new();
    let mut manual = Vec::new();
    for item in findings.iter().filter(|f| f.state != "ok") {
        let action = INIT_ACTIONS.iter().find(|(k, _)| *k == (item.role.as_str(), item.check.as_str())).map(|(_, a)| *a);
        let action = action.or_else(|| (item.check.starts_with("cli:") && agent_roles().contains(&item.role.as_str())).then_some("agent-cli"));
        if let Some(init) = item.init.filter(|_| (item.state == "missing" || item.state == "drift") && item.level != "manual") {
            if !extra.contains(&init.step) {
                extra.push(init.step);
            }
            continue;
        }
        match action {
            // 人工项（例如缺少前置条件）不排进自动步骤，避免每次 init 都在同一处失败。
            Some(a) if (item.state == "missing" || item.state == "drift") && item.level != "manual" => {
                if !actions.contains(&a) {
                    actions.push(a);
                }
            }
            _ => manual.push(item.clone()),
        }
    }
    if actions.contains(&"provision") {
        actions.retain(|a| *a != "upgrade");
    }
    (INIT_ORDER.iter().copied().filter(|s| actions.contains(s)).chain(extra).collect(), manual)
}

/// 收回控制端前确认舰队还有健康的长期控制端，且工作区消费方不受影响。
pub fn control_blockers(devices: &Devices, findings: &[Finding], device: &Device) -> Vec<String> {
    let healthy = |name: &str| {
        let state = |check: &str| findings.iter().filter(|f| f.device == name && f.role == "controller" && f.check == check).last().map(|f| f.state.clone());
        state("promoted").as_deref() == Some("ok") && state("daemon").as_deref() == Some("ok")
    };
    let others = devices.iter().any(|d| d.name != device.name && d.has("controller") && healthy(&d.name));
    let mut blockers: Vec<String> = if others { vec![] } else { vec!["没有其他已验证健康的长期控制端".into()] };
    for other in devices {
        if other.workspace.get("source").and_then(Value::as_str) != Some(device.name.as_str()) || !other.has("workspace-hc") {
            continue;
        }
        let states: Vec<&str> = findings.iter().filter(|f| f.device == other.name && f.check.starts_with("hc:")).map(|f| f.state.as_str()).collect();
        if states.is_empty() || states.iter().any(|s| *s != "ok") {
            blockers.push(format!("{} 到工作区的 hc 连接未验证", other.name));
        }
    }
    blockers
}

// ---- 角色变更预览 ----

#[derive(Clone)]
pub struct ChangePlan {
    pub device: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub install: Vec<String>,
    pub remove: Vec<String>,
    pub keep_program: Vec<String>,
    pub keep_shared: Vec<String>,
    pub keep_data: Vec<String>,
    pub manual: Vec<String>,
    pub blockers: Vec<String>,
    pub install_ids: Vec<String>,
    pub remove_ids: Vec<String>,
    pub manual_notes: Vec<String>,
}

impl ChangePlan {
    pub fn to_json(&self) -> Value {
        json!({
            "device": self.device, "before": self.before, "after": self.after, "install": self.install, "remove": self.remove,
            "keep_program": self.keep_program, "keep_shared": self.keep_shared, "keep_data": self.keep_data, "manual": self.manual,
            "blockers": self.blockers, "install_ids": self.install_ids, "remove_ids": self.remove_ids, "manual_notes": self.manual_notes,
        })
    }

    pub fn render(&self) -> String {
        let list = |items: &[String]| if items.is_empty() { "无".to_string() } else { items.join(", ") };
        let mut lines = vec![format!("{}  {} → {}", self.device, list(&self.before), list(&self.after))];
        let sections: [(&str, &Vec<String>); 7] = [
            ("将安装", &self.install), ("将停用并移除配置", &self.remove), ("程序保留，只移除 HB 集成", &self.keep_program),
            ("其他角色仍在使用，不动", &self.keep_shared), ("数据保留", &self.keep_data), ("需要人工处理", &self.manual), ("阻止执行", &self.blockers),
        ];
        for (title, rows) in sections {
            lines.extend(rows.iter().map(|r| format!("[{title}] {r}")));
        }
        if lines.len() == 1 {
            lines.push("没有组件变化".into());
        }
        lines.push("当前只是预览，没有修改声明或设备；确认后加 --apply --confirm 执行".into());
        lines.join("\n")
    }
}

fn components_of(catalog: &Catalog, roles: &[String]) -> Vec<String> {
    dedup(roles.iter().filter_map(|r| catalog.role(r)).flat_map(|r| r.components.iter().cloned()))
}

fn change_blockers(fleet: &Fleet, devices: &Devices, device: &Device, removed: &[String], after: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for r in removed {
        if BASE_ROLES.contains(&r.as_str()) {
            out.push(format!("{r} 是基础角色，不能单独删除"));
        } else if after.contains(r) {
            let users: Vec<&str> = if after.iter().all(|n| role(n).is_some()) {
                after.iter().filter(|n| role(n).unwrap().requires.contains(&r.as_str())).map(String::as_str).collect()
            } else {
                vec![]
            };
            out.push(format!("{r} 仍被 {} 依赖", if users.is_empty() { "其他角色".to_string() } else { users.join("、") }));
        }
    }
    let others: Vec<&Device> = devices.iter().filter(|d| d.name != device.name).collect();
    let removing = |r: &str| removed.iter().any(|x| x == r);
    if removing("docker-host") {
        let children: Vec<&str> = others.iter().filter(|d| d.form == "container" && physical_host(fleet, &d.name) == device.name).map(|d| d.name.as_str()).collect();
        if !children.is_empty() {
            out.push(format!("这台宿主机上还有容器节点：{}", children.join("、")));
        }
    }
    if removing("workspace") {
        let users: Vec<&str> = others
            .iter()
            .filter(|d| workspace_sources(&d.workspace).iter().any(|e| e.get("source").and_then(Value::as_str) == Some(device.name.as_str())))
            .map(|d| d.name.as_str())
            .collect();
        if !users.is_empty() {
            out.push(format!("这些设备正在使用它的工作区：{}", users.join("、")));
        }
    }
    if CONTROL_ROLES.iter().any(|r| removing(r)) && !others.iter().any(|d| d.has("controller")) {
        out.push("舰队里没有其他长期控制端".into());
    }
    if removing("jump") && !others.iter().any(|d| d.has("jump")) {
        out.push("这是最后一个固定跳板".into());
    }
    if removing("tailnet-connector") {
        let bound = fleet.clash.as_ref().is_some_and(|c| c.networks.iter().any(|n| n.provider_name == device.name));
        if bound {
            out.push("还有 Clash 网络绑定到这个 Connector".into());
        }
    }
    out
}

/// 处理器能不能由 hb 执行这个动作：内置处理器总是可以；扩展没有提供时交给人工，扩展不可用时阻止执行。
fn extension_ready(handler: &str, install: bool, blockers: &mut Vec<String>) -> bool {
    if !handler.starts_with("ext:") {
        return true;
    }
    match crate::ext::handler_supports(handler, install) {
        Ok(ready) => ready,
        Err(p) => {
            if !blockers.contains(&p.why) {
                blockers.push(p.why);
            }
            true
        }
    }
}

/// 生成变更计划；组件仍被其他角色使用时不会列入卸载。
pub fn preview(catalog: &Catalog, fleet: &Fleet, devices: &Devices, name: &str, add: &[String], remove: &[String], workspace: Option<&Map<String, Value>>) -> Result<ChangePlan, String> {
    let device = find(devices, name).unwrap();
    let unknown: Vec<&str> = add.iter().chain(remove.iter()).filter(|r| role(r).is_none()).map(String::as_str).collect();
    if !unknown.is_empty() {
        return Err(format!("未知角色：{}", unknown.join("、")));
    }
    let missing: Vec<&str> = remove.iter().filter(|r| !device.has(r)).map(String::as_str).collect();
    if !missing.is_empty() {
        return Err(format!("{name} 没有这些角色：{}", missing.join("、")));
    }
    let mut wanted: Vec<String> = device.roles.iter().filter(|r| !remove.contains(r)).cloned().collect();
    wanted.extend(add.iter().filter(|r| !device.roles.contains(r)).cloned());
    let after = expand(&wanted, &device.kind);
    let proposed = workspace.unwrap_or(&device.workspace);
    let candidate = Device {
        name: device.name.clone(), form: device.form.clone(), kind: device.kind.clone(), roles: wanted.clone(), unconfirmed: vec![],
        hc: device.hc.clone(), workspace: workspace_after(proposed, &after), effective: after.clone(),
    };
    let mut with_candidate = devices.clone();
    if let Some(slot) = with_candidate.iter_mut().find(|d| d.name == name) {
        *slot = candidate.clone();
    }
    let mut plan = ChangePlan {
        device: name.into(), before: device.roles.clone(), after: wanted, install: vec![], remove: vec![], keep_program: vec![], keep_shared: vec![],
        keep_data: vec![], manual: vec![], blockers: vec![], install_ids: vec![], remove_ids: vec![], manual_notes: vec![],
    };
    plan.blockers = validate(&candidate, &with_candidate, fleet);
    plan.blockers.extend(change_blockers(fleet, devices, device, remove, &after));
    let old = components_of(catalog, &device.effective);
    let new = components_of(catalog, &after);
    for component in new.iter().filter(|c| !old.contains(c)) {
        let spec = catalog.component(component).ok_or_else(|| format!("KeyError: '{component}'"))?;
        if spec.handler == "manual" || !extension_ready(&spec.handler, true, &mut plan.blockers) {
            plan.manual.push(spec.label.clone());
            plan.manual_notes.push(format!("安装 {} 需要人工处理", spec.label));
        } else {
            plan.install.push(spec.label.clone());
            plan.install_ids.push(component.clone());
        }
    }
    for component in old.iter().filter(|c| !new.contains(c)) {
        let spec = catalog.component(component).ok_or_else(|| format!("KeyError: '{component}'"))?;
        plan.keep_data.extend(spec.data.iter().cloned());
        if spec.handler == "manual" || !extension_ready(&spec.handler, false, &mut plan.blockers) {
            plan.manual.push(spec.label.clone());
            plan.manual_notes.push(format!("移除 {} 需要人工处理", spec.label));
            continue;
        }
        plan.remove_ids.push(component.clone());
        if spec.keep_on_remove {
            plan.keep_program.push(spec.label.clone());
        } else {
            plan.remove.push(spec.label.clone());
        }
    }
    let removed: Vec<String> = remove.iter().filter_map(|r| catalog.role(r)).flat_map(|r| r.components.iter().cloned()).collect();
    plan.keep_shared = new.iter().filter(|c| removed.contains(c)).filter_map(|c| catalog.component(c)).map(|c| c.label.clone()).collect();
    Ok(plan)
}

/// 角色目录校验用的角色名（代码中定义的全部角色）。
pub fn role_names() -> Vec<&'static str> {
    all_roles().map(|r| r.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_care_images_come_from_config() {
        let fleet = |text: &str| config::parse_fleet(config::parse_text(text).unwrap(), true).unwrap();
        // 没有登记镜像仓库时不清理任何镜像。
        assert_eq!(disk_care_params(&fleet("[nodes.a]\n"), "a").unwrap(), ("300M".to_string(), vec![]));
        let set = fleet("[nodes.a]\n[role_params.a.disk-care]\nimages = [\"ghcr.io/alice/desktop\"]\n");
        assert_eq!(disk_care_params(&set, "a").unwrap().1, vec!["ghcr.io/alice/desktop"]);
    }

    #[test]
    fn expand_adds_base_and_requirements() {
        assert_eq!(expand(&["backup".into()], "hf"), vec!["member", "backup", "controller", "secrets"]);
        assert_eq!(expand(&["android".into()], "ssh"), vec!["ssh-target", "android", "docker-host"]);
    }

    #[test]
    fn agent_cli_findings_map_to_one_init_step() {
        let stale = Finding::new("h", "agent-sub", "cli:claude", "drift", "claude 装在不能写的位置，不能自动更新", "auto", "");
        let missing = Finding::new("h", "agent-custom", "cli:dsh", "missing", "没有 dsh", "auto", "");
        let (steps, manual) = init_steps(&[stale, missing]);
        assert_eq!(steps, vec!["agent-cli"]);
        assert!(manual.is_empty());
        assert_eq!(init_level("agent-cli"), "auto");
        // 没有 npm 时 dsh 缺失是人工项，不排进自动步骤。
        let no_npm = Finding::new("h", "agent-sub", "cli:dsh", "missing", "没有 dsh（设备上没有 npm）", "manual", "");
        let (steps, manual) = init_steps(&[no_npm]);
        assert!(steps.is_empty());
        assert_eq!(manual.len(), 1);
        let script = agent_cli_script(&["claude", "dsh"]);
        assert!(script.ends_with("rc=0\nhf_cli_install claude || { [ $? = 3 ] || rc=1; }\nhf_cli_install dsh || { [ $? = 3 ] || rc=1; }\nexit $rc\n"));
        assert!(PROBE.contains("kv \"cli_$t\" \"$(hf_cli_state \"$t\")\""));
    }

    #[test]
    fn disk_care_version_matches_script_and_maps_to_init() {
        let script = include_str!("../../../deploy/disk-care/clean.sh");
        assert_eq!(script.lines().nth(1), Some(format!("# hf-disk-care {DISK_CARE_VERSION}").as_str()));
        let items: Vec<Finding> = ["journal", "timer", "cleaner"].iter()
            .map(|c| Finding::new("h", "disk-care", c, "drift", "", "auto", "")).collect();
        assert_eq!(init_steps(&items).0, vec!["disk-care"]);
        let android = Finding::new("h", "android", "on-demand", "drift", "", "auto", "");
        assert_eq!(init_steps(&[android]).0, vec!["android-on-demand"]);
        let verge = Finding::new("h", "clash-client", "verge-runtime", "drift", "", "auto", "");
        assert_eq!(init_steps(&[verge]).0, vec!["clash-verge-runtime"]);
        assert_eq!(init_level("clash-verge-runtime"), "auto");
        assert_eq!(init_level("disk-care"), "auto");
    }

    fn wg_device() -> Device {
        Device {
            name: "pc".into(),
            form: "pc".into(),
            kind: "hf".into(),
            roles: vec!["wg-peer".into()],
            unconfirmed: vec![],
            hc: "pc".into(),
            workspace: Map::new(),
            effective: vec!["member".into(), "wg-peer".into()],
        }
    }

    fn wg_findings(fleet_text: &str, probe_text: &str) -> Vec<Finding> {
        let fleet = config::parse_fleet(config::parse_text(fleet_text).unwrap(), true).unwrap();
        let device = wg_device();
        let mut report = Report { device: &device, items: vec![] };
        check_live(&mut report, &fleet, &parse_probe(probe_text));
        report.items.into_iter().filter(|f| f.role == "wg-peer").collect()
    }

    const WG_FLEET: &str = "[nodes.vps]\nroutes = [{name = \"wireguard\", type = \"ssh\", host = \"10.0.0.7\", port = 2222, requires_role = \"wg-peer\"}]\n[nodes.pc]\n";

    #[test]
    fn wg_peer_checks_tunnel_by_ssh_banner() {
        // 目标取自 requires_role = "wg-peer" 的线路。
        assert_eq!(wg_peer_targets(&config::parse_fleet(config::parse_text(WG_FLEET).unwrap(), true).unwrap()), vec!["10.0.0.7:2222"]);
        let ok = wg_findings(WG_FLEET, "hf=hb 0.2.35\nwg_ssh=yes\n");
        assert_eq!((ok.len(), ok[0].state.as_str()), (1, "ok"));
        let down = wg_findings(WG_FLEET, "hf=hb 0.2.35\nwg_ssh=no 10.0.0.7:2222\n");
        assert_eq!((down[0].state.as_str(), down[0].level.as_str()), ("missing", "manual"));
        assert!(down[0].detail.contains("10.0.0.7:2222"), "{}", down[0].detail);
        // 探测没返回这个键（旧探测脚本）：按全部目标不通处理，不当作正常。
        assert_eq!(wg_findings(WG_FLEET, "hf=hb 0.2.35\n")[0].state, "missing");
        // 设备上没有 timeout：只报未知，不报错。
        assert_eq!(wg_findings(WG_FLEET, "hf=hb 0.2.35\nwg_ssh=unknown\n")[0].state, "unknown");
    }

    #[test]
    fn wg_peer_without_any_route_requiring_it_is_flagged() {
        let none = wg_findings("[nodes.vps]\nroutes = [{name = \"direct\", type = \"ssh\", host = \"198.51.100.7\", port = 2222}]\n[nodes.pc]\n", "hf=hb 0.2.35\nwg_ssh=yes\n");
        assert_eq!((none[0].check.as_str(), none[0].state.as_str()), ("targets", "drift"));
    }

    #[test]
    fn python_paths() {
        assert_eq!(python_path("a//b/"), "a/b");
        assert_eq!(python_path("./x"), "x");
    }

    /// 探测脚本里的守护进程一行：新旧名字都认，别的目录（例如容器里）的同名进程不算。
    #[test]
    fn daemon_probe_matches_own_install_only() {
        let line = PROBE.lines().find(|l| l.starts_with("kv daemon ")).unwrap();
        let root = std::env::temp_dir().join(format!("hf-daemon-probe-{}", std::process::id()));
        let probe = |home: &str| {
            let script = format!("has() {{ if \"$@\" >/dev/null 2>&1; then echo yes; else echo no; fi; }}\nkv() {{ echo \"$1=$2\"; }}\n{line}");
            let out = std::process::Command::new("sh").args(["-c", &script]).env("HOME", root.join(home)).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        for home in ["host", "box"] {
            std::fs::create_dir_all(root.join(home).join(".local/bin")).unwrap();
        }
        // 用 sh 的链接冒充 hb：`hb daemon` 会执行当前目录里名为 daemon 的脚本，命令行与真的一样。
        std::fs::write(root.join("daemon"), "read line\n").unwrap();
        for name in ["hb", "hf"] {
            let exe = root.join("box/.local/bin").join(name);
            std::os::unix::fs::symlink("/bin/sh", &exe).unwrap();
            let mut child = std::process::Command::new(&exe).arg("daemon").current_dir(&root).stdin(std::process::Stdio::piped()).spawn().unwrap();
            let seen = (0..50).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                probe("box") == "daemon=yes"
            });
            let other = probe("host");
            let _ = child.kill();
            let _ = child.wait();
            assert!(seen, "{name} daemon 应当认得");
            assert_eq!(other, "daemon=no", "别的目录里的 {name} 不算");
        }
        assert_eq!(probe("box"), "daemon=no");
        let _ = std::fs::remove_dir_all(&root);
    }
}
