// 移植自 CPython 3.12.3 的 Lib/urllib/parse.py（https://github.com/python/cpython），用 Rust 改写，只保留 urlsplit。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! URL 切分（urllib.parse.urlsplit 的规则）。

use serde_json::Value;

use crate::pyos::py_repr;

pub struct Split {
    pub scheme: String,
    pub netloc: String,
    pub query: String,
    pub fragment: String,
}

impl Split {
    /// SplitResult.hostname
    pub fn hostname(&self) -> Option<String> {
        let hostinfo = self.netloc.rsplit_once('@').map(|(_, h)| h).unwrap_or(&self.netloc);
        let host = match hostinfo.split_once('[') {
            Some((_, bracketed)) => bracketed.split_once(']').map(|(h, _)| h).unwrap_or(bracketed),
            None => hostinfo.split_once(':').map(|(h, _)| h).unwrap_or(hostinfo),
        };
        if host.is_empty() {
            return None;
        }
        Some(match host.split_once('%') {
            Some((h, zone)) => format!("{}%{zone}", h.to_lowercase()),
            None => host.to_lowercase(),
        })
    }
}

fn check_bracketed_host(host: &str) -> Result<(), String> {
    if let Some(rest) = host.strip_prefix('v') {
        let ok = rest.split_once('.').is_some_and(|(hex, tail)| {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) && !tail.is_empty() && !tail.contains('\n')
        });
        return if ok { Ok(()) } else { Err("IPvFuture address is invalid".into()) };
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(());
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return Err("An IPv4 address cannot be in brackets".into());
    }
    Err(format!("{} does not appear to be an IPv4 or IPv6 address", py_repr(&Value::String(host.into()))))
}

pub fn urlsplit(url: &str) -> Result<Split, String> {
    let url: String = url.trim_start_matches(|c: char| (c as u32) <= 0x20).chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        let head = &rest[..i];
        if i > 0
            && head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && head.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            scheme = head.to_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
        rest = &after[end..];
        if (netloc.contains('[') && !netloc.contains(']')) || (netloc.contains(']') && !netloc.contains('[')) {
            return Err("Invalid IPv6 URL".into());
        }
        if netloc.contains('[') && netloc.contains(']') {
            let bracketed = netloc.split_once('[').map(|(_, b)| b).unwrap_or("");
            check_bracketed_host(bracketed.split_once(']').map(|(h, _)| h).unwrap_or(bracketed))?;
        }
    }
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (_, query) = rest.split_once('?').unwrap_or((rest, ""));
    Ok(Split { scheme, netloc, query: query.into(), fragment: fragment.into() })
}
