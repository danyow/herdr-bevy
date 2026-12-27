// 排版规则移植自 tomlkit 0.15.3 的 container.py（https://github.com/python-poetry/tomlkit），用 Rust 改写。
// MIT，Copyright (c) 2018 Sébastien Eustace。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 按 tomlkit 的排版增删改 fleet.toml 里的一张标准表（`container[key] = table`、`container.pop(key)`）。
//!
//! 只处理保守的写法：目标所在的容器是由点分表头隐式形成的超级表（如 `[sites.a]` 中的
//! `sites`），目标及其子表都有自己的表头且在文件中连续，表头不带注释，没有多行字符串。
//! 其他写法返回 `None`，调用方在任何副作用之前报错。
//!
//! 排版规则取自 tomlkit 0.15 的 Container.append / _replace_at：
//! - 新表接在容器（或最深的已存在祖先）最后一段之后；前文不以空行结尾时先补一个换行；
//! - 替换时旧表连同其后的空行和注释一起换掉，若旧表不是容器里最后一张、或旧表体以空行结尾，
//!   新表后补一个换行；
//! - 删除时整段（含其后的空行和注释）一起去掉，变空的隐式容器不再输出。
//! 新表自身：表头、键值各一行，子表前空一行，末尾不留空行。

use toml_edit::{DocumentMut, Item, Table};

/// 一张待写入的表：自身的键值（值已按 tomlkit 渲染）与子表（相对路径）。
pub struct NewTable {
    pub values: Vec<(String, String)>,
    pub subtables: Vec<(Vec<String>, Vec<(String, String)>)>,
}

struct Region {
    path: Vec<String>,
    header: bool,
    text: String,
}

fn bare(key: &str) -> bool {
    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 表头里的键路径：裸键、不含转义的基本字符串和字面字符串；其他写法返回 None。
fn header_path(inner: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = inner.trim_matches([' ', '\t']);
    loop {
        let (key, after) = if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"')?;
            if r[..end].contains('\\') {
                return None;
            }
            (r[..end].to_string(), &r[end + 1..])
        } else if let Some(r) = rest.strip_prefix('\'') {
            let end = r.find('\'')?;
            (r[..end].to_string(), &r[end + 1..])
        } else {
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            (rest[..end].to_string(), &rest[end..])
        };
        out.push(key);
        let after = after.trim_start_matches([' ', '\t']);
        if after.is_empty() {
            return Some(out);
        }
        rest = after.strip_prefix('.')?.trim_start_matches([' ', '\t']);
    }
}

/// 把文本切成区段：第 0 段是首个表头之前的内容，其后每段是一个表头及其下到下一个表头之前的所有行。
fn regions(text: &str) -> Option<Vec<Region>> {
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    if text.contains("\"\"\"") || text.contains("'''") || text.contains('\r') {
        return None;
    }
    let mut out = vec![Region { path: Vec::new(), header: false, text: String::new() }];
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        if body.trim_start().starts_with('[') {
            if !body.starts_with('[') {
                return None;
            }
            let aot = body.starts_with("[[");
            let inner = if aot {
                body.strip_prefix("[[")?.trim_end_matches([' ', '\t']).strip_suffix("]]")?
            } else {
                body.strip_prefix('[')?.trim_end_matches([' ', '\t']).strip_suffix(']')?
            };
            if inner.contains(['[', ']', '#']) {
                return None;
            }
            out.push(Region { path: header_path(inner)?, header: true, text: line.to_string() });
        } else {
            out.last_mut().unwrap().text.push_str(line);
        }
    }
    Some(out)
}

fn starts_with(path: &[String], prefix: &[String]) -> bool {
    path.len() >= prefix.len() && path[..prefix.len()] == *prefix
}

/// 路径落在 prefix 之下的区段下标；不连续时返回 None。
fn subtree(regs: &[Region], prefix: &[String]) -> Option<Vec<usize>> {
    let idx: Vec<usize> = (1..regs.len()).filter(|&i| starts_with(&regs[i].path, prefix)).collect();
    if idx.windows(2).any(|w| w[1] != w[0] + 1) {
        return None;
    }
    Some(idx)
}

fn lookup<'a>(doc: &'a DocumentMut, path: &[String]) -> Option<&'a Item> {
    let mut item = doc.as_item();
    for key in path {
        item = item.as_table_like()?.get(key)?;
    }
    Some(item)
}

/// 子树里的表都由表头给出（或为隐式超级表），没有点分键、内联表和表数组。
fn plain_subtree(table: &Table, path: &mut Vec<String>, regs: &[Region]) -> bool {
    if table.is_dotted() {
        return false;
    }
    let has_header = regs.iter().any(|r| r.header && r.path == *path);
    if table.is_implicit() == has_header {
        return false;
    }
    for (key, item) in table.iter() {
        match item {
            Item::Table(sub) => {
                path.push(key.to_string());
                let ok = plain_subtree(sub, path, regs);
                path.pop();
                if !ok {
                    return false;
                }
            }
            Item::ArrayOfTables(_) => return false,
            Item::Value(v) if v.is_inline_table() => return false,
            _ => {}
        }
    }
    true
}

/// 结构检查：表头都对应解析出的表；容器是隐式超级表；目标子树都是带表头的标准表。
fn checked(text: &str, path: &[String]) -> Option<Vec<Region>> {
    let regs = regions(text)?;
    let doc: DocumentMut = text.parse().ok()?;
    for r in &regs[1..] {
        match lookup(&doc, &r.path)? {
            Item::Table(t) if !t.is_implicit() && !t.is_dotted() => {}
            Item::ArrayOfTables(_) => {}
            _ => return None,
        }
    }
    let container = &path[..path.len() - 1];
    for n in 1..=container.len() {
        let prefix = &container[..n];
        let Some(item) = lookup(&doc, prefix) else { break };
        let Item::Table(t) = item else { return None };
        if t.is_dotted() {
            return None;
        }
        if n == container.len() && (!t.is_implicit() || regs.iter().any(|r| r.path == prefix)) {
            return None;
        }
    }
    if let Some(item) = lookup(&doc, path) {
        let Item::Table(t) = item else { return None };
        if !plain_subtree(t, &mut path.to_vec(), &regs) || t.is_implicit() {
            return None;
        }
    }
    Some(regs)
}

fn concat(regs: &[Region]) -> String {
    regs.iter().map(|r| r.text.as_str()).collect()
}

fn header(path: &[String]) -> Option<String> {
    path.iter().all(|k| bare(k)).then(|| format!("[{}]\n", path.join(".")))
}

fn render(path: &[String], table: &NewTable) -> Option<String> {
    let mut out = header(path)?;
    for (k, v) in &table.values {
        out += &format!("{k} = {v}\n");
    }
    for (rel, values) in &table.subtables {
        let full: Vec<String> = path.iter().chain(rel.iter()).cloned().collect();
        out.push('\n');
        out += &header(&full)?;
        for (k, v) in values {
            out += &format!("{k} = {v}\n");
        }
    }
    Some(out)
}

/// `container[key] = table`（容器不存在时与 setdefault 一样逐级新建隐式超级表）。
pub fn set_table(text: &str, path: &[&str], table: &NewTable) -> Option<String> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let regs = checked(text, &path)?;
    let body = render(&path, table)?;
    subtree(&regs, &path[..path.len() - 1])?;
    let idx = subtree(&regs, &path)?;
    if let (Some(&first), Some(&last)) = (idx.first(), idx.last()) {
        if regs[first].path != path {
            return None;
        }
        // 旧表是否为容器里最后一张，以及旧表体（无子表时）是否以空行结尾。
        let parent = &path[..path.len() - 1];
        let later_sibling = regs[last + 1..].iter().any(|r| starts_with(&r.path, parent) && r.path.len() > parent.len());
        let ends_ws = idx.len() == 1 && regs[first].text.ends_with("\n\n");
        let mut out = concat(&regs[..first]);
        out += &body;
        if later_sibling || ends_ws {
            out.push('\n');
        }
        out += &concat(&regs[last + 1..]);
        return Some(out);
    }
    let mut end = regs.len() - 1;
    for n in (1..path.len()).rev() {
        let found = subtree(&regs, &path[..n])?;
        if let Some(&last) = found.last() {
            end = last;
            break;
        }
    }
    let before = concat(&regs[..=end]);
    let mut out = before.clone();
    if !before.is_empty() && !before.ends_with("\n\n") {
        out.push('\n');
    }
    out += &body;
    out += &concat(&regs[end + 1..]);
    Some(out)
}

/// `container.pop(key)`（及随后把变空的隐式容器去掉）；目标不存在时原样返回。
pub fn remove_table(text: &str, path: &[&str]) -> Option<String> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let regs = checked(text, &path)?;
    subtree(&regs, &path[..path.len() - 1])?;
    let idx = subtree(&regs, &path)?;
    let (Some(&first), Some(&last)) = (idx.first(), idx.last()) else { return Some(text.to_string()) };
    if regs[first].path != path {
        return None;
    }
    Some(concat(&regs[..first]) + &concat(&regs[last + 1..]))
}

/// tomlkit 的基本字符串：转义引号、反斜杠和控制字符。
pub fn string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\u{8}' => out += "\\b",
            '\t' => out += "\\t",
            '\n' => out += "\\n",
            '\u{c}' => out += "\\f",
            '\r' => out += "\\r",
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 字符串数组（单行，逗号后空一格）。
pub fn string_array(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| string(s)).collect::<Vec<_>>().join(", "))
}

// ---- 表内的键值与表数组（扩展改写自己的目录文件时用） ----

/// tomlkit 写键：只含字母、数字、`_`、`-` 时裸写，否则写成基本字符串。
pub fn key_text(key: &str) -> String {
    if bare(key) { key.to_string() } else { string(key) }
}

/// 从 `start` 起的一个 TOML 值（单行）的结束位置。
fn value_end(s: &str, start: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = start;
    match *b.get(i)? {
        b'"' => {
            i += 1;
            while i < b.len() {
                match b[i] {
                    b'\\' => i += 2,
                    b'"' => return Some(i + 1),
                    b'\n' => return None,
                    _ => i += 1,
                }
            }
            None
        }
        b'\'' => s[i + 1..].find(['\'', '\n']).filter(|&n| b[i + 1 + n] == b'\'').map(|n| i + n + 2),
        b'[' | b'{' => {
            let mut depth = 0usize;
            while i < b.len() {
                match b[i] {
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    b'"' | b'\'' => {
                        i = value_end(s, i)?;
                        continue;
                    }
                    b'\n' | b'#' => return None,
                    _ => {}
                }
                i += 1;
            }
            None
        }
        _ => {
            let end = s[i..].find([' ', '\t', ',', ']', '}', '#', '\n', '\r']).map(|n| i + n).unwrap_or(s.len());
            (end > i).then_some(end)
        }
    }
}

/// 键（裸键、不含转义的基本字符串或字面字符串）：返回（键，结束位置）。点分键返回 None。
fn key_at(s: &str, start: usize) -> Option<(String, usize)> {
    let rest = &s[start..];
    let (key, len) = if let Some(r) = rest.strip_prefix('"') {
        let end = r.find('"')?;
        if r[..end].contains(['\\', '\n']) {
            return None;
        }
        (r[..end].to_string(), end + 2)
    } else if let Some(r) = rest.strip_prefix('\'') {
        let end = r.find('\'')?;
        if r[..end].contains('\n') {
            return None;
        }
        (r[..end].to_string(), end + 2)
    } else {
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        (rest[..end].to_string(), end)
    };
    let after = start + len;
    if s[after..].trim_start_matches([' ', '\t']).starts_with('.') {
        return None;
    }
    Some((key, after))
}

/// 一行 `key = value  # 注释`：返回（键，值的起止）。
fn kv_line(line: &str) -> Option<(String, usize, usize)> {
    let start = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (key, after) = key_at(line, start)?;
    let rest = &line[after..];
    let eq = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if !rest[eq..].starts_with('=') {
        return None;
    }
    let vstart = after + eq + 1;
    let vstart = vstart + (line[vstart..].len() - line[vstart..].trim_start_matches([' ', '\t']).len());
    let vend = value_end(line, vstart)?;
    let tail = line[vend..].trim_start_matches([' ', '\t']);
    if !(tail.is_empty() || tail == "\n" || tail.starts_with('#')) {
        return None;
    }
    Some((key, vstart, vend))
}

fn blank(line: &str) -> bool {
    line.trim_matches([' ', '\t', '\n']).is_empty()
}

fn comment(line: &str) -> bool {
    line.trim_start_matches([' ', '\t']).starts_with('#')
}

/// 带表头的标准表 path：返回它的区段下标；结构超出范围时 None，表不存在时 Some(None)。
fn plain_table(regs: &[Region], doc: &DocumentMut, path: &[String]) -> Option<Option<usize>> {
    let idx = subtree(regs, path)?;
    for r in &regs[1..] {
        lookup(doc, &r.path)?;
    }
    match lookup(doc, path) {
        None => return idx.is_empty().then_some(None),
        Some(Item::Table(t)) if !t.is_implicit() && !t.is_dotted() => {
            if t.iter().any(|(_, item)| !matches!(item, Item::Value(_))) {
                return None;
            }
        }
        _ => return None,
    }
    if idx.len() != 1 || regs[idx[0]].path != path || regs[idx[0]].text.starts_with("[[") {
        return None;
    }
    for n in 1..path.len() {
        match lookup(doc, &path[..n])? {
            Item::Table(t) if t.is_implicit() && !t.is_dotted() && !regs.iter().any(|r| r.path == path[..n]) => {}
            _ => return None,
        }
    }
    let lines: Vec<&str> = regs[idx[0]].text.split_inclusive('\n').skip(1).collect();
    if !lines.iter().all(|l| blank(l) || comment(l) || kv_line(l).is_some()) {
        return None;
    }
    Some(Some(idx[0]))
}

fn parse_doc(text: &str) -> Option<(Vec<Region>, DocumentMut)> {
    Some((regions(text)?, text.parse().ok()?))
}

/// 标准表 path 的键值（键，值的原文）；表不存在时 Some(None)。
pub fn table_entries(text: &str, path: &[&str]) -> Option<Option<Vec<(String, String)>>> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let (regs, doc) = parse_doc(text)?;
    let Some(at) = plain_table(&regs, &doc, &path)? else { return Some(None) };
    let entries = regs[at]
        .text
        .split_inclusive('\n')
        .skip(1)
        .filter_map(|l| kv_line(l).map(|(k, a, b)| (k, l[a..b].to_string())))
        .collect();
    Some(Some(entries))
}

/// `table[key] = value`：已有的键只换值的原文（保留键的写法与行尾注释），否则接在表体最后一个非空行之后。
pub fn set_key(text: &str, path: &[&str], key: &str, value: &str) -> Option<String> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let (mut regs, doc) = parse_doc(text)?;
    let at = plain_table(&regs, &doc, &path)??;
    let lines: Vec<String> = regs[at].text.split_inclusive('\n').map(str::to_string).collect();
    let mut out: Vec<String> = lines.clone();
    if let Some(n) = (1..lines.len()).find(|&n| kv_line(&lines[n]).is_some_and(|(k, _, _)| k == key)) {
        let (_, a, b) = kv_line(&lines[n]).unwrap();
        out[n] = format!("{}{value}{}", &lines[n][..a], &lines[n][b..]);
    } else {
        let last = (0..lines.len()).rev().find(|&n| !blank(&lines[n])).unwrap_or(0);
        out.insert(last + 1, format!("{} = {value}\n", key_text(key)));
    }
    regs[at].text = out.concat();
    Some(concat(&regs))
}

/// `del table[key]`：整行去掉；键不存在时原样返回。
pub fn remove_key(text: &str, path: &[&str], key: &str) -> Option<String> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    let (mut regs, doc) = parse_doc(text)?;
    let at = plain_table(&regs, &doc, &path)??;
    let lines: Vec<&str> = regs[at].text.split_inclusive('\n').collect();
    let kept: Vec<&str> =
        lines.iter().enumerate().filter(|(n, l)| *n == 0 || !kv_line(l).is_some_and(|(k, _, _)| k == key)).map(|(_, l)| *l).collect();
    regs[at].text = kept.concat();
    Some(concat(&regs))
}

/// 内联表 `{k = v, …}` 的各项（键，值的原文）；写法超出范围时 None。
pub fn inline_items(value: &str) -> Option<Vec<(String, String)>> {
    let s = value.strip_prefix('{')?;
    let mut out = Vec::new();
    let mut i = 0;
    let ws = |i: usize| i + (s[i..].len() - s[i..].trim_start_matches([' ', '\t']).len());
    loop {
        i = ws(i);
        if s[i..].starts_with('}') {
            return (i + 1 == s.len() && (out.is_empty() || !s[..i].trim_end().ends_with(','))).then_some(out);
        }
        let (key, after) = key_at(s, i)?;
        i = ws(after);
        s[i..].starts_with('=').then_some(())?;
        i = ws(i + 1);
        let end = value_end(s, i)?;
        out.push((key, s[i..end].to_string()));
        i = ws(end);
        if s[i..].starts_with(',') {
            i += 1;
        } else if !s[i..].starts_with('}') {
            return None;
        }
    }
}

/// 一个表数组元素：保留原有的第 n 项（原文），或新写的一项（含表头的完整文本）。
pub enum AotItem {
    Kept(usize),
    New(String),
}

/// 表数组 `[[name]]` 的原文各项；不存在时为空。结构超出范围时 None。
pub fn aot_items(text: &str, name: &str) -> Option<Vec<String>> {
    let path = vec![name.to_string()];
    let (regs, doc) = parse_doc(text)?;
    let idx = subtree(&regs, &path)?;
    match lookup(&doc, &path) {
        None if idx.is_empty() => return Some(vec![]),
        Some(Item::ArrayOfTables(_)) => {}
        _ => return None,
    }
    if idx.iter().any(|&i| regs[i].path != path || !regs[i].text.starts_with("[[")) {
        return None;
    }
    Some(idx.iter().map(|&i| regs[i].text.clone()).collect())
}

/// `doc[name] = aot(items)`（items 为空时 `del doc[name]`）：按 tomlkit 重建表数组，元素之间补一个换行。
pub fn replace_aot(text: &str, name: &str, items: &[AotItem]) -> Option<String> {
    let path = vec![name.to_string()];
    let old = aot_items(text, name)?;
    let regs = regions(text)?;
    let idx = subtree(&regs, &path)?;
    let parts: Vec<String> = items
        .iter()
        .map(|item| match item {
            AotItem::Kept(n) => old.get(*n).cloned(),
            AotItem::New(t) => Some(t.clone()),
        })
        .collect::<Option<_>>()?;
    let body = parts.join("\n");
    if let (Some(&first), Some(&last)) = (idx.first(), idx.last()) {
        return Some(concat(&regs[..first]) + &body + &concat(&regs[last + 1..]));
    }
    if parts.is_empty() {
        return Some(text.to_string());
    }
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    Some(out + &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(values: &[(&str, &str)]) -> NewTable {
        NewTable { values: values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), subtables: vec![] }
    }

    #[test]
    fn add_replace_remove() {
        let text = "[defaults]\nyolo = true\n\n[sites.alpha]\ndomain = \"a\"  # c\nx = \"u\"\n\n# 注释\n[nodes.a]\nuser = \"x\"\n";
        let added = set_table(text, &["sites", "new"], &t(&[("domain", "\"n\"")])).unwrap();
        assert_eq!(added, "[defaults]\nyolo = true\n\n[sites.alpha]\ndomain = \"a\"  # c\nx = \"u\"\n\n# 注释\n\n[sites.new]\ndomain = \"n\"\n[nodes.a]\nuser = \"x\"\n");
        let replaced = set_table(text, &["sites", "alpha"], &t(&[("domain", "\"b\"")])).unwrap();
        assert_eq!(replaced, "[defaults]\nyolo = true\n\n[sites.alpha]\ndomain = \"b\"\n[nodes.a]\nuser = \"x\"\n");
        assert_eq!(remove_table(text, &["sites", "alpha"]).unwrap(), "[defaults]\nyolo = true\n\n[nodes.a]\nuser = \"x\"\n");
        let absent = "[nodes.a]\nuser = \"x\"\n";
        assert_eq!(set_table(absent, &["sites", "n"], &t(&[("d", "1")])).unwrap(), "[nodes.a]\nuser = \"x\"\n\n[sites.n]\nd = 1\n");
    }

    #[test]
    fn unsupported_layouts() {
        assert!(set_table("[sites]\n[sites.a]\nd = 1\n", &["sites", "b"], &t(&[])).is_none());
        assert!(set_table("sites.a.d = 1\n", &["sites", "b"], &t(&[])).is_none());
        assert!(set_table("[sites.a]\nd = 1\n[x]\n[sites.b]\nd = 1\n", &["sites", "c"], &t(&[])).is_none());
        assert!(set_table("[a]\nx = \"\"\"\n[b]\n\"\"\"\n", &["sites", "c"], &t(&[])).is_none());
        assert!(set_table("[sites.a] # c\nd = 1\n", &["sites", "c"], &t(&[])).is_none());
    }

    #[test]
    fn quoted_headers_and_strings() {
        assert_eq!(header_path("work.projects.\"a.b/c\""), Some(vec!["work".into(), "projects".into(), "a.b/c".into()]));
        assert_eq!(string("x\"\\\n\t\u{1}\u{7f}é"), "\"x\\\"\\\\\\n\\t\\u0001\\u007fé\"");
    }
}
