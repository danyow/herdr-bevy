//! 工作树表格与详情文本，命令行与看板共用同一套格式。

use serde_json::Value;

use crate::config::truthy;
use crate::pyos::{self, py_str};

pub const COLUMNS: [&str; 11] = ["名称", "分支", "合并", "改动", "未推送", "磁盘(忽略项)", "内存", "创建", "最近活跃", "状态", "建议"];
const LIMITS: [usize; 11] = [44, 36, 18, 5, 6, 14, 7, 11, 18, 14, 18];
pub const SORTS: [&str; 5] = ["active", "created", "mem", "name", "size"];

/// unicodedata.east_asian_width 为 W 或 F 的码位区间（Unicode 15.1.0；许可证见 THIRD-PARTY-NOTICES.md）。
const WIDE: [(u32, u32); 120] = [
    (0x1100, 0x115F), (0x231A, 0x231B), (0x2329, 0x232A), (0x23E9, 0x23EC), (0x23F0, 0x23F0), (0x23F3, 0x23F3),
    (0x25FD, 0x25FE), (0x2614, 0x2615), (0x2648, 0x2653), (0x267F, 0x267F), (0x2693, 0x2693), (0x26A1, 0x26A1),
    (0x26AA, 0x26AB), (0x26BD, 0x26BE), (0x26C4, 0x26C5), (0x26CE, 0x26CE), (0x26D4, 0x26D4), (0x26EA, 0x26EA),
    (0x26F2, 0x26F3), (0x26F5, 0x26F5), (0x26FA, 0x26FA), (0x26FD, 0x26FD), (0x2705, 0x2705), (0x270A, 0x270B),
    (0x2728, 0x2728), (0x274C, 0x274C), (0x274E, 0x274E), (0x2753, 0x2755), (0x2757, 0x2757), (0x2795, 0x2797),
    (0x27B0, 0x27B0), (0x27BF, 0x27BF), (0x2B1B, 0x2B1C), (0x2B50, 0x2B50), (0x2B55, 0x2B55), (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3), (0x2F00, 0x2FD5), (0x2FF0, 0x303E), (0x3041, 0x3096), (0x3099, 0x30FF), (0x3105, 0x312F),
    (0x3131, 0x318E), (0x3190, 0x31E3), (0x31EF, 0x321E), (0x3220, 0x3247), (0x3250, 0x4DBF), (0x4E00, 0xA48C),
    (0xA490, 0xA4C6), (0xA960, 0xA97C), (0xAC00, 0xD7A3), (0xF900, 0xFAFF), (0xFE10, 0xFE19), (0xFE30, 0xFE52),
    (0xFE54, 0xFE66), (0xFE68, 0xFE6B), (0xFF01, 0xFF60), (0xFFE0, 0xFFE6), (0x16FE0, 0x16FE4), (0x16FF0, 0x16FF1),
    (0x17000, 0x187F7), (0x18800, 0x18CD5), (0x18D00, 0x18D08), (0x1AFF0, 0x1AFF3), (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE), (0x1B000, 0x1B122), (0x1B132, 0x1B132), (0x1B150, 0x1B152), (0x1B155, 0x1B155),
    (0x1B164, 0x1B167), (0x1B170, 0x1B2FB), (0x1F004, 0x1F004), (0x1F0CF, 0x1F0CF), (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A), (0x1F200, 0x1F202), (0x1F210, 0x1F23B), (0x1F240, 0x1F248), (0x1F250, 0x1F251),
    (0x1F260, 0x1F265), (0x1F300, 0x1F320), (0x1F32D, 0x1F335), (0x1F337, 0x1F37C), (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA), (0x1F3CF, 0x1F3D3), (0x1F3E0, 0x1F3F0), (0x1F3F4, 0x1F3F4), (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440), (0x1F442, 0x1F4FC), (0x1F4FF, 0x1F53D), (0x1F54B, 0x1F54E), (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A), (0x1F595, 0x1F596), (0x1F5A4, 0x1F5A4), (0x1F5FB, 0x1F64F), (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC), (0x1F6D0, 0x1F6D2), (0x1F6D5, 0x1F6D7), (0x1F6DC, 0x1F6DF), (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC), (0x1F7E0, 0x1F7EB), (0x1F7F0, 0x1F7F0), (0x1F90C, 0x1F93A), (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF), (0x1FA70, 0x1FA7C), (0x1FA80, 0x1FA88), (0x1FA90, 0x1FABD), (0x1FABF, 0x1FAC5),
    (0x1FACE, 0x1FADB), (0x1FAE0, 0x1FAE8), (0x1FAF0, 0x1FAF8), (0x20000, 0x2FFFD), (0x30000, 0x3FFFD),
];

/// 按终端显示宽度计算，中文占两列（unicodedata.east_asian_width 为 W/F 的字符）。
pub fn char_width(c: char) -> usize {
    let n = c as u32;
    let mut lo = 0;
    let mut hi = WIDE.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (a, b) = WIDE[mid];
        if n < a {
            hi = mid;
        } else if n > b {
            lo = mid + 1;
        } else {
            return 2;
        }
    }
    1
}

pub fn width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// 右侧补空格到指定显示宽度。
pub fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(width(s))))
}

/// 超出显示宽度时截断并加省略号。
pub fn clip(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        if (used + char_width(c)) as isize > w as isize - 1 {
            break;
        }
        used += char_width(c);
        out.push(c);
    }
    out + "…"
}

/// 按字符数左对齐。
pub fn ljust(s: &str, n: usize) -> String {
    format!("{s}{}", " ".repeat(n.saturating_sub(s.chars().count())))
}

/// 按字符数右对齐。
pub fn rjust(s: &str, n: usize) -> String {
    format!("{}{s}", " ".repeat(n.saturating_sub(s.chars().count())))
}

/// 取数值（整数或浮点）；None、0 与非数值按假处理时由调用方判断。
pub fn num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(*b as i64 as f64),
        _ => None,
    }
}

/// 取数值；缺失或为空值时为 0。
pub fn num_or0(v: Option<&Value>) -> f64 {
    num(v).unwrap_or(0.0)
}

/// 把时间戳写成“几小时前”这样的相对时间。
pub fn ago(ts: Option<&Value>, now: f64) -> String {
    let Some(ts) = ts.filter(|v| truthy(v)).and_then(|v| num(Some(v))) else { return "-".into() };
    let s = (now - ts).max(0.0);
    if s < 90.0 {
        "刚刚".into()
    } else if s < 3600.0 {
        format!("{:.0}分钟前", (s / 60.0).floor())
    } else if s < 48.0 * 3600.0 {
        format!("{:.0}小时前", s / 3600.0)
    } else {
        format!("{:.0}天前", s / 86400.0)
    }
}

/// 当年显示月日时分，跨年显示完整日期。
pub fn stamp(ts: Option<&Value>) -> String {
    let Some(ts) = ts.filter(|v| truthy(v)).and_then(|v| num(Some(v))) else { return "-".into() };
    let same_year = pyos::local_year(ts) == pyos::local_year(pyos::now());
    pyos::strftime_local(if same_year { "%m-%d %H:%M" } else { "%Y-%m-%d" }, ts)
}

/// 字节数写成 K/M/G（None 为 "-"）。
pub fn size(n: Option<&Value>) -> String {
    match n {
        None | Some(Value::Null) => "-".into(),
        Some(v) => size_num(num(Some(v)).unwrap_or(0.0), v.is_f64()),
    }
}

/// 字节数写成 K/M/G；`float` 表示原值是浮点数（只影响不足 1K 时的写法）。
pub fn size_num(n: f64, float: bool) -> String {
    for (unit, scale) in [("G", (1u64 << 30) as f64), ("M", (1u64 << 20) as f64), ("K", 1024.0)] {
        if n.abs() >= scale {
            return if unit == "G" { format!("{:.1}{unit}", n / scale) } else { format!("{:.0}{unit}", n / scale) };
        }
    }
    if float { format!("{}B", crate::pyjson::float_repr(n)) } else { format!("{}B", n as i64) }
}

pub fn size_int(n: i64) -> String {
    size_num(n as f64, false)
}

/// 进程内存：按共享比例分摊的内存求和，取不到时用 RSS。
pub fn memory(t: &Value) -> i64 {
    t.get("processes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|p| {
            let pick = |k: &str| p.get(k).filter(|v| truthy(v)).and_then(|v| num(Some(v)));
            pick("pss").or_else(|| pick("rss")).unwrap_or(0.0) as i64
        })
        .sum()
}

fn get_text(t: &Value, key: &str, default: &str) -> String {
    match t.get(key) {
        None => default.to_string(),
        Some(v) => py_str(v),
    }
}

fn flag(t: &Value, key: &str) -> bool {
    t.get(key).is_some_and(truthy)
}

/// 合并状态的简短说明。
pub fn merge_text(t: &Value) -> String {
    if flag(t, "missing") {
        return "-".into();
    }
    match t.get("merge_state").and_then(Value::as_str) {
        Some("merged") => "已合入".into(),
        Some("equivalent") => format!("已合入(等价,领先{})", get_text(t, "ahead", "0")),
        Some("unmerged") => {
            let n = match t.get("unique") {
                Some(v) if !v.is_null() => py_str(v),
                _ => get_text(t, "ahead", "?"),
            };
            format!("未合入 +{n}")
        }
        _ => "未知".into(),
    }
}

/// 相对公共目录显示名称，便于在窄终端中辨认。
pub fn name_of(path: &str, base: &str) -> String {
    let rel = pyos::relpath(path, base);
    if rel.starts_with("..") { path.to_string() } else { rel }
}

pub fn path_of(t: &Value) -> String {
    t.get("path").map(py_str).unwrap_or_default()
}

/// 所有仓库的公共上级目录。
pub fn base_of(trees: &[Value]) -> String {
    let mut repos: Vec<String> = trees.iter().map(|t| pyos::dirname(&t.get("repo").map(py_str).unwrap_or_default())).collect();
    repos.sort();
    repos.dedup();
    if repos.is_empty() { "/".into() } else { pyos::commonpath(&repos) }
}

/// 工作树表格的一行，列顺序与 COLUMNS 一致。
pub fn row(t: &Value, base: &str, now: f64) -> Vec<String> {
    let disk = match t.get("disk_bytes") {
        None | Some(Value::Null) => "-".to_string(),
        Some(d) => {
            let ignored = num_or0(t.get("ignored_bytes"));
            size(Some(d)) + &if ignored > (1u64 << 20) as f64 { format!("({})", size(t.get("ignored_bytes"))) } else { String::new() }
        }
    };
    let unpushed = if flag(t, "missing") || t.get("branch").and_then(Value::as_str) == Some("detached") {
        "-".to_string()
    } else if !flag(t, "upstream") {
        "无远端".to_string()
    } else {
        get_text(t, "unpushed", "-")
    };
    let state = if flag(t, "active_now") {
        format!("● 活跃{}", if flag(t, "active_why") { format!("({})", py_str(&t["active_why"])) } else { String::new() })
    } else {
        "○ 闲置".to_string()
    };
    let src = t.get("last_active_src").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "-".into());
    let active = format!("{}·{src}", ago(t.get("last_active_at"), now));
    let mem = memory(t);
    vec![
        name_of(&path_of(t), base),
        get_text(t, "branch", "-"),
        merge_text(t),
        t.get("files").and_then(Value::as_array).map(Vec::len).unwrap_or(0).to_string(),
        unpushed,
        disk,
        if mem != 0 { size_int(mem) } else { "-".into() },
        stamp(t.get("created_at")),
        active,
        state,
        get_text(t, "advice", "-"),
    ]
}

/// 纯文本表格。
pub fn table(trees: &[Value], now: f64) -> String {
    let base = base_of(trees);
    let rows: Vec<Vec<String>> = trees.iter().map(|t| row(t, &base, now)).collect();
    let widths: Vec<usize> = (0..COLUMNS.len())
        .map(|i| LIMITS[i].min(rows.iter().map(|r| width(&r[i])).chain([width(COLUMNS[i])]).max().unwrap_or(0)))
        .collect();
    let mut lines = vec![
        COLUMNS.iter().zip(&widths).map(|(h, w)| pad(h, *w)).collect::<Vec<_>>().join("  "),
        widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("  "),
    ];
    for r in &rows {
        lines.push(r.iter().zip(&widths).map(|(c, w)| pad(&clip(c, *w), *w)).collect::<Vec<_>>().join("  "));
    }
    lines.join("\n")
}

/// 数量、磁盘、内存与可回收空间汇总。
pub fn summary(trees: &[Value]) -> String {
    let disk = |t: &Value| t.get("disk_bytes").filter(|v| truthy(v)).cloned().unwrap_or(Value::from(0));
    let total = sum_values(trees.iter().map(disk));
    let reclaim = sum_values(trees.iter().filter(|t| t.get("advice").and_then(Value::as_str) == Some("可回收")).map(disk));
    format!(
        "共 {} 个 | 活跃 {} | 未合入 {} | 有未提交 {} | 磁盘 {} | 内存 {} | 可回收 {}",
        trees.len(),
        trees.iter().filter(|t| flag(t, "active_now")).count(),
        trees.iter().filter(|t| t.get("merge_state").and_then(Value::as_str) == Some("unmerged")).count(),
        trees.iter().filter(|t| flag(t, "files")).count(),
        size(Some(&total)),
        size_int(trees.iter().map(memory).sum()),
        size(Some(&reclaim)),
    )
}

/// 求和：全是整数时得整数，出现浮点后为浮点。
pub fn sum_values(values: impl Iterator<Item = Value>) -> Value {
    let mut int: i64 = 0;
    let mut float: Option<f64> = None;
    for v in values {
        match (&mut float, v.as_i64()) {
            (None, Some(i)) => int += i,
            (None, None) => float = Some(int as f64 + v.as_f64().unwrap_or(0.0)),
            (Some(f), _) => *f += v.as_f64().unwrap_or(0.0),
        }
    }
    match float {
        Some(f) => Value::from(f),
        None => Value::from(int),
    }
}

/// 单个工作树的完整证据，按人能读的顺序排列。
pub fn detail(t: &Value, sessions: &[Value], now: f64) -> String {
    let text_or = |k: &str, d: &str| t.get(k).filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| d.to_string());
    let project = t.get("alias").filter(|v| truthy(v)).or(t.get("project")).map(py_str).unwrap_or_else(|| "None".into());
    let mut lines = vec![
        format!("路径      {}", path_of(t)),
        format!("项目      {project}    分支 {}    目标 {}", get_text(t, "branch", "None"), text_or("target", "无")),
    ];
    if flag(t, "missing") {
        let unregistered = t.get("registered").is_some_and(|v| !truthy(v));
        lines.push(format!("目录不存在{}", if unregistered { "（已从 Git 登记移除）" } else { "" }));
    }
    let state = if flag(t, "active_now") { format!("活跃({})", text_or("active_why", "")) } else { "闲置".into() };
    lines.push(format!(
        "合并      {}    领先 {}    独有补丁 {}    远端 {}    未推送 {}",
        merge_text(t),
        get_text(t, "ahead", "-"),
        get_text(t, "unique", "-"),
        text_or("upstream", "无"),
        get_text(t, "unpushed", "-")
    ));
    lines.push(format!("           {}；目标引用更新于 {}", get_text(t, "merge_evidence", ""), ago(t.get("last_fetch"), now)));
    lines.push(format!(
        "时间      创建 {}    最近活跃 {}（{}）    状态 {state}",
        stamp(t.get("created_at")),
        ago(t.get("last_active_at"), now),
        text_or("last_active_src", "-")
    ));
    lines.push(format!(
        "           改动 {} | git操作 {} | 提交 {} | 会话操作 {}",
        ago(t.get("files_at"), now),
        ago(t.get("reflog_at"), now),
        ago(t.get("commit_at"), now),
        ago(t.get("session_at"), now)
    ));
    lines.push(format!("最近提交   {}", text_or("last_commit", "-")));
    lines.push(format!("建议      {}", get_text(t, "advice", "-")));
    if let Some(m) = t.get("retained").filter(|v| truthy(v)) {
        let key = m.get("iid").filter(|v| truthy(v)).or(m.get("key")).map(py_str).unwrap_or_else(|| "None".into());
        let note = m.get("note").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        lines.push(format!("外部登记   {key} {} {note}", get_text(m, "status", "None")));
    }
    // 忽略项可能包含手写资料，不能仅凭目录大小推断为可重建。
    if let Some(paths) = t.get("ignored_paths") {
        lines.push(format!("忽略项示例 {paths}"));
    }
    if let Some(e) = t.get("registry_error") {
        lines.push(format!("登记错误   {}", py_str(e)));
    }
    if flag(t, "error") {
        lines.push(format!("检查错误   {}", py_str(&t["error"])));
    }
    let mut procs: Vec<Value> = t.get("processes").and_then(Value::as_array).cloned().unwrap_or_default();
    let mem_of = |p: &Value| {
        let pick = |k: &str| p.get(k).filter(|v| truthy(v)).and_then(|v| num(Some(v)));
        pick("pss").or_else(|| pick("rss")).unwrap_or(0.0)
    };
    procs.sort_by(|a, b| mem_of(b).partial_cmp(&mem_of(a)).unwrap_or(std::cmp::Ordering::Equal));
    lines.push(format!(
        "进程      {} 个，内存 {}{}",
        procs.len(),
        size_int(memory(t)),
        if flag(t, "process_unknown") { "；有无法判定归属的进程" } else { "" }
    ));
    for p in procs.iter().take(10) {
        let cpu = match p.get("cpu_percent") {
            None | Some(Value::Null) => "-".to_string(),
            Some(v) => format!("{:.0}%", num(Some(v)).unwrap_or(0.0)),
        };
        let mem = p.get("pss").filter(|v| truthy(v)).or(p.get("rss"));
        lines.push(format!(
            "  {} {} {} {}  CPU {cpu}{}",
            ljust(&get_text(p, "pid", ""), 8),
            ljust(&get_text(p, "kind", ""), 6),
            ljust(&get_text(p, "name", ""), 20),
            rjust(&size(mem), 7),
            if flag(p, "test") { "  测试" } else { "" }
        ));
    }
    let files: Vec<Value> = t.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    if !files.is_empty() {
        lines.push(format!("未提交    {} 个", files.len()));
        for f in files.iter().take(15) {
            lines.push(format!("  {} {}", get_text(f, "status", ""), get_text(f, "path", "")));
        }
        if files.len() > 15 {
            lines.push(format!("  … 另有 {} 个", files.len() - 15));
        }
    }
    if t.get("disk_bytes").is_some_and(|v| !v.is_null()) {
        lines.push(format!(
            "磁盘      {}，其中 Git 忽略项 {}，统计于 {}",
            size(t.get("disk_bytes")),
            size(t.get("ignored_bytes")),
            ago(t.get("disk_at"), now)
        ));
        for e in t.get("disk_detail").and_then(Value::as_array).into_iter().flatten().take(8) {
            let name = e.get(0).map(py_str).unwrap_or_default();
            let ignored = e.get(2).is_some_and(truthy);
            lines.push(format!("  {}  {name}{}", rjust(&size(e.get(1)), 7), if ignored { "  [ignored]" } else { "" }));
        }
    }
    let empty = Value::Object(Default::default());
    let act = t.get("activity").filter(|v| truthy(v)).unwrap_or(&empty);
    let started = t.get("native").filter(|v| truthy(v)).unwrap_or(&empty);
    if flag(act, "sessions") || flag(started, "claude") || flag(started, "codex") {
        let live: Vec<&Value> = sessions.iter().filter(|s| flag(s, "active")).filter_map(|s| s.get("id")).collect();
        lines.push(format!(
            "会话      操作过此目录 {} 个（写入 {} / 执行 {}）；在此启动 Claude {} / Codex {}",
            get_text(act, "sessions", "0"),
            get_text(act, "writes", "0"),
            get_text(act, "execs", "0"),
            get_text(started, "claude", "0"),
            get_text(started, "codex", "0")
        ));
        for r in act.get("recent").and_then(Value::as_array).into_iter().flatten() {
            let session = get_text(r, "session", "");
            let mark = if r.get("session").is_some_and(|s| live.contains(&s)) { "●" } else { " " };
            let short: String = session.chars().take(22).collect();
            lines.push(format!(
                "  {mark} {} 写{} 执{} {} {}",
                ljust(&short, 22),
                ljust(&get_text(r, "writes", ""), 4),
                ljust(&get_text(r, "execs", ""), 5),
                ljust(&ago(r.get("last"), now), 10),
                r.get("title").filter(|v| truthy(v)).map(py_str).unwrap_or_default()
            ));
        }
    }
    lines.join("\n")
}

/// 任务归属（report.task_keys）：同一上级目录下来自不同仓库的工作树合并为一个任务。
pub fn task_keys(trees: &[Value]) -> Vec<(String, (String, String))> {
    let mut siblings: Vec<(String, Vec<String>)> = Vec::new();
    let repo_of = |t: &Value| t.get("repo").map(py_str).unwrap_or_default();
    for t in trees.iter().filter(|t| !flag(t, "main")) {
        let parent = pyos::dirname(&path_of(t));
        match siblings.iter_mut().find(|(p, _)| *p == parent) {
            Some(entry) => entry.1.push(repo_of(t)),
            None => siblings.push((parent, vec![repo_of(t)])),
        }
    }
    let mut out = Vec::new();
    for t in trees {
        let path = path_of(t);
        let parent = pyos::dirname(&path);
        let repos = siblings.iter().find(|(p, _)| *p == parent).map(|(_, r)| r.clone()).unwrap_or_default();
        let mut unique = repos.clone();
        unique.sort();
        unique.dedup();
        let flat = pyos::path_name(&parent) == pyos::path_name(&repo_of(t)) || unique.len() < repos.len();
        let key = if flag(t, "main") || !flat { task_of(t) } else { (path.clone(), pyos::path_name(&path)) };
        out.push((path, key));
    }
    out
}

/// 工作树所属任务（report.task_of）。
pub fn task_of(t: &Value) -> (String, String) {
    let path = path_of(t);
    let repo = t.get("repo").map(py_str).unwrap_or_default();
    if flag(t, "main") {
        return (format!("main:{repo}"), pyos::path_name(&path));
    }
    let parent = pyos::dirname(&path);
    if pyos::path_name(&parent) == pyos::path_name(&repo) {
        return (path.clone(), pyos::path_name(&path));
    }
    (parent.clone(), pyos::path_name(&parent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn widths_and_sizes() {
        assert_eq!(width("名称ab"), 6);
        assert_eq!(clip("工作树名称很长", 7), "工作树…");
        assert_eq!(size_int(1536), "2K");
        assert_eq!(size_int(3 << 30), "3.0G");
        assert_eq!(size_int(12), "12B");
        assert_eq!(size(Some(&json!(null))), "-");
        assert_eq!(ago(Some(&json!(100.0)), 100.0 + 7200.0), "2小时前");
        assert_eq!(ago(Some(&json!(0)), 5.0), "-");
    }
}
