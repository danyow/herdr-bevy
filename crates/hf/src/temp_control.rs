//! 临时控制端的开关：`hb role temp ls|on|off`。
//!
//! 只把已有的几步串起来：写入或移除 `temp-controller` 角色、提权或取消控制端、更新互信与 SSH 授权、同步 Deploy Key。
//! - 打开：先确认设备在线，再写声明（带原因与撤除条件），然后提权。
//! - 关闭：先移除声明并收回授权，再到设备上取消控制端，这样设备离线时授权也能先收回；设备上没有完成的步骤
//!   如实报告并以 1 退出，设备上线后再执行一次即可补完。
//!
//! 只有长期控制端能操作。这是命令一侧的检查，防止临时控制端顺手给自己续期或打开别的机器；
//! 能直接改舰队配置仓库的人不受它限制。

use serde_json::{Value, json};

use crate::config::{self, Fleet};
use crate::roles::{self, Device, Devices};
use crate::{config_cmd, fleet_ops, provision, pyjson, role_catalog, ssh_access, ssh_ops};

pub const ROLE: &str = "temp-controller";

/// 写在 `[role_params.<设备>.temp-controller]` 里的一项；没有时为空。
pub fn param(fleet: &Fleet, device: &str, key: &str) -> String {
    let table = fleet.raw.get("role_params").and_then(|p| p.get(device)).and_then(|e| e.get(ROLE));
    table.and_then(|t| t.get(key)).filter(|v| config::truthy(v)).map(role_catalog::py_str).unwrap_or_default().trim().to_string()
}

fn declares(fleet: &Fleet, device: &str, role: &str) -> bool {
    fleet.node(device).is_some_and(|n| roles::declared_roles(&n.raw).iter().any(|r| r == role))
}

/// 本机是临时控制端（不是长期控制端）：不能授予控制端角色，也不能提权别的机器。
pub fn local_is_temporary(fleet: &Fleet) -> bool {
    let me = config::load_node().name;
    declares(fleet, &me, ROLE) && !declares(fleet, &me, "controller")
}

pub const TEMPORARY: &str = "本机是临时控制端，不能授予控制端角色；请在长期控制端上执行";

/// 本机能否操作开关：声明了 controller 且已经提权。
pub fn operator_problem(fleet: &Fleet) -> Option<String> {
    let me = config::load_node();
    if local_is_temporary(fleet) {
        return Some(TEMPORARY.into());
    }
    if !(me.controller && declares(fleet, &me.name, "controller")) {
        return Some("这项操作只能由长期控制端执行；请在声明了 controller 的控制端上执行".into());
    }
    None
}

/// 有 SSH 授权策略时，授权要由运维端签名；不在运维端执行会只做完一半。
fn signing_problem() -> Result<Option<String>, String> {
    if fleet_ops::defer_signed() {
        return Ok(Some(fleet_ops::signed_problem()));
    }
    if ssh_access::policy_path().is_file() && !ssh_ops::ensure_operator()? {
        return Ok(Some("SSH 授权要由运维端签名，请在 SSH 运维端上执行".into()));
    }
    Ok(None)
}

/// 设备上报的控制端状态：None 表示连不上。
fn promoted(machine: &str) -> Result<Option<bool>, String> {
    let inv = provision::inventory(machine)?;
    Ok(inv.ok.then(|| inv.controller()))
}

pub fn list(fleet: &Fleet, as_json: bool) -> Result<i32, String> {
    let local = config::load_node().name;
    let mut rows = Vec::new();
    for node in fleet.nodes.iter().filter(|n| declares(fleet, &n.name, ROLE)) {
        let live = promoted(if node.name == local { "" } else { node.hc() })?;
        let state = match live {
            Some(true) => "on",
            Some(false) => "pending",
            None => "offline",
        };
        rows.push(json!({
            "device": node.name, "state": state,
            "reason": param(fleet, &node.name, "reason"), "retire_when": param(fleet, &node.name, "retire_when"),
        }));
    }
    if as_json {
        println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
        return Ok(0);
    }
    if rows.is_empty() {
        println!("没有打开的临时控制端");
    }
    for row in &rows {
        let text = |k: &str| row[k].as_str().unwrap_or("").to_string();
        let state = match row["state"].as_str() {
            Some("on") => "已打开",
            Some("pending") => "已声明，设备上还没有提权",
            _ => "已声明，设备连不上",
        };
        println!("{}  {state}", text("device"));
        for (key, label) in [("reason", "原因"), ("retire_when", "撤除条件")] {
            println!("  {label}：{}", Some(text(key)).filter(|t| !t.is_empty()).unwrap_or_else(|| "没有写".into()));
        }
    }
    Ok(0)
}

/// 能原样写进 fleet.toml 的一行说明。
fn sentence(label: &str, text: &str) -> Result<String, String> {
    let text = text.trim();
    let same = config_cmd::parse_value(text).ok().and_then(|i| i.as_str().map(|s| s == text)).unwrap_or(false);
    if text.contains(['\n', '\r']) || !same {
        return Err(format!("{label}要写成一行文字"));
    }
    Ok(text.to_string())
}

/// 执行开关需要的上下文；`write` 写入角色声明并发布（role_cmd 提供）。
pub struct Switch<'a> {
    pub fleet: &'a Fleet,
    pub devices: &'a Devices,
    pub device: &'a Device,
    pub apply: bool,
    pub write: &'a dyn Fn(&Fleet, &str, &[String]) -> Result<Vec<String>, String>,
}

fn log(line: &str) {
    println!("{line}");
}

impl Switch<'_> {
    fn machine(&self) -> &str {
        if self.device.name == config::load_node().name { "" } else { &self.device.hc }
    }

    fn check(&self) -> Result<(), String> {
        if let Some(p) = operator_problem(self.fleet) {
            return Err(p);
        }
        if self.device.has("controller") {
            return Err(format!("{} 是长期控制端，不能用这个开关", self.device.name));
        }
        if self.fleet.node(&self.device.name).is_none() || self.device.kind != "hf" {
            return Err(format!("{} 没有安装 hb，不能作为控制端", self.device.name));
        }
        // 预览只读：签名身份可能要从配置仓库解出，只在执行时检查。
        match if self.apply { signing_problem()? } else { None } {
            Some(p) => Err(p),
            None => Ok(()),
        }
    }

    pub fn on(&self, reason: &str, until: &str) -> Result<i32, String> {
        self.check()?;
        let name = &self.device.name;
        let given = |text: &str, key: &str| if text.trim().is_empty() { param(self.fleet, name, key) } else { text.to_string() };
        let (reason, until) = (given(reason, "reason"), given(until, "retire_when"));
        if reason.is_empty() || until.is_empty() {
            return Err("请用 --reason 写明原因，用 --until 写明什么时候关闭".into());
        }
        let (reason, until) = (sentence("原因", &reason)?, sentence("撤除条件", &until)?);
        if self.fleet.node(name).is_some_and(|n| !n.can_control) {
            return Err(format!("{name} 在舰队配置中标记为 can_control = false"));
        }
        let Some(live) = promoted(self.machine())? else {
            return Err(format!("{name} 连不上，没有做任何改动"));
        };
        let declared = self.device.has(ROLE);
        println!("将把 {name} 打开为临时控制端：它能免密登录全舰队，经它工作时工作区隔离不生效");
        println!("  原因：{reason}\n  撤除条件：{until}");
        if !self.apply {
            println!("当前只是预览，加 --apply 执行");
            return Ok(0);
        }
        let old = [("reason", param(self.fleet, name, "reason")), ("retire_when", param(self.fleet, name, "retire_when"))];
        let changed = old[0].1 != reason || old[1].1 != until;
        if changed || !declared {
            self.set_params(&[("reason", &reason), ("retire_when", &until)])?;
            if declared {
                config_cmd::publish(&format!("更新 {name} 作为临时控制端的说明")).iter().for_each(|l| log(l));
            } else {
                let wanted: Vec<String> = self.declared_roles().into_iter().chain([ROLE.to_string()]).collect();
                if let Err(e) = (self.write)(&config::load_fleet()?, name, &wanted).map(|lines| lines.iter().for_each(|l| log(l))) {
                    // 角色没有写成时不留下说明。
                    if !declares(&config::load_fleet()?, name, ROLE) {
                        self.clear_params()?;
                    }
                    return Err(e);
                }
            }
        }
        if declared && live {
            println!("{name} 已经是临时控制端{}", if changed { "，说明已更新" } else { "" });
            return Ok(0);
        }
        if !fleet_ops::promote_remote(self.machine(), true, &log)? {
            println!("没有全部完成：处理上面的问题后执行 hb fleet trust 补发授权；要放弃就执行 hb role temp off {name} --apply");
            return Ok(1);
        }
        println!("已打开。用完后执行 hb role temp off {name} --apply");
        Ok(0)
    }

    pub fn off(&self) -> Result<i32, String> {
        self.check()?;
        let name = &self.device.name;
        let declared = self.device.has(ROLE);
        let live = promoted(self.machine())?;
        if !declared && live != Some(true) {
            match live {
                Some(_) => println!("{name} 不是临时控制端，没有需要关闭的"),
                None => println!("{name} 没有声明为临时控制端，但设备连不上，不能确认设备上是否已取消控制端"),
            }
            return Ok(if live.is_some() { 0 } else { 1 });
        }
        let findings = roles::evaluate(self.fleet, self.devices, None, true)?;
        let blockers = roles::control_blockers(self.devices, &findings, self.device);
        blockers.iter().for_each(|b| println!("[阻止] {b}"));
        if !blockers.is_empty() {
            return Ok(1);
        }
        println!("将关闭 {name} 的临时控制端：移除角色，收回 SSH 授权与控制端公钥，在设备上取消控制端");
        if live.is_none() {
            println!("⚠ {name} 连不上：现在只能收回授权，设备上的步骤要等它上线后再执行一次");
        }
        if !self.apply {
            println!("当前只是预览，加 --apply 执行");
            return Ok(0);
        }
        if declared {
            self.clear_params()?;
            let wanted: Vec<String> = self.declared_roles().into_iter().filter(|r| r != ROLE).collect();
            (self.write)(&config::load_fleet()?, name, &wanted)?.iter().for_each(|l| log(l));
        }
        let mut left: Vec<String> = Vec::new();
        // 各步互不依赖：设备或别的机器离线时，其余的权限照样收回。
        if live.is_some() && !provision::step("取消控制端", self.machine(), &format!("{} demote", provision::CLI), 120, None)? {
            left.push("设备上取消控制端失败".into());
        }
        if !fleet_ops::step_trust(None, &log)? {
            left.push("有机器还没收到新的 SSH 授权（见上面），它们恢复后执行 hb fleet trust 补发".into());
        }
        fleet_ops::step_github_keys(self.machine(), Some(false), &log)?;
        // 回读确认，不只看命令有没有报错。
        match promoted(self.machine())? {
            Some(false) => {}
            Some(true) => left.push(format!("{name} 上仍是控制端")),
            None => left.push(format!("{name} 连不上，设备上还没有取消控制端；它上线后再执行一次 hb role temp off {name} --apply")),
        }
        let fleet = config::load_fleet()?;
        if declares(&fleet, name, ROLE) {
            left.push("舰队配置里仍声明着这个角色".into());
        }
        if ssh_access::runtime()?.is_none() && fleet.node(name).and_then(|n| n.raw.get("ssh_key")).is_some_and(config::truthy) {
            left.push("舰队配置里仍登记着它的控制端公钥".into());
        }
        if left.is_empty() {
            println!("已关闭，并已确认生效");
            return Ok(0);
        }
        println!("没有全部完成：{}", left.join("；"));
        Ok(1)
    }

    fn declared_roles(&self) -> Vec<String> {
        self.fleet.node(&self.device.name).map(|n| roles::declared_roles(&n.raw)).unwrap_or_default()
    }

    fn set_params(&self, items: &[(&str, &str)]) -> Result<(), String> {
        for (key, value) in items {
            config_cmd::set_value(&format!("role_params.{}.{ROLE}.{key}", self.device.name), Some(value))?;
        }
        Ok(())
    }

    fn clear_params(&self) -> Result<(), String> {
        let fleet = config::load_fleet()?;
        let mine = fleet.raw.get("role_params").and_then(|p| p.get(&self.device.name)).and_then(Value::as_object);
        match mine {
            Some(m) if m.contains_key(ROLE) => {
                let path = format!("role_params.{}", self.device.name);
                // 只剩这一项时连同空表一起移除。
                config_cmd::set_value(&if m.len() == 1 { path } else { format!("{path}.{ROLE}") }, None)
            }
            _ => Ok(()),
        }
    }
}
