//! 挂载线路的候选与测速。
//!
//! 看板挂载页与 `hb session-route --probe` 共用：[`candidates`] 列出自动选路、本机出口与各 SSH 跳板，
//! [`probe`] 按挂载实际使用的线路测速，[`probe_all`] 逐条测量并按行输出。

use crate::config::{self, Fleet, Node};
use crate::routes::State;
use crate::speedtest::SpeedResult;
use crate::sshconfig::Selection;
use crate::{connections, container_probe, route_probe, sessions};

/// 一条候选线路：选择与菜单说明。
#[derive(Clone, Debug)]
pub struct Candidate {
    pub selection: Selection,
    pub label: String,
}

/// 目标可用的线路：自动、本机出口、经宿主机与各 SSH 跳板，与看板线路菜单一致。
pub fn candidates(fleet: &Fleet, target: &Node) -> Vec<Candidate> {
    let me = config::load_node().name;
    let state = State::load();
    let auto = match route_probe::selected_route(fleet, target, &Selection::default()) {
        Ok(current) => format!("自动选路（当前 {}）", connections::route_label(fleet, &current)),
        Err(_) => "自动选路（当前无可用线路）".into(),
    };
    let mut items = vec![Candidate { selection: Selection::default(), label: auto }];
    items.extend(container_probe::candidates(fleet, target, &me, &state).into_iter().map(|(selection, label)| Candidate { selection, label }));
    items
}

/// 按挂载会实际使用的线路测速：冷启动、交互 RTT、抖动、重传与下行吞吐。
pub fn probe(fleet: &Fleet, target: &Node, selection: &Selection, on_error: &mut dyn FnMut(String)) -> Option<SpeedResult> {
    match route_probe::selected_route(fleet, target, selection) {
        Ok(route) => route_probe::probe_route(fleet, target, &route, route_probe::MEASURE_TIMEOUT, crate::speedtest::SAMPLE_COUNT, true, on_error),
        Err(e) => {
            on_error(e);
            None
        }
    }
}

fn pad(text: &str, width: usize) -> String {
    let n = text.chars().count();
    if n >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - n)) }
}

/// 逐条测量某个挂载的候选线路，并标出当前使用的线路；挂载或节点不存在时返回 false。
pub fn probe_all(fleet: &Fleet, session: &str, label: &str, log: &mut dyn FnMut(String)) -> bool {
    let me = config::load_node().name;
    let mounts = sessions::wanted(session, fleet, &me);
    let Some((_, machine, _)) = mounts.iter().rev().find(|(l, _, _)| l == label) else {
        log(format!("会话 {session} 没有挂载 {label}"));
        return false;
    };
    let Some(target) = fleet.host_by_name(machine) else {
        log(format!("舰队中没有节点 {machine}"));
        return false;
    };
    let current = sessions::mount_routes(session, fleet).into_iter().rev().find(|(l, _)| l == label).map(|(_, s)| s).unwrap_or_default().spec();
    log(format!("{label} 的候选线路（当前 {current}）："));
    let container = target.raw.get("parent").is_some_and(config::truthy) && target.raw.get("container").is_some_and(config::truthy);
    for item in candidates(fleet, target) {
        let spec = item.selection.spec();
        let mark = if spec == current { "›" } else { " " };
        if container && !item.selection.automatic() {
            // 容器分段显示到宿主机和进容器各花多少，结果与线路页共用缓存。
            let measured = container_probe::probe(fleet, target, &item);
            container_probe::save_result(fleet, &measured);
            log(format!("{mark} {} {} · {}", pad(&spec, 22), item.label, container_probe::summary(&measured)));
            continue;
        }
        let mut errors: Vec<String> = Vec::new();
        let result = probe(fleet, target, &item.selection, &mut |e| errors.push(e));
        let text = match result {
            Some(r) => r.summary(),
            None => errors.into_iter().next().unwrap_or_else(|| "连接失败".into()),
        };
        log(format!("{mark} {} {} · {text}", pad(&spec, 22), item.label));
    }
    log(format!("设置：hb session-route {session} {label} <线路>"));
    true
}
