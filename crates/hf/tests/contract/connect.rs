//! 约定：ssh 的 ProxyCommand（`hb connect`）连上后限时等对端第一个字节。
//!
//! SSH 服务端连上后会先发版本行。代理或 Clash/Mihomo 的 TUN 会先在本地完成握手、再替我们拨号，目标到不了时
//! 以前要等它自己放弃（可能超过两分钟）。这里在本机回环上起一个 TCP 服务（测试线程里）：
//! - 只接受连接、一个字节也不发：HB_FIRST_BYTE_TIMEOUT 秒后报错，退出码 1；
//! - 先发版本行：照常转发，退出码 0，不受时限影响（转发途中停顿也不算超时）。
//!
//! stdout、stderr 与退出码记在快照 golden/snapshots/connect.json。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::harness::{Sandbox, Snapshots, fixture_dir, run_command};

const BANNER: &str = "SSH-2.0-contract\r\n";

/// 本机回环上的 TCP 服务。silent：接受后不发数据，连接保持到关闭；否则先发版本行，停顿后再发一行，读到 EOF 后关闭。
struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    held: Arc<Mutex<Vec<TcpStream>>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(silent: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Mutex::new(vec![]));
        let (s, h) = (stop.clone(), held.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        if silent {
                            h.lock().unwrap().push(conn);
                        } else {
                            std::thread::spawn(move || talk(conn));
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self { port, stop, held, thread: Some(thread) }
    }
}

fn talk(mut conn: TcpStream) {
    let _ = conn.write_all(BANNER.as_bytes());
    // 停顿超过时限再发：收到第一个字节后不再限时。
    std::thread::sleep(Duration::from_millis(1500));
    let _ = conn.write_all(b"after-pause\n");
    // 读到 EOF 再关闭；对端异常时最多等 30 秒，线程不会一直留着。
    let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buf = [0u8; 65536];
    while matches!(conn.read(&mut buf), Ok(n) if n > 0) {}
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.held.lock().unwrap().clear();
    }
}

/// 并行测试里不会被别的用例用到的主机名（替换夹具里的 vps-a）。
const PROBE: &str = "connect-probe";

/// 在沙盒里运行 `hb connect <PROBE>`（指向本机端口的节点），返回 (退出码, stdout, 归一化的 stderr, 用时)。
fn run(port: u16, timeout: &str) -> (i32, String, String, Duration) {
    let fixture = std::fs::read_to_string(fixture_dir().join("config/fleet/fleet.toml")).unwrap();
    let fleet = fixture.replacen("host = \"198.51.100.7\"\nport = 22", &format!("host = \"127.0.0.1\"\nport = {port}"), 1);
    assert!(fleet.contains(&format!("port = {port}")));
    // 换成只有本测试用的名字：别的测试（例如 route pin）会让 hb 按名字结束全机正在 `hb connect <节点>` 的进程，
    // 并行运行时会误杀这里的连接。
    let fleet = fleet.replace("vps-a", PROBE);
    let b = Sandbox::new();
    std::fs::write(b.config.join("fleet/fleet.toml"), fleet).unwrap();
    let started = Instant::now();
    // 标准输入立即关闭（转发只关闭写方向，不会因此结束），之后只有对端的数据、关闭或时限能让它结束。
    let mut c = b.command(&crate::harness::hf_bin(), &["connect", PROBE], &[("HB_FIRST_BYTE_TIMEOUT", timeout)]);
    let out = run_command(&mut c, Some(""), Duration::from_secs(30));
    let elapsed = started.elapsed();
    let err = b.normalize(&out.stderr).replace(&port.to_string(), "<PORT>");
    (out.code, out.stdout, err, elapsed)
}

#[test]
fn silent_target_times_out() {
    let server = Server::start(true);
    let (code, out, err, elapsed) = run(server.port, "1");
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("hb proxy-connect: 经代理 ，连接 127.0.0.1:<PORT> 后 1 秒内没有收到任何数据"), "{err}");
    assert!(err.contains("SSH 服务端连上后会先发版本行"), "{err}");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    let mut snap = Snapshots::open("connect");
    snap.check("静默目标超时", json!([code, out, err]));
    snap.finish();
}

#[test]
fn banner_is_relayed_without_limit() {
    let server = Server::start(false);
    // 对端发完两行、读到 EOF 后关闭，转发正常结束。
    let (code, out, err, _) = run(server.port, "1");
    assert_eq!((code, out.as_str(), err.as_str()), (0, format!("{BANNER}after-pause\n").as_str(), ""));
}

#[test]
fn invalid_setting_falls_back_to_default() {
    // 无效值按默认 15 秒：对端立即发版本行，正常结束，不会误报超时。
    let server = Server::start(false);
    for value in ["abc", "0", "-1", "inf", "nan"] {
        let (code, _, err, _) = run(server.port, value);
        assert_eq!((code, err.as_str()), (0, ""), "{value}");
    }
}
