//! 约定：用到 HTTP(S) 客户端的子路径。
//!
//! 每个测试函数在本进程里起一套本地服务（127.0.0.1:0）：HTTP、HTTPS（`openssl` 现签的测试 CA，经 SSL_CERT_FILE 信任）、
//! 假的 Mihomo 控制器（TCP 与按需的 Unix socket）、CONNECT 代理和其后的假 Tailscale 管理 API。按路径回放各种响应：
//! 正常、401/403/5xx 带或不带 JSON 正文、重定向（含跳到 HTTP）、不回应就断开、分块编码、超出大小上限等；
//! 另有连接被拒与域名解析失败。记录 stdout、stderr、退出码、沙盒里的文件（时间戳抹平）、提交记录，
//! 以及服务端收到的请求行与请求头（顺序、大小写与取值）。
//!
//! 覆盖：`hb clash refresh` 的订阅下载、
//! `hb clash compose/publish` 在缓存过期或 `--refresh` 时的上游下载（含失败后退回旧缓存）、`hb clash verify/apply/scene/
//! rollback/inspect`，以及 `hb ssh isolate` 等经 Tailscale 管理 API 的机外线路。
//!
//! 用例与素材在 cases/misc_rest_http.json：文件内容里的 `{http}`、`{https}`、`{ctl}`、`{root}`
//! 环境变量里的 `{certs}` 换成测试 CA 目录。期望值在 golden/snapshots/misc_rest_http-*.json；
//! 本地服务的端口、CA 目录与运行者的用户名在快照里换成占位符。
//! 逐字节一致的输出固化）；本地服务的端口、CA 目录与运行者的用户名在快照里换成占位符。
//!
//! 桩都是 sh：假的 Mihomo 内核（bin/mihomo）记下参数与候选配置，运行时请测试线程（[`Mihomo`]）在配置的控制端口上回放
//! API；ssh 场景用 ssh_write 的世界（[`World`]：固定测试密钥、记账的 ssh/hc/docker/适配器桩、远端节点）。

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::harness::{Sandbox, Snapshots, hf_bin};
use crate::ssh_write::World;

fn data() -> &'static Value {
    static D: OnceLock<Value> = OnceLock::new();
    D.get_or_init(|| {
        let path = crate::harness::data_dir().join("cases/misc_rest_http.json");
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    })
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

/// 固定的 git 提交时间。
const GIT_ENV: &[(&str, &str)] = &[("GIT_AUTHOR_DATE", "2001-02-03T04:05:06Z"), ("GIT_COMMITTER_DATE", "2001-02-03T04:05:06Z")];

// ---- 默认分隔符、非 ASCII 转义的 JSON：假服务的回复与写出的文件 ----

fn py_str(out: &mut String, text: &str, ascii: bool) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ascii && (c as u32) > 0x7e) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn py_dumps(v: &Value) -> String {
    fn go(out: &mut String, v: &Value) {
        match v {
            Value::Object(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    py_str(out, k, true);
                    out.push_str(": ");
                    go(out, v);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    go(out, v);
                }
                out.push(']');
            }
            Value::String(t) => py_str(out, t, true),
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    go(&mut out, v);
    out
}

// ---- 测试 CA 与证书 ----

static SEQ: AtomicU64 = AtomicU64::new(0);

/// openssl 现签的测试 CA 与服务端证书（SAN 含 127.0.0.1、localhost、api.tailscale.com），离开作用域时删除。
struct Certs {
    dir: PathBuf,
}

impl Certs {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("hf-http-certs-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let certs = Self { dir };
        let ec = "-newkey ec -pkeyopt ec_paramgen_curve:P-256 -pkeyopt ec_param_enc:named_curve -nodes";
        // 自带配置文件，不用 -addext：OpenSSL 1.1.1 会与默认配置里的扩展重复，这样的证书会被拒绝。
        fs::write(
            certs.dir.join("ca.cnf"),
            "[req]\ndistinguished_name=dn\nx509_extensions=ca\n[dn]\n[ca]\nbasicConstraints=critical,CA:TRUE\n\
             keyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
        )
        .unwrap();
        certs.openssl(&format!("req -x509 {ec} -config ca.cnf -keyout ca.key -out ca.pem -days 3 -subj /CN=hf-contract-CA"));
        certs.openssl(&format!("req {ec} -keyout srv.key -out srv.csr -subj /CN=127.0.0.1"));
        fs::write(
            certs.dir.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost,DNS:api.tailscale.com\nbasicConstraints=CA:FALSE\n\
             extendedKeyUsage=serverAuth\nkeyUsage=digitalSignature\n",
        )
        .unwrap();
        certs.openssl("x509 -req -sha256 -in srv.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out srv.pem -days 3 -extfile ext.cnf");
        certs
    }

    /// 参数按空白切分（都不含空格）。
    fn openssl(&self, args: &str) {
        let args: Vec<&str> = args.split_whitespace().collect();
        let out = Command::new("openssl").args(&args).current_dir(&self.dir).output().expect("需要 openssl");
        assert!(out.status.success(), "openssl {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    }

    fn ca(&self) -> String {
        self.dir.join("ca.pem").display().to_string()
    }

    fn server_config(&self) -> Arc<rustls::ServerConfig> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let chain: Vec<CertificateDer<'static>> =
            CertificateDer::pem_file_iter(self.dir.join("srv.pem")).unwrap().map(|c| c.unwrap()).collect();
        let key = PrivateKeyDer::from_pem_file(self.dir.join("srv.key")).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        Arc::new(config)
    }
}

impl Drop for Certs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// ---- 监听与 HTTP 解析 ----

/// 一个监听线程；离开作用域时停止接受新连接并等待线程结束。已建立的连接随客户端断开结束。
struct Listener {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

trait Accept: Send + 'static {
    type Conn: Send + 'static;
    fn accept_one(&self) -> std::io::Result<Self::Conn>;
}

impl Accept for TcpListener {
    type Conn = TcpStream;
    fn accept_one(&self) -> std::io::Result<TcpStream> {
        let (s, _) = self.accept()?;
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(s)
    }
}

impl Accept for UnixListener {
    type Conn = std::os::unix::net::UnixStream;
    fn accept_one(&self) -> std::io::Result<Self::Conn> {
        let (s, _) = self.accept()?;
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(s)
    }
}

fn serve<L: Accept>(listener: L, handler: impl Fn(L::Conn) + Send + Sync + 'static) -> Listener {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handler = Arc::new(handler);
    let thread = std::thread::spawn(move || {
        while !flag.load(Ordering::SeqCst) {
            match listener.accept_one() {
                Ok(conn) => {
                    let h = handler.clone();
                    std::thread::spawn(move || h(conn));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    Listener { stop, thread: Some(thread) }
}

fn tcp() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

struct Request {
    method: String,
    path: String,
    version: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// 与 http.server 的 HTTP/1.1 一样：默认保持连接，`Connection: close` 或 HTTP/1.0 时关闭。
    fn closes(&self) -> bool {
        let conn = self.header("Connection").unwrap_or("").to_ascii_lowercase();
        conn == "close" || (self.version != "HTTP/1.1" && conn != "keep-alive")
    }
}

/// 读一个请求；`body` 时按 Content-Length 读正文。连接已断开时为 None。
fn read_request(r: &mut impl BufRead, body: bool) -> Option<Request> {
    let mut line = vec![];
    if r.read_until(b'\n', &mut line).ok()? == 0 {
        return None;
    }
    let first = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
    let mut parts = first.split_whitespace();
    let (method, path, version) =
        (parts.next()?.to_string(), parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("HTTP/0.9").to_string());
    let mut headers = vec![];
    loop {
        let mut h = vec![];
        if r.read_until(b'\n', &mut h).ok()? == 0 {
            break;
        }
        let h = String::from_utf8_lossy(&h).to_string();
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.to_string(), v.trim_start_matches([' ', '\t']).to_string()));
        }
    }
    let mut req = Request { method, path, version, headers, body: vec![] };
    if body {
        let n: usize = req.header("Content-Length").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        let mut buf = vec![0; n];
        r.read_exact(&mut buf).ok()?;
        req.body = buf;
    }
    Some(req)
}

fn phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        418 => "I'm a Teapot",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// 写出状态行与响应头，不带 Server、Date。
fn head(code: u16, headers: &[(&str, String)]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {code} {}\r\n", phrase(code));
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

fn send(w: &mut impl Write, code: u16, headers: &[(&str, String)], body: &[u8], length: bool) {
    let mut all: Vec<(&str, String)> = headers.to_vec();
    if length {
        all.push(("Content-Length", body.len().to_string()));
    } else {
        all.push(("Connection", "close".into()));
    }
    let mut data = head(code, &all);
    data.extend_from_slice(body);
    let _ = w.write_all(&data);
    let _ = w.flush();
}

/// 端口换成占位符：只换前后不是数字的整段。
fn port_sub(text: &str, port: u16, tag: &str) -> String {
    let p = port.to_string();
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut last = 0;
    for (i, _) in text.match_indices(&p) {
        let before = i > 0 && bytes[i - 1].is_ascii_digit();
        let after = bytes.get(i + p.len()).is_some_and(|b| b.is_ascii_digit());
        if !before && !after && i >= last {
            out.push_str(&text[last..i]);
            out.push_str(tag);
            last = i + p.len();
        }
    }
    out.push_str(&text[last..]);
    out
}

// ---- 本地服务 ----

/// 一套服务共用的记录与状态，每套服务一份。
#[derive(Default)]
struct State {
    requests: Vec<String>,
    controller: Vec<String>,
    now: String,
    payload: String,
    ts_root: Option<PathBuf>,
    http: u16,
    https: u16,
}

type Shared = Arc<Mutex<State>>;

fn big() -> &'static [u8] {
    static B: OnceLock<Vec<u8>> = OnceLock::new();
    B.get_or_init(|| {
        let mut b = b"x: ".to_vec();
        b.extend(std::iter::repeat_n(b'a', 8 * 1024 * 1024));
        b.push(b'\n');
        b
    })
}

const USERINFO: &str = "upload=1073741824; download=536870912; total=107374182400; expire=1767225600";

/// HTTP 与 HTTPS 服务：按路径回放各种响应，回复后关闭连接。
fn upstream_handler<S: Read + Write>(stream: S, st: &Shared) {
    let mut r = BufReader::new(stream);
    let Some(req) = read_request(&mut r, false) else { return };
    let path = req.path.as_str();
    let http = {
        let mut g = st.lock().unwrap();
        if !path.starts_with("/quiet") {
            let mut text = format!("{} {path} {}", req.method, req.version);
            for (k, v) in &req.headers {
                text.push_str(&format!("\n{k}: {v}"));
            }
            let text = port_sub(&port_sub(&text, g.http, "<HTTP>"), g.https, "<HTTPS>");
            g.requests.push(text);
        }
        g.http
    };
    let key = req.header("x-api-key").unwrap_or("");
    let w = r.get_mut();
    let reply = |w: &mut S, code: u16, body: &[u8], headers: &[(&str, String)]| send(w, code, headers, body, true);
    let profile = s(&data()["profile"]).as_bytes().to_vec();
    let upstream = s(&data()["upstream_ok"]).as_bytes().to_vec();
    if path.ends_with("/ok/v1/models") || path == "/v1/models" {
        reply(w, 200, br#"{"data": []}"#, &[]);
    } else if path.ends_with("/auth/v1/models") {
        if key == "sk-good" {
            reply(w, 200, b"{}", &[]);
        } else {
            reply(w, 401, r#"{"code": "INVALID_API_KEY", "message": "bad key"}"#.as_bytes(), &[]);
        }
    } else if path.ends_with("/forbid/v1/models") {
        let body = format!(r#"{{"code": "FORBIDDEN", "message": "无权\n访问\u0001{}"}}"#, "x".repeat(400));
        reply(w, 403, body.as_bytes(), &[]);
    } else if path.ends_with("/forbid-empty/v1/models") {
        reply(w, 403, b"", &[]);
    } else if path.ends_with("/teapot/v1/models") {
        reply(w, 418, br#"{"error": "short", "code": 0}"#, &[]);
    } else if path.ends_with("/num/v1/models") {
        reply(w, 500, br#"{"code": 42, "message": "", "error": true}"#, &[]);
    } else if path.ends_with("/float/v1/models") {
        reply(w, 429, br#"{"code": 1.5e+300, "message": null}"#, &[]);
    } else if path.ends_with("/text/v1/models") {
        reply(w, 502, b"<html>bad gateway</html>", &[]);
    } else if path.ends_with("/list/v1/models") {
        reply(w, 400, b"[1, 2]", &[]);
    } else if path.ends_with("/redirect/v1/models") {
        reply(w, 302, b"moved", &[("Location", "/ok/v1/models".into())]);
    } else if path.ends_with("/chunked/v1/models") {
        let body = br#"{"message": "not here"}"#;
        let mut data = head(404, &[("Transfer-Encoding", "chunked".into())]);
        data.extend(format!("{:x}\r\n", body.len()).into_bytes());
        data.extend_from_slice(body);
        data.extend_from_slice(b"\r\n0\r\n\r\n");
        let _ = w.write_all(&data);
        let _ = w.flush();
    } else if path.ends_with("/nolen/v1/models") {
        send(w, 503, &[], br#"{"message": "busy"}"#, false);
    } else if path.ends_with("/close/v1/models") || path == "/sub/close" {
        // 不回应就断开。
    } else if path == "/sub/good" {
        reply(w, 200, &profile, &[("Subscription-Userinfo", USERINFO.into())]);
    } else if path == "/sub/redirect" {
        reply(w, 301, b"", &[("Location", "/sub/good".into())]);
    } else if path == "/sub/to-http" {
        reply(w, 302, b"", &[("Location", format!("http://127.0.0.1:{http}/sub/good"))]);
    } else if path == "/sub/list" {
        reply(w, 200, b"- a\n- b\n", &[]);
    } else if path == "/sub/nodns" {
        reply(w, 200, b"mode: rule\n", &[]);
    } else if path == "/sub/badrules" {
        reply(w, 200, b"dns: {}\nrules: {a: 1}\n", &[]);
    } else if path == "/quiet/big" {
        reply(w, 200, big(), &[]);
    } else if path == "/up/good" {
        reply(
            w,
            200,
            &upstream,
            &[("subscription-userinfo", "upload=0; download=0; total=1073741824".into()), ("Profile-Update-Interval", "24".into())],
        );
    } else if path == "/up/nolist" {
        reply(w, 200, b"mode: rule\nproxies: []\n", &[]);
    } else {
        reply(w, 404, b"nope", &[]);
    }
}

/// 假的 Mihomo 控制器：按 Authorization 里的令牌决定行为，记录收到的请求。
fn controller_handler<S: Read + Write>(stream: S, st: &Shared) {
    static RULE: OnceLock<Regex> = OnceLock::new();
    let rule = RULE.get_or_init(|| Regex::new(r"(?m)^- ([A-Z0-9-]+),([^,\n]+),([^,\n]+)").unwrap());
    let types = |t: &str| match t {
        "DOMAIN" => Some("Domain"),
        "DOMAIN-SUFFIX" => Some("DomainSuffix"),
        "DOMAIN-WILDCARD" => Some("DomainWildcard"),
        "IP-CIDR" => Some("IPCIDR"),
        "IP-CIDR6" => Some("IPCIDR6"),
        _ => None,
    };
    let mut r = BufReader::new(stream);
    while let Some(req) = read_request(&mut r, true) {
        let mode = req.header("Authorization").unwrap_or("Bearer ok").split_whitespace().last().unwrap_or("").to_string();
        let path = req.path.as_str();
        let body = String::from_utf8_lossy(&req.body).to_string();
        let mut g = st.lock().unwrap();
        let mut lines = vec![format!("{} {path}", req.method)];
        lines.extend(req.headers.iter().map(|(k, v)| format!("{k}: {v}")));
        lines.push(body.chars().take(200).collect());
        g.controller.push(lines.join("\n"));
        let (code, out): (u16, Vec<u8>) = if mode == "down" {
            (500, vec![])
        } else if mode == "nostart" && path == "/version" {
            (503, vec![])
        } else if path.starts_with("/proxies/") {
            if req.method == "PUT" {
                if mode != "stuck" {
                    let v: Value = serde_json::from_str(&body).unwrap();
                    g.now = s(&v["name"]).to_string();
                }
                (204, vec![])
            } else if mode == "list" {
                (200, b"[1]".to_vec())
            } else if mode == "badjson" {
                (200, b"not json".to_vec())
            } else {
                (200, py_dumps(&json!({"name": "scene", "now": g.now})).into_bytes())
            }
        } else if path.starts_with("/configs") && mode == "reject" {
            (400, br#"{"message": "bad"}"#.to_vec())
        } else if path.starts_with("/configs") {
            let v: Value = serde_json::from_str(&body).unwrap();
            g.payload = s(&v["payload"]).to_string();
            (204, vec![])
        } else if path == "/rules" {
            let mut rules: Vec<Value> = if mode == "norules" {
                vec![]
            } else {
                rule.captures_iter(&g.payload)
                    .filter_map(|m| types(&m[1]).map(|t| json!({"type": t, "payload": &m[2], "proxy": &m[3]})))
                    .collect()
            };
            rules.push(json!({"type": "Match", "payload": "", "proxy": "X"}));
            rules.push(json!("x"));
            (200, py_dumps(&json!({"rules": rules})).into_bytes())
        } else if path.starts_with("/dns/query") {
            if path.contains("git.corp.example") && !path.contains("type=A&") && path.ends_with("type=A") {
                (200, py_dumps(&json!({"Answer": [{"data": "192.0.2.5"}, {"data": ""}, "x"]})).into_bytes())
            } else if mode == "fakeip" && path.contains("mac-arm") {
                (200, py_dumps(&json!({"Answer": [{"data": "198.18.0.7"}, {"data": "::ffff:198.19.0.1"}]})).into_bytes())
            } else {
                (200, br#"{"Answer": null}"#.to_vec())
            }
        } else if path == "/version" {
            (200, br#"{"version": "fake"}"#.to_vec())
        } else {
            (204, vec![])
        };
        drop(g);
        send(r.get_mut(), code, &[], &out, true);
        if req.closes() {
            break;
        }
    }
}

/// 假的 Tailscale 管理 API：设备批准状态与请求记录放在沙盒根。
fn tsapi_handler<S: Read + Write>(stream: S, st: &Shared) {
    let mut r = BufReader::new(stream);
    while let Some(req) = read_request(&mut r, true) {
        let Some(root) = st.lock().unwrap().ts_root.clone() else { return };
        let body = String::from_utf8_lossy(&req.body).to_string();
        let h = |k: &str| req.header(k).unwrap_or("None").to_string();
        append(
            &root.join("tsapi.log"),
            &format!("{} {} {} {} {} {body}\n", req.method, req.path, h("Authorization"), h("Content-Type"), h("User-Agent")),
        );
        let state_path = root.join("tsapi.json");
        let mut state: Map<String, Value> =
            fs::read_to_string(&state_path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut reply = json!({});
        let mut code = 200;
        let path = req.path.as_str();
        if path == "/api/v2/oauth/token" {
            if body.contains("client_secret=s%2F1") {
                reply = json!({"access_token": "oauth-token"});
            } else if body.contains("client_secret=deny") {
                code = 401;
                reply = json!({"message": "invalid client"});
            }
        } else if path.ends_with("/authorized") {
            let parts: Vec<&str> = path.split('/').collect();
            let device = parts[parts.len() - 2];
            let v: Value = serde_json::from_str(&body).unwrap();
            state.insert(device.into(), v["authorized"].clone());
            fs::write(&state_path, py_dumps(&Value::Object(state.clone()))).unwrap();
        } else if path.starts_with("/api/v2/device/") {
            let device = path.rsplit('/').next().unwrap();
            if device == "gone" {
                code = 404;
                reply = json!({"message": "not found"});
            } else if device == "moved" {
                code = 302;
            } else {
                reply = json!({"id": device, "authorized": state.get(device).cloned().unwrap_or(json!(true))});
            }
        }
        let data = py_dumps(&reply);
        let mut headers = vec![];
        if code == 302 {
            headers.push(("Location", "/api/v2/device/dev1".to_string()));
        }
        send(r.get_mut(), code, &headers, data.as_bytes(), true);
        if req.closes() {
            break;
        }
    }
}

fn append(path: &Path, text: &str) {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

/// 最小的 CONNECT 代理：记下请求行与请求头，把隧道接到本地的假 API。
fn proxy_handler(mut client: TcpStream, target: u16, st: &Shared) {
    let mut head = vec![];
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match client.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    if let Some(root) = st.lock().unwrap().ts_root.clone() {
        append(&root.join("tsapi.log"), &(String::from_utf8_lossy(&head).replace("\r\n", " | ") + "\n"));
    }
    let Ok(upstream) = TcpStream::connect(("127.0.0.1", target)) else { return };
    let _ = client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
    fn pump(mut a: TcpStream, b: TcpStream) {
        let mut buf = [0u8; 65536];
        let mut b2 = &b;
        while let Ok(n) = a.read(&mut buf) {
            if n == 0 || b2.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = b.shutdown(Shutdown::Write);
    }
    let (u2, c2) = (upstream.try_clone().unwrap(), client.try_clone().unwrap());
    let t = std::thread::spawn(move || pump(u2, c2));
    pump(client, upstream);
    let _ = t.join();
}

// ---- 假的 Mihomo 内核：桩（cases 里的 bin/mihomo，sh）请求，测试线程在控制端口上回放 API ----

/// 进程是否还在（僵尸进程视为不在）。
fn alive(pid: i32) -> bool {
    crate::harness::running(pid as u32)
}

/// 桩在 <沙盒>/mihomo-req/<pid>.req 写下控制端口、模式与日志路径；这里监听该端口，按模式应答，
/// 桩进程退出后关闭端口；结束时收掉仍在的桩进程。
struct Mihomo {
    stop: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<i32>>>,
    thread: Option<JoinHandle<()>>,
}

impl Mihomo {
    fn start(dir: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let pids: Arc<Mutex<Vec<i32>>> = Arc::default();
        let (stop2, pids2) = (stop.clone(), pids.clone());
        let thread = std::thread::spawn(move || {
            let mut workers = vec![];
            while !stop2.load(Ordering::SeqCst) {
                for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    let Some(pid) = name.strip_suffix(".req").and_then(|p| p.parse::<i32>().ok()) else { continue };
                    let req = fs::read_to_string(e.path()).unwrap_or_default();
                    let _ = fs::remove_file(e.path());
                    pids2.lock().unwrap().push(pid);
                    let (dir, stop) = (dir.clone(), stop2.clone());
                    workers.push(std::thread::spawn(move || Self::serve(&dir, pid, &req, &stop)));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self { stop, pids, thread: Some(thread) }
    }

    fn serve(dir: &Path, pid: i32, req: &str, stop: &AtomicBool) {
        let mut lines = req.lines();
        let (port, mode, log) =
            (lines.next().unwrap_or(""), lines.next().unwrap_or("").to_string(), PathBuf::from(lines.next().unwrap_or("")));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let listener = loop {
            match TcpListener::bind(format!("127.0.0.1:{port}")) {
                Ok(l) => break l,
                Err(e) if std::time::Instant::now() > deadline => {
                    let _ = fs::write(dir.join(format!("{pid}.err")), format!("{e}\n"));
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        listener.set_nonblocking(true).unwrap();
        fs::write(dir.join(format!("{pid}.ok")), "").unwrap();
        // 与 http.server.HTTPServer 一样逐个处理请求，HTTP/1.0，每个连接一次应答后关闭。
        while !stop.load(Ordering::SeqCst) && alive(pid) {
            let Ok((conn, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut r = BufReader::new(conn);
            let Some(req) = read_request(&mut r, true) else { continue };
            let (code, body): (u16, &[u8]) = match req.method.as_str() {
                "GET" => (if mode == "v500" { 500 } else { 200 }, b"{}"),
                "PUT" => {
                    let text = String::from_utf8_lossy(&req.body).to_string();
                    append(&log, &format!("PUT {} {text} {}\n", req.path, req.header("Content-Type").unwrap_or("None")));
                    (if text.contains("office") && mode != "allok" { 404 } else { 204 }, b"")
                }
                _ => (501, b""),
            };
            let mut out = format!("HTTP/1.0 {code} {}\r\nContent-Length: {}\r\n\r\n", phrase(code), body.len()).into_bytes();
            out.extend_from_slice(body);
            let conn = r.get_mut();
            let _ = conn.write_all(&out);
            let _ = conn.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Mihomo {
    fn drop(&mut self) {
        for pid in self.pids.lock().unwrap().iter() {
            if alive(*pid) {
                // SAFETY: 只向本测试起的桩进程发信号。
                unsafe {
                    libc::kill(*pid, libc::SIGTERM);
                }
            }
        }
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 一个测试函数用的一套服务。
struct Servers {
    st: Shared,
    http: u16,
    https: u16,
    ctl: u16,
    proxy: u16,
    closed: u16,
    _listeners: Vec<Listener>,
    certs: Certs,
}

impl Servers {
    fn start() -> Self {
        let certs = Certs::new();
        let tls = certs.server_config();
        let st: Shared = Arc::default();
        let mut listeners = vec![];
        let (l, http) = tcp();
        let s1 = st.clone();
        listeners.push(serve(l, move |c| upstream_handler(c, &s1)));
        let (l, https) = tcp();
        let (s2, t2) = (st.clone(), tls.clone());
        listeners.push(serve(l, move |c| {
            if let Ok(conn) = rustls::ServerConnection::new(t2.clone()) {
                upstream_handler(rustls::StreamOwned::new(conn, c), &s2)
            }
        }));
        let (l, ctl) = tcp();
        let s3 = st.clone();
        listeners.push(serve(l, move |c| controller_handler(c, &s3)));
        let (l, api) = tcp();
        let (s4, t4) = (st.clone(), tls);
        listeners.push(serve(l, move |c| {
            if let Ok(conn) = rustls::ServerConnection::new(t4.clone()) {
                tsapi_handler(rustls::StreamOwned::new(conn, c), &s4)
            }
        }));
        let (l, proxy) = tcp();
        let s5 = st.clone();
        listeners.push(serve(l, move |c| proxy_handler(c, api, &s5)));
        // 没人监听的端口：绑定后立即释放。
        let closed = crate::harness::closed_port();
        {
            let mut g = st.lock().unwrap();
            g.http = http;
            g.https = https;
        }
        Self { st, http, https, ctl, proxy, closed, _listeners: listeners, certs }
    }

    fn now(offset: f64) -> String {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + offset;
        format!("{t}")
    }

    fn fill(&self, text: &str, root: &str) -> String {
        text.replace("{http}", &format!("http://127.0.0.1:{}", self.http))
            .replace("{https}", &format!("https://127.0.0.1:{}", self.https))
            .replace("{ctl}", &self.ctl.to_string())
            .replace("{root}", root)
            .replace("{closed}", &self.closed.to_string())
            .replace("{now-60}", &Self::now(-60.0))
            .replace("{now}", &Self::now(0.0))
    }

    /// 端口、CA 目录换成占位符。
    fn ports_neutral(&self, text: &str) -> String {
        let mut t = text.to_string();
        for (port, tag) in
            [(self.http, "<HTTP>"), (self.https, "<HTTPS>"), (self.ctl, "<CTL>"), (self.closed, "<CLOSED>"), (self.proxy, "<PROXY>")]
        {
            t = port_sub(&t, port, tag);
        }
        t.replace(&self.certs.dir.display().to_string(), "<CERTS>")
    }

    /// 另把提权安装时的属主（运行者的 uid、gid）换成占位符。
    fn norm(&self, b: &Sandbox, text: &str) -> String {
        // SAFETY: 只读取本进程的 uid、gid。
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        volatile(&self.ports_neutral(&b.normalize(text))).replace(&format!("install -o {uid} -g {gid} "), "install -o <UID> -g <GID> ")
    }

    /// 按用例准备沙盒并运行一次：返回快照记录与是否写了 state/forward.jsonl（不应出现）。
    fn run_case(&self, files: &Map<String, Value>, argv: &[&str], stdin: &str, env: &Map<String, Value>, repo: bool) -> (Value, bool) {
        let b = Sandbox::new();
        let root = b.root_str();
        for (rel, content) in files {
            if let Some(text) = content.as_str() {
                b.write(rel, &self.fill(text, &root));
            }
        }
        if repo {
            init_repo(&b);
        }
        {
            let mut g = self.st.lock().unwrap();
            g.requests.clear();
            g.controller.clear();
            g.now = "home".into();
            g.payload.clear();
        }
        let mihomo = files.contains_key("bin/mihomo").then(|| Mihomo::start(b.root.join("mihomo-req")));
        let unix = b.home.join("unix-controller").exists().then(|| {
            let l = UnixListener::bind(b.home.join("ctl.sock")).unwrap();
            l.set_nonblocking(true).unwrap();
            let st = self.st.clone();
            serve(l, move |c| controller_handler(c, &st))
        });
        let certs = self.certs.dir.display().to_string();
        let mut envs: Vec<(String, String)> = GIT_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        envs.extend(env.iter().map(|(k, v)| (k.clone(), s(v).replace("{certs}", &certs))));
        let env_ref: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let out = b.run_bin(&hf_bin(), argv, Some(stdin), &env_ref, Duration::from_secs(90));
        drop(unix);
        drop(mihomo);
        let mut snapshot = vec![];
        for base in [&b.home, &b.config, &b.state] {
            for p in walk(base) {
                let rel = p.strip_prefix(&b.root).unwrap();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if !p.is_file()
                    || rel.components().any(|c| c.as_os_str() == ".git")
                    || name.starts_with("forward")
                    || name.ends_with(".lock")
                {
                    continue;
                }
                let mode = format!("0o{:o}", fs::metadata(&p).unwrap().permissions().mode() & 0o777);
                let text = if p.display().to_string().contains("/.ssh/hf-") && name.contains("deploy") {
                    "<KEY>".to_string()
                } else {
                    sha(&times(&self.norm(&b, &String::from_utf8_lossy(&fs::read(&p).unwrap()))))
                };
                snapshot.push((volatile(&rel.display().to_string()), mode, text));
            }
        }
        snapshot.sort();
        let clash = b.state.join("clash");
        let mut dirs: Vec<(String, String)> = walk(&clash)
            .into_iter()
            .filter(|p| p.is_dir())
            .map(|p| {
                let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
                (volatile(&rel), format!("0o{:o}", fs::metadata(&p).unwrap().permissions().mode() & 0o777))
            })
            .collect();
        dirs.sort();
        let log = if repo { git(&b.config.join("fleet"), &["log", "--format=%s", "--stat"]) } else { String::new() };
        let requests: Vec<String> = {
            let g = self.st.lock().unwrap();
            g.requests.iter().map(|r| self.ports_neutral(r)).chain(g.controller.iter().map(|r| volatile(&self.ports_neutral(r)))).collect()
        };
        let forwarded = b.state.join("forward.jsonl").exists();
        let record = json!([
            out.code,
            self.norm(&b, &out.stdout),
            traceback_line(&self.norm(&b, &out.stderr)),
            snapshot.iter().map(|(a, m, c)| json!([a, m, c])).collect::<Vec<_>>(),
            dirs.iter().map(|(a, m)| json!([a, m])).collect::<Vec<_>>(),
            log,
            requests,
        ]);
        (record, forwarded)
    }
}

/// 目录下全部条目（不进入指向目录的符号链接）；目录不存在时为空。
fn walk(base: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![base.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort();
    out
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo(b: &Sandbox) {
    let dir = b.config.join("fleet");
    for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "init"]] {
        let st = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@x"])
            .args(args)
            .envs(GIT_ENV.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} 失败");
    }
}

/// 提权写入时的暂存文件名（进程号与纳秒时间）、临时文件名、备份版本号与耗时。
fn volatile(text: &str) -> String {
    static RES: OnceLock<[Regex; 4]> = OnceLock::new();
    let [a, b, c, d] = RES.get_or_init(|| {
        [
            Regex::new(r"\.hf-\d+-\d+").unwrap(),
            Regex::new(r"/hf-clash-[A-Za-z0-9_]+").unwrap(),
            Regex::new(r"/backups/ctl-linux/17\d{17}(\D|$)").unwrap(),
            Regex::new(r"（\d+ ms）").unwrap(),
        ]
    });
    let t = a.replace_all(text, "<V>");
    let t = b.replace_all(&t, "<V>");
    let t = c.replace_all(&t, "/backups/ctl-linux/<V>$1");
    d.replace_all(&t, "<V>").into_owned()
}

fn times(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""(fetched_at|refreshed_at|rolled_back_at|applied_at|time|pulled|at|updated_at)": [0-9.e+]+"#).unwrap())
        .replace_all(text, "\"$1\": <T>")
        .into_owned()
}

/// 提交哈希：提交内容含沙盒路径与本地端口，每次运行不同。
fn sha(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[0-9a-f]{40}\b").unwrap()).replace_all(text, "<SHA>").into_owned()
}

/// 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
fn traceback_line(text: &str) -> String {
    let mark = "Traceback (most recent call last):\n";
    let Some(i) = text.find(mark) else { return text.to_string() };
    let tail = &text[i + mark.len()..];
    let last = tail.trim_end_matches('\n').lines().last().unwrap_or("");
    let msg = last.split_once(": ").map(|(_, m)| m).unwrap_or("");
    format!("{}hb: {msg}\n", &text[..i])
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array().unwrap().iter().map(s).collect()
}

fn empty() -> Map<String, Value> {
    Map::new()
}

// ---- Clash ----

fn clash_cases(name: &str, key: &str, repo: bool, extra: Option<(&str, &Map<String, Value>, &[&str])>) {
    let srv = Servers::start();
    let mut snap = Snapshots::open(name);
    for case in data()[key].as_array().unwrap() {
        let title = s(&case["title"]);
        // 以系统服务运行 Clash Verge、经 sudo 改它的配置，只在 Linux 上支持（systemd、GNU stat）。
        if cfg!(target_os = "macos") && title == "rollback 服务模式" {
            snap.skip(title);
            continue;
        }
        let (rec, fwd) = srv.run_case(case["files"].as_object().unwrap(), &strs(&case["argv"]), "", case["env"].as_object().unwrap(), repo);
        snap.check(title, rec);
        if case["local"].as_bool().unwrap() {
            assert!(!fwd, "{title}：不应转交给其他程序");
        }
    }
    if let Some((title, files, argv)) = extra {
        let (rec, _) = srv.run_case(files, argv, "", &empty(), false);
        snap.check(title, rec);
    }
    snap.finish();
}

/// 订阅下载、compose/publish 的上游下载、隔离验证、scene、rollback、inspect。
#[test]
fn clash_http() {
    clash_cases("misc_rest_http-clash", "clash_cases", false, None);
}

/// apply 与 verify --live（含不带配置仓库的一次）。
#[test]
fn clash_apply() {
    let files = data()["apply_files"].as_object().unwrap();
    clash_cases("misc_rest_http-apply", "apply_cases", true, Some(("apply 没有配置仓库", files, &["clash", "apply", "ctl-linux"])));
}

// ---- ssh 机外线路：Tailscale 管理 API（沿用 ssh_write 的世界：固定测试密钥、sh 桩、远端节点）----

/// mac-arm 登记 Tailnet 隔离线路（tn → 设备 dev1），`hb ssh isolate --level network` 经
/// https_proxy（本地 CONNECT 代理）与测试 CA 访问假的 Tailscale 管理 API 撤销设备批准，retry、recover 重新批准；
/// 另有新设备待批准、代理不通、证书不受信任、OAuth 凭据换取令牌（成功、没有令牌、被拒）、设备不存在与重定向。
/// 每个用例记录各步输出与相对起点变化的文件（含 API 与代理收到的请求 tsapi.log、设备批准状态 tsapi.json）。
#[test]
fn ssh_tailscale_api() {
    if crate::ssh_write::skip() {
        return;
    }
    let srv = Servers::start();
    let mut w = World::new("Tailscale API");
    srv.st.lock().unwrap().ts_root = Some(w.b.root.clone());
    let mut data = w.policy(true, 5);
    // 恢复要求全部接收端回读成功：去掉世界里故意不可达（down-node）与拒绝公钥（perm-node）的两台。
    for gone in ["down-node", "perm-node"] {
        data["devices"].as_object_mut().unwrap().shift_remove(gone);
    }
    // Tailnet 隔离要核对过设备审批，且不能标为完整隔离（只撤销 Tailnet 批准，其他入网方式仍在）。
    data["devices"]["mac-arm"]["network"] = json!({"tn": {"kind": "tailscale", "resource": "dev1", "level": 3, "adapter": "",
        "approval_checked": true, "complete": false, "note": ""}});
    w.operator(&data, true, true);
    w.device_key();
    // 丢失的 mac-arm 已不在 hc 的连接里（否则恢复前的会话核对一直失败）。
    let machines = json!({"machines": [{"name": "spare", "state": "connected"}]});
    fs::write(w.b.root.join("machines.json"), py_dumps(&machines)).unwrap();
    let plain = w.snapshot();
    let credentials = |w: &World, pairs: &[(&str, &str)]| {
        w.prepare(&["ssh", "credentials-init"], None);
        for (name, value) in pairs {
            w.prepare(&["ssh", "credential-set", name], Some(value));
        }
    };
    let isolate: &[&str] = &["ssh", "isolate", "mac", "--reason", "丢失", "--apply", "--level", "network"];
    credentials(&w, &[("tailscale", "tskey-api-abc")]);
    let token = w.snapshot();
    let (new_key, rot_key) = (w.file("new.pub", &format!("{}\n", w.k["new"])), w.file("rot.pub", &format!("{}\n", w.k["rot"])));
    let host_keys = w.file("host-keys", &format!("{}\n", w.hostkey));
    let recover = |key: &'static str, device: &'static str| -> Vec<&str> {
        let (k, h) = (if key == "new" { new_key.as_str() } else { rot_key.as_str() }, host_keys.as_str());
        vec!["ssh", "recover", "mac", "--verified", "--public-key", k, "--host-keys", h, "--tailscale-device", device]
    };
    let proxy = format!("http://127.0.0.1:{}", srv.proxy);
    let ca = srv.certs.ca();
    let env: Vec<(&str, &str)> = vec![("https_proxy", &proxy), ("SSL_CERT_FILE", &ca)];
    let run = |w: &mut World, title: &str, steps: &[&[&str]], saved: &Path, env: &[(&str, &str)]| {
        let steps: Vec<Vec<String>> = steps.iter().map(|a| a.iter().map(|x| x.to_string()).collect()).collect();
        w.compare_full(title, &steps, saved, None, env, false);
    };
    run(
        &mut w,
        "API 令牌：断网、重试、恢复",
        &[
            isolate,
            &["ssh", "retry", "mac"],
            &["ssh", "status"],
            &["ssh", "recover", "mac", "--verified", "--tailscale-device", "dev1"],
            &["ssh", "recover", "mac", "--verified", "--tailscale-device", "dev2"],
            // 登记新公钥与主机公钥，让恢复真正经 API 核对新设备；
            // 其余入网方式人工确认后恢复完成。
            &recover("new", "dev2"),
            &["ssh", "acknowledge", "mac", "other-networks", "--evidence", "已恢复", "--restored"],
            &recover("new", "dev2"),
            &["ssh", "status"],
        ],
        &token,
        &env,
    );
    // 从已有令牌的起点出发：新设备 dev2 尚未批准。
    w.restore(&token);
    fs::write(w.b.root.join("tsapi.json"), py_dumps(&json!({"dev2": false}))).unwrap();
    let saved = w.snapshot();
    run(
        &mut w,
        "新设备需要批准",
        &[isolate, &["ssh", "recover", "mac", "--verified", "--tailscale-device", "dev2"], &recover("rot", "dev2")],
        &saved,
        &env,
    );
    w.restore(&token);
    run(&mut w, "代理不通", &[isolate], &token, &[env[0], ("https_proxy", "http://127.0.0.1:1"), env[1]]);
    run(&mut w, "证书不受信任", &[isolate], &token, &[env[0], env[1], ("SSL_CERT_FILE", "/nonexistent")]);
    w.restore(&plain);
    credentials(&w, &[("tailscale-client-id", "cid"), ("tailscale-client-secret", "s/1")]);
    let saved = w.snapshot();
    run(&mut w, "OAuth 凭据", &[isolate], &saved, &env);
    w.restore(&plain);
    credentials(&w, &[("tailscale-client-id", "cid"), ("tailscale-client-secret", "wrong")]);
    let saved = w.snapshot();
    run(&mut w, "OAuth 换取失败", &[isolate], &saved, &env);
    w.restore(&plain);
    credentials(&w, &[("tailscale-client-id", "cid"), ("tailscale-client-secret", "deny")]);
    let saved = w.snapshot();
    run(&mut w, "OAuth 换取被拒", &[isolate], &saved, &env);
    for resource in ["gone", "moved"] {
        w.restore(&plain);
        data["devices"]["mac-arm"]["network"]["tn"]["resource"] = json!(resource);
        w.operator(&data, true, true);
        w.device_key();
        credentials(&w, &[("tailscale", "tok")]);
        let saved = w.snapshot();
        run(&mut w, &format!("设备 {resource}"), &[isolate], &saved, &env);
    }
    let records: Vec<(String, Value)> = std::mem::take(&mut w.records.0)
        .into_iter()
        .map(|(title, rec)| (title, serde_json::from_str(&srv.ports_neutral(&rec.to_string())).unwrap()))
        .collect();
    // 核对：经代理与测试 CA 真正到达假的 Tailscale 管理 API，断网撤销批准、恢复批准新设备，各类失败如实报告。
    let rec = |title: &str| records.iter().find(|(t, _)| t.ends_with(title)).unwrap_or_else(|| panic!("缺少用例 {title}")).1.clone();
    let tsapi = |r: &Value| r["files"]["tsapi.log"].as_str().unwrap_or("").to_string();
    let step = |r: &Value, i: usize| (r["steps"][i][0].as_i64().unwrap(), r["steps"][i][1].as_str().unwrap().to_string());
    let first = rec("API 令牌：断网、重试、恢复");
    let log = tsapi(&first);
    assert!(log.contains("CONNECT api.tailscale.com:443"), "没有经代理访问 Tailscale API：{log}");
    // API 令牌按 HTTP Basic 的用户名发送（base64("tskey-api-abc:")）。
    assert!(log.contains("POST /api/v2/device/dev1/authorized Basic dHNrZXktYXBpLWFiYzo= application/json"), "{log}");
    assert!(step(&first, 0).1.contains("mac-arm/tn · 已验证 · 已从机外管理接口回读"), "{first}");
    assert_eq!(first["files"]["tsapi.json"], json!("{\"dev1\": false}"));
    let (code, out) = step(&first, 7);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("已批准并回读新 Tailnet 设备 dev2"), "{out}");
    let approve = rec("新设备需要批准");
    assert!(tsapi(&approve).contains("POST /api/v2/device/dev2/authorized Basic dHNrZXktYXBpLWFiYzo= application/json"), "{approve}");
    assert!(approve["files"]["tsapi.json"].as_str().unwrap().contains("\"dev2\": true"), "{approve}");
    let oauth = rec("OAuth 凭据");
    assert!(tsapi(&oauth).contains("POST /api/v2/oauth/token") && tsapi(&oauth).contains("Bearer oauth-token"), "{oauth}");
    for (title, expect) in [
        ("代理不通", "无法连接 Tailscale 管理 API"),
        ("证书不受信任", "无法连接 Tailscale 管理 API"),
        ("OAuth 换取失败", "用 OAuth 凭据换取 Tailscale 令牌失败：返回结果里没有 access_token"),
        ("OAuth 换取被拒", "用 OAuth 凭据换取 Tailscale 令牌失败：Tailscale API 返回 HTTP 401"),
        ("设备 gone", "Tailscale API 返回 HTTP 404"),
        ("设备 moved", "Tailscale API 返回 HTTP 302"),
    ] {
        let r = rec(title);
        assert!(step(&r, 0).1.contains(&format!("mac-arm/tn · 失败 · {expect}")), "{title}：{r}");
    }
    let mut snap = Snapshots::open("misc_rest_http-ssh");
    for (title, rec) in records {
        snap.check(&title, rec);
    }
    snap.finish();
}
