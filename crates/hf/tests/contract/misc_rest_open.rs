//! 约定：`hb open` 的显式线路、SSH 授权策略、桌面使用方与远程桌面，以及有策略时的常驻 `hb forward`。
//!
//! 每个场景在独立沙盒里依次执行若干条命令，逐项记录：stdout、stderr、退出码、forwards.json（PID、时间、进程标识、
//! 系统分配的端口与线路签名抹平）、假 ssh 收到的参数、ssh-sessions 登记、Remmina 连接文件、FreeRDP 证书记录与假 remmina
//! 的调用。期望值在 golden/snapshots/misc_rest_open/<场景名>.json，
//! 每步一条记录。测试进程分配的端口（本地回显服务、假 RDP 服务、固定本地端口）换成 `<echo>`、`<rdp>`、`<lp1>` 等占位符，
//! 随机生成的密钥、指纹和证书也换成占位符。
//!
//! - 假 ssh（cases/misc_rest_open.json 的 bin/ssh，sh 脚本）：带 `-L` 时请测试线程（session_write::Forwarder）在本机监听并把连接接到目标端口，命令行要求
//!   LocalCommand 时在监听后输出就绪信号；不带 `-L` 时视为远程命令（远程桌面的准备脚本、docker），按 home 下的文件回放。
//! - 本地回显服务充当远端网页服务；远程桌面用本地的假 RDP 服务（X.224 协商后用 openssl 生成的自签证书做 TLS，rustls）。
//! - 钥匙环：DBUS_SESSION_BUS_ADDRESS 与 XDG_RUNTIME_DIR 指向沙盒，写入必然失败，不会碰到真实钥匙环。

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, data_dir, hf_bin, pretty};
use crate::session_write::Forwarder;

fn cases() -> &'static Value {
    static C: OnceLock<Value> = OnceLock::new();
    C.get_or_init(|| serde_json::from_str(&fs::read_to_string(data_dir().join("cases/misc_rest_open.json")).unwrap()).unwrap())
}

fn have(tool: &str) -> bool {
    Command::new("sh").args(["-c", &format!("command -v {tool} >/dev/null")]).status().is_ok_and(|s| s.success())
}

fn free_port() -> u16 {
    if cfg!(target_os = "macos") {
        // 系统按顺序分配临时端口，刚放掉的很快会被并行的用例占用；改用临时端口范围以外的。
        return crate::harness::closed_port();
    }
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// 等假 ssh 的转发放开端口：`--stop` 发完信号就返回，紧接着再打开会报端口被占用。
fn wait_closed(port: u16) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(std::time::Instant::now() < deadline, "端口 {port} 一直没有放开");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn re(pat: &str) -> Regex {
    Regex::new(pat).unwrap()
}

// ---- 本地服务 ----

/// 在测试线程里接受连接的 TCP 服务，`close` 或离开作用域时停止。
struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(handle: impl Fn(TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = Arc::new(handle);
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(conn) = conn else { continue };
                let h = handle.clone();
                std::thread::spawn(move || h(conn));
            }
        });
        Self { port, stop, thread: Some(thread) }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 回显收到的数据并加前缀，充当远端节点上的网页服务。
fn echo_server() -> Server {
    Server::start(|mut conn| {
        let mut buf = vec![0u8; 65536];
        if let Ok(n) = conn.read(&mut buf)
            && n > 0
        {
            let mut out = b"echo:".to_vec();
            out.extend_from_slice(&buf[..n]);
            let _ = conn.write_all(&out);
        }
    })
}

/// X.224 协商后用自签证书完成 TLS 握手的假 RDP 服务。
fn rdp_server(cert: &Path, key: &Path) -> Server {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert).unwrap().map(Result::unwrap).collect();
    let key = PrivateKeyDer::from_pem_file(key).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    let config = Arc::new(config);
    Server::start(move |mut conn| {
        let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = conn.set_write_timeout(Some(Duration::from_secs(10)));
        let mut head = [0u8; 19];
        if conn.read_exact(&mut head).is_err() {
            return;
        }
        let reply: Vec<u8> =
            (0..19).map(|i| u8::from_str_radix(&"030000130ed000001234000200080001000000"[i * 2..i * 2 + 2], 16).unwrap()).collect();
        if conn.write_all(&reply).is_err() {
            return;
        }
        let Ok(server) = rustls::ServerConnection::new(config.clone()) else { return };
        let mut tls = rustls::StreamOwned::new(server, conn);
        let mut one = [0u8; 1];
        let _ = tls.read(&mut one);
    })
}

fn roundtrip(port: u16) -> String {
    let run = || -> std::io::Result<String> {
        let mut sock = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(10))?;
        sock.set_read_timeout(Some(Duration::from_secs(10)))?;
        sock.write_all(b"hi")?;
        sock.shutdown(Shutdown::Write)?;
        let mut data = vec![];
        sock.read_to_end(&mut data)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    };
    // 这里只用于“连接失败”的场景，统一写说明，不区分具体的错误类型。
    run().unwrap_or_else(|_| "连接失败".into())
}

fn port_open(port: u16) -> bool {
    TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1)).is_ok()
}

fn wait(check: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 在新会话里起一个进程（argv[0] 可与程序不同），由后台线程立即回收，结束后不会作为僵尸一直“存活”。
fn spawn_detached(argv: &[&str]) -> i32 {
    use std::os::unix::process::CommandExt;
    let program = if argv[0] == "python3" { "/bin/sh" } else { argv[0] };
    let mut c = Command::new(program);
    c.arg0(argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let mut child = c.spawn().unwrap();
    let pid = child.id() as i32;
    std::thread::spawn(move || child.wait());
    pid
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// traceback 只保留最后一行（错误类型与说明），写成 `hb: …`。
fn traceback_line(err: &str) -> String {
    if !err.contains("Traceback (most recent call last)") {
        return err.to_string();
    }
    format!("hb: {}\n", err.trim_end_matches('\n').lines().last().unwrap_or_default())
}

fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&m[k]))).collect::<Map<_, _>>())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        _ => v.clone(),
    }
}

/// 键排序的紧凑 JSON，非 ASCII 原样写出，末尾带换行。
fn to_json(v: &Value) -> String {
    serde_json::to_string(&sorted(v)).unwrap() + "\n"
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

// ---- 一个沙盒里的一串命令 ----

/// 测试分配的端口：名字与端口号。端口号小于 1024 的是固定值（例如不用的回显服务记为 1），原样保留。
type Ports = Vec<(&'static str, u16)>;

fn port(ports: &Ports, name: &str) -> u16 {
    ports.iter().find(|(n, _)| *n == name).unwrap().1
}

fn fleet(ports: &Ports, ctl_extra: &str, extra: &str, unlock: &str) -> String {
    let mut text =
        cases()["fleet"].as_str().unwrap().replace("{ctl_extra}", ctl_extra).replace("{extra}", extra).replace("{unlock}", unlock);
    for (name, p) in ports {
        text = text.replace(&format!("{{{name}}}"), &p.to_string());
    }
    text
}

struct Session {
    ports: Ports,
    fixed: BTreeSet<String>,
    /// 随机值（密钥、指纹、证书等）→ 占位符，快照前替换。
    replace: Vec<(String, String)>,
    b: Sandbox,
    steps: Vec<Value>,
    pids: BTreeSet<i32>,
    /// 假 ssh 的 -L 端口转发（测试线程里监听），在 Drop 里结束进程之后停止。
    _forwarder: Forwarder,
}

impl Session {
    fn new(ports: &Ports, files: &[(&str, String)]) -> Self {
        let mut b = Sandbox::new();
        b.env.insert("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={}/no-bus", b.root_str()));
        for (rel, content) in cases()["tools"].as_object().unwrap() {
            b.write(rel, content.as_str().unwrap());
        }
        for (rel, content) in files {
            b.write(rel, content);
        }
        let fixed = ports.iter().map(|(_, p)| p.to_string()).collect();
        let forwarder = Forwarder::start(b.root.join("fwd"));
        Self { ports: ports.clone(), fixed, replace: vec![], b, steps: vec![], pids: BTreeSet::new(), _forwarder: forwarder }
    }

    /// 归一化，再把测试分配的端口与随机值换成占位符。
    fn norm(&self, text: &str) -> String {
        static SIG: OnceLock<Regex> = OnceLock::new();
        static PID: OnceLock<Regex> = OnceLock::new();
        static TIME: OnceLock<Regex> = OnceLock::new();
        static ADDR: OnceLock<Regex> = OnceLock::new();
        static PEM: OnceLock<Regex> = OnceLock::new();
        let text = self.b.normalize(text);
        let text = SIG.get_or_init(|| re(r"[0-9a-f]{64}")).replace_all(&text, "<SIG>");
        let text = PID.get_or_init(|| re(r"PID \d+")).replace_all(&text, "PID <PID>");
        let text = TIME.get_or_init(|| re(r"\b\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} ")).replace_all(&text, "<T> ");
        let text = ADDR
            .get_or_init(|| re(r"127\.0\.0\.1[:.](\d+)"))
            .replace_all(&text, |c: &Captures| if self.fixed.contains(&c[1]) { c[0].to_string() } else { c[0].replace(&c[1], "<PORT>") });
        let text = PEM.get_or_init(|| re(r"(\d+)_(\d+)\.pem")).replace_all(&text, |c: &Captures| {
            if c[1] != c[2] || self.fixed.contains(&c[1]) { c[0].to_string() } else { "<PORT>_<PORT>.pem".to_string() }
        });
        self.placeholders(&text)
    }

    fn placeholders(&self, text: &str) -> String {
        static DIGITS: OnceLock<Regex> = OnceLock::new();
        static CERT: OnceLock<Regex> = OnceLock::new();
        let mut text = text.to_string();
        for (from, to) in &self.replace {
            text = text.replace(from, to);
        }
        let text =
            CERT.get_or_init(|| re(r"-----BEGIN CERTIFICATE-----[A-Za-z0-9+/=\s]*-----END CERTIFICATE-----")).replace_all(&text, "<CERT>");
        DIGITS
            .get_or_init(|| re(r"\d+"))
            .replace_all(&text, |c: &Captures| self.port_name(&c[0]).unwrap_or_else(|| c[0].to_string()))
            .into_owned()
    }

    /// 测试分配的端口（≥ 1024）对应的占位符。
    fn port_name(&self, digits: &str) -> Option<String> {
        self.ports.iter().find(|(_, p)| *p >= 1024 && p.to_string() == digits).map(|(n, _)| format!("<{n}>"))
    }

    fn forwards(&mut self) -> Value {
        let Some(text) = self.b.read("state/forwards.json") else { return Value::Null };
        let data: Value = serde_json::from_str(&text).unwrap();
        let mut out = Map::new();
        for (key, item) in data.as_object().unwrap() {
            if let Some(pid) = item["pid"].as_i64() {
                self.pids.insert(pid as i32);
            }
            let mut record = Map::new();
            for (k, v) in item.as_object().unwrap() {
                let v = match k.as_str() {
                    "pid" => json!("<PID>"),
                    "started" => json!("<T>"),
                    "stamp" => json!("<STAMP>"),
                    "port" => {
                        let s = v.to_string();
                        if !self.fixed.contains(&s) {
                            json!("<PORT>")
                        } else if let Some(name) = self.port_name(&s) {
                            json!(name)
                        } else {
                            v.clone()
                        }
                    }
                    _ => v.clone(),
                };
                record.insert(k.clone(), v);
            }
            out.insert(self.norm(key), Value::Object(record));
        }
        Value::Object(out)
    }

    fn hf(&mut self, argv: &[&str]) {
        self.hf_env(argv, &[]);
    }

    fn hf_env(&mut self, argv: &[&str], env: &[(&str, &str)]) {
        let out = self.b.run_bin(&hf_bin(), argv, None, env, Duration::from_secs(90));
        let stdout = self.norm(&out.stdout);
        let stderr = argparse_neutral(&traceback_line(&self.norm(&out.stderr)));
        let forwards = self.forwards();
        self.steps.push(json!([argv, out.code, stdout, stderr, forwards]));
    }

    fn note(&mut self, items: Value) {
        self.steps.push(items);
    }

    fn port_of(&self, key_part: &str) -> u16 {
        let data: Value = serde_json::from_str(&self.b.read("state/forwards.json").unwrap()).unwrap();
        let (_, v) = data.as_object().unwrap().iter().find(|(k, _)| k.contains(key_part)).unwrap();
        v["port"].as_u64().unwrap() as u16
    }

    fn write(&self, rel: &str, content: &str) {
        self.b.write(rel, content);
    }

    fn collect(&mut self) -> Vec<Value> {
        let mut files = Map::new();
        for rel in ["home/ssh.log", "home/docker.log", "home/remmina.log"] {
            let v = match self.b.read(rel) {
                Some(text) => {
                    let norm = self.norm(&text);
                    let mut lines: Vec<&str> = norm.lines().collect();
                    lines.sort();
                    json!(lines)
                }
                None => Value::Null,
            };
            files.insert(rel.into(), v);
        }
        let sessions = self.b.state.join("ssh-sessions");
        if sessions.exists() {
            let mut records = vec![];
            for e in fs::read_dir(&sessions).unwrap().flatten() {
                if e.path().extension().is_some_and(|x| x == "json") {
                    let mut data: Value = serde_json::from_str(&fs::read_to_string(e.path()).unwrap()).unwrap();
                    data["pid"] = json!("<PID>");
                    data["stamp"] = json!("<STAMP>");
                    records.push(self.placeholders(&self.b.normalize(&serde_json::to_string(&sorted(&data)).unwrap())));
                }
            }
            records.sort();
            files.insert("ssh-sessions".into(), json!(records));
        }
        for base in ["home/.local/share/remmina", "home/.config/freerdp/server"] {
            let folder = self.b.root.join(base);
            let Ok(entries) = fs::read_dir(&folder) else { continue };
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                let rel = p.strip_prefix(&self.b.root).unwrap().display().to_string();
                let text = String::from_utf8_lossy(&fs::read(&p).unwrap()).into_owned();
                files.insert(self.norm(&rel), json!(self.norm(&text)));
            }
        }
        self.steps.push(Value::Object(files));
        self.steps.clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for pid in &self.pids {
            unsafe {
                libc::killpg(*pid, libc::SIGTERM);
            }
        }
    }
}

/// 跑完一个场景并与快照逐步比较，返回步骤序列供场景里的断言使用。
fn run_scenario(name: &str, s: &mut Session, script: impl FnOnce(&mut Session)) -> Vec<Value> {
    script(s);
    let steps = s.collect();
    let mut snap = Snapshots::open(&format!("misc_rest_open/{name}"));
    for (i, step) in steps.iter().enumerate() {
        let what = match step {
            Value::Array(a) if a.first().is_some_and(Value::is_array) => {
                a[0].as_array().unwrap().iter().map(|x| x.as_str().unwrap_or_default()).collect::<Vec<_>>().join(" ")
            }
            Value::Array(a) => a.first().and_then(Value::as_str).unwrap_or_default().to_string(),
            _ => "文件".into(),
        };
        snap.check(&format!("{:02} {what}", i + 1), step.clone());
    }
    snap.finish();
    steps
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("不是字符串：{}", pretty(v)))
}

// ---- 显式线路、策略与桌面使用方 ----

fn explicit_ports(echo: u16) -> Ports {
    vec![("echo", echo), ("rdp", 1), ("lp1", free_port()), ("lp2", free_port()), ("lp3", free_port()), ("lp4", free_port())]
}

/// 网页终端复用桌面线路，本机、子目录和不支持的远程桌面都按各自的规则打开或报错。
#[test]
fn test_web_terminal_reuses_desktop_forward() {
    let echo = echo_server();
    let ports = explicit_ports(echo.port);
    let local = "[nodes.ctl-linux.services.local]\nport = 3000\n";
    let mut s = Session::new(&ports, &[("config/fleet/fleet.toml", fleet(&ports, local, "", ""))]);
    let out = run_scenario("test_web_terminal_reuses_desktop_forward", &mut s, |s| {
        s.hf(&["open", "sn/web", "--no-browser", "--terminal"]);
        s.hf(&["open", "sn/web", "--no-browser"]);
        s.hf(&["open", "sn/web", "--no-browser", "--terminal"]);
        s.hf(&["open", "sn/web", "--stop"]);
        s.hf(&["open", "local", "--no-browser", "--terminal"]);
        s.hf(&["open", "sn/share", "--no-browser", "--terminal"]);
        s.hf(&["open", "--terminal"]);
    });
    assert_eq!(out[0][1], 0);
    assert!(text(&out[0][2]).contains("/ui/terminal/"), "{}", out[0][2]);
    assert_eq!(out[0][4], out[2][4]);
    assert!(text(&out[4][2]).contains("http://127.0.0.1:<PORT>/terminal/"), "{}", out[4][2]);
    assert_eq!(out[5][1], 1);
    assert_eq!(out[6][1], 1);
}

/// 服务端固定尺寸的桌面：经 SSH 改尺寸文件并重启单元，失败、auto 与普通桌面的网址参数都符合快照。
#[test]
fn test_server_resolution() {
    let echo = echo_server();
    let ports = explicit_ports(echo.port);
    let fleet = fleet(&ports, "", "", "")
        .replacen("[nodes.ssh-node]\nuser = \"bob\"\n", "[nodes.ssh-node]\nuser = \"bob\"\nroles = [\"desktop-tools\"]\n", 1)
        .replacen(
            "path = \"/ui/\"\n",
            "path = \"/ui/\"\nresolution_file = \"~/.local/share/d/size.conf\"\nresolution_unit = \"screen.service\"\n",
            1,
        );
    let mut s = Session::new(&ports, &[("config/fleet/fleet.toml", fleet)]);
    let out = run_scenario("test_server_resolution", &mut s, |s| {
        s.hf(&["open", "sn/web", "--no-browser", "--resolution", "1600×900"]);
        s.hf(&["open", "sn/web", "--no-browser", "--resolution", "auto"]);
        s.hf(&["open", "sn/web", "--no-browser", "--resolution", "1600x901"]);
        s.write("home/remote.rc", "1");
        s.write("home/remote.err", "X11 时序对齐后的可用尺寸为 1368×768\n");
        s.hf(&["open", "sn/web", "--no-browser", "--resolution", "1366x768"]);
        s.hf(&["open", "sn/chromium", "--no-browser", "--resolution", "1280x720"]);
        s.hf(&["open", "sn/web", "--stop"]);
        s.hf(&["open", "sn/chromium", "--stop"]);
    });
    assert_eq!(out[0][1], 0);
    assert!(text(&out[0][2]).starts_with("远端画面已调为 1600 × 900\n"), "{}", out[0][2]);
    assert!(text(&out[1][3]).contains("服务端固定尺寸"), "{}", out[1][3]);
    assert_eq!(out[2][1], 1);
    assert!(text(&out[3][3]).contains("调整分辨率失败，已恢复原尺寸：X11 时序对齐后的可用尺寸为 1368×768"), "{}", out[3][3]);
    assert!(text(&out[4][2]).contains("?hf_resolution=1280x720"), "{}", out[4][2]);
    let log = out.last().unwrap()["home/ssh.log"].as_array().unwrap().iter().map(text).collect::<Vec<_>>().join("\n");
    assert!(log.contains("apply '1600 900' && exit 0"), "{log}");
    assert!(log.contains("unit=screen.service"), "{log}");
}

/// --route 与 --via（含首跳/出站选择、线路签名键）建立独立转发、复用、停止，以及各类报错。
#[test]
fn test_explicit_routes() {
    let echo = echo_server();
    let ports = explicit_ports(echo.port);
    let mut s = Session::new(&ports, &[("config/fleet/fleet.toml", fleet(&ports, "", "", ""))]);
    let out = run_scenario("test_explicit_routes", &mut s, |s| {
        let env = [("HB_CLASH_PROXY", "http://127.0.0.1:7890")];
        let routes: [&[&str]; 4] =
            [&["--route", "clash"], &["--route", "tailscale"], &["--via", "jb"], &["--via", "jumpbox", "--egress", "tailscale"]];
        for argv in routes {
            let with = |extra: &[&'static str]| -> Vec<&str> {
                let mut v: Vec<&str> = vec!["open", "sn/web"];
                v.extend_from_slice(extra);
                v.extend_from_slice(argv);
                v
            };
            s.hf_env(&with(&["--no-browser"]), &env);
            let key = match argv[0] {
                "--route" => format!("#{}", argv[1]),
                _ if argv.len() == 2 => "@jumpbox".into(),
                _ => "!!tailscale!".into(),
            };
            let port = s.port_of(&key);
            s.note(json!(["转发", argv, roundtrip(port)]));
            s.hf_env(&with(&["--no-browser"]), &env); // 复用
            let mut stop = with(&[]);
            stop.push("--stop");
            s.hf_env(&stop, &env);
            s.note(json!(["停止后", argv, wait(|| !port_open(port), Duration::from_secs(10))]));
        }
        s.hf(&["open", "sn/web", "--no-browser", "--route", "clash"]); // 没有 Clash 代理
        s.hf(&["open", "sn/web", "--no-browser", "--via", "nobody"]);
        s.hf(&["open", "sn/web", "--no-browser", "--via", "ctl-linux"]);
        s.hf(&["open", "sn/web", "--no-browser", "--via", "jb", "--egress", "direct"]);
        s.hf(&["open", "sn/web", "--no-browser", "--entry", "direct"]);
        s.hf(&["open", "sn/web", "--no-browser", "--via", "jb", "--route", "direct"]);
        // 本机服务也可以显式指定线路（经 SSH 连回自己）。
        s.write("home/ssh.fail", "");
        s.hf(&["open", "sn/web", "--no-browser", "--route", "tailscale"]);
        s.hf(&["open", "sn/box", "--no-browser", "--route", "tailscale"]);
    });
    let forwarded: Vec<&Value> = out.iter().filter(|s| s[0] == "转发").map(|s| &s[2]).collect();
    assert_eq!(forwarded, vec!["echo:hi"; 4]);
}

/// 本机是桌面使用方：转发改用受限专用密钥，按需服务不再经 SSH 启动容器。
#[test]
fn test_desktop_client() {
    let echo = echo_server();
    let ports = explicit_ports(echo.port);
    let extra = "\n[role_params.ctl-linux.desktop-client]\nservices = [\"sn/box\", \"nope/x\"]\n";
    let files = [
        ("config/fleet/fleet.toml", fleet(&ports, "roles = [\"desktop-client\"]\n", extra, "")),
        ("home/.ssh/hf-desktop-client", "k\n".into()),
        ("home/docker.state", "exited\n".into()),
    ];
    let mut s = Session::new(&ports, &files);
    let lp4 = port(&ports, "lp4");
    run_scenario("test_desktop_client", &mut s, |s| {
        s.hf(&["open", "sn/box", "--no-browser"]);
        s.note(json!(["转发", roundtrip(lp4)]));
        s.hf(&["open", "sn/box", "--stop"]);
        wait_closed(lp4);
        s.hf(&["open", "sn/web", "--no-browser", "--route", "tailscale"]);
        s.hf(&["open", "sn/web", "--route", "tailscale", "--stop"]);
        wait_closed(lp4);
        fs::remove_file(s.b.home.join(".ssh/hf-desktop-client")).unwrap();
        s.hf(&["open", "sn/box", "--no-browser"]);
        s.hf(&["open", "sn/box", "--stop"]);
    });
}

fn keygen(path: &Path, comment: &str) -> String {
    let st = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"]).arg(path).status().unwrap();
    assert!(st.success());
    let text = fs::read_to_string(path.with_extension("pub")).unwrap();
    text.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

fn ssh_keygen(args: &[&str], input: &str) -> String {
    let mut c = Command::new("ssh-keygen");
    c.args(args);
    let out = crate::harness::run_command(&mut c, Some(input), Duration::from_secs(30));
    assert_eq!(out.code, 0, "ssh-keygen {args:?}：{}", out.stderr);
    out.stdout
}

/// `SHA256:<指纹>`（不含前缀）。
fn fingerprint(public: &str) -> String {
    let out = ssh_keygen(&["-lf", "-"], &format!("{public}\n"));
    out.split_whitespace().nth(1).unwrap().trim_start_matches("SHA256:").to_string()
}

/// 本机已接收 SSH 授权策略：按策略核对线路、登记会话与进程标识、替换或拒绝策略启用前的旧转发，常驻转发同样登记。
#[test]
fn test_policy() {
    if !have("ssh-keygen") {
        eprintln!("跳过：需要 ssh-keygen");
        return;
    }
    let echo = echo_server();
    let ports = explicit_ports(echo.port);
    // 密钥放在单独的临时目录（沙盒随 Sandbox 删除）。
    let keys = Sandbox::with("", "ctl-linux");
    let keydir = keys.root.join("keys");
    fs::create_dir_all(&keydir).unwrap();
    let signer = keydir.join("signer");
    let signer_pub = keygen(&signer, "herdr-bevy 运维签名");
    let ctl_pub = keygen(&keydir.join("ctl"), "k");
    let host_pub = keygen(&keydir.join("host"), "k");
    let device = |account: &str, roles: &[&str], keys: &[&str]| json!({"kind": "hf", "account": account, "roles": roles, "keys": keys, "host_keys": [host_pub], "network": {}});
    let signed = |ctl_roles: &[&str], isolate: &str| -> String {
        let isolation =
            if isolate.is_empty() { json!({}) } else { json!({isolate: {"level": 3, "reason": "丢失", "had_key": true, "since": 4}}) };
        let data = json!({"schema": 2, "revision": 5, "active": true, "grants": {"controller": ["*"], "desktop-client": ["mobile"]},
            "forwarding": {}, "retired": [], "tunnels": {}, "legacy": [], "isolation": isolation,
            "devices": {"ctl-linux": device("alice", ctl_roles, &[&ctl_pub]), "ssh-node": device("bob", &["workstation"], &[]),
                        "jumpbox": device("carol", &["workstation"], &[])}});
        let sig = ssh_keygen(&["-Y", "sign", "-n", "herdr-fleet-ssh", "-f", signer.to_str().unwrap()], &to_json(&data));
        // 缩进 2、键排序的 JSON，非 ASCII 原样写出。
        let mut buf = vec![];
        let fmt = serde_json::ser::PrettyFormatter::with_indent(b"  ");
        let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
        serde::Serialize::serialize(&sorted(&json!({"policy": data, "signature": sig})), &mut ser).unwrap();
        String::from_utf8(buf).unwrap() + "\n"
    };
    let ctl_fp = fingerprint(&ctl_pub);
    let ident = format!("home/.ssh/hf-keys/{}", ctl_fp.replace('/', "_").replace('+', "-"));
    let files = [
        ("config/ssh-authority.json", to_json(&json!({"key": signer_pub, "minimum": 1}))),
        (ident.as_str(), fs::read_to_string(keydir.join("ctl")).unwrap()),
        ("config/fleet/fleet.toml", fleet(&ports, "roles = [\"controller\"]\n", "", "")),
        ("state/ssh-access.json", signed(&["controller"], "")),
    ];
    let mut s = Session::new(&ports, &files);
    for (name, public) in [("SIGNER", &signer_pub), ("CTL", &ctl_pub), ("HOST", &host_pub)] {
        let fp = fingerprint(public);
        s.replace.push((public.split_whitespace().nth(1).unwrap().to_string(), format!("<{name}_KEY>")));
        s.replace.push((fp.replace('/', "_").replace('+', "-"), format!("<{name}_FP>")));
        s.replace.push((fp, format!("<{name}_FP>")));
    }
    let lp1 = port(&ports, "lp1");
    // 策略启用前的旧转发：hb 按 `ps -o args=` 的最后两段（forward <服务>）与启动时间识别。
    // 这里用 sh 充当，argv[0] 写 python3（当时的命令行就是这样）；
    // 脚本末尾的 `:` 让 dash 不把 sleep exec 掉，进程与命令行在整个过程中不变。
    let legacy: &[&str] = &["python3", "-c", "sleep 60; :", "forward", "ssh-node/web"];
    let plain: &[&str] = &["sleep", "60"];
    run_scenario("test_policy", &mut s, |s| {
        s.hf(&["open", "sn/web", "--no-browser"]);
        s.note(json!(["转发", roundtrip(lp1)]));
        s.hf(&["open", "sn/web", "--no-browser"]); // 复用：节点记录覆盖本次线路
        s.hf(&["open", "sn/web", "--stop"]);
        s.note(json!(["停止后", wait(|| !port_open(lp1), Duration::from_secs(10))]));
        s.hf(&["open", "sn/web", "--no-browser", "--route", "tailscale"]);
        s.hf(&["open", "sn/web", "--route", "tailscale", "--stop"]);
        s.hf(&["open", "sn/web", "--no-browser", "--via", "jb"]);
        s.hf(&["open", "sn/web", "--via", "jb", "--stop"]);
        // 策略启用前的旧转发：命令行与启动时间吻合时替换，否则拒绝。
        for (argv, title) in [(legacy, "吻合"), (plain, "不符")] {
            let pid = spawn_detached(argv);
            s.pids.insert(pid);
            s.write("state/forwards.json", &json!({"ssh-node/web": {"pid": pid, "port": lp1, "started": now()}}).to_string());
            s.hf(&["open", "sn/web", "--no-browser"]);
            s.note(json!(["旧转发", title, wait(|| !alive(pid), Duration::from_secs(3))]));
            s.hf(&["open", "sn/web", "--stop"]);
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        let _ = fs::remove_file(s.b.state.join("forwards.json"));
        // 隔离目标、本机是桌面使用方（只放行已授权服务的直连）。
        s.write("state/ssh-access.json", &signed(&["controller"], "ssh-node"));
        s.hf(&["open", "sn/web", "--no-browser"]);
        s.hf(&["forward", "sn/web"]);
        s.write("config/fleet/fleet.toml", &fleet(&s.ports, "roles = [\"desktop-client\"]\n", "", ""));
        s.write("state/ssh-access.json", &signed(&["desktop-client"], ""));
        s.hf(&["open", "sn/chromium", "--no-browser"]);
        s.hf(&["open", "sn/chromium", "--stop"]);
        s.hf(&["open", "sn/web", "--no-browser"]);
        s.hf(&["open", "sn/chromium", "--no-browser", "--via", "jb"]);
        s.write("state/ssh-access.json", "{\"policy\": {}, \"signature\": \"x\"}");
        s.hf(&["open", "sn/web", "--no-browser"]);
    });
}

// ---- 远程桌面 ----

fn rdp_status(port: u16, fingerprint: &str, user: &str, password: &str) -> String {
    format!(
        "hf-rdp-section user\nOverall:\n\tUnit status: active\nRDP:\n\tStatus: enabled\n\tPort: {port}\n\tTLS fingerprint: {fingerprint}\n\
         \tUsername: {user}\n\tPassword: {password}\nVNC:\n\tPort: 5900\n\
         hf-rdp-section system\nRDP:\n\tPort: 3389\n\tUsername: (hidden)\n\tPassword: (hidden)\n"
    )
}

#[test]
fn test_rdp() {
    if !have("openssl") {
        eprintln!("跳过：需要 openssl 生成自签证书");
        return;
    }
    let certs = Sandbox::with("", "ctl-linux");
    let (cert, key) = (certs.root.join("cert.pem"), certs.root.join("key.pem"));
    let st = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        // 带一个扩展，macOS 的 LibreSSL 才会签出 v3 证书（rustls 不接受 v1）。
        .args(["-days", "2", "-subj", "/CN=hf-rdp-test", "-addext", "subjectAltName=DNS:hf-rdp-test"])
        .output()
        .unwrap();
    assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
    let rdp = rdp_server(&cert, &key);
    let der = {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;
        CertificateDer::from_pem_file(&cert).unwrap()
    };
    let digest: String = Sha256::digest(der.as_ref()).iter().map(|b| format!("{b:02X}")).collect();
    let fp = digest.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
    let ports: Ports =
        vec![("echo", 1), ("rdp", rdp.port), ("lp1", free_port()), ("lp2", free_port()), ("lp3", free_port()), ("lp4", free_port())];
    let rdp_port = rdp.port;
    let files = [
        ("config/fleet/fleet.toml", fleet(&ports, "", "", "unlock = true\n")),
        ("home/remote.out", format!("hb-rdp-display created\n{}", rdp_status(rdp_port, &fp, "rdp-user", " p:w "))),
        // 沙盒里没有可用的钥匙环：secret-tool 查不到也写不进。
        ("bin/secret-tool", "#!/bin/sh\ncat >/dev/null\nexit 1\n".to_string()),
    ];
    let mut s = Session::new(&ports, &files);
    // 宿主没有装 Remmina 的 secret 插件时（例如 CI），停在写钥匙环之前的一步，说明不同；结果同样是没有填入凭据。
    s.replace.push((
        "本机 Remmina 没有 secret 插件（sudo apt install remmina-plugin-secret）".into(),
        "写入钥匙环失败，钥匙环可能未解锁".into(),
    ));
    s.replace.push((fp.clone(), "<FP>".into()));
    s.replace.push((fp.to_lowercase(), "<fp>".into()));
    s.replace.push((digest.clone(), "<FP_HEX>".into()));
    s.replace.push((digest.to_lowercase(), "<fp_hex>".into()));
    run_scenario("test_rdp", &mut s, |s| {
        s.hf(&["open", "sn/share", "--no-browser"]); // 解锁、核对证书、钥匙环写入失败、生成连接文件
        s.hf(&["open", "sn/share"]); // 复用转发并启动 Remmina
        s.write("home/remote.out", &format!("hb-rdp-display reused\n{}", rdp_status(rdp_port, &fp, "(hidden)", " p:w ")));
        s.hf(&["open", "sn/share", "--no-browser", "--route", "tailscale"]); // 稳定端口；没有凭据
        s.hf(&["open", "sn/share", "--route", "tailscale", "--stop"]);
        s.write("home/remote.out", &rdp_status(1, "AA:BB", "rdp-user", " p:w "));
        s.hf(&["open", "sn/share", "--no-browser"]); // 指纹不符
        s.write("home/remote.out", "");
        s.hf(&["open", "sn/share", "--no-browser"]); // 没有证书指纹：不核对
        s.write("home/remote.err", "x\n目标机的远程桌面没有监听端口 3390\n");
        s.write("home/remote.rc", "4");
        s.hf(&["open", "sn/share", "--no-browser"]);
        s.write("home/remote.err", "");
        s.hf(&["open", "sn/share", "--no-browser"]);
        s.write("home/remote.rc", "0");
        s.hf(&["open", "sn/share", "--stop"]);
        s.hf(&["open", "sn/share", "--no-browser", "--via", "nobody"]);
        s.hf(&["open", "sn/share", "--no-browser", "--route", "clash"]);
        s.b.env.insert("HB_NODE".into(), "ssh-node".into()); // 本机的远程桌面
        s.hf(&["open", "sn/share", "--no-browser"]);
    });
    drop(s);
    check_macos_rdp(&ports);
    drop(rdp);
}

/// 目标机只在确认无屏时尝试启动服务。已接屏和未知状态都不触发系统依赖。
#[test]
fn rdp_display_probe() {
    let b = Sandbox::with("", "ctl-linux");
    let cmd = ["internal", "rdp-display", "3390"];
    assert_eq!(b.hf(&["internal", "--has", "rdp-display"]).code, 0);
    assert_eq!(b.hf(&["internal", "rdp-display", "0"]).code, 2);
    b.write("bin/systemd-run", "#!/bin/sh\ntouch \"$HOME/started\"\nexit 1\n");
    b.write("bin/busctl", "#!/bin/sh\nexit 1\n");
    assert_eq!(b.hf(&cmd).stdout.trim(), "unknown");
    b.write("bin/busctl", "#!/bin/sh\necho '{\"data\":[1,[{}],[{}],{}]}'\n");
    let runtime = b.home.to_str().unwrap();
    let env = [("XDG_RUNTIME_DIR", runtime)];
    assert_eq!(b.run(&cmd, None, &env).stdout.trim(), "present");
    b.write("home/hb-rdp-display/ready", "");
    assert_eq!(b.run(&cmd, None, &env).stdout.trim(), "reused");
    b.write("bin/busctl", "#!/bin/sh\necho '{\"data\":[1,[],[],{}]}'\n");
    b.write("bin/gst-inspect-1.0", "#!/bin/sh\nexit 1\n");
    let out = b.hf(&cmd);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("目标机无屏"), "{}", out.stderr);
    assert!(b.read("home/started").is_none());
}

/// 用同一台测试服务器模拟 Mac。假 ssh 的转发只看端口，终点地址从它的日志核对。
fn check_macos_rdp(ports: &Ports) {
    let config = |extra| fleet(ports, "", "", extra)
        .replacen("user = \"bob\"\nplatform = \"linux\"", "user = \"bob\"\nplatform = \"darwin\"", 1);
    let mut s = Session::new(ports, &[
        ("config/fleet/fleet.toml", config("unlock = true\n")),
        ("bin/secret-tool", "#!/bin/sh\ncat >/dev/null\nexit 1\n".to_string()),
    ]);
    let open = ["open", "sn/share", "--no-browser"];
    s.hf(&open);
    assert!(text(&s.steps[0][3]).contains("不支持 unlock"));
    assert!(s.b.read("home/ssh.log").is_none());
    s.write("config/fleet/fleet.toml", &config(""));
    // 失败分支不能创建转发。
    for (output, reason) in [("auth \nlisten 192.168.7.9\n", "无法确认 Remotr"), ("auth disabled\nlisten 127.0.0.1\n", "没有在可用的地址上监听")] {
        s.write("home/remote.out", output);
        s.hf(&open);
        let step = s.steps.last().unwrap();
        assert_ne!(step[1], 0);
        assert!(text(&step[3]).contains(reason), "{step}");
        assert!(step[4].is_null());
    }
    let rdp = port(ports, "rdp");
    // 免费版：终点是 Mac 的局域网地址；换了地址后重建转发。
    for ip in ["192.168.7.9", "192.168.7.10"] {
        s.write("home/remote.out", &format!("auth disabled\nlisten 127.0.0.1\nlisten {ip}\n"));
        s.hf(&open);
        let step = s.steps.last().unwrap();
        assert_eq!(step[1], 0, "{step}");
        assert_eq!(step[4]["ssh-node/share"]["target"], ip, "{step}");
        let log = s.b.read("home/ssh.log").unwrap();
        assert!(log.contains(&format!(":{ip}:{rdp}")) && log.contains("netstat -an -p tcp") && !log.contains("grdctl"), "{log}");
    }
    let pid = s.forwards()["ssh-node/share"].clone();
    s.hf(&open);
    assert_eq!(s.forwards()["ssh-node/share"], pid);
    if cfg!(target_os = "linux") {
        let port = s.port_of("ssh-node/share");
        let path = format!("home/.config/freerdp/server/127.0.0.1.{port}_{port}.pem");
        assert!(s.b.read(&path).unwrap().contains("BEGIN CERTIFICATE"));
    }
    // 开了账号认证：走回环，账号由用户输入。
    s.write("home/remote.out", "auth remotr\nlisten 127.0.0.1\nlisten 192.168.7.10\n");
    s.hf(&open);
    let step = s.steps.last().unwrap();
    assert_eq!(step[1], 0, "{step}");
    assert!(text(&step[2]).contains("为 Remotr 配置的账号和密码"), "{step}");
    assert!(step[4]["ssh-node/share"].get("target").is_none(), "{step}");
    s.hf(&["open", "sn/share", "--stop"]);
    assert_eq!(s.steps.last().unwrap()[1], 0);
}
