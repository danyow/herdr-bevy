//! 把 SSH 与 hb 代理的 stderr 归纳成可读失败原因和稳定类别。

const NOISE_PREFIXES: [&str; 4] = ["debug", "** ", "Warning: Permanently added", "Pseudo-terminal will not"];
const GENERIC: [&str; 4] = [
    "connection closed by unknown port", "connection to unknown port", "kex_exchange_identification: connection closed",
    "kex_exchange_identification: read: connection reset",
];
const RULES: [(&str, &[&str]); 7] = [
    ("host_key", &["host key verification failed", "remote host identification has changed", "host key for", "no matching host key"]),
    ("unauthorized", &["permission denied", "too many authentication failures", "缺少探测私钥", "no supported authentication methods"]),
    ("forward", &["administratively prohibited", "open failed", "channel_open", "stdio forwarding failed"]),
    ("proxy", &["hb proxy-connect", "hb direct-connect", "hb connect", "proxy", "socks"]),
    ("dns", &["could not resolve hostname", "name or service not known", "nodename nor servname", "temporary failure in name resolution"]),
    ("refused", &["connection refused"]),
    ("timeout", &["timed out", "timeout", "operation timed out"]),
];

pub struct Diagnosis {
    pub category: String,
    pub reason: String,
}

fn meaningful_lines(stderr: &str) -> Vec<String> {
    stderr.lines().map(str::trim).filter(|l| !l.is_empty() && !NOISE_PREFIXES.iter().any(|p| l.starts_with(p))).map(str::to_string).collect()
}

fn category(line: &str) -> &'static str {
    let low = line.to_lowercase();
    RULES.iter().find(|(_, markers)| markers.iter().any(|m| low.contains(m))).map(|(c, _)| *c).unwrap_or("other")
}

fn rule_order(c: &str) -> usize {
    RULES.iter().position(|(k, _)| *k == c).unwrap_or(usize::MAX)
}

fn generic(line: &str) -> bool {
    let low = line.to_lowercase();
    GENERIC.iter().any(|g| low.starts_with(g))
}

/// 秒数的紧凑写法（这里只会出现整秒或常见小数）。
fn g(value: f64) -> String {
    if value.fract() == 0.0 { format!("{}", value as i64) } else { format!("{value}") }
}

pub fn summarize(stderr: &str, timed_out: bool, timeout: Option<f64>, stage: &str, fallback: &str) -> Diagnosis {
    let lines = meaningful_lines(stderr);
    let specific: Vec<&String> = lines.iter().filter(|l| !generic(l)).collect();
    let ranked = specific.iter().enumerate().filter(|(_, l)| category(l) != "other").min_by_key(|(i, l)| (rule_order(category(l)), *i)).map(|(_, l)| (*l).clone());
    let chosen = ranked.or_else(|| specific.last().map(|l| (*l).clone())).unwrap_or_default();
    let mut cat = if chosen.is_empty() { "other" } else { category(&chosen) }.to_string();
    let reason;
    if timed_out {
        let waited = timeout.filter(|t| *t != 0.0).map(|t| format!(" {} 秒", g(t))).unwrap_or_default();
        let prefix = format!("{}超时{waited}", if stage.is_empty() { "冷启动" } else { stage });
        if cat == "other" {
            cat = "timeout".into();
        }
        reason = if chosen.is_empty() { prefix } else { format!("{prefix}：{chosen}") };
    } else if !chosen.is_empty() {
        reason = chosen;
    } else if lines.iter().any(|l| generic(l)) {
        cat = "proxy".into();
        reason = format!("跳板或代理在 SSH 握手前关闭了连接（{}）", lines.last().unwrap());
    } else {
        let r = if !fallback.is_empty() { fallback.to_string() } else { lines.last().cloned().unwrap_or_default() };
        let r = if r.is_empty() { "连接中断，没有错误输出".to_string() } else { r };
        cat = if r == "连接中断，没有错误输出" { "other".into() } else { category(&r).into() };
        reason = r;
    }
    Diagnosis { category: cat, reason: reason.chars().take(300).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_root_cause() {
        let d = summarize("Warning: Permanently added x\nhb proxy-connect: [Errno 111] Connection refused\nConnection closed by UNKNOWN port 65535\n", false, None, "", "");
        assert_eq!((d.category.as_str(), d.reason.as_str()), ("proxy", "hb proxy-connect: [Errno 111] Connection refused"));
        let t = summarize("", true, Some(8.0), "", "");
        assert_eq!((t.category.as_str(), t.reason.as_str()), ("timeout", "冷启动超时 8 秒"));
        let p = summarize("Connection closed by UNKNOWN port 65535", false, None, "", "");
        assert_eq!(p.category, "proxy");
    }
}
