//! `hb gh status`：各设备 GitHub CLI（gh）的登录账号、实际权限范围与令牌过期时间。
//!
//! 经 hc 在各节点执行只读探测脚本 PROBE：用 roles::FIND 的 hf_find 找 gh（不在 PATH 里的 ~/.local/bin/gh 也能找到），
//! 读 `gh auth status`，再用 `gh api -i /user` 在线验证令牌，取 X-OAuth-Scopes 与 GitHub-Authentication-Token-Expiration
//! 响应头。令牌只在设备上按前缀判断种类，不出现在任何输出里。结果缓存在状态目录的 github.json，看板“机器 › GitHub”读它。

use std::ffi::OsString;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet};
use crate::{paths, pyjson, residue, roles, util};

/// 单台设备的探测超时（秒）；脚本里 gh api 自己最多等 15 秒。
const TIMEOUT: u64 = 40;
/// 令牌在这么多天内过期时提醒。
pub const EXPIRE_WARN_DAYS: i64 = 14;
const STATE_FILE: &str = "github.json";

/// 设备上执行的探测脚本（前面拼上 roles::FIND）。每行“键<TAB>值”；status 行是 `gh auth status` 的原文（已去掉 Token 行）。
pub const PROBE: &str = r#"
kv() { printf '%s\t%s\n' "$1" "$2"; }
g=$(hf_find gh)
if [ -z "$g" ]; then kv gh ""; exit 0; fi
kv gh "$g"
kv version "$("$g" --version 2>/dev/null | head -1 | awk '{print $3}')"
# 令牌只用来判断种类，不输出。
t=$(GH_PROMPT_DISABLED=1 "$g" auth token --hostname github.com 2>/dev/null)
case "$t" in
  "") k=none ;; gho_*) k=oauth ;; ghp_*) k=classic ;; github_pat_*) k=fine ;; ghu_*) k=app ;; *) k=other ;;
esac
unset t
kv kind "$k"
GH_PROMPT_DISABLED=1 "$g" auth status --hostname github.com 2>&1 | grep -v -i 'token:' | head -30 | while IFS= read -r line; do kv status "$line"; done
[ "$k" = none ] && exit 0
# 在线验证；gh 没有超时参数，后台运行并在 15 秒后结束它。看门狗不能持有标准输出，否则 hc exec 会等它的 sleep 结束。
out=$(mktemp)
GH_PROMPT_DISABLED=1 NO_COLOR=1 "$g" api -i /user >"$out" 2>&1 </dev/null &
p=$!
( sleep 15; kill "$p" 2>/dev/null ) >/dev/null 2>&1 </dev/null &
w=$!
wait "$p"; rc=$?
kill "$w" 2>/dev/null
kv api_rc "$rc"
kv api_status "$(head -1 "$out" | tr -d '\r')"
grep -i -E '^(x-oauth-scopes|github-authentication-token-expiration):' "$out" | tr -d '\r' | while IFS= read -r line; do kv header "$line"; done
kv login "$(grep -o '"login":"[^"]*"' "$out" | head -1 | cut -d'"' -f4)"
[ "$rc" = 0 ] || kv api_error "$(grep -v -i -E '^[a-z0-9-]+: |^HTTP/|^\{' "$out" | tr -d '\r' | grep . | tail -1)"
rm -f "$out"
"#;

/// 一台设备的探测结果（缓存里的一行）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub device: String,
    pub checked: f64,
    /// 探测本身失败（离线、超时、维护中）。
    pub error: String,
    pub has_role: bool,
    pub path: String,
    pub version: String,
    /// none、oauth、classic、fine、app、other；没装 gh 时为空。
    pub kind: String,
    pub login: String,
    pub source: String,
    pub protocol: String,
    /// `gh auth status` 列出的权限范围（本地记录）。
    pub status_scopes: Vec<String>,
    /// 在线验证：空为没有验证（未登录），ok、invalid（401）、error（网络等）。
    pub api: String,
    pub api_error: String,
    /// X-OAuth-Scopes；没有这个响应头时为 None（细粒度令牌）。
    pub scopes: Option<Vec<String>>,
    /// GitHub-Authentication-Token-Expiration 原文；没有为空。
    pub expires: String,
    pub status_text: Vec<String>,
}

fn split_scopes(text: &str) -> Vec<String> {
    text.split(',').map(|s| s.trim().trim_matches('\'').to_string()).filter(|s| !s.is_empty()).collect()
}

/// 从 `gh auth status` 的原文取当前账号的登录名、凭据位置、协议和权限范围（多账号时取 Active account 的那一段）。
fn parse_status(lines: &[String]) -> (String, String, String, Vec<String>) {
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in lines {
        let t = line.trim();
        if t.contains(" to github.com account ") {
            blocks.push(vec![t]);
        } else if let Some(b) = blocks.last_mut() {
            b.push(t);
        }
    }
    let block = blocks.iter().find(|b| b.iter().any(|l| l.ends_with("Active account: true"))).or(blocks.first());
    let Some(block) = block else { return Default::default() };
    let head = block[0];
    let rest = head.split(" account ").nth(1).unwrap_or("");
    let (login, source) = match rest.split_once(" (") {
        Some((l, s)) => (l.trim().to_string(), s.trim_end_matches(')').to_string()),
        None => (rest.trim().to_string(), String::new()),
    };
    let field = |name: &str| block.iter().find_map(|l| l.strip_prefix("- ").and_then(|l| l.strip_prefix(name))).map(|v| v.trim().to_string());
    let protocol = field("Git operations protocol:").unwrap_or_default();
    let scopes = field("Token scopes:").map(|s| split_scopes(&s)).unwrap_or_default();
    (login, source, protocol, scopes)
}

/// 解析探测脚本的输出。
pub fn parse(device: &str, text: &str, checked: f64, has_role: bool) -> Row {
    let mut row = Row { device: device.into(), checked, has_role, ..Default::default() };
    let mut api_rc: Option<i64> = None;
    let mut http = String::new();
    for line in text.lines() {
        let (key, value) = line.split_once('\t').unwrap_or((line, ""));
        match key {
            "gh" => row.path = value.into(),
            "version" => row.version = value.into(),
            "kind" => row.kind = value.into(),
            "status" => row.status_text.push(value.into()),
            "api_rc" => api_rc = value.trim().parse().ok(),
            "api_status" => http = value.into(),
            "header" => {
                if let Some((name, v)) = value.split_once(':') {
                    match name.trim().to_ascii_lowercase().as_str() {
                        "x-oauth-scopes" => row.scopes = Some(split_scopes(v)),
                        "github-authentication-token-expiration" => row.expires = v.trim().into(),
                        _ => {}
                    }
                }
            }
            "login" if !value.is_empty() => row.login = value.into(),
            "api_error" => row.api_error = value.into(),
            _ => {}
        }
    }
    let (login, source, protocol, status_scopes) = parse_status(&row.status_text);
    if row.login.is_empty() {
        row.login = login;
    }
    (row.source, row.protocol, row.status_scopes) = (source, protocol, status_scopes);
    if let Some(rc) = api_rc {
        let code = http.split_whitespace().nth(1).unwrap_or("");
        row.api = if rc == 0 && code == "200" {
            "ok".into()
        } else if code == "401" || row.api_error.contains("401") || row.api_error.contains("Bad credentials") {
            "invalid".into()
        } else {
            if row.api_error.is_empty() {
                row.api_error = if http.is_empty() { "15 秒内没有响应".into() } else { http.clone() };
            }
            "error".into()
        };
    }
    row
}

/// 过期时间原文（如 `2026-12-31 23:59:59 UTC` 或 `… -0800`）换成 Unix 时间。
pub fn expiry_epoch(text: &str) -> Option<f64> {
    let t = text.trim();
    let num = |a: usize, b: usize| t.get(a..b).and_then(|s| s.parse::<i64>().ok());
    let (y, mo, d, h, mi, s) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let zone = t.get(19..).unwrap_or("").trim();
    let offset = match zone {
        "" | "UTC" | "Z" | "GMT" => 0,
        z if z.len() == 5 && (z.starts_with('+') || z.starts_with('-')) => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            sign * (z[1..3].parse::<i64>().ok()? * 3600 + z[3..5].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    let days = residue::days_from_civil(y, mo, d);
    Some((days * 86400 + h * 3600 + mi * 60 + s - offset) as f64)
}

/// 判定：(级别, 状态, 建议)。级别 ok、warn、error，或空（没有要求的设备没装 gh）。
pub fn assess(row: &Row, now: f64) -> (&'static str, String, String) {
    let device = &row.device;
    let login_hint = format!("在 {device} 上运行 gh auth login -h github.com（由人完成）");
    if !row.error.is_empty() {
        return ("warn", "读取失败".into(), row.error.clone());
    }
    if row.path.is_empty() {
        return if row.has_role {
            ("error", "未安装".into(), format!("设备声明了 github-cli 角色：hb role init {device}"))
        } else {
            ("", "未安装".into(), String::new())
        };
    }
    let role = |level: &'static str| if row.has_role { "error" } else { level };
    if row.kind == "none" {
        let failed = row.status_text.iter().any(|l| l.contains("Failed to log in"));
        if failed {
            let mut hint = format!("令牌失效，或读不到存放令牌的密钥环。{login_hint}");
            if row.path.starts_with("/Users/") || row.source == "default" {
                hint = format!("令牌失效，或经 SSH 读不到 macOS 钥匙串。先在 {device} 本机终端运行 gh auth status 确认，失效时 gh auth login -h github.com（由人完成）");
            }
            return (role("warn"), "无法读取令牌".into(), hint);
        }
        return (role("warn"), "未登录".into(), login_hint);
    }
    match row.api.as_str() {
        "invalid" => return ("error", "令牌失效".into(), login_hint),
        "error" => return ("warn", "无法验证".into(), format!("在线验证失败：{}", row.api_error)),
        _ => {}
    }
    if let Some(at) = expiry_epoch(&row.expires) {
        let days = ((at - now) / 86400.0).floor() as i64;
        if at <= now {
            return ("error", "已过期".into(), format!("令牌已于 {} 过期。{login_hint}", row.expires));
        }
        if days < EXPIRE_WARN_DAYS {
            return ("warn", format!("{days} 天后过期"), format!("令牌将于 {} 过期。到期前 {login_hint}", row.expires));
        }
    }
    ("ok", "正常".into(), String::new())
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "oauth" => "OAuth 令牌（gh 登录）",
        "classic" => "经典 PAT",
        "fine" => "细粒度 PAT",
        "app" => "GitHub App 用户令牌",
        "other" => "其他令牌",
        _ => "",
    }
}

/// 实际权限范围：在线验证得到的优先，其次 gh auth status 记录的。
pub fn scopes_text(row: &Row) -> String {
    match &row.scopes {
        Some(s) if !s.is_empty() => s.join(", "),
        Some(_) if row.kind == "fine" => "按仓库授权".into(),
        Some(_) => "（无）".into(),
        None if row.api == "ok" && row.kind == "fine" => "按仓库授权".into(),
        None => row.status_scopes.join(", "),
    }
}

/// 过期：日期与剩余天数；在线验证成功但没有过期头时为“不过期”。
pub fn expiry_text(row: &Row, now: f64) -> String {
    match expiry_epoch(&row.expires) {
        Some(at) => {
            let date = row.expires.get(..10).unwrap_or(&row.expires).to_string();
            let days = ((at - now) / 86400.0).floor() as i64;
            if at <= now { format!("{date}（已过期）") } else { format!("{date}（{days} 天）") }
        }
        None if row.api == "ok" => "不过期".into(),
        None => String::new(),
    }
}

pub fn source_text(source: &str) -> String {
    match source {
        "keyring" => "密钥环".into(),
        "" => String::new(),
        // 完整路径见 gh auth status 原文；这里只留文件名，表格列放得下。
        s if s.contains('/') => format!("文件 {}", s.rsplit('/').next().unwrap_or(s)),
        s if s.starts_with("GH_") || s.starts_with("GITHUB_") => format!("环境变量 {s}"),
        s => s.into(),
    }
}

pub fn to_value(row: &Row) -> Value {
    json!({
        "device": row.device, "checked": row.checked, "error": row.error, "has_role": row.has_role,
        "path": row.path, "version": row.version, "kind": row.kind, "login": row.login, "source": row.source,
        "protocol": row.protocol, "status_scopes": row.status_scopes, "api": row.api, "api_error": row.api_error,
        "scopes": row.scopes, "expires": row.expires, "status_text": row.status_text,
    })
}

fn from_value(v: &Value) -> Option<Row> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let list = |k: &str| -> Vec<String> { v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect() };
    let device = s("device");
    if device.is_empty() {
        return None;
    }
    Some(Row {
        device,
        checked: v.get("checked").and_then(Value::as_f64).unwrap_or(0.0),
        error: s("error"),
        has_role: v.get("has_role").and_then(Value::as_bool).unwrap_or(false),
        path: s("path"),
        version: s("version"),
        kind: s("kind"),
        login: s("login"),
        source: s("source"),
        protocol: s("protocol"),
        status_scopes: list("status_scopes"),
        api: s("api"),
        api_error: s("api_error"),
        scopes: v.get("scopes").filter(|x| x.is_array()).map(|_| list("scopes")),
        expires: s("expires"),
        status_text: list("status_text"),
    })
}

/// 缓存：(保存时间, 各设备结果)。
pub fn load_state() -> (f64, Vec<Row>) {
    let Ok(text) = std::fs::read_to_string(paths::state_dir().join(STATE_FILE)) else { return (0.0, vec![]) };
    let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let rows = data.get("rows").and_then(Value::as_array).into_iter().flatten().filter_map(from_value).collect();
    (data.get("at").and_then(Value::as_f64).unwrap_or(0.0), rows)
}

fn save_state(rows: &[Row]) -> Result<(), String> {
    let payload = json!({"at": util::now(), "rows": rows.iter().map(to_value).collect::<Vec<_>>()});
    let path = paths::state_dir().join(STATE_FILE);
    util::atomic_write(&path, pyjson::dumps(&payload).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

fn has_role(fleet: &Fleet, name: &str) -> bool {
    fleet.node(name).is_some_and(|n| roles::declared_roles(&n.raw).iter().any(|r| r == "github-cli"))
}

/// 并行探测指定设备；离线、超时或维护中都记为读取失败。
fn probe(fleet: &Fleet, names: &[String]) -> Vec<Row> {
    let connected = roles::connected_machines();
    let local = config::load_node().name;
    let script = format!("{}{PROBE}", roles::FIND);
    let one = |name: &String| -> Row {
        let now = util::now();
        let role = has_role(fleet, name);
        let node = fleet.node(name).expect("只探测舰队节点");
        if node.raw.get("maintenance").is_some_and(config::truthy) {
            return Row { device: name.clone(), checked: now, error: "维护中".into(), has_role: role, ..Default::default() };
        }
        let (text, error) = residue::read(fleet, name, &script, &connected, &local, TIMEOUT);
        if !error.is_empty() {
            return Row { device: name.clone(), checked: now, error, has_role: role, ..Default::default() };
        }
        parse(name, &text, now, role)
    };
    let mut out = Vec::new();
    for batch in names.chunks(8) {
        let rows: Vec<Row> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch.iter().map(|n| scope.spawn(|| one(n))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        out.extend(rows);
    }
    out
}

/// 探测指定设备，与缓存合并后保存（只保留仍在舰队里的设备），返回按舰队顺序排列的全部结果。
pub fn refresh(fleet: &Fleet, names: &[String]) -> Result<Vec<Row>, String> {
    let fresh = probe(fleet, names);
    let (_, mut rows) = load_state();
    for row in fresh {
        match rows.iter_mut().find(|r| r.device == row.device) {
            Some(slot) => *slot = row,
            None => rows.push(row),
        }
    }
    let order: Vec<&str> = fleet.nodes.iter().map(|n| n.name.as_str()).collect();
    rows.retain(|r| order.contains(&r.device.as_str()));
    rows.sort_by_key(|r| order.iter().position(|n| *n == r.device));
    save_state(&rows)?;
    Ok(rows)
}

fn summary(row: &Row, now: f64) -> String {
    let (_, status, _) = assess(row, now);
    let mut parts = vec![status];
    if !row.version.is_empty() {
        parts.push(format!("gh {}", row.version));
    }
    if !row.login.is_empty() {
        parts.push(format!("账号 {}", row.login));
    }
    let kind = kind_label(&row.kind);
    if !kind.is_empty() {
        parts.push(kind.into());
    }
    let scopes = scopes_text(row);
    if !scopes.is_empty() {
        parts.push(format!("权限 {scopes}"));
    }
    let expiry = expiry_text(row, now);
    if !expiry.is_empty() {
        parts.push(format!("过期 {expiry}"));
    }
    let source = source_text(&row.source);
    if !source.is_empty() {
        parts.push(format!("凭据 {source}"));
    }
    parts.push(format!("检查于 {}", crate::monitor::ago(now - row.checked)));
    parts.join("  ")
}

fn render(fleet: &Fleet, rows: &[Row]) -> String {
    let now = util::now();
    let mut lines = Vec::new();
    for row in rows {
        let label = fleet.node(&row.device).map(|n| n.display_name().to_string()).unwrap_or_else(|| row.device.clone());
        lines.push(format!("{label}  {}", summary(row, now)));
        let (level, _, hint) = assess(row, now);
        if !hint.is_empty() {
            lines.push(format!("  [{}] {hint}", if level == "error" { "错误" } else { "提示" }));
        }
    }
    lines.join("\n")
}

fn parser() -> Parser {
    Parser {
        prog: "hb gh status",
        description: "各设备 gh 的登录账号、令牌有效性、权限范围与过期时间",
        args: vec![
            Arg::positional("devices", "只检查这些设备（别名或登记名）；默认全部").metavar("设备").zero_or_more(),
            Arg::flag(&["--cached"], "cached", "只显示上次检查的结果，不连接设备"),
            Arg::flag(&["--json"], "json", "输出 JSON"),
        ],
    }
}

/// `hb gh`：目前只有 status。有错误（令牌失效、已过期、有 github-cli 角色却没装或没登录）时退出码为 1。
pub fn main(args: &[OsString]) -> i32 {
    let top = Parser {
        prog: "hb gh",
        description: "GitHub CLI（gh）",
        args: vec![Arg::subcommand("action", &["status"]).metavar("<操作>").subhelp(&["各设备 gh 的登录账号、令牌有效性、权限范围与过期时间"])],
    };
    if args.first().map(|a| a.to_string_lossy() != "status").unwrap_or(true) {
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(c)) => c,
        };
    }
    let m = match parser().parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(c)) => return c,
    };
    let fleet = match config::load_fleet() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    let mut names = Vec::new();
    for wanted in m.values("devices") {
        match fleet.host_by_name(&wanted).filter(|n| fleet.node(&n.name).is_some()) {
            Some(n) => names.push(n.name.clone()),
            None => {
                eprintln!("hb gh status：舰队中没有节点 {wanted}");
                return 2;
            }
        }
    }
    let all = names.is_empty();
    if all {
        names = fleet.nodes.iter().map(|n| n.name.clone()).collect();
    }
    let rows = if m.flag("cached") {
        load_state().1
    } else {
        match refresh(&fleet, &names) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("hb: {e}");
                return 1;
            }
        }
    };
    let rows: Vec<Row> = rows.into_iter().filter(|r| all || names.contains(&r.device)).collect();
    let now = util::now();
    let failed = rows.iter().any(|r| assess(r, now).0 == "error");
    if m.flag("json") {
        let payload: Vec<Value> = rows
            .iter()
            .map(|r| {
                let (level, status, hint) = assess(r, now);
                let mut v = to_value(r);
                if let Some(o) = v.as_object_mut() {
                    o.insert("level".into(), json!(level));
                    o.insert("state".into(), json!(status));
                    o.insert("hint".into(), json!(hint));
                    o.insert("expires_at".into(), json!(expiry_epoch(&r.expires)));
                }
                v
            })
            .collect();
        println!("{}", pyjson::dumps_indent(&Value::Array(payload), 2));
    } else if rows.is_empty() {
        println!("还没有检查结果；运行 hb gh status 检查全部设备");
    } else {
        println!("{}", render(&fleet, &rows));
    }
    if failed { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "gh\t/usr/bin/gh\nversion\t2.100.0\nkind\toauth\nstatus\tgithub.com\n\
status\t  ✓ Logged in to github.com account alice (keyring)\nstatus\t  - Active account: true\n\
status\t  - Git operations protocol: https\nstatus\t  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'\n\
api_rc\t0\napi_status\tHTTP/2.0 200 OK\nheader\tX-Oauth-Scopes: gist, read:org, repo, workflow\nlogin\talice\n";

    #[test]
    fn parses_logged_in_device() {
        let row = parse("alice", OK, 100.0, true);
        assert_eq!((row.path.as_str(), row.version.as_str(), row.kind.as_str()), ("/usr/bin/gh", "2.100.0", "oauth"));
        assert_eq!((row.login.as_str(), row.source.as_str(), row.protocol.as_str()), ("alice", "keyring", "https"));
        assert_eq!(row.scopes, Some(vec!["gist".into(), "read:org".into(), "repo".into(), "workflow".into()]));
        assert_eq!(row.status_scopes.len(), 4);
        assert_eq!(row.api, "ok");
        assert_eq!(assess(&row, 100.0), ("ok", "正常".into(), String::new()));
        assert_eq!(expiry_text(&row, 100.0), "不过期");
        assert_eq!(source_text(&row.source), "密钥环");
        // 往返缓存不丢字段。
        assert_eq!(from_value(&to_value(&row)), Some(row));
    }

    #[test]
    fn invalid_and_unreadable_tokens() {
        let text = OK.replace("HTTP/2.0 200 OK", "HTTP/2.0 401 Unauthorized").replace("api_rc\t0", "api_rc\t1")
            + "api_error\tgh: Bad credentials (HTTP 401)\n";
        let row = parse("d", &text, 0.0, false);
        assert_eq!(row.api, "invalid");
        assert_eq!(assess(&row, 0.0).1, "令牌失效");
        // macOS 经 SSH 读不到钥匙串：gh auth token 取不到，status 报 Failed to log in。
        let mac = "gh\t/Users/a/.local/bin/gh\nversion\t2.100.0\nkind\tnone\nstatus\tgithub.com\n\
status\t  X Failed to log in to github.com account alice (default)\nstatus\t  - Active account: true\n\
status\t  - The token in default is invalid.\n";
        let row = parse("mac", mac, 0.0, false);
        assert_eq!((row.login.as_str(), row.source.as_str(), row.api.as_str()), ("alice", "default", ""));
        let (level, status, hint) = assess(&row, 0.0);
        assert_eq!((level, status.as_str()), ("warn", "无法读取令牌"));
        assert!(hint.contains("macOS 钥匙串"), "{hint}");
        assert_eq!(assess(&Row { has_role: true, ..row }, 0.0).0, "error");
    }

    #[test]
    fn missing_and_logged_out() {
        let row = parse("box", "gh\t\n", 0.0, false);
        assert_eq!(assess(&row, 0.0), ("", "未安装".into(), String::new()));
        let row = parse("box", "gh\t\n", 0.0, true);
        assert_eq!(assess(&row, 0.0).0, "error");
        let row = parse("box", "gh\t/usr/bin/gh\nversion\t2.1\nkind\tnone\nstatus\tYou are not logged into any GitHub hosts.\n", 0.0, false);
        assert_eq!(assess(&row, 0.0).1, "未登录");
        let row = Row { device: "x".into(), error: "离线".into(), ..Default::default() };
        assert_eq!(assess(&row, 0.0), ("warn", "读取失败".into(), "离线".into()));
    }

    #[test]
    fn expiry_and_fine_grained() {
        assert_eq!(expiry_epoch("1970-01-02 00:00:00 UTC"), Some(86400.0));
        assert_eq!(expiry_epoch("1970-01-02 00:00:00 +0100"), Some(82800.0));
        assert_eq!(expiry_epoch("坏的"), None);
        let text = OK.replace("kind\toauth", "kind\tfine").replace("header\tX-Oauth-Scopes: gist, read:org, repo, workflow\n", "")
            + "header\tgithub-authentication-token-expiration: 1970-01-31 00:00:00 UTC\n";
        let row = parse("d", &text, 0.0, false);
        assert_eq!(scopes_text(&row), "按仓库授权");
        let day = 86400.0;
        assert_eq!(assess(&row, 0.0).0, "ok");
        assert_eq!(expiry_text(&row, 0.0), "1970-01-31（30 天）");
        assert_eq!(assess(&row, 20.0 * day).1, "10 天后过期");
        assert_eq!(assess(&row, 31.0 * day).1, "已过期");
        let net = OK.replace("api_rc\t0", "api_rc\t1").replace("HTTP/2.0 200 OK", "") + "api_error\terror connecting to api.github.com\n";
        let row = parse("d", &net, 0.0, false);
        assert_eq!(assess(&row, 0.0), ("warn", "无法验证".into(), "在线验证失败：error connecting to api.github.com".into()));
    }

    #[test]
    fn picks_active_account() {
        let lines: Vec<String> = [
            "github.com",
            "  ✓ Logged in to github.com account old (keyring)",
            "  - Active account: false",
            "  - Token scopes: 'repo'",
            "  ✓ Logged in to github.com account new (/home/a/.config/gh/hosts.yml)",
            "  - Active account: true",
            "  - Git operations protocol: ssh",
            "  - Token scopes: 'gist', 'repo'",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (login, source, protocol, scopes) = parse_status(&lines);
        assert_eq!((login.as_str(), protocol.as_str()), ("new", "ssh"));
        assert_eq!(source_text(&source), "文件 hosts.yml");
        assert_eq!(scopes, vec!["gist", "repo"]);
    }
}
