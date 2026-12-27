//! 角色变更中依赖舰队其他模块的处理器。
//!
//! 输出逐行打印到标准输出。Err 是失败说明（role_apply 记为“失败：说明”）。
//! DERP、EasyTier 与桌面授权的处理器分别在 derp.rs、easytier.rs、desktop_access.rs。

use serde_json::{Map, Value};

use crate::config::{self, Fleet, Node};
use crate::devcall::{self, Fail};
use crate::pyos::py_str;
use crate::services::{self, Service};
use crate::work::shell_quote as q;
use crate::{deploy_bundle, hc, internal};

pub type Log<'a> = &'a dyn Fn(&str);

/// 本机直接 `sh -c`，其余经舰队线路；输出取末尾 600 个字符打印，返回是否成功。
pub fn run_on_node(fleet: &Fleet, node: &str, script: &str, input: Option<&str>, timeout: u64, log: Log) -> Result<bool, Fail> {
    let done = devcall::remote_sh(fleet, node, script, input, timeout)?;
    let output = format!("{}{}", done.stdout, done.stderr);
    let output = devcall::strip(&output);
    if !output.is_empty() {
        log(&devcall::tail(output, 600));
    }
    Ok(done.code == 0)
}

/// 部署脚本依赖设备上的 hb internal：脚本以 [`internal::locate`] 开头，设备上没有可用的 hb 时
/// 以 MISSING_CODE 退出、什么也不做；这里从发布仓库安装 hb 后重试一次。其余同 [`run_on_node`]。
pub fn run_on_node_hf(fleet: &Fleet, node: &str, script: &str, input: Option<&str>, timeout: u64, log: Log) -> Result<bool, Fail> {
    let mut done = devcall::remote_sh(fleet, node, script, input, timeout)?;
    if internal::missing(done.code, &done.stderr) {
        let version = internal::ensure_hf(node, |install| {
            let got = devcall::remote_sh(fleet, node, install, None, 600).map_err(|e| e.text().to_string())?;
            if got.code == 0 { Ok(got.stdout) } else { Err(devcall::tail(devcall::strip(&format!("{}{}", got.stdout, got.stderr)), 300).to_string()) }
        })
        .map_err(Fail::Rt)?;
        log(&format!("{node} 已从发布仓库安装 hb {version}"));
        done = devcall::remote_sh(fleet, node, script, input, timeout)?;
    }
    let output = format!("{}{}", done.stdout, done.stderr);
    let output = devcall::strip(&output);
    if !output.is_empty() {
        log(&devcall::tail(output, 600));
    }
    // 缺的是扩展：装 hb 解决不了，直接说明。
    if let Some(why) = crate::ext::device_problem(node, done.code, &done.stderr) {
        return Err(Fail::Rt(why));
    }
    Ok(done.code == 0)
}

fn node<'a>(fleet: &'a Fleet, name: &str) -> Result<&'a Node, String> {
    fleet.host(name).ok_or_else(|| format!("'{name}'"))
}

/// [role_params.<设备>.<角色>]
pub fn role_params(fleet: &Fleet, device: &str, role: &str) -> Map<String, Value> {
    fleet
        .raw
        .get("role_params")
        .and_then(Value::as_object)
        .and_then(|r| r.get(device))
        .and_then(Value::as_object)
        .and_then(|d| d.get(role))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn given<'a>(params: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    params.get(key).filter(|v| config::truthy(v))
}

// ---- Clash ----

pub(crate) fn clash(install: bool, device: &str, log: Log) -> Result<bool, String> {
    let (ok, message) = crate::clash_live::role_change(install, device)?;
    if !message.is_empty() {
        log(&message);
    }
    Ok(ok)
}

// ---- 延迟探测授权 ----

/// 延迟探测的准备与撤销：进度逐行输出，结束后再把结果的全部行打印一遍。
pub(crate) fn latency(install: bool, fleet: &Fleet, device: &str) -> Result<bool, String> {
    let sources = vec![device.to_string()];
    // fleet.toml 的写法超出 tomlkit.rs 的改写范围时 prepare_context 返回报错（latency_prepare::keys_check）。
    let context = crate::latency::prepare_context(fleet, &sources, install)?;
    let sink = |line: &str| {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    let outcome = if install {
        crate::latency_prepare::prepare(fleet, &sources, &context, &sink)
    } else {
        crate::latency_prepare::revoke(fleet, &sources, &context, &sink)?
    };
    for line in &outcome.lines {
        println!("{line}");
    }
    Ok(outcome.ok)
}

// ---- Chromium 工作桌面 ----

const CHROMIUM_ENV: [(&str, &str); 9] = [
    ("image", "HF_CHROMIUM_IMAGE"),
    ("hostname", "HF_CHROMIUM_HOSTNAME"),
    ("agent_home", "HF_CHROMIUM_AGENT_HOME"),
    ("hostkeys", "HF_CHROMIUM_HOSTKEYS"),
    ("authorized", "HF_CHROMIUM_AUTHORIZED"),
    ("config_volume", "HF_CHROMIUM_CONFIG_VOLUME"),
    ("restart", "HF_CHROMIUM_RESTART"),
    ("memory", "HF_CHROMIUM_MEMORY"),
    ("cpus", "HF_CHROMIUM_CPUS"),
];

fn chromium_env(params: &Map<String, Value>) -> Result<String, String> {
    let missing: Vec<&str> = CHROMIUM_ENV.iter().filter(|(k, _)| given(params, k).is_none()).map(|(k, _)| *k).collect();
    if !missing.is_empty() {
        return Err(format!("缺少 role_params 的 desktop 参数：{}", missing.join(", ")));
    }
    Ok(CHROMIUM_ENV.iter().map(|(k, env)| format!("{env}={}", q(&py_str(&params[*k])))).collect::<Vec<_>>().join(" "))
}

fn chromium_services(fleet: &Fleet, device: &str) -> Vec<Service> {
    services::services(fleet)
        .into_iter()
        .filter(|s| s.name == "chromium" && !s.lifecycle.is_empty() && (s.container == device || (s.container.is_empty() && s.node == device)))
        .collect()
}

pub(crate) fn chromium_install(fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    let items = chromium_services(fleet, device);
    if items.is_empty() {
        return Err("没有登记 chromium 服务，请先在 fleet.toml 登记 services.chromium".into());
    }
    for item in &items {
        if services::status(fleet, item, 20)?.status == "missing" {
            let env = chromium_env(&role_params(fleet, device, "desktop"))?;
            log(&format!("部署 {}", item.display_key()));
            let script = deploy_bundle::script(&format!("{env} sh \"$d/chromium/install.sh\""));
            let bundle = deploy_bundle::bundle(&["chromium"], &[])?;
            if !run_on_node(fleet, &item.node, &script, Some(&bundle), 900, log).map_err(|e| e.text().to_string())? {
                return Ok(false);
            }
        }
        log(&services::describe(&services::start(fleet, item)?));
    }
    Ok(true)
}

/// 只删除带 HB 标签的容器本体，不带 -v，卷和挂载目录都保留。
fn chromium_remove_script(container: &str) -> String {
    let name = q(container);
    let label = "{{index .Config.Labels \"io.hf.chromium.managed\"}}";
    format!(
        "id=$(docker inspect --format {} {name} 2>/dev/null) || exit 0; [ \"$(docker inspect --format {} \"$id\")\" = 1 ] || \
         {{ echo \"容器没有 HB 管理标签，未删除\" >&2; exit 4; }}; docker stop --time 20 \"$id\" >/dev/null && docker rm \"$id\" >/dev/null",
        q("{{.Id}}"),
        q(label)
    )
}

pub(crate) fn chromium_remove(fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    for item in chromium_services(fleet, device) {
        // 停止转发时会重新读取舰队配置。
        services::stop_forward(&config::load_fleet()?, &item.key(), None, None, None, None)?;
        let result = services::remote_line(fleet, &item, &chromium_remove_script(&item.docker_container), 60)?;
        match result {
            Some((0, _, _)) => {}
            other => {
                let detail = match other {
                    Some((_, out, err)) => devcall::strip(if err.is_empty() { &out } else { &err }).to_string(),
                    None => "连接超时".into(),
                };
                return Err(format!("{} 未移除：{}", item.display_key(), detail.chars().take(160).collect::<String>()));
            }
        }
        log(&format!("已移除容器 {}，卷和数据目录保留", item.docker_container));
    }
    Ok(true)
}

fn run_ok(argv: &[String], timeout: u64) -> bool {
    hc::run(argv, std::time::Duration::from_secs(timeout), None).is_some_and(|o| o.status.success())
}

// ---- 局域网 Tailnet 网关 ----

pub(crate) fn tailnet_gateway_install(fleet: &Fleet, device: &str) -> Result<bool, String> {
    let mut log = |line: String| println!("{line}");
    crate::tailnet_gateway::deploy(fleet, node(fleet, device)?, crate::tailnet_gateway::DEFAULT_PORT, &mut log)?;
    Ok(true)
}

/// tailnet_gateway.remove：撤下容器和登记；机密保留，重新部署时沿用，手机订阅不必换密码。
pub(crate) fn tailnet_gateway_remove(fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    let target = node(fleet, device)?;
    let container = crate::tailnet_gateway::CONTAINER;
    let script = format!("docker inspect {container} >/dev/null 2>&1 || exit 0; docker rm -f {container} >/dev/null");
    if !run_ok(&devcall::node_argv(fleet, target, &["sh".into(), "-c".into(), script])?, 60) {
        return Err("网关容器未移除".into());
    }
    log(&format!("已移除容器 {container}，~/.local/share/hf/tailnet-gw 保留"));
    if target.raw.contains_key("tailnet_gateway") {
        crate::config_cmd::set_value(&format!("nodes.{device}.tailnet_gateway"), None)?;
        log(&format!("已删除 nodes.{device}.tailnet_gateway；用 hb clash publish <手机> 重新发布设备订阅"));
    }
    Ok(true)
}

/// 宿主机以 root 运行 deploy/disk-care/install.sh（日志上限、清理脚本和每周定时器）。
pub(crate) fn disk_care(install: bool, fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    let (journal, images) = crate::roles::disk_care_params(fleet, device)?;
    let mut args = if install { vec!["on".to_string(), journal] } else { vec!["off".to_string()] };
    if install {
        args.extend(images);
    }
    let quoted: Vec<String> = args.iter().map(|a| q(a)).collect();
    let bundle = deploy_bundle::bundle(&["disk-care"], &[])?;
    let script = deploy_bundle::script(&format!("sh \"$d/disk-care/install.sh\" {}", quoted.join(" ")));
    run_on_node(fleet, device, &script, Some(&bundle), 900, log).map_err(|e| e.text().to_string())
}

/// 写入或移除安卓按需启动所需的 Waydroid drop-in（deploy/android/on-demand.sh）。
pub(crate) fn android_on_demand(install: bool, fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    let unit = crate::roles::android_on_demand_unit(fleet, device);
    if unit.is_empty() {
        log("android 服务不是按需启动（lifecycle = \"on_demand\" 且有 systemd_unit），无需 drop-in");
        return Ok(true);
    }
    let bundle = deploy_bundle::bundle(&["android"], &[])?;
    let action = if install { "on" } else { "off" };
    let script = deploy_bundle::script(&format!("sh \"$d/android/on-demand.sh\" {} {}", q(action), q(&unit)));
    run_on_node(fleet, device, &script, Some(&bundle), 120, log).map_err(|e| e.text().to_string())
}

/// 开机时建好 Clash Verge 服务恢复内核所需的用户目录（deploy/clash-verge/runtime-dir.sh），没装服务时跳过。
pub(crate) fn clash_verge_runtime(install: bool, fleet: &Fleet, device: &str, log: Log) -> Result<bool, String> {
    let bundle = deploy_bundle::bundle(&["clash-verge"], &[])?;
    let action = if install { "on" } else { "off" };
    let script = deploy_bundle::script(&format!("sh \"$d/clash-verge/runtime-dir.sh\" {action}"));
    run_on_node(fleet, device, &script, Some(&bundle), 120, log).map_err(|e| e.text().to_string())
}
