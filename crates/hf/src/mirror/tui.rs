//! 通过 Herdr 的增量接口操作。layout.apply 会销毁原标签，不能用于重排。
use super::*;

pub struct View {
    pub socket: String,
    pub snap: Value,
    pub ids: BTreeMap<String, String>,
}

impl View {
    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        pane::herdr_call(&self.socket, method, params, Duration::from_secs(2))
    }

    pub fn read(&self, link: &mut Link, space: &str, node: &str, live: &Live) -> Result<Space> {
        if link.ws.is_empty() {
            return Ok(Space::default());
        }
        let workspace = array(&self.snap["workspaces"]).iter().find(|w| w["workspace_id"] == link.ws).ok_or("工作区暂不可见，保留终端")?;
        let mut tabs = vec![];
        for t in array(&self.snap["tabs"]).iter().filter(|t| t["workspace_id"] == link.ws) {
            let tid = required(t, "tab_id")?;
            let out = self.call("layout.export", json!({"tab_id":tid}))?;
            let root = Tree::tui(&out["layout"]["root"], &self.ids)?;
            let id = link
                .tabs
                .entry(tid.into())
                .or_insert_with(|| {
                    let stored = s(&live[root.first()]["labels"], "herdr.tab");
                    if !stored.is_empty() && link.base.is_none() && live[root.first()]["labels"]["herdr.space"] == space {
                        stored.to_owned()
                    } else {
                        tab_id(node, &link.session, &link.ws, tid)
                    }
                })
                .clone();
            let mut label = s(t, "label");
            if label == t["number"].to_string()
                && link.base.as_ref().and_then(|b| b.tabs.iter().find(|t| t.id == id)).is_none_or(|t| t.name.is_empty())
            {
                label = "";
            }
            tabs.push(Tab { id, name: label.into(), root });
        }
        if tabs.is_empty() {
            return Err("工作区没有可读的标签".into());
        }
        Ok(Space { name: s(workspace, "label").into(), tabs })
    }

    pub fn current(&self, link: &mut Link, id: &str, node: &str, live: &Live, prior: &Space) -> Result<bool> {
        if link.ws.is_empty() {
            return Ok(true);
        }
        let now = Self { socket: self.socket.clone(), snap: self.call("session.snapshot", json!({}))?["snapshot"].take(), ids: self.ids.clone() };
        Ok(now.read(link, id, node, live)? == *prior)
    }

    pub fn pane(&self, a: &str) -> Option<&str> {
        self.ids.iter().find(|(_, addr)| *addr == a).map(|(p, _)| p.as_str())
    }

    fn target(&self, a: &str) -> Result<&str> {
        self.pane(a).ok_or_else(|| format!("等待 {a} 挂接"))
    }

    fn remember(&mut self, p: &Value, a: &str) -> Result<()> {
        let id = required(p, "pane_id")?;
        self.ids.retain(|_, v| v != a);
        self.ids.insert(id.into(), a.into());
        Ok(())
    }

    fn move_to(&mut self, a: &str, destination: Value) -> Result<Value> {
        let out = self.call("pane.move", json!({"pane_id":self.target(a)?,"destination":destination,"focus":false}))?;
        let result = &out["move_result"];
        if result["changed"] != true {
            return Err(format!("窗格未移动 {}", s(result, "reason")));
        }
        let p = &result["pane"];
        self.remember(p, a)?;
        Ok(p.clone())
    }

    fn split(&mut self, tid: &str, at: &str, a: &str, down: bool, n: u32) -> Result<()> {
        let direction = if down { "down" } else { "right" };
        let ratio = n as f64 / 10000.;
        let target = self.target(at)?;
        if self.pane(a).is_some() {
            self.move_to(a, json!({"type":"tab","tab_id":tid,"target_pane_id":target,"split":direction,"ratio":ratio}))?;
        } else {
            let out =
                self.call("pane.split", json!({"target_pane_id":target,"direction":direction,"ratio":ratio,"env":{"HB_ATTACH":a},"focus":false}))?;
            self.remember(&out["pane"], a)?;
        }
        Ok(())
    }

    fn grow(&mut self, tid: &str, tree: &Tree) -> Result<()> {
        if let Tree::Split(d, n, l, r) = tree {
            self.split(tid, l.first(), r.first(), *d, *n)?;
            self.grow(tid, l)?;
            self.grow(tid, r)?;
        }
        Ok(())
    }

    fn resize(&self, tid: &str, cur: &Tree, want: &Tree, path: &mut Vec<bool>) -> Result<()> {
        if let (Tree::Split(_, old, a, b), Tree::Split(_, n, l, r)) = (cur, want) {
            if old != n {
                self.call("layout.set_split_ratio", json!({"tab_id":tid,"path":path,"ratio":*n as f64/10000.}))?;
            }
            for (side, x, y) in [(false, a, l), (true, b, r)] {
                path.push(side);
                self.resize(tid, x, y, path)?;
                path.pop();
            }
        }
        Ok(())
    }

    fn titles(&self, tree: &Tree, cur: Option<&Tree>) -> Result<()> {
        match tree {
            Tree::Pane(a, name) => {
                if title(cur, a).unwrap_or("") != name {
                    self.call("pane.rename", json!({"pane_id":self.target(a)?,"label":(!name.is_empty()).then_some(name)}))?;
                }
            }
            Tree::Split(_, _, l, r) => {
                self.titles(l, cur)?;
                self.titles(r, cur)?;
            }
        }
        Ok(())
    }

    fn arrange(&mut self, tid: &str, cur: &Tree, want: &Tree) -> Result<()> {
        let mut old = vec![];
        let mut new = vec![];
        cur.leaves(&mut old);
        want.leaves(&mut new);
        if shape(cur, want) && new.iter().all(|a| old.contains(a)) {
            for (i, a) in new.iter().enumerate() {
                if old[i] != *a {
                    let j = old.iter().position(|b| b == a).ok_or("窗格已变化")?;
                    self.call("pane.swap", json!({"source_pane_id":self.target(old[i])?,"target_pane_id":self.target(a)?}))?;
                    old.swap(i, j);
                }
            }
            return self.resize(tid, cur, want, &mut vec![]);
        }
        if let Some((at, a, d, n)) = added(cur, want) {
            return self.split(tid, at, a, d, n);
        }
        // 同标签内不能直接改变父分屏。移到临时标签后搬回，保留 PTY 和 HC 进程。
        if !old.contains(&want.first()) || old.iter().any(|a| !new.contains(a)) {
            return Err("等待跨标签移动完成".into());
        }
        for a in old.into_iter().filter(|a| *a != want.first()) {
            self.move_to(a, json!({"type":"new_tab"}))?;
        }
        self.grow(tid, want)
    }

    pub fn apply(&mut self, link: &mut Link, cur: &Space, want: &Space) -> Result<()> {
        if !link.ws.is_empty() && cur.name != want.name {
            self.call("workspace.rename", json!({"workspace_id":link.ws,"label":want.name}))?;
        }
        // 先处理接收窗格的标签，迁出后再读一次源标签，避免拿旧树调整它。
        let mut tabs = want.tabs.iter().enumerate().collect::<Vec<_>>();
        tabs.sort_by_key(|(_, tab)| {
            let mut here = vec![];
            let mut needed = vec![];
            if let Some(old) = cur.tabs.iter().find(|t| t.id == tab.id) {
                old.root.leaves(&mut here);
            }
            tab.root.leaves(&mut needed);
            here.iter().any(|a| !needed.contains(a))
        });
        for (i, tab) in tabs {
            let current = cur.tabs.iter().find(|x| x.id == tab.id);
            let tid = if let Some(prev) = current {
                let id = link.tabs.iter().find(|(_, v)| **v == tab.id).ok_or("标签未关联")?.0.clone();
                if prev.name != tab.name {
                    self.call("tab.rename", json!({"tab_id":id,"label":tab.name}))?;
                }
                if prev.root != tab.root {
                    let mut before = vec![];
                    let mut after = vec![];
                    prev.root.leaves(&mut before);
                    tab.root.leaves(&mut after);
                    if before.iter().any(|a| !after.contains(a)) {
                        return Ok(());
                    }
                    self.arrange(&id, &prev.root, &tab.root)?;
                }
                id
            } else {
                let a = tab.root.first();
                let p = if self.pane(a).is_some() {
                    self.move_to(a, json!({"type":"new_tab","workspace_id":link.ws,"label":tab.name}))?
                } else if link.ws.is_empty() {
                    let out = self.call("workspace.create", json!({"label":want.name,"env":{"HB_ATTACH":a},"focus":false}))?;
                    let p = &out["root_pane"];
                    link.ws = required(p, "workspace_id")?.into();
                    if !tab.name.is_empty() {
                        self.call("tab.rename", json!({"tab_id":p["tab_id"],"label":tab.name}))?;
                    }
                    p.clone()
                } else {
                    let out = self.call("tab.create", json!({"workspace_id":link.ws,"label":tab.name,"env":{"HB_ATTACH":a},"focus":false}))?;
                    out["root_pane"].clone()
                };
                self.remember(&p, a)?;
                let id = required(&p, "tab_id")?.to_owned();
                link.tabs.insert(id.clone(), tab.id.clone());
                self.grow(&id, &tab.root)?;
                id
            };
            self.titles(&tab.root, current.map(|t| &t.root))?;
            if cur.tabs.get(i).is_some_and(|t| t.id != tab.id) {
                self.call("tab.move", json!({"tab_id":tid,"insert_index":i}))?;
                break;
            }
        }
        Ok(())
    }
}

fn title<'a>(tree: Option<&'a Tree>, addr: &str) -> Option<&'a str> {
    match tree? {
        Tree::Pane(a, label) => (a == addr).then_some(label),
        Tree::Split(_, _, l, r) => title(Some(l), addr).or_else(|| title(Some(r), addr)),
    }
}

fn shape(a: &Tree, b: &Tree) -> bool {
    match (a, b) {
        (Tree::Pane(..), Tree::Pane(..)) => true,
        (Tree::Split(x, _, a, b), Tree::Split(y, _, l, r)) => x == y && shape(a, l) && shape(b, r),
        _ => false,
    }
}

fn added<'a>(a: &Tree, b: &'a Tree) -> Option<(&'a str, &'a str, bool, u32)> {
    match (a, b) {
        (Tree::Pane(x, _), Tree::Split(d, n, l, r)) if x == l.first() && matches!(**l, Tree::Pane(..)) && matches!(**r, Tree::Pane(..)) => {
            Some((l.first(), r.first(), *d, *n))
        }
        (Tree::Split(x, _, a, b), Tree::Split(y, _, l, r)) if x == y => added(a, l).or_else(|| added(b, r)),
        _ => None,
    }
}
