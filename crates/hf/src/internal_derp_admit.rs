//! `hb internal derp-admit [端口]`：DERP 准入服务，只放行白名单里的舰队节点公钥。
//!
//! derper 每次有客户端连接时 POST 一个 tailcfg.DERPAdmitClientRequest，这里按 /etc/hf-derp/allow.json
//! （或环境变量 HF_DERP_ALLOW）回答 {"Allow": bool}。白名单由控制端同步，文件不可读时一律拒绝，
//! derper 也以 fail-open=false 运行。只监听 127.0.0.1，每个连接一个线程，HTTP/1.0 应答后关闭。
//!
//! `hb internal derp-certname <证书>`：输出 derper 自签名证书的 CertName（`sha256-raw:<DER 的 SHA-256>`），
//! 供 install.sh 使用。

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;

use base64::Engine;
use serde_json::Value;
use sha2::Digest;

const DEFAULT_ALLOW: &str = "/etc/hf-derp/allow.json";

/// 按修改时间缓存的白名单：(mtime_ns, 公钥集合)。
#[derive(Default)]
pub(crate) struct Allow {
    path: String,
    cache: Mutex<(Option<i128>, HashSet<String>)>,
}

impl Allow {
    pub(crate) fn new(path: &str) -> Allow {
        Allow { path: path.to_string(), cache: Mutex::new((None, HashSet::new())) }
    }

    /// 文件不可 stat 时为空；文件坏掉时沿用上次读到的内容。
    fn allowed(&self) -> HashSet<String> {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(&self.path) else { return HashSet::new() };
        let stamp = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.0 != Some(stamp) {
            let Ok(text) = std::fs::read_to_string(&self.path) else { return cache.1.clone() };
            let Ok(keys) = serde_json::from_str::<Value>(&text) else { return cache.1.clone() };
            let set = match keys {
                Value::Array(items) => items.into_iter().filter_map(|k| k.as_str().map(String::from)).collect(),
                _ => HashSet::new(),
            };
            *cache = (Some(stamp), set);
        }
        cache.1.clone()
    }

    /// decide：返回（是否放行, 来源说明）。
    pub(crate) fn decide(&self, body: &[u8]) -> (bool, String) {
        let body = if body.is_empty() { b"{}".as_slice() } else { body };
        let Ok(request) = serde_json::from_slice::<Value>(body) else { return (false, String::new()) };
        let Value::Object(map) = &request else { return (false, String::new()) };
        let ok = match map.get("NodePublic") {
            None => self.allowed().contains(""),
            Some(Value::String(key)) => self.allowed().contains(key),
            Some(_) => false,
        };
        let source = match map.get("Source") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => crate::pyjson::dumps(other),
        };
        (ok, source)
    }
}

/// 处理一个连接：读请求行与头部，只回答 POST；其他方法按 BaseHTTPRequestHandler 回 501。
fn handle(stream: TcpStream, allow: &Allow) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut writer = stream;
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let method = line.split_whitespace().next().unwrap_or("").to_string();
    let mut length: Option<i64> = Some(0);
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 {
            break;
        }
        let header = header.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let v = v.trim();
            // int('') 报错时原服务的处理函数抛异常、不回应；空值按 0。
            length = if v.is_empty() { Some(0) } else { v.parse().ok() };
        }
    }
    if method != "POST" {
        let body = format!(
            "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: 501</p>\n        <p>Message: Unsupported method ('{method}').</p>\n        <p>Error code explanation: 501 - Server does not support this operation.</p>\n    </body>\n</html>\n"
        );
        let _ = write!(writer, "HTTP/1.0 501 Unsupported method ('{method}')\r\nConnection: close\r\nContent-Type: text/html;charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        return;
    }
    let Some(length) = length else { return };
    let mut body = Vec::new();
    if length < 0 {
        let _ = reader.read_to_end(&mut body);
    } else {
        let _ = reader.by_ref().take(length.min(4096) as u64).read_to_end(&mut body);
    }
    let (ok, source) = allow.decide(&body);
    if !ok {
        eprintln!("拒绝非舰队节点 {}", if source.is_empty() { "未知来源" } else { &source });
    }
    let payload = format!("{{\"Allow\": {ok}}}");
    let _ = write!(writer, "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}", payload.len());
    let _ = writer.flush();
}

pub(crate) fn serve(listener: TcpListener, allow: &'static Allow) {
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || handle(stream, allow));
    }
}

pub fn internal_main(args: &[String]) -> i32 {
    let port: u16 = match args.first() {
        None => 24381,
        Some(text) => match text.trim().parse::<i64>() {
            Ok(p) if (0..=65535).contains(&p) => p as u16,
            Ok(_) => {
                eprintln!("OverflowError: bind(): port must be 0-65535.");
                return 1;
            }
            Err(_) => {
                eprintln!("ValueError: invalid literal for int() with base 10: '{text}'");
                return 1;
            }
        },
    };
    let path = std::env::var("HF_DERP_ALLOW").unwrap_or_else(|_| DEFAULT_ALLOW.into());
    let allow: &'static Allow = Box::leak(Box::new(Allow::new(&path)));
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("OSError: {}", crate::util::os_error(&e, None));
            return 1;
        }
    };
    serve(listener, allow);
    0
}

/// 把 PEM 证书转成 DER 后取 SHA-256：derpMap 里固定自签名证书用的 CertName。
pub(crate) fn certname(pem: &str) -> Result<String, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    if !pem.starts_with(BEGIN) {
        return Err(format!("Invalid PEM encoding; must start with {BEGIN}"));
    }
    if !pem.trim().ends_with(END) {
        return Err(format!("Invalid PEM encoding; must end with {END}"));
    }
    let inner = &pem.trim()[BEGIN.len()..pem.trim().len() - END.len()];
    // base64.decodebytes：跳过换行等非字母表字符。
    let cleaned: String = inner.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(cleaned).map_err(|e| e.to_string())?;
    Ok(format!("sha256-raw:{}", sha2::Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

pub fn certname_main(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("用法：hb internal derp-certname <证书>");
        return 2;
    };
    let result = std::fs::read_to_string(path).map_err(|e| crate::util::os_error(&e, Some(std::path::Path::new(path)))).and_then(|pem| certname(&pem));
    match result {
        Ok(name) => {
            println!("{name}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decides_by_allow_list() {
        let dir = std::env::temp_dir().join(format!("hf-derp-admit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("allow.json");
        let allow = Allow::new(&path.to_string_lossy());
        assert_eq!(allow.decide(br#"{"NodePublic":"nodekey:a"}"#), (false, String::new()));
        std::fs::write(&path, r#"["nodekey:a", 1]"#).unwrap();
        assert_eq!(allow.decide(br#"{"NodePublic":"nodekey:a","Source":"1.2.3.4"}"#), (true, "1.2.3.4".into()));
        assert_eq!(allow.decide(br#"{"NodePublic":"nodekey:b","Source":"x"}"#), (false, "x".into()));
        assert_eq!(allow.decide(b"not json"), (false, String::new()));
        assert_eq!(allow.decide(b""), (false, String::new()));
        // 文件坏掉时沿用上次的内容（修改时间变了才重读）。
        std::fs::write(&path, "[broken").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert!(allow.decide(br#"{"NodePublic":"nodekey:a"}"#).0);
        std::fs::remove_file(&path).unwrap();
        assert!(!allow.decide(br#"{"NodePublic":"nodekey:a"}"#).0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serves_http() {
        let dir = std::env::temp_dir().join(format!("hf-derp-admit-http-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("allow.json");
        std::fs::write(&path, r#"["k1"]"#).unwrap();
        let allow: &'static Allow = Box::leak(Box::new(Allow::new(&path.to_string_lossy())));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(listener, allow));
        let ask = |body: &str| {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(s, "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        let yes = ask(r#"{"NodePublic":"k1"}"#);
        assert!(yes.starts_with("HTTP/1.0 200 OK\r\n") && yes.ends_with("\r\n\r\n{\"Allow\": true}"), "{yes}");
        assert!(ask(r#"{"NodePublic":"k2"}"#).ends_with("{\"Allow\": false}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn certname_from_pem() {
        let der = b"hello der";
        let pem = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", base64::engine::general_purpose::STANDARD.encode(der));
        let expect = format!("sha256-raw:{}", sha2::Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(certname(&pem).unwrap(), expect);
        assert!(certname("junk").is_err());
    }
}
