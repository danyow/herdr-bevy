//! 约定：线路探测与测速（hb route probe、session-route --probe、latency containers --probe）与延迟探测的准备与撤销
//! （hb latency prepare/revoke、scan --prepare）。
//!
//! 测试线程里起几个本地 TCP 服务固定探测结果：
//! - 假 sshd：发 SSH 横幅，收到客户端标识后回一段数据，收满大包后关闭连接；
//! - 非 SSH 服务：发 HTTP 状态行；
//! - 关闭的端口：连接被拒绝。
//!
//! 假 ssh 是 bash 脚本：带 `-W` 时用 bash 的 /dev/tcp 把标准输入输出接到本地端口（经跳板探测）；
//! 否则记下参数，目标端口是关闭的端口或目标名含 down 时报连接被拒绝，其余在本机用 sh 执行测速脚本（回显与下行数据）。
//! 测速的毫秒、秒和吞吐数值随运行变化，比较前抹成 N；并行测速的 ssh 调用记录排序后比较；本次分配的端口号换成占位符。
//!
//! 延迟探测的准备：假 ssh（POSIX sh）把目标地址的主机名当设备名，off 拒绝连接，其余在 remote/<设备> 作为家目录执行命令行，
//! 远端设备的 hb 是被测程序本身。比较输出（并发设备的进度按行排序）、沙盒文件、远端调用与提交记录。
//!
//! 期望值在 golden/snapshots/probes.json 与 probes_prepare.json，用例在 cases/probes.json。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, hf_bin};

// ---- 假服务 ----

/// 本地 TCP 服务：每个连接一个线程，离开作用域时停止接受连接。
struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(handler: fn(TcpStream)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                        std::thread::spawn(move || handler(conn));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return,
                }
            }
        });
        Self { port, stop, thread: Some(thread) }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 假 sshd：发横幅，读到客户端标识后回一段数据，收满 1800 字节或连接关闭后断开。
fn ssh_handler(mut sock: TcpStream) {
    if sock.write_all(b"SSH-2.0-OpenSSH_fake\r\n").is_err() {
        return;
    }
    let mut data = vec![];
    let mut buf = [0u8; 4096];
    while !data.contains(&b'\n') {
        match sock.read(&mut buf[..256]) {
            Ok(0) | Err(_) => return,
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
    if sock.write_all(b"\x00\x00\x00\x0ckexinit-fake").is_err() {
        return;
    }
    let mut rest = data.len() - data.iter().position(|b| *b == b'\n').unwrap() - 1;
    while rest < 1800 {
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => rest += n,
        }
    }
}

fn http_handler(mut sock: TcpStream) {
    let _ = sock.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n");
}

// ---- 假 ssh ----

/// 线路探测与测速用的假 ssh（bash：经跳板时要用 /dev/tcp 接到本地端口）。
const FAKE_SSH: &str = r#"#!/bin/bash
# 带 -W：把标准输入输出接到本地端口（经跳板探测）。
prev=
for a in "$@"; do
  if [ "$prev" = -W ]; then
    echo "$*" >> "$HOME/ssh-jump"
    port=${a##*:}
    if ! { exec 3<>"/dev/tcp/127.0.0.1/$port"; } 2>/dev/null; then
      echo "channel 0: open failed: connect failed: Connection refused" >&2
      exit 255
    fi
    # 没有作业控制时后台命令的标准输入默认是 /dev/null，要显式接上。
    cat <&0 >&3 &
    exec cat <&3
  fi
  prev=$a
done
script=${!#}
dest=${@: -2:1}
head=("${@:1:$#-1}")
envs=$(env | LC_ALL=C grep '^HB_CONNECT_' | LC_ALL=C sort | tr '\n' ' ')
printf '%s%s\n' "$envs" "${head[*]}" >> "$HOME/ssh-calls"
case "$dest" in
  *hang*) echo 'debug1: Connecting' >&2; exec sleep 60 ;;
esac
down=
for a in "$@"; do
  [ -n "$FAKE_CLOSED" ] && [ "$a" = "$FAKE_CLOSED" ] && down=1
done
for a in "${head[@]}"; do
  case "$a" in *down*) down=1 ;; esac
done
case "$HB_CONNECT_VIA" in *down*) down=1 ;; esac
if [ -n "$down" ]; then
  echo "ssh: connect to host $dest port 22: Connection refused" >&2
  exit 255
fi
case "$dest" in
  *deny*) echo 'Permission denied (publickey).' >&2; exit 255 ;;
esac
exec /bin/sh -c "$script"
"#;

/// 延迟探测准备用的假 ssh（POSIX sh）：目标地址的主机名即设备名；off 拒绝连接，其余在 remote/<设备> 作为家目录执行命令行，
/// 记下设备、命令行与标准输入（latency-auth apply 的请求，去掉首尾空白）。
const PREP_SSH: &str = r#"#!/bin/sh
eval "line=\${$#}"
eval "dest=\${$(($# - 1))}"
host=${dest##*@}
if [ -t 0 ]; then data=; else data=$(cat; printf x); data=${data%x}; fi
stripped=$(printf '%s' "$data" | awk 'BEGIN { RS = "\001" } { s = s $0 } END { sub(/^[ \t\r\n\v\f]+/, "", s); sub(/[ \t\r\n\v\f]+$/, "", s); printf "%s", s }')
# 先写成单独的文件再整块追加：bash 3.2 的 printf 会把长内容分几次写，并行时互相穿插。
printf '%s %s <<%s\n' "$host" "$line" "$stripped" > "$HOME/.ssh-call.$$"
cat "$HOME/.ssh-call.$$" >> "$HOME/ssh-calls"
rm -f "$HOME/.ssh-call.$$"
if [ "$host" = off ]; then
  echo "ssh: connect to host $host port 22: Connection refused" >&2
  exit 255
fi
home="$FAKE_ROOT/remote/$host"
mkdir -p "$home"
printf '%s' "$data" | env -i HOME="$home" PATH="$PATH" LANG=C.UTF-8 LC_ALL=C.UTF-8 TZ=UTC HB_NODE="$host" sh -c "$line"
"#;

// ---- 归一化 ----

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// 测得的毫秒、秒与吞吐抹成 N；P50/95/99 的前两个数一并抹掉。
/// 原正则 `\d+(?:\.\d+)?(?:ms|s|KB/s|MB/s)(?![A-Za-z])` 带向前否定断言，这里逐个匹配并检查后一个字符。
fn timing_neutral(text: &str) -> String {
    static UNITS: OnceLock<Regex> = OnceLock::new();
    static CHAIN: OnceLock<Regex> = OnceLock::new();
    let units = re(&UNITS, r"\d+(?:\.\d+)?(?:ms|s|KB/s|MB/s)");
    let mut out = String::new();
    let mut last = 0;
    let mut pos = 0;
    while let Some(m) = units.find_at(text, pos) {
        let next = text[m.end()..].chars().next();
        if next.is_some_and(|c| c.is_ascii_alphabetic()) {
            pos = m.start() + text[m.start()..].chars().next().unwrap().len_utf8();
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push('N');
        last = m.end();
        pos = m.end();
    }
    out.push_str(&text[last..]);
    re(&CHAIN, r"(?:\d+/)+N").replace_all(&out, "N").into_owned()
}

/// 原正则 `(?<![\w.])-?\d+\.\d+(?:e[+-]?\d+)?` 带向后否定断言：改为连同前一个字符一起匹配、原样保留前一个字符。
fn floats_neutral(text: &str) -> String {
    static FLOATS: OnceLock<Regex> = OnceLock::new();
    re(&FLOATS, r"(^|[^\w.])-?\d+\.\d+(?:e[+-]?\d+)?").replace_all(text, "${1}N").into_owned()
}

/// 状态文件按原文比较，测得的毫秒与时间戳抹成 N。
fn state_file(path: &Path) -> Value {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = floats_neutral(&String::from_utf8_lossy(&bytes));
            json!(re(&TIMES, r#""(checked|updated_at)": \d+"#).replace_all(&text, "\"$1\": N"))
        }
        Err(_) => Value::Null,
    }
}

fn sorted_lines(b: &Sandbox, path: &Path) -> Vec<String> {
    let mut lines: Vec<String> = match std::fs::read(path) {
        Ok(bytes) => b.normalize(&String::from_utf8_lossy(&bytes)).lines().map(str::to_string).collect(),
        Err(_) => vec![],
    };
    lines.sort();
    lines
}

/// 本次分配的端口号换成占位符（快照与端口无关）；配置摘要随舰队配置里的端口号变化，一并抹掉。
fn unport(v: &mut Value, ports: &[(u16, &str)]) {
    static DIGEST: OnceLock<Regex> = OnceLock::new();
    match v {
        Value::String(s) => {
            for (port, name) in ports {
                *s = Regex::new(&format!(r"\b{port}\b")).unwrap().replace_all(s, *name).into_owned();
            }
            *s = re(&DIGEST, r#"("config_digest\\?": ?\\?")[0-9a-f]{64}"#).replace_all(s, "${1}<DIGEST>").into_owned();
        }
        Value::Array(a) => a.iter_mut().for_each(|x| unport(x, ports)),
        Value::Object(m) => m.values_mut().for_each(|x| unport(x, ports)),
        _ => {}
    }
}

fn cases() -> Value {
    let path = crate::harness::data_dir().join("cases/probes.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

// ---- 线路探测与测速 ----

fn probe_run(b: &Sandbox, argv: &[String], env: &[(String, String)]) -> Value {
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = b.run_bin(&hf_bin(), &args, None, &env, Duration::from_secs(180));
    let mut logs = serde_json::Map::new();
    for name in ["ssh-calls", "ssh-jump"] {
        logs.insert(name.into(), json!(sorted_lines(b, &b.home.join(name))));
    }
    let mut states = serde_json::Map::new();
    for name in ["routes.json", "latency-containers.json"] {
        states.insert(name.into(), state_file(&b.state.join(name)));
    }
    let mut stdout = timing_neutral(&b.normalize(&out.stdout));
    if stdout.starts_with('[') {
        stdout = floats_neutral(&stdout);
    }
    json!([out.code, stdout, argparse_neutral(&timing_neutral(&b.normalize(&out.stderr))), logs, states])
}

#[test]
fn probes() {
    let data = cases();
    let ssh = Server::start(ssh_handler);
    let http = Server::start(http_handler);
    let closed = crate::harness::closed_port();
    let fleet = data["fleet"]
        .as_str()
        .unwrap()
        .replace("{ok}", &ssh.port.to_string())
        .replace("{http}", &http.port.to_string())
        .replace("{closed}", &closed.to_string());
    let ports = [(ssh.port, "<SSH_PORT>"), (http.port, "<HTTP_PORT>"), (closed, "<CLOSED_PORT>")];
    let mut snap = Snapshots::open("probes");
    for group in ["cases", "mount_cases"] {
        for case in data[group].as_array().unwrap() {
            let b = Sandbox::new();
            let files = case["files"].as_object().unwrap();
            let extra = files
                .get("+fleet")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace("{closed}", &closed.to_string())
                .replace("{http}", &http.port.to_string());
            let mut prepared: BTreeMap<String, String> = BTreeMap::new();
            prepared.insert("config/fleet/fleet.toml".into(), fleet.clone() + &extra);
            prepared.insert("bin/ssh".into(), FAKE_SSH.into());
            prepared.insert("bin/hb".into(), "#!/bin/sh\nexit 1\n".into());
            for (rel, content) in files.iter().filter(|(k, _)| *k != "+fleet") {
                prepared.insert(rel.clone(), content.as_str().unwrap().into());
            }
            for (rel, content) in &prepared {
                b.write(rel, &content.replace("{root}", &b.root_str()));
            }
            let mut env = vec![("FAKE_CLOSED".to_string(), closed.to_string())];
            env.extend(case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())));
            let mut record = probe_run(&b, &strs(&case["argv"]), &env);
            unport(&mut record, &ports);
            // 调用记录按行排序：端口号换成占位符后重新排序，次序才与本次分配的端口无关。
            for log in record[3].as_object_mut().unwrap().values_mut() {
                log.as_array_mut().unwrap().sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
            snap.check(case["title"].as_str().unwrap(), record);
        }
    }
    snap.finish();
}

// ---- 延迟探测的准备与撤销 ----

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn git(dir: &Path, args: &[&str], env: &[(String, String)]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).envs(env.iter().map(|(k, v)| (k, v))).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 并发设备的进度按完成先后输出：JSON 里的 lines 与文字输出都按行排序后比较。
fn sorted_output(text: &str) -> Value {
    let stripped = text.trim();
    if stripped.starts_with('{') {
        let Ok(mut data) = serde_json::from_str::<Value>(stripped) else { return json!(text) };
        if let Some(lines) = data.get_mut("lines").and_then(Value::as_array_mut) {
            lines.sort_by(|a, b| match (a.as_str(), b.as_str()) {
                (Some(x), Some(y)) => x.cmp(y),
                _ => a.to_string().cmp(&b.to_string()),
            });
        }
        return data;
    }
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort();
    json!(lines)
}

fn prep_run(b: &Sandbox, argv: &[String], env: &[(String, String)]) -> Value {
    static TIMES: OnceLock<Regex> = OnceLock::new();
    static WHEEL: OnceLock<Regex> = OnceLock::new();
    static SOURCE: OnceLock<Regex> = OnceLock::new();
    static EXC: OnceLock<Regex> = OnceLock::new();
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = b.run_bin(&hf_bin(), &args, None, &env_ref, Duration::from_secs(300));
    let times = re(&TIMES, r#""(queued_at|updated_at|at)": [0-9.e+]+"#);
    let mut paths = vec![];
    walk(&b.root, &mut paths);
    let mut files: Vec<(String, String)> = paths
        .into_iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            if rel.starts_with("bin/") || rel.starts_with("config/fleet/.git/") || rel == "state/forward.jsonl" || rel == "home/ssh-calls" {
                return None;
            }
            let text = b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
            Some((rel, times.replace_all(&text, "\"$1\": T").into_owned()))
        })
        .collect();
    files.sort();
    let log = git(&b.config.join("fleet"), &["log", "--format=%H %s|%an|%ae"], &[]);
    // 临时目录名随机。
    let wheel = re(&WHEEL, r"hf-wheel-[a-z0-9_]+");
    let source = re(&SOURCE, r"(hf-wheel-X |打包 hb（)[^）\s]+");
    // 转述远端错误时，“错误类型: 说明” 与 “hb: 说明” 两种写法统一成后者。
    let exc = re(&EXC, r"：[A-Z][A-Za-z]*Error: ");
    let clean = |text: &str| {
        let text = source.replace_all(&wheel.replace_all(&b.normalize(text), "hf-wheel-X"), "${1}<SRC>").into_owned();
        exc.replace_all(&text, "：hb: ").into_owned()
    };
    json!([
        out.code,
        sorted_output(&clean(&out.stdout)),
        argparse_neutral(&clean(&out.stderr)),
        files.into_iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        sorted_lines(b, &b.home.join("ssh-calls")),
        log
    ])
}

#[test]
fn probes_prepare() {
    let data = cases();
    let genv: Vec<(String, String)> =
        data["git_env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
    let mut snap = Snapshots::open("probes_prepare");
    for case in data["prep_cases"].as_array().unwrap() {
        let b = Sandbox::new();
        let mut prepared: BTreeMap<String, String> = BTreeMap::new();
        prepared.insert("config/fleet/fleet.toml".into(), data["prep_fleet"].as_str().unwrap().into());
        prepared.insert("bin/ssh".into(), PREP_SSH.into());
        // 远端设备的 hb 用被测程序本身。
        for (rel, content) in data["remote_files"].as_object().unwrap() {
            prepared.insert(rel.clone(), content.as_str().unwrap().replace("{hf}", &hf_bin()));
        }
        for (rel, content) in case["files"].as_object().unwrap() {
            prepared.insert(rel.clone(), content.as_str().unwrap().into());
        }
        for (rel, content) in &prepared {
            let p = b.write(rel, content);
            if rel.contains("/.local/bin/") {
                crate::harness::set_mode(&p, 0o755);
            }
        }
        if case["repo"].as_bool().unwrap() {
            let dir = b.config.join("fleet");
            for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "init"]] {
                let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@x"];
                full.extend_from_slice(args);
                let out = Command::new("git").arg("-C").arg(&dir).args(&full).envs(genv.iter().map(|(k, v)| (k, v))).output().unwrap();
                assert!(out.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        let mut env = genv.clone();
        env.push(("FAKE_ROOT".into(), b.root_str()));
        let mut record = prep_run(&b, &strs(&case["argv"]), &env);
        if !case["calls"].as_bool().unwrap() {
            record.as_array_mut().unwrap().remove(4);
        }
        snap.check(case["title"].as_str().unwrap(), record);
    }
    snap.finish();
}
