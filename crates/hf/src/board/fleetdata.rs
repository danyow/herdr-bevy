//! 看板各页共用的舰队快照：
//! - `snapshot`：hc 机器与全部存活终端，每次刷新重读；
//! - 机器信息：后台每 60 秒最多 8 台并行读取一次，结果放在全局缓存里，
//!   总览与机器页共用；`generation` 在有新结果时递增，页面据此重排。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::config::truthy;
use crate::pyos::py_str;

/// 一台机器的信息；本机的机器名为空串。
#[derive(Clone, Debug, Default)]
pub struct Inv {
    pub machine: String,
    pub ok: bool,
    pub error: String,
    pub data: Map<String, Value>,
}

impl Inv {
    pub fn pending(machine: &str, error: &str) -> Inv {
        Inv { machine: machine.to_string(), ok: false, error: error.to_string(), data: Map::new() }
    }
    pub fn has(&self, tool: &str) -> bool {
        self.data.get(tool).is_some_and(truthy)
    }
    pub fn controller(&self) -> bool {
        self.data.get("controller").and_then(Value::as_str) == Some("true")
    }
    pub fn get(&self, key: &str) -> String {
        self.data.get(key).map(py_str).unwrap_or_default()
    }
    /// 只取版本号（“herdr 0.9.5” → “0.9.5”）；未安装返回空。
    pub fn version(&self, tool: &str) -> String {
        let v = self.data.get(tool).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        v.split_whitespace().last().unwrap_or("").to_string()
    }
}

/// 读取一台机器的信息（同步）。
pub fn read_inventory(machine: &str) -> Inv {
    match crate::provision::inventory(machine) {
        Ok(inv) => Inv { machine: machine.to_string(), ok: inv.ok, error: inv.error, data: inv.data },
        Err(e) => Inv::pending(machine, &e),
    }
}

#[derive(Default)]
struct Store {
    inventories: BTreeMap<String, Inv>,
    loading: bool,
    last: Option<Instant>,
    generation: u64,
}

static STORE: Mutex<Store> = Mutex::new(Store { inventories: BTreeMap::new(), loading: false, last: None, generation: 0 });

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn inventories() -> BTreeMap<String, Inv> {
    store().inventories.clone()
}

pub fn inventory_of(machine: &str) -> Option<Inv> {
    store().inventories.get(machine).cloned()
}

/// 有新的机器信息时递增。
pub fn generation() -> u64 {
    store().generation
}

pub fn set_inventory(inv: Inv) {
    let mut s = store();
    s.inventories.insert(inv.machine.clone(), inv);
    s.generation += 1;
}

/// 后台重读全部机器信息：force 时立即读，否则距上次超过 60 秒才读；正在读时不重复。
pub fn refresh_inventories(force: bool) {
    {
        let mut s = store();
        if s.loading || (!force && s.last.is_some_and(|t| t.elapsed() < Duration::from_secs(60))) {
            return;
        }
        s.loading = true;
        s.last = Some(Instant::now());
    }
    std::thread::spawn(|| {
        let names = crate::provision::machines();
        let queue = Mutex::new(names.into_iter());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| loop {
                    let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some(name) = next else { break };
                    set_inventory(read_inventory(&name));
                });
            }
        });
        store().loading = false;
    });
}

/// hc 中的机器与存活终端。
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub machines: Vec<Value>,
    pub terminals: Vec<Value>,
}

/// 整理出 agent 与 status（字符串）。
pub fn normalize_terminal(t: &Value) -> Value {
    let mut t = t.clone();
    let status = t.get("status").filter(|s| s.is_object()).cloned().unwrap_or(Value::Null);
    let fg = t.get("foreground").filter(|s| s.is_object()).cloned().unwrap_or(Value::Null);
    let pick = |v: &Value, k: &str| v.get(k).filter(|x| truthy(x)).cloned();
    let agent = pick(&status, "app").or_else(|| pick(&fg, "name")).unwrap_or(Value::String(String::new()));
    let state = pick(&status, "state").unwrap_or(Value::String(String::new()));
    if let Some(obj) = t.as_object_mut() {
        obj.insert("agent".into(), agent);
        obj.insert("status".into(), state);
    }
    t
}

/// `hc events --json` 的第一条是完整快照，读完即断开；只留 live 的终端。
pub fn full_terminals(timeout: Duration) -> Vec<Value> {
    let Some(hc) = crate::hc::find_tool("hc") else { return vec![] };
    let Ok(mut child) = Command::new(hc).args(["events", "--json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return vec![];
    };
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(timeout).unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    let data: Value = if line.trim().is_empty() { Value::Null } else { serde_json::from_str(&line).unwrap_or(Value::Null) };
    data.get("terminals")
        .and_then(Value::as_array)
        .map(|ts| ts.iter().filter(|t| t.get("state").and_then(Value::as_str) == Some("live")).cloned().collect())
        .unwrap_or_default()
}

/// 读取 hc 机器与终端；hc 出错时返回错误说明。
pub fn snapshot() -> Result<Snapshot, String> {
    let machines = crate::ssh_manage::hc_machines()?;
    let terminals = full_terminals(Duration::from_secs(15)).iter().map(normalize_terminal).collect();
    Ok(Snapshot { machines, terminals })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize() {
        let t = normalize_terminal(&json!({"address": "a", "status": {"app": "claude", "state": "idle"}}));
        assert_eq!(t["agent"], "claude");
        assert_eq!(t["status"], "idle");
        let t = normalize_terminal(&json!({"address": "a", "foreground": {"name": "bash"}}));
        assert_eq!(t["agent"], "bash");
        assert_eq!(t["status"], "");
        let inv = Inv { data: json!({"herdr": "herdr 0.9.5"}).as_object().unwrap().clone(), ..Default::default() };
        assert_eq!(inv.version("herdr"), "0.9.5");
    }
}
