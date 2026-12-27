//! 会话树中的镜像状态与归属。看板不持有同步器，只向目标节点提交一次选择。
use super::app::{Cx, MenuLayer};
use super::sessforms::CreateSession;
use super::sessions::{Data, Scan};
use super::topo::{machine_display_name, mirror_session};
use super::tree::{Build, plain};
use super::treepage::{Msg, Tx};
use super::ui;
use crate::{
    config::{self, Fleet},
    mirror, session_write,
};
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Target {
    node: String,
    machine: Option<String>,
    version: u64,
    row: Value,
}

pub fn scan(nodes: Vec<String>, previous: Vec<Target>) -> Vec<Target> {
    let Ok(fleet) = config::load_fleet() else { return vec![] };
    let me = config::load_node().name;
    let mut targets = vec![];
    std::thread::scope(|scope| {
        for chunk in nodes.chunks(8) {
            let mut jobs = vec![];
            for n in chunk {
                let machine = if n.is_empty() {
                    None
                } else {
                    let Some(host) = fleet.node(n) else { continue };
                    Some(host.hc().to_owned())
                };
                let node = if n.is_empty() { me.clone() } else { n.clone() };
                let previous = &previous;
                jobs.push(scope.spawn(move || {
                    let doc = match mirror::board(machine.as_deref()) {
                        Ok(v) if v["value"]["node"] == node => v,
                        Ok(_) => return vec![],
                        // 未启用镜像的节点没有空间可展示。断线时保留已知空间，避免误判为解除。
                        Err(e) => {
                            return previous
                                .iter()
                                .filter(|t| t.node == node && t.machine == machine)
                                .cloned()
                                .map(|mut t| {
                                    t.row["status"] = json!("同步异常");
                                    t.row["error"] = json!(format!("等待节点恢复，{e}"));
                                    t
                                })
                                .collect();
                        }
                    };
                    let version = doc["value"]["revision"].as_u64().unwrap_or(0);
                    let now = crate::work::now_nanos() / 1_000_000_000;
                    let stale = doc["value"]["checked"].as_u64().is_some_and(|t| now.abs_diff(t) > 45);
                    doc["value"]["rows"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|row| {
                            let mut row = row.clone();
                            if stale && row.is_object() {
                                row["status"] = json!("同步异常");
                                row["error"] = json!("等待节点重新核对");
                            }
                            Target { node: node.clone(), machine: machine.clone(), version, row }
                        })
                        .collect::<Vec<_>>()
                }));
            }
            for job in jobs {
                targets.extend(job.join().unwrap_or_default());
            }
        }
    });
    targets
}

pub fn build(b: &mut Build<Data>, targets: &[Target], fleet: &Fleet) {
    if targets.is_empty() {
        return;
    }
    let title = "双向镜像";
    b.put(
        "mirrors",
        None,
        vec![vec![plain(title)]],
        title,
        Data { text: "选择空间后按 Enter 管理镜像，Esc 返回".into(), ..Default::default() },
        true,
        true,
        None,
    );
    for group in ["待关联", "已同步", "同步异常"] {
        let rows = targets.iter().filter(|t| t.row["status"] == group).collect::<Vec<_>>();
        if rows.is_empty() {
            continue;
        }
        let key = format!("mirrors/{group}");
        b.put(&key, Some("mirrors"), vec![vec![plain(group)]], group, Data { text: group.into(), ..Default::default() }, true, true, None);
        for t in rows {
            let r = &t.row;
            let host = machine_display_name(fleet, &t.node);
            let name = r["name"].as_str().filter(|x| !x.is_empty()).unwrap_or("未命名空间");
            let session = r["session"].as_str().map(|x| format!("{x} / ")).unwrap_or_default();
            let count = if r["id"].is_string() { format!("  {} 标签  {} 终端", r["tabs"], r["count"]) } else { String::new() };
            let error = r["error"].as_str().unwrap_or("");
            let text = format!("{host}  {session}{name}{count}  {error}");
            let id = r["id"].as_str().unwrap_or("");
            let detail = format!("{text}\n{id}  Enter 选择归属、解除或立即核对  Esc 返回");
            b.put(
                format!("mirror\0{}\0{id}", t.node),
                Some(&key),
                vec![vec![plain(text.clone())]],
                text.clone(),
                Data { text, detail, mirror: (!id.is_empty()).then(|| t.clone()), ..Default::default() },
                false,
                false,
                None,
            );
        }
    }
}

fn submit(t: Target, session: Option<String>, tx: Tx, cx: &mut Cx) {
    cx.notify("正在提交镜像选择…");
    std::thread::spawn(move || {
        if let Some(name) = session.as_deref().filter(|s| !s.is_empty()) {
            let node = if t.machine.is_some() { &t.node } else { "" };
            let (ok, msg) = session_write::create_or_start(node, name).unwrap_or_else(|e| (false, e));
            if !ok {
                tx.error(msg, 8);
                return;
            }
        }
        let id = t.row["id"].as_str().unwrap_or_default();
        match mirror::request(t.machine.as_deref(), &t.node, id, session.as_deref(), t.version) {
            Ok(()) => tx.info("已提交，等待目标节点核对", 5),
            Err(e) => tx.error(e, 8),
        }
        tx.send(Msg::Rescan);
        tx.send(Msg::Refresh);
    });
}

pub fn open(t: Target, scan: &Scan, tx: Tx, cx: &mut Cx) {
    let Ok(fleet) = config::load_fleet() else { return };
    let host = machine_display_name(&fleet, &t.node);
    let node = if t.machine.is_some() { t.node.as_str() } else { "" };
    let mut items = vec![];
    let mut add = |key: String, label: String| items.push(ui::Item::Choice { key, label, enabled: true });
    let legacy = mirror_session(&fleet);
    let current = t.row["session"].as_str();
    let mut names = scan.data.iter().filter(|(n, _)| n == node).flat_map(|(_, v)| v.iter().map(|s| s.name.clone())).collect::<Vec<_>>();
    if !names.iter().any(|n| n == "default") {
        names.push("default".into());
    }
    for name in names.iter().filter(|n| **n != legacy && Some(n.as_str()) != current) {
        add(format!("bind:{name}"), format!("{} {name}", if current.is_some() { "重新关联到" } else { "关联到" }));
    }
    add("new".into(), "新建会话并关联".into());
    add("check".into(), "立即核对".into());
    if current.is_some() {
        add("unlink".into(), "解除镜像，保留运行任务".into());
    }
    let heading = format!("空间归属   {host} / {}\n↑↓ 选择  Enter 确认  Esc 稍后处理", t.row["name"].as_str().unwrap_or(""));
    cx.push(
        MenuLayer::new(
            items,
            "",
            Box::new(move |key: String, cx: &mut Cx| match key.as_str() {
                "new" => cx.push(CreateSession::new(
                    vec![(String::new(), host)],
                    "",
                    vec![],
                    None,
                    Box::new(move |(_, name, _), cx| {
                        if name == legacy {
                            cx.warn("旧镜像会话不能作为归属");
                            return;
                        }
                        submit(t, Some(name), tx, cx);
                    }),
                )),
                "check" => submit(t, None, tx, cx),
                "unlink" => submit(t, Some(String::new()), tx, cx),
                _ => {
                    if let Some(name) = key.strip_prefix("bind:") {
                        submit(t, Some(name.to_owned()), tx, cx);
                    }
                }
            }),
        )
        .with_preview(heading),
    );
}
