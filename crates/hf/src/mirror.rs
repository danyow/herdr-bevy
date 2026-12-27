//! 每个 HC 节点只有持有 daemon.lock 的进程执行镜像。控制端只提交带版本的归属选择。
mod layout;
mod tui;

use crate::{hc, pane, paths, util};
use layout::{Space, Tab, Tree};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tui::View;

type Result<T> = std::result::Result<T, String>;
type Live = BTreeMap<String, Value>;
const APP: &str = "herdr-app";
const BOARD: &str = "hf-mirror";

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn required<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|x| !x.is_empty()).ok_or_else(|| format!("缺少 {k}"))
}

fn rpc<const N: usize>(calls: [(&str, Value); N]) -> Result<[Value; N]> {
    let exe = hc::find_tool("hc").ok_or("未安装 hc")?;
    let mut input = String::new();
    for (i, (method, params)) in calls.iter().enumerate() {
        input.push_str(&json!({"jsonrpc":"2.0","id":i,"method":method,"params":params}).to_string());
        input.push('\n');
    }
    let output = hc::run(&[exe.to_string_lossy().into_owned(), "connect".into()], Duration::from_secs(4), Some(&input)).ok_or("HC 连接超时")?;
    if !output.status.success() {
        return Err("HC 连接失败".into());
    }
    let mut results = [const { Value::Null }; N];
    for line in output.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let mut v: Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        if !v["error"].is_null() {
            return Err(format!("HC {}", s(&v["error"], "message")));
        }
        let i = v["id"].as_u64().ok_or("HC 响应缺少序号")? as usize;
        *results.get_mut(i).ok_or("HC 响应序号错误")? = v["result"].take();
    }
    if results.iter().any(Value::is_null) {
        return Err("HC 响应不完整".into());
    }
    Ok(results)
}

fn get(name: &str, on: Option<&str>) -> Result<Value> {
    let [doc] = rpc([("doc.get", json!({"name":name,"on":on}))])?;
    Ok(doc)
}

// 与上游 mirror_sync 一致，发生版本冲突时放弃本轮，下一轮重新读两端并计算差异。
fn compare_set(name: &str, on: Option<&str>, old: &Value, value: &Value) -> Result<()> {
    let version = old["version"].as_u64().ok_or("缺少文档版本")?;
    let [out] = rpc([("doc.set", json!({"name":name,"on":on,"version":version,"value":value}))])?;
    if out["version"].as_u64().is_none() {
        return Err("无法确认文档版本".into());
    }
    Ok(())
}

pub fn board(on: Option<&str>) -> Result<Value> {
    get(BOARD, on)
}

pub fn request(on: Option<&str>, node: &str, id: &str, session: Option<&str>, revision: u64) -> Result<()> {
    let doc = board(on)?;
    let mut value = doc["value"].clone();
    if value["node"] != node || value["revision"] != revision || !value["request"].is_null() {
        return Err("镜像状态已变化，请刷新后重选".into());
    }
    if !array(&value["rows"]).iter().any(|r| r["id"] == id) {
        return Err("空间已变化".into());
    }
    value["request"] = json!({"id":id,"session":session});
    compare_set(BOARD, on, &doc, &value)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Link {
    session: String,
    ws: String,
    tabs: BTreeMap<String, String>,
    base: Option<Space>,
    detached: bool,
    importing: bool,
    // 同一 App 版本可能在连续拖动中收到多次差量，任何一份都可能先提交。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<(u64, Space)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied: Option<Space>,
}

impl Link {
    fn acknowledge(&mut self, version: u64, app: &Space, tui: &Space) {
        if self.sent.iter().any(|(v, sent)| *v < version && sent == app) {
            self.base = Some(app.clone());
        } else if self.applied.as_ref() == Some(tui) {
            self.base = Some(tui.clone());
        }
        self.sent.retain(|(v, _)| *v >= version);
        self.applied = None;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    node: String,
    core: String,
    links: BTreeMap<String, Link>,
    // 会话内的 terminal_id 跨工作区移动不变，pane_id 会变。
    terminals: BTreeMap<String, BTreeMap<String, String>>,
    handled: u64,
    #[serde(default)]
    order: BTreeMap<String, Vec<String>>,
}

fn state_path() -> std::path::PathBuf {
    paths::state_dir().join("mirror.json")
}
fn load() -> Result<State> {
    match std::fs::read(state_path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("镜像记录损坏，已暂停：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e.to_string()),
    }
}

fn space_id(node: &str, session: &str, ws: &str) -> String {
    format!("sphf{}", pane::digest(&[node, session, ws]))
}
fn tab_id(node: &str, session: &str, ws: &str, tab: &str) -> String {
    format!("tbhf{}", pane::digest(&[node, session, ws, tab]))
}

pub fn labels(node: &str, session: &str, ws: &str, tab: &str) -> Vec<(String, String)> {
    let mut space = space_id(node, session, ws);
    let mut tid = tab_id(node, session, ws, tab);
    if let Ok(state) = load()
        && state.node == node
    {
        for (id, l) in state.links {
            if l.session == session && l.ws == ws {
                if l.detached {
                    return vec![];
                }
                space = id;
                if let Some(saved) = l.tabs.get(tab) {
                    tid = saved.clone();
                }
                break;
            }
        }
    }
    vec![("herdr.space".into(), space), ("herdr.tab".into(), tid)]
}

pub enum Close {
    Keep,
    Unbind,
    End,
}

pub fn closing(node: &str, session: &str, addr: &str, terminal: &Value, stable: &str) -> Close {
    let id = s(&terminal["labels"], "herdr.space");
    if id.is_empty() || addr.contains('/') {
        return Close::Keep;
    }
    let Ok(state) = load() else { return Close::Keep };
    if state.node != node || state.terminals.get(session).and_then(|m| m.get(stable)).is_none_or(|a| a != addr) {
        return Close::Keep;
    }
    let Ok([hello, board]) = rpc([("hello", json!({})), ("doc.get", json!({"name":BOARD}))]) else { return Close::Keep };
    if hello["core"]["id"] != state.core || board["value"]["node"] != node || board["value"]["request"]["id"] == id {
        return Close::Keep;
    }
    match state.links.get(id) {
        Some(l) if l.detached || l.session != session => Close::Unbind,
        Some(l) if !l.importing => Close::End,
        _ => Close::Keep,
    }
}

fn bind(view: &mut View, name: &str, state: &mut State, live: &Live) -> Result<()> {
    let key = format!("hf.pane.{}.{name}", state.node);
    let known = state.terminals.entry(name.into()).or_default();
    let mut next = BTreeMap::new();
    for p in array(&view.snap["panes"]) {
        let pid = required(p, "pane_id")?;
        let terminal = required(p, "terminal_id")?;
        let mut matches = live.iter().filter(|(_, v)| v["labels"][&key] == pid);
        let by_label = matches.next().map(|(a, _)| a);
        if matches.next().is_some() {
            return Err(format!("窗格 {pid} 重复绑定"));
        }
        let Some(addr) = known.get(terminal).filter(|a| live.contains_key(*a)).or(by_label) else { continue };
        if by_label.is_some_and(|a| a != addr) || view.pane(addr).is_some() {
            return Err(format!("窗格 {pid} 身份冲突"));
        }
        let labels = &live[addr]["labels"];
        if by_label.is_none() {
            hc::label(addr, &[(&key, pid.into())])?;
        }
        view.ids.insert(pid.into(), addr.clone());
        next.insert(terminal.to_owned(), addr.clone());
        let ws = required(p, "workspace_id")?;
        let id = s(labels, "herdr.space");
        if id.is_empty() || state.links.values().any(|l| l.session == name && l.ws == ws) {
            continue;
        }
        if let Some(l) = state.links.get_mut(id) {
            if l.session == name && l.ws.is_empty() && !l.detached {
                l.ws = ws.into();
            }
            continue;
        }
        if labels.as_object().is_some_and(|m| m.keys().any(|k| k.starts_with("hf.pane.") && k != &key)) {
            continue;
        }
        state.links.insert(id.into(), Link { session: name.into(), ws: ws.into(), ..Link::default() });
    }
    // 快照可能早于关闭事件，保留仍存活的旧身份供事件核验。
    known.retain(|_, a| live.contains_key(a) && !next.values().any(|v| v == a));
    known.extend(next);
    Ok(())
}

fn local_live(data: &Value) -> Result<Live> {
    let mut live = Live::new();
    for t in data["terminals"].as_array().ok_or("HC 终端清单不完整")? {
        let a = required(t, "address")?;
        if t["state"] == "live" && !a.contains('/') {
            live.insert(a.into(), t.clone());
        }
    }
    Ok(live)
}

fn check_shell() -> Result<()> {
    let file = crate::apply::herdr_config_path();
    let cfg = std::fs::read_to_string(file).map_err(|_| "无法确认 Herdr 已启用 hf-pane-shell")?;
    let v = cfg.parse::<toml::Table>().map_err(|e| e.to_string())?;
    if !v.get("terminal").and_then(|v| v.get("default_shell")).and_then(|v| v.as_str()).is_some_and(|x| x.ends_with("/hf-pane-shell")) {
        return Err("需先启用 Herdr 的 hf-pane-shell".into());
    }
    Ok(())
}

// 记录接收顺序。定时快照补齐未发送事件的拖动，布局相同的回声不触发写入。
#[derive(Default)]
pub struct Signals {
    seq: u64,
    app: u64,
    tui: BTreeMap<String, u64>,
}
impl Signals {
    pub fn app(&mut self) {
        self.seq += 1;
        self.app = self.seq;
    }
    pub fn tui(&mut self, name: &str) {
        self.seq += 1;
        self.tui.insert(name.into(), self.seq);
    }
    fn newer(&self, name: &str) -> bool {
        self.tui.get(name).copied().unwrap_or_default() > self.app
    }
}

fn choose<T: Clone + PartialEq>(base: Option<&T>, a: &T, t: &T, tui_newer: bool) -> T {
    if base == Some(a) || (base != Some(t) && tui_newer) { t.clone() } else { a.clone() }
}

fn merge(link: &Link, a: &Space, t: &Space, newer: bool) -> Space {
    if link.importing {
        return a.clone();
    }
    let base = link.base.as_ref();
    let aa = a.addresses();
    let tt = t.addresses();
    let old = base.map(Space::addresses).unwrap_or_default();
    // App 会先按标签自动收养 TUI 新建的终端，首次看到时可能还只是默认横排。
    let app_added = aa.iter().any(|x| !tt.contains(x) && !old.contains(x));
    let tui_added = tt.iter().any(|x| !old.contains(x));
    let prefer_tui = !app_added && (tui_added || newer || base.is_none());
    let mut want = choose(base, a, t, prefer_tui);
    let legacy = a.name == format!("{} · {}", link.session, t.name);
    want.name = choose(base.map(|b| &b.name), &a.name, &t.name, newer || (base.is_none() && (a.name.is_empty() || legacy)));
    for tab in &mut want.tabs {
        let find = |v: &Space| v.tabs.iter().position(|x| x.id == tab.id);
        let (Some(i), Some(j)) = (find(a), find(t)) else { continue };
        let old = base.and_then(|v| find(v).map(|k| &v.tabs[k]));
        let (x, y) = (&a.tabs[i], &t.tabs[j]);
        tab.name = choose(old.map(|b| &b.name), &x.name, &y.name, newer || (old.is_none() && x.name.is_empty()));
        tab.root = choose(old.map(|b| &b.root), &x.root, &y.root, prefer_tui);
    }
    want
}

fn apply_request(state: &mut State, board: &Value, spaces: &[Value]) -> Result<()> {
    let req = &board["value"]["request"];
    if req.is_null() || board["version"] == state.handled {
        return Ok(());
    }
    let id = required(req, "id")?;
    if board["value"]["node"] != state.node || !spaces.iter().any(|v| v["id"] == id) {
        return Ok(());
    }
    let link = state.links.entry(id.into()).or_default();
    if let Some(name) = req["session"].as_str() {
        if name.is_empty() {
            link.detached = true;
        } else {
            crate::session_write::check_session_name(name)?;
            if link.session != name || link.detached {
                *link = Link { session: name.into(), importing: true, ..Link::default() };
            }
            link.detached = false;
        }
    } else if link.session.is_empty() {
        state.links.remove(id);
    }
    state.handled = board["version"].as_u64().ok_or("未读取到归属版本")?;
    Ok(())
}

struct Round<'a> {
    node: &'a str,
    live: &'a Live,
    doc: &'a Value,
    blocks: BTreeMap<String, Value>,
    values: Vec<Value>,
    moved: BTreeSet<String>,
    signals: &'a std::sync::Mutex<Signals>,
}

impl Round<'_> {
    fn sync(&mut self, id: &str, link: &mut Link, view: &mut View) -> Result<()> {
        let raw = self.values.iter().find(|v| v["id"] == id);
        let app = raw.map(Space::app).transpose()?.unwrap_or_default();
        if !app.tabs.is_empty()
            && app.addresses().iter().all(|a| self.moved.contains(*a))
            && !array(&view.snap["workspaces"]).iter().any(|w| w["workspace_id"] == link.ws)
        {
            self.values.retain(|v| v["id"] != id);
            return Err("正在核对迁出空间".into());
        }
        let tui = view.read(link, id, self.node, self.live)?;
        if raw.is_none() && link.base.is_some() && !tui.addresses().iter().all(|a| self.moved.contains(*a)) {
            return Err("空间暂不可见，等待 HC 核对".into());
        }
        let mut seen = BTreeSet::new();
        for addr in app.addresses() {
            let t = self.live.get(addr).ok_or_else(|| format!("等待 HC 终端 {addr} 恢复"))?;
            if !seen.insert(addr) {
                return Err("空间内终端重复".into());
            }
            if s(&t["labels"], "herdr.space") != id && !self.moved.contains(addr) {
                return Err(format!("终端 {addr} 归属待核对"));
            }
        }
        let version = self.doc["version"].as_u64().ok_or("缺少 App 布局版本")?;
        link.acknowledge(version, &app, &tui);
        let newer = self.signals.lock().unwrap_or_else(|e| e.into_inner()).newer(&link.session);
        let mut want = merge(link, &app, &tui, newer);
        if app.name.is_empty() && !tui.name.is_empty() && link.base.is_none() {
            want.name = tui.name.clone();
        }
        let aa = app.addresses();
        let tt = tui.addresses();
        let wa = want.addresses();
        if wa.is_empty() {
            return Err("没有可镜像的终端".into());
        }
        if aa.iter().chain(&tt).any(|a| !wa.contains(a) && !self.moved.contains(*a)) {
            return Err("两端终端集合不一致，保留任务等待核对".into());
        }
        if app != want {
            // 再读一次 TUI，避免把导出布局期间发生的移动或调整写回另一端。
            if !view.current(link, id, self.node, self.live, &tui)? {
                return Err("TUI 正在变化，重新核对".into());
            }
            if !wa.iter().all(|x| tt.contains(x)) {
                return Err("等待两端绑定稳定".into());
            }
            let v = match self.values.iter_mut().find(|v| v["id"] == id) {
                Some(v) => v,
                None => {
                    let folder = s(&self.live[wa[0]], "cwd");
                    self.values.push(json!({"id":id,"folder":folder,"tabs":[]}));
                    self.values.last_mut().unwrap()
                }
            };
            want.patch(v, &self.blocks)?;
            return Err("等待 App 接受布局，需启用精确布局扩展".into());
        }
        if tui != want {
            check_shell()?;
            if get(APP, None)?["version"] != self.doc["version"] {
                return Err("App 已更新，重新核对".into());
            }
            if link.ws.is_empty() && wa.iter().any(|a| view.pane(a).is_some()) {
                return Err("存在已有窗格，等待身份核对".into());
            }
            if !view.current(link, id, self.node, self.live, &tui)? {
                return Err("TUI 已更新，重新核对".into());
            }
            view.apply(link, &tui, &want)?;
            link.applied = Some(want);
            return Err("正在回读 TUI 布局".into());
        }
        let mut changed = false;
        for tab in &app.tabs {
            let mut addrs = vec![];
            tab.root.leaves(&mut addrs);
            for a in addrs {
                let labels = &self.live[a]["labels"];
                if labels["herdr.space"] != id || labels["herdr.tab"] != tab.id {
                    hc::label(a, &[("herdr.space", id.into()), ("herdr.tab", tab.id.clone())])?;
                    changed = true;
                }
            }
        }
        if changed {
            return Err("正在核对终端标签".into());
        }
        link.importing = false;
        link.sent.clear();
        link.base = Some(app);
        Ok(())
    }
}

// 每个会话只排列自己占用的空间，保持其他会话和待关联空间的相对位置。
fn order(name: &str, view: &View, state: &mut State, round: &mut Round<'_>) -> Result<()> {
    let spaces = &mut round.values;
    let mapping = state
        .links
        .iter()
        .filter(|(_, l)| !l.detached && !l.ws.is_empty() && l.session == name)
        .map(|(id, l)| (l.ws.clone(), id.clone()))
        .collect::<BTreeMap<_, _>>();
    let ws = array(&view.snap["workspaces"]);
    let tui = ws.iter().filter_map(|w| mapping.get(s(w, "workspace_id")).cloned()).collect::<Vec<_>>();
    let app = spaces.iter().map(|v| s(v, "id").to_owned()).filter(|id| tui.contains(id)).collect::<Vec<_>>();
    if tui.len() != app.len() {
        return Ok(());
    }
    if app == tui {
        state.order.insert(name.into(), app);
        return Ok(());
    }
    let old = state.order.get(name);
    let newer = round.signals.lock().unwrap_or_else(|e| e.into_inner()).newer(name);
    if choose(old, &app, &tui, newer) == tui {
        let mut wanted = tui.iter();
        for i in 0..spaces.len() {
            if !app.iter().any(|id| spaces[i]["id"] == *id) {
                continue;
            }
            let id = wanted.next().ok_or("空间顺序变化")?;
            let j = spaces.iter().position(|v| v["id"] == *id).ok_or("空间已移动")?;
            spaces.swap(i, j);
        }
    } else {
        if get(APP, None)?["version"] != round.doc["version"] {
            return Err("空间顺序已变化".into());
        }
        let i = app.iter().zip(&tui).position(|(a, b)| a != b).ok_or("空间已移动")?;
        let target = &state.links[&tui[i]].ws;
        let index = ws.iter().position(|w| w["workspace_id"] == *target).ok_or("工作区已移动")?;
        view.call("workspace.move", json!({"workspace_id":state.links[&app[i]].ws,"insert_index":index}))?;
    }
    Err("正在回读工作区顺序，写入 App 需精确布局扩展".into())
}

pub fn tick(node: &str, sessions: &[(String, String)], signals: &std::sync::Mutex<Signals>) -> Result<()> {
    let [hello, doc, board, data] =
        rpc([("hello", json!({})), ("doc.get", json!({"name":APP})), ("doc.get", json!({"name":BOARD})), ("terminal.list", json!({}))])?;
    let core = required(&hello["core"], "id")?;
    let mut state = load()?;
    let before = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
    if !state.core.is_empty() && (state.core != core || state.node != node) {
        return Err("HC 身份变化，暂停旧镜像".into());
    }
    state.node = node.into();
    state.core = core.into();
    let live = local_live(&data)?;
    let spaces = if doc["value"].is_null() { &[][..] } else { doc["value"]["spaces"].as_array().ok_or("无法解码 App 空间列表")?.as_slice() };
    let mut round = Round { node, live: &live, doc: &doc, blocks: BTreeMap::new(), values: spaces.to_vec(), moved: BTreeSet::new(), signals };
    let mut ids = BTreeSet::new();
    for sp in spaces {
        if !ids.insert(required(sp, "id")?.to_owned()) {
            return Err("空间标识重复".into());
        }
        for tab in array(&sp["tabs"]) {
            layout::blocks(&tab["root"], &mut round.blocks)?;
        }
    }
    apply_request(&mut state, &board, spaces)?;
    let pending = &board["value"]["layout"];
    if let Some(version) = pending["version"].as_u64() {
        for change in array(&pending["spaces"]) {
            if let Some(link) = state.links.get_mut(s(change, "id"))
                && !link.detached
                && !link.importing
                && let Ok(sent) = Space::app(change)
                && link.sent.last().is_none_or(|(_, last)| last != &sent)
            {
                link.sent.push((version, sent));
                // App 每半秒消费一次事件，只保留最近的请求，避免离线拖动无限累积。
                if link.sent.len() > 4 {
                    link.sent.remove(0);
                }
            }
        }
    }
    let mut views = BTreeMap::new();
    let mut problems = BTreeMap::new();
    for (name, socket) in sessions {
        let mut view = View { socket: socket.clone(), snap: Value::Null, ids: BTreeMap::new() };
        match view.call("session.snapshot", json!({})).and_then(|v| {
            view.snap = v["snapshot"].clone();
            if !view.snap["panes"].is_array() {
                return Err("会话快照不完整".into());
            }
            bind(&mut view, name, &mut state, &live)
        }) {
            Ok(()) => {
                views.insert(name.clone(), view);
            }
            Err(e) => {
                problems.insert(name, e);
            }
        }
    }
    for (name, view) in &views {
        for p in array(&view.snap["panes"]) {
            let Some(a) = view.ids.get(s(p, "pane_id")) else { continue };
            let old = s(&live[a]["labels"], "herdr.space");
            if let Some(l) = state.links.get(old)
                && l.session == *name
                && !l.detached
                && l.ws != p["workspace_id"]
            {
                let ws = required(p, "workspace_id")?;
                if !state.links.values().any(|v| v.session == *name && v.ws == ws) {
                    state.links.insert(space_id(node, name, ws), Link { session: name.clone(), ws: ws.into(), ..Link::default() });
                }
                round.moved.insert(a.clone());
            }
        }
    }
    ids.extend(state.links.keys().cloned());
    let mut rows = Vec::new();
    for id in ids {
        let raw = spaces.iter().find(|v| v["id"] == id);
        let mut row = json!({"id":id,"name":raw.map(|v|s(v,"name")).unwrap_or_default(),"tabs":raw.map(|v|array(&v["tabs"]).len()).unwrap_or(0),
            "count":live.values().filter(|v|v["labels"]["herdr.space"]==id).count(),"status":"待关联"});
        if let Some(link) = state.links.get_mut(&id) {
            if raw.is_none()
                && row["count"] == 0
                && !views.get(&link.session).is_some_and(|v| array(&v.snap["workspaces"]).iter().any(|w| w["workspace_id"] == link.ws))
            {
                if views.contains_key(&link.session) {
                    state.links.remove(&id);
                    continue;
                }
            }
            if !link.detached {
                row["session"] = json!(link.session);
                let outcome = match views.get_mut(&link.session) {
                    Some(view) => round.sync(&id, link, view),
                    None => Err(problems.get(&link.session).cloned().unwrap_or_else(|| "等待会话恢复".into())),
                };
                match outcome {
                    Ok(()) => row["status"] = json!("已同步"),
                    Err(e) => {
                        row["status"] = json!("同步异常");
                        row["error"] = json!(e);
                    }
                }
            } else {
                row["detached"] = json!(true);
            }
        }
        rows.push(row);
    }
    for (name, view) in &views {
        if rows.iter().any(|r| r["session"] == *name && r["status"] != "已同步") {
            continue;
        }
        if let Err(e) = order(name, view, &mut state, &mut round) {
            for r in rows.iter_mut().filter(|r| r["session"] == *name) {
                r["status"] = json!("同步异常");
                r["error"] = json!(e);
            }
        }
    }
    let bytes = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
    if bytes != before {
        util::atomic_write(&state_path(), &bytes, 0o600).map_err(|e| e.to_string())?;
    }
    // 由 App 在自己的事件循环内接受差量，HB 不能写正在编辑的 herdr-app 文档。
    let mut layout = Value::Null;
    if round.values != spaces {
        let mut check = BTreeMap::new();
        let mut tabs = BTreeSet::new();
        for sp in &round.values {
            for t in array(&sp["tabs"]) {
                if !tabs.insert(required(t, "id")?) {
                    return Err("拒绝写入重复的 App 标签身份".into());
                }
                layout::blocks(&t["root"], &mut check)?;
            }
        }
        if round.blocks.keys().any(|k| !check.contains_key(k)) {
            return Err("核对未通过，拒绝丢失已有窗格".into());
        }
        let order = round.values.iter().map(|v| &v["id"]).collect::<Vec<_>>();
        let delta = round.values.iter().filter(|v| !spaces.contains(v)).collect::<Vec<_>>();
        if get(APP, None)?["version"] != doc["version"] {
            return Err("App 布局已经变化，重新核对".into());
        }
        layout = json!({"version":doc["version"],"order":order,"spaces":delta});
    }
    let previous = &board["value"];
    let now = crate::work::now_nanos() / 1_000_000_000;
    let changed = previous["node"] != node
        || array(&previous["rows"]) != rows
        || !previous["request"].is_null()
        || previous["revision"].is_null()
        || previous["layout"] != layout;
    let interval = if layout.is_null() { 15 } else { 3 };
    if changed || (!rows.is_empty() && now.abs_diff(previous["checked"].as_u64().unwrap_or_default()) >= interval) {
        let revision = if changed { &board["version"] } else { &previous["revision"] };
        let result = json!({"node":node,"rows":rows,"checked":now,"revision":revision,"layout":layout});
        compare_set(BOARD, None, &board, &result)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(a: &str) -> Value {
        json!({"id":format!("p{a}"),"type":"block","content":{"terminal":a},"extension":7})
    }

    #[test]
    fn three_levels_and_private_fields_survive_round_trip() {
        let root = json!({"type":"row","children":[block("t1"),{"type":"column","children":[block("t2"),
            {"type":"row","children":[block("t3"),block("t4"),block("t5")]}]}]});
        let mut raw = json!({"id":"s","name":"工作区","folder":"/tmp","tabs":[{"id":"a","name":"标签","root":root,"future":42}]});
        let mut blocks = BTreeMap::new();
        layout::blocks(&root, &mut blocks).unwrap();
        let mut model = Space::app(&raw).unwrap();
        assert_eq!(model.addresses(), ["t1", "t2", "t3", "t4", "t5"]);
        let Tree::Split(false, n, l, r) = &mut model.tabs[0].root else { panic!() };
        *n = 3731;
        std::mem::swap(l, r);
        model.patch(&mut raw, &blocks).unwrap();
        assert_eq!(Space::app(&raw).unwrap(), model);
        assert_eq!(raw["folder"], "/tmp");
        assert_eq!(raw["tabs"][0]["future"], 42);
        assert_eq!(raw["tabs"][0]["root"]["children"][1]["id"], "pt1");
        assert_eq!(raw["tabs"][0]["root"]["children"][1]["extension"], 7);
    }

    #[test]
    fn reject_duplicate_terminal_and_unsupported_layout() {
        let mut nodes = BTreeMap::new();
        assert!(layout::blocks(&json!({"children":[block("t1"),block("t1")]}), &mut nodes).is_err());
        for root in [json!({"type":"stack"}), json!({"type":"block","content":{"mod":"files"}}), json!({"type":"column","children":[]})] {
            assert!(Space::app(&json!({"tabs":[{"id":"tab","root":root}]})).is_err());
        }
    }

    #[test]
    fn independent_names_merge_and_last_event_breaks_ties() {
        let base = Space::app(&json!({"name":"A","tabs":[{"id":"tab","name":"B","root":block("t1")}]})).unwrap();
        let link = Link { base: Some(base.clone()), ..Default::default() };
        let (mut app, mut tui) = (base.clone(), base.clone());
        app.name = "甲".into();
        tui.tabs[0].name = "乙".into();
        let both = merge(&link, &app, &tui, false);
        assert_eq!(both.name, "甲");
        assert_eq!(both.tabs[0].name, "乙");
        tui.name = "丙".into();
        let mut order = Signals::default();
        order.app();
        order.tui("demo");
        assert_eq!(merge(&link, &app, &tui, order.newer("demo")).name, "丙");
        order.app();
        assert_eq!(merge(&link, &app, &tui, order.newer("demo")).name, "甲");
        assert_eq!(merge(&link, &base, &base, true), base);
    }

    #[test]
    fn delayed_layout_echo_must_not_undo_a_newer_drag() {
        let split = |n| Space {
            name: "a".into(),
            tabs: vec![Tab {
                id: "t".into(),
                name: String::new(),
                root: Tree::Split(false, n, Box::new(Tree::Pane("t1".into(), String::new())), Box::new(Tree::Pane("t2".into(), String::new()))),
            }],
        };
        let mut link = Link { base: Some(split(5000)), sent: vec![(7, split(4300)), (7, split(6200))], ..Default::default() };
        link.acknowledge(8, &split(4300), &split(3400));
        assert_eq!(merge(&link, &split(4300), &split(3400), false), split(3400));
        assert!(link.sent.is_empty());
        link.applied = Some(split(6200));
        link.acknowledge(9, &split(5100), &split(6200));
        assert_eq!(merge(&link, &split(5100), &split(6200), true), split(5100));
    }

    #[test]
    fn no_name_guess_or_remote_duplicate() {
        let live =
            local_live(&json!({"terminals":[{"address":"box/t1","state":"live"},{"address":"t1","state":"live","labels":{"herdr.space":"s"}}]}))
                .unwrap();
        assert_eq!(live.len(), 1);
        let mut state = State { node: "lab".into(), ..Default::default() };
        let mut view = View {
            socket: String::new(),
            ids: BTreeMap::new(),
            snap: json!({"panes":[{"pane_id":"p1","terminal_id":"pty","workspace_id":"w1","label":"s"}]}),
        };
        bind(&mut view, "demo", &mut state, &live).unwrap();
        assert!(state.links.is_empty());
        let req = json!({"version":2,"value":{"node":"lab","request":{"id":"s","session":"demo"}}});
        apply_request(&mut state, &req, &[json!({"id":"s"})]).unwrap();
        assert!(state.links["s"].importing);
        let mut detach = req.clone();
        detach["version"] = json!(3);
        detach["value"]["request"]["session"] = json!("");
        apply_request(&mut state, &detach, &[json!({"id":"s"})]).unwrap();
        assert!(state.links["s"].detached);
        assert!(live.contains_key("t1"));
    }
}
