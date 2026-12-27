//! 将 App 的带权多叉树和 TUI 的二叉树归一为按 HC 地址标识的分屏树。
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Tree {
    Pane(String, String),
    Split(bool, u32, Box<Tree>, Box<Tree>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub root: Tree,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Space {
    pub name: String,
    pub tabs: Vec<Tab>,
}

pub fn ratio(v: f64) -> Result<u32> {
    let n = (v * 10000.).round() as u32;
    if !(1..10000).contains(&n) {
        return Err("分屏比例超出可表示范围".into());
    }
    Ok(n)
}

impl Tree {
    pub fn first(&self) -> &str {
        match self {
            Self::Pane(a, _) => a,
            Self::Split(_, _, l, _) => l.first(),
        }
    }

    pub fn leaves<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Pane(a, _) => out.push(a),
            Self::Split(_, _, l, r) => {
                l.leaves(out);
                r.leaves(out);
            }
        }
    }

    fn app(node: &Value, depth: usize) -> Result<Self> {
        if depth > 48 || node.get("floating").is_some_and(|v| !array(v).is_empty()) {
            return Err("布局过深或含浮动窗格，保留原布局".into());
        }
        let down = match s(node, "type") {
            "block" => return Ok(Self::Pane(required(&node["content"], "terminal")?.into(), s(node, "title").into())),
            "row" => false,
            "column" => true,
            _ => return Err("不支持此 App 布局节点".into()),
        };
        let mut children = array(&node["children"]).iter().rev();
        let weight = |child: &Value| -> Result<f64> {
            if child["size"].is_null() {
                return Ok(1.);
            }
            child["size"]["weight"].as_f64().filter(|w| *w > 0.).ok_or("不支持固定像素分屏".into())
        };
        let last = children.next().ok_or("空分屏")?;
        let mut tree = Self::app(last, depth + 1)?;
        let mut sum = weight(last)?;
        for (i, child) in children.enumerate() {
            if depth + i > 48 {
                return Err("同层分屏过多".into());
            }
            let w = weight(child)?;
            sum += w;
            tree = Self::Split(down, ratio(w / sum)?, Box::new(Self::app(child, depth + 1)?), Box::new(tree));
        }
        Ok(tree)
    }

    pub fn tui(node: &Value, ids: &BTreeMap<String, String>) -> Result<Self> {
        match s(node, "type") {
            "pane" => {
                let id = required(node, "pane_id")?;
                Ok(Self::Pane(ids.get(id).ok_or_else(|| format!("等待窗格 {id} 绑定 HC"))?.clone(), s(node, "label").into()))
            }
            "split" if matches!(s(node, "direction"), "right" | "down") => Ok(Self::Split(
                s(node, "direction") == "down",
                ratio(node["ratio"].as_f64().ok_or("缺少比例")?)?,
                Box::new(Self::tui(&node["first"], ids)?),
                Box::new(Self::tui(&node["second"], ids)?),
            )),
            _ => Err("无法读取 TUI 布局".into()),
        }
    }

    fn render(&self, nodes: &BTreeMap<String, Value>, key: &str) -> Value {
        match self {
            Self::Pane(a, title) => {
                let mut node = nodes.get(a).cloned().unwrap_or_else(|| json!({"id":format!("adopt:p:{a}"),"type":"block","content":{"terminal":a}}));
                let fields = node.as_object_mut().unwrap();
                fields.remove("size");
                fields.remove("title");
                if !title.is_empty() {
                    node["title"] = json!(title);
                }
                node
            }
            Self::Split(down, n, l, r) => {
                let mut first = l.render(nodes, &format!("{key}0"));
                let mut second = r.render(nodes, &format!("{key}1"));
                first["size"] = json!({"weight":*n as f64/10000.});
                second["size"] = json!({"weight":(10000-n) as f64/10000.});
                json!({"id":key,"type":if *down {"column"} else {"row"},"children":[first,second]})
            }
        }
    }
}

pub fn blocks(v: &Value, nodes: &mut BTreeMap<String, Value>) -> Result<()> {
    if let Some(a) = v["content"]["terminal"].as_str() {
        if nodes.insert(a.into(), v.clone()).is_some() {
            return Err(format!("App 多处引用 {a}，暂停镜像"));
        }
    }
    for child in array(&v["children"]) {
        blocks(child, nodes)?;
    }
    Ok(())
}

impl Space {
    pub fn addresses(&self) -> Vec<&str> {
        let mut items = vec![];
        for tab in &self.tabs {
            tab.root.leaves(&mut items);
        }
        items
    }
    pub fn app(v: &Value) -> Result<Self> {
        let mut tabs = vec![];
        for t in v["tabs"].as_array().ok_or("缺少标签列表")? {
            let id = required(t, "id")?.to_owned();
            if tabs.iter().any(|tab: &Tab| tab.id == id) {
                return Err("App 标签身份重复".into());
            }
            tabs.push(Tab { id, name: s(t, "name").into(), root: Tree::app(&t["root"], 0)? });
        }
        Ok(Self { name: s(v, "name").into(), tabs })
    }

    /// 仅在本轮读出的版本上修改目标标签，沿用原窗格标识和扩展字段，视图状态由 App 自行维护。
    pub fn patch(&self, space: &mut Value, nodes: &BTreeMap<String, Value>) -> Result<()> {
        space["name"] = json!(self.name);
        let tabs = space["tabs"].as_array_mut().ok_or("缺少标签列表")?;
        let mut next = Vec::new();
        for tab in &self.tabs {
            let mut t = tabs.iter().find(|x| x["id"] == tab.id).cloned().unwrap_or_else(|| json!({"id":tab.id}));
            t["name"] = json!(tab.name);
            if Tree::app(&t["root"], 0).ok().as_ref() != Some(&tab.root) {
                let root = tab.root.render(nodes, &tab.id);
                t["root"] = if matches!(tab.root, Tree::Pane(..)) { json!({"type":"row","id":tab.id,"children":[root]}) } else { root };
            }
            next.push(t);
        }
        *tabs = next;
        Ok(())
    }
}
