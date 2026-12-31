//! `hb status --stale`：列出可能已经没人用的 hc 终端。只读，不结束任何终端。
//!
//! 两类：没有窗格、停在提示符超过一天的 shell；名字只有末段编号不同、成批留下的终端（例如每换一版就新开的预览服务）。

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::{hc, pyjson};

const SHELLS: [&str; 9] = ["bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh", "nu", "login"];
const IDLE_MS: i64 = 24 * 3600 * 1000;
/// 同一批至少这么多个才提示。
const PILE: usize = 4;
/// 同时查询的终端数。
const WORKERS: usize = 8;

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn is_shell(name: &str) -> bool {
    SHELLS.contains(&name.trim_start_matches('-'))
}

/// 显示在某个 Herdr 窗格或 herdr-app 里。
fn placed(detail: &Value) -> bool {
    let labels = detail.get("labels").and_then(Value::as_object);
    labels.is_some_and(|l| l.iter().any(|(k, v)| v.as_str() != Some("") && (k == "where" || k.starts_with("herdr.") || k.starts_with("hf.pane."))))
}

/// 停在提示符的交互 shell：前台就是终端的根进程，启动参数里没有脚本或 -c。
fn idle_shell(detail: &Value) -> bool {
    let fg = &detail["foreground"];
    let argv: Vec<&str> = detail["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    text(detail, "state") == "live"
        && is_shell(text(fg, "name"))
        && fg["pid"].is_i64()
        && fg["pid"] == detail["pid"]
        && argv.iter().skip(1).all(|a| ["-l", "-i", "-il", "-li", "--login"].contains(a))
}

/// 去掉带编号的末段：`web-12a` → `web`，`batch-job14` → `batch`。
fn family(name: &str) -> Option<&str> {
    let (head, tail) = name.rsplit_once(['-', '_', '.'])?;
    (!head.is_empty() && tail.chars().any(|c| c.is_ascii_digit())).then_some(head)
}

/// 逐个查询终端详情，保持原来的顺序；查不到的为 None。
fn details(addresses: &[String]) -> Vec<Option<Value>> {
    let mut out = vec![];
    for chunk in addresses.chunks(WORKERS) {
        out.extend(std::thread::scope(|s| {
            let jobs: Vec<_> = chunk.iter().map(|a| s.spawn(move || hc::get(a))).collect();
            jobs.into_iter().map(|j| j.join().ok().flatten()).collect::<Vec<_>>()
        }));
    }
    out
}

/// (机器, 名字前缀) → 地址。机器为空表示本机。
type Piles = BTreeMap<(String, String), Vec<String>>;

fn classify(items: &[(String, Value)], now_ms: i64) -> (Vec<Value>, Piles) {
    let (mut idle, mut piles) = (vec![], Piles::new());
    for (address, detail) in items {
        if placed(detail) {
            continue;
        }
        let age = now_ms - detail["created_ms"].as_i64().unwrap_or(now_ms);
        let name = text(detail, "name");
        if idle_shell(detail) {
            if age >= IDLE_MS {
                idle.push(json!({"address": address, "name": name, "cwd": text(detail, "cwd"), "days": age / IDLE_MS}));
            }
        } else if let Some(head) = family(name) {
            let machine = address.rsplit_once('/').map_or("", |(m, _)| m);
            piles.entry((machine.to_string(), head.to_string())).or_default().push(address.clone());
        }
    }
    piles.retain(|_, v| v.len() >= PILE);
    (idle, piles)
}

pub fn main(as_json: bool) -> i32 {
    let data = match hc::call(&["ls"], Duration::from_secs(20)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    // 显示在窗格里的和正在运行 agent 的不必再查。
    let addresses: Vec<String> = (data["terminals"].as_array().into_iter().flatten())
        .filter(|t| text(t, "state") == "live" && text(t, "where").is_empty() && text(t, "status").is_empty())
        .map(|t| text(t, "address").to_string())
        .collect();
    let found = details(&addresses);
    let failed = found.iter().filter(|d| d.is_none()).count();
    let items: Vec<(String, Value)> = addresses.into_iter().zip(found).filter_map(|(a, d)| Some((a, d?))).collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let (idle, piles) = classify(&items, now);
    let away: Vec<&str> = (data["machines"].as_array().into_iter().flatten()).filter(|m| text(m, "state") != "connected").map(|m| text(m, "name")).collect();
    if as_json {
        let piles: Vec<Value> = piles.iter().map(|((m, n), a)| json!({"machine": m, "prefix": n, "addresses": a})).collect();
        println!("{}", pyjson::dumps_indent(&json!({"idle_shells": idle, "piles": piles, "failed": failed, "unreachable": away}), 2));
        return 0;
    }
    if !idle.is_empty() {
        println!("没有窗格、闲置超过一天的 shell（{} 个）：", idle.len());
        for t in &idle {
            println!("  {}  {}  {} 天  {}", text(t, "address"), text(t, "name"), t["days"], text(t, "cwd"));
        }
    }
    if !piles.is_empty() {
        println!("成批留下、仍在运行的终端：");
        for ((machine, name), list) in &piles {
            let place = if machine.is_empty() { "本机" } else { machine };
            println!("  {place}  {name}-*  {} 个：{}", list.len(), list.join(" "));
        }
    }
    if idle.is_empty() && piles.is_empty() {
        println!("没有发现闲置终端");
    } else {
        println!("只列出，不会自动清理。确认不再需要后逐个执行：hc kill <地址>; hc rm <地址>");
    }
    if failed > 0 {
        println!("{failed} 个终端没有查到详情，未列入");
    }
    if !away.is_empty() {
        println!("未连接、没有检查的机器：{}", away.join("、"));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(name: &str, argv: &[&str], fg: (&str, i64), labels: Value) -> Value {
        json!({"state": "live", "name": name, "argv": argv, "pid": 10, "foreground": {"name": fg.0, "pid": fg.1}, "created_ms": 0, "labels": labels, "cwd": "/w"})
    }

    #[test]
    fn family_needs_a_numbered_tail() {
        assert_eq!(family("batch-job14"), Some("batch"));
        assert_eq!(family("web-12a"), Some("web"));
        assert_eq!(family("review-guide"), None);
        assert_eq!(family("logs"), None);
    }

    #[test]
    fn only_unplaced_prompts_are_idle() {
        let shell = |labels| term("a", &["/bin/zsh", "-l"], ("zsh", 10), labels);
        let items = vec![
            ("m/t1".to_string(), shell(json!({"hf.spawn.by": "t9"}))),
            ("m/t2".to_string(), shell(json!({"where": "主 / 1"}))),
            ("m/t3".to_string(), shell(json!({"hf.pane.main": "w1:p1"}))),
            // 解除绑定后标签值为空。
            ("m/t4".to_string(), shell(json!({"hf.pane.main": ""}))),
            ("m/t5".to_string(), term("b", &["bash", "serve.sh"], ("bash", 10), json!({}))),
            ("m/t6".to_string(), term("c", &["bash", "-lc", "sleep 9"], ("bash", 10), json!({}))),
            ("m/t7".to_string(), term("d", &["bash"], ("vim", 11), json!({}))),
        ];
        let at = |now| classify(&items, now).0.iter().map(|t| text(t, "address").to_string()).collect::<Vec<_>>();
        assert_eq!(at(IDLE_MS), ["m/t1", "m/t4"]);
        assert!(at(IDLE_MS - 1).is_empty(), "不到一天的不列");
    }

    #[test]
    fn piles_group_by_machine_and_prefix() {
        let serve = |i: usize| term(&format!("stage-{i}a"), &["bash", "s.sh"], ("dotnet", 11), json!({}));
        let mut items: Vec<(String, Value)> = (1..=PILE).map(|i| (format!("m/t{i}"), serve(i))).collect();
        items.push(("n/t9".into(), serve(9)));
        let (idle, piles) = classify(&items, IDLE_MS * 3);
        assert!(idle.is_empty());
        assert_eq!(piles.into_iter().collect::<Vec<_>>(), [(("m".into(), "stage".into()), vec!["m/t1".into(), "m/t2".into(), "m/t3".into(), "m/t4".into()])]);
    }
}
