//! `hb latency-worker --source <源> [--check]`：远端延迟工作器。读一行请求，逐行输出 ready / result / done / error。

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node};
use crate::routes::{self, Route, State};
use crate::{jumps, paths, pyjson, ssh_diag};

pub const SCHEMA: i64 = 1;
pub const PROTOCOL_VERSION: i64 = 2;
pub const LIGHT_TIMEOUT: f64 = 8.0;
pub const JUMP_TIMEOUT: f64 = 20.0;
pub const MAX_PATHS: usize = 4;
const BANDWIDTH_START: &str = "__hf_latency_bandwidth__";
const BANDWIDTH_DONE: &[u8] = b"__hf_latency_bandwidth_done__";
const EXIT_TOKEN: &str = "__hf_latency_exit__";
const RESERVED_ROUTE_NAMES: [&str; 6] = ["direct", "clash", "tailscale", "system", "auto", "parent"];

pub fn route_word(mode: &str) -> String {
    match mode {
        "direct" => "直连".into(),
        "clash" => "Clash".into(),
        "tailscale" => "TS".into(),
        "system" => "系统".into(),
        other => other.into(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct PathSpec {
    pub source: String,
    pub target: String,
    pub jump: String,
    pub first_hop: String,
    pub second_hop: String,
    pub local_route: String,
    pub available: bool,
    pub reason: String,
}

impl PathSpec {
    pub fn id(&self) -> String {
        let value = [&self.source, &self.target, &self.jump, &self.first_hop, &self.second_hop, &self.local_route].map(|s| s.as_str()).join("|");
        let digest = Sha256::digest(value.as_bytes());
        format!("latency-{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>().chars().take(24).collect::<String>())
    }

    pub fn from_dict(raw: &Value) -> Result<PathSpec, String> {
        let text = |k: &str| match raw.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(v) if config::truthy(v) => v.to_string(),
            _ => String::new(),
        };
        let required = |k: &str| match raw.get(k) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(v) => Ok(v.to_string()),
            None => Err(format!("'{k}'")),
        };
        let path = PathSpec {
            source: required("source")?,
            target: required("target")?,
            jump: text("jump"),
            first_hop: text("first_hop"),
            second_hop: text("second_hop"),
            local_route: text("local_route"),
            available: raw.get("available").is_none_or(config::truthy),
            reason: text("reason"),
        };
        match raw.get("id") {
            None | Some(Value::Null) => {}
            Some(Value::String(id)) if *id == path.id() => {}
            _ => return Err("延迟缓存中的路径标识不稳定".into()),
        }
        Ok(path)
    }
}

#[derive(Default)]
pub struct Measured {
    pub status: String,
    pub cold_start_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub timeout_percent: Option<f64>,
    pub retransmits: Option<i64>,
    pub throughput_kbps: Option<f64>,
    pub error: String,
    pub updated_at: f64,
    pub category: String,
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn num(v: Option<f64>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

fn result_dict(m: &Measured, path: &PathSpec) -> Value {
    json!({
        "path_id": path.id(), "source": path.source, "target": path.target, "status": m.status,
        "cold_start_ms": num(m.cold_start_ms), "p50_ms": num(m.p50_ms), "p95_ms": num(m.p95_ms), "p99_ms": num(m.p99_ms),
        "jitter_ms": num(m.jitter_ms), "timeout_percent": num(m.timeout_percent),
        "retransmits": m.retransmits.map(|r| json!(r)).unwrap_or(Value::Null), "throughput_kbps": num(m.throughput_kbps),
        "error": m.error, "updated_at": m.updated_at, "category": m.category, "detailed": false, "rounds": [],
    })
}

fn percentile(values: &[f64], percent: f64) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if ordered.is_empty() {
        return 0.0;
    }
    let position = (ordered.len() - 1) as f64 * percent.clamp(0.0, 100.0) / 100.0;
    let lower = position as usize;
    let upper = (lower + 1).min(ordered.len() - 1);
    ordered[lower] + (ordered[upper] - ordered[lower]) * (position - lower as f64)
}

fn jitter(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    values.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (values.len() - 1) as f64
}

// ---- 路径解析 ----

pub fn named_routes(fleet: &Fleet, node: &Node) -> Vec<(String, Route)> {
    let endpoint = routes::ssh_endpoint(fleet, node);
    let mut named: Vec<(String, Route)> = Vec::new();
    for route in routes::routes_for(fleet, node) {
        if route.kind != "ssh" || route.host.is_empty() || !route.jump.is_empty() || !route.proxy.is_empty() {
            continue;
        }
        if RESERVED_ROUTE_NAMES.contains(&route.name.as_str()) || named.iter().any(|(n, _)| *n == route.name) {
            continue;
        }
        if endpoint.as_ref().is_some_and(|e| (e.host.as_str(), e.port) == (route.host.as_str(), route.port)) {
            continue;
        }
        named.push((route.name.clone(), route));
    }
    named
}

pub fn merge(mut base: Vec<(String, Route)>, extra: Vec<(String, Route)>) -> Vec<(String, Route)> {
    for (k, v) in extra {
        match base.iter_mut().find(|(n, _)| *n == k) {
            Some(e) => e.1 = v,
            None => base.push((k, v)),
        }
    }
    base
}

fn ssh_common(identity_name: &str, node: &Node, fleet: &Fleet, connect_timeout: f64) -> Result<Vec<String>, String> {
    let identity = paths::home().join(".ssh/hf-latency").join(identity_name);
    if !identity.is_file() {
        return Err(format!("源设备缺少探测私钥 {}", identity.display()));
    }
    let known = routes::write_known_hosts(fleet, None).map_err(|e| crate::util::os_error(&e, None))?;
    let mut argv: Vec<String> = [
        "ssh", "-F", "/dev/null", "-T", "-i", &identity.to_string_lossy(), "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none",
        "-o", "ForwardAgent=no", "-o", "ForwardX11=no", "-o", "ControlPath=none", "-o", "ClearAllForwardings=yes", "-o", "BatchMode=yes",
        "-o", &format!("ConnectTimeout={}", (connect_timeout as i64).max(1)), "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2",
        "-o", "GlobalKnownHostsFile=/dev/null", "-o", &format!("UserKnownHostsFile={}", known.display()), "-o", &format!("HostKeyAlias={}", node.name),
    ]
    .map(str::to_string)
    .to_vec();
    if node.raw.get("host_keys").is_some_and(config::truthy) {
        argv.extend(["-o", "StrictHostKeyChecking=yes", "-o", "UpdateHostKeys=no"].map(str::to_string));
    } else {
        argv.extend(["-o", "StrictHostKeyChecking=accept-new"].map(str::to_string));
    }
    Ok(argv)
}

fn join(argv: &[String]) -> String {
    argv.iter().map(|a| crate::work::shell_quote(a)).collect::<Vec<_>>().join(" ")
}

fn ssh_for_route(fleet: &Fleet, node: &Node, route: &Route, identity: &str, proxy_command: Option<&[String]>, local_forward: &str, connect_timeout: f64) -> Result<Vec<String>, String> {
    if route.host.is_empty() {
        return Err(format!("{} 没有可连接的 SSH 地址", node.display_name()));
    }
    let mut argv = ssh_common(identity, node, fleet, connect_timeout)?;
    argv.splice(1..1, ["-p".to_string(), route.port.to_string()]);
    if let Some(proxy) = proxy_command {
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={}", join(proxy).replace('%', "%%"))]);
    } else if !route.proxy.is_empty() {
        let command = join(&[routes::hf_bin(), "proxy-connect".into(), route.proxy.clone(), "%h".into(), "%p".into()]);
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={command}")]);
    } else if route.kind == "direct" {
        let command = join(&[routes::hf_bin(), "direct-connect".into(), "%h".into(), "%p".into()]);
        argv.extend(["-o".into(), "ProxyUseFdpass=no".into(), "-o".into(), format!("ProxyCommand={command}")]);
    }
    if !local_forward.is_empty() {
        argv.extend(["-W".into(), local_forward.into()]);
    }
    let user = if route.user.is_empty() { &node.user } else { &route.user };
    argv.push(routes::ssh_destination(user, &route.host)?);
    Ok(argv)
}

pub fn path_argv(fleet: &Fleet, path: &PathSpec, policy: Option<&crate::ssh_access::Policy>) -> Result<Vec<String>, String> {
    if !path.available {
        return Err(if path.reason.is_empty() { "路径不可用".into() } else { path.reason.clone() });
    }
    let target = fleet.host_by_name(&path.target).ok_or_else(|| format!("舰队中没有目标设备 {}", path.target))?;
    let state = State::load();
    if path.jump.is_empty() {
        let local = merge(routes::local_ssh_routes(fleet, target, &state), named_routes(fleet, target));
        let route = jumps::get(&local, &path.local_route).ok_or_else(|| format!("源设备无法使用{}", route_word(&path.local_route)))?;
        return ssh_for_route(fleet, target, &route, "target", None, "", LIGHT_TIMEOUT);
    }
    let jump = fleet.host_by_name(&path.jump).ok_or_else(|| format!("舰队中没有跳板 {}", path.jump))?;
    let destination = jumps::get(&jumps::egress_routes(fleet, target, jump), &path.second_hop)
        .ok_or_else(|| format!("{} 不能使用{}出站", jump.display_name(), route_word(&path.second_hop)))?;
    let managed = jump.jump.as_ref().is_some_and(|j| !j.relay_user.is_empty());
    if managed {
        let (_, _, relay) = jumps::resolve(fleet, target, jump, Some(&path.first_hop), Some(&path.second_hop), policy)?;
        if relay.proxy_argv.is_empty() {
            return Err(format!("{} 没有生成受限转发命令", jump.display_name()));
        }
        return ssh_for_route(fleet, target, &destination, "target", Some(&relay.proxy_argv), "", JUMP_TIMEOUT);
    }
    let mut entries: Vec<(String, Route)> = jumps::entry_routes(fleet, jump, policy)?.into_iter().filter(|(n, _)| n != "auto").collect();
    entries = merge(entries, named_routes(fleet, jump));
    let entry = jumps::get(&entries, &path.first_hop).ok_or_else(|| format!("{} 缺少{}入口", jump.display_name(), route_word(&path.first_hop)))?;
    let host = if destination.host.contains(':') && !destination.host.starts_with('[') { format!("[{}]", destination.host) } else { destination.host.clone() };
    let relay = ssh_for_route(fleet, jump, &entry, "jump", None, &format!("{host}:{}", destination.port), JUMP_TIMEOUT)?;
    ssh_for_route(fleet, target, &destination, "target", Some(&relay), "", JUMP_TIMEOUT)
}

// ---- 测量 ----

enum Failure {
    Timeout,
    Eof,
    Os(String),
}

struct Session {
    child: Child,
    buffer: Vec<u8>,
}

impl Session {
    fn fill(&mut self, deadline: Instant) -> Result<(), Failure> {
        let stdout = self.child.stdout.as_mut().unwrap();
        let fd = stdout.as_raw_fd();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Failure::Timeout);
            }
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let ms = remaining.as_millis().min(100) as i32;
            let n = unsafe { libc::poll(&mut pfd, 1, ms.max(1)) };
            if n > 0 {
                let mut chunk = vec![0u8; 65536];
                let got = stdout.read(&mut chunk).map_err(|e| Failure::Os(crate::util::os_error(&e, None)))?;
                if got == 0 {
                    return Err(Failure::Eof);
                }
                self.buffer.extend_from_slice(&chunk[..got]);
                return Ok(());
            }
        }
    }

    fn read_line(&mut self, deadline: Instant, expected: &[u8]) -> Result<(), Failure> {
        loop {
            while let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=pos).collect();
                line.pop();
                if line.ends_with(b"\r") {
                    line.pop();
                }
                if expected.is_empty() || line == expected {
                    return Ok(());
                }
            }
            self.fill(deadline)?;
        }
    }

    fn exchange(&mut self, token: &str, timeout: f64) -> Result<f64, Failure> {
        let started = Instant::now();
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{token}\n").as_bytes()).and_then(|_| stdin.flush()).map_err(|e| Failure::Os(crate::util::os_error(&e, None)))?;
        self.read_line(started + Duration::from_secs_f64(timeout), token.as_bytes())?;
        Ok(started.elapsed().as_secs_f64() * 1000.0)
    }

    fn terminate(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = self.child.id() as i32;
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn stderr(&mut self) -> String {
        let mut out = vec![0u8; 8192];
        let Some(err) = self.child.stderr.as_mut() else { return String::new() };
        let mut pfd = libc::pollfd { fd: err.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let mut total = 0;
        while total < out.len() && unsafe { libc::poll(&mut pfd, 1, 200) } > 0 {
            match err.read(&mut out[total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
        String::from_utf8_lossy(&out[..total]).into_owned()
    }
}

fn token_hex() -> String {
    let mut bytes = [0u8; 8];
    crate::util::fill_random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn retransmits(root: u32) -> Option<i64> {
    let ss = crate::hc::which("ss")?;
    let mut pids = vec![root];
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) else { continue };
        for child in text.split_whitespace().filter_map(|c| c.parse::<u32>().ok()) {
            if !pids.contains(&child) {
                pids.push(child);
                pending.push(child);
            }
        }
    }
    let out = Command::new(ss).arg("-tinp").stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut matched_socket, mut matched_any, mut total) = (false, false, 0i64);
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            matched_socket = pids.iter().any(|p| line.contains(&format!("pid={p},")) || line.contains(&format!("pid={p})")));
            matched_any |= matched_socket;
        }
        if !matched_socket || !line.contains("retrans:") {
            continue;
        }
        let value = line.split("retrans:").nth(1).and_then(|v| v.split_whitespace().next()).unwrap_or("").trim_end_matches(',');
        if let Some(n) = value.split('/').nth(1).and_then(|n| n.parse::<i64>().ok()) {
            total += n;
        }
    }
    matched_any.then_some(total)
}

pub fn measure(argv: &[String], detailed: bool, cold_timeout: f64) -> Measured {
    let spawned = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C")
        .process_group(0)
        .spawn();
    let mut session = match spawned {
        Ok(child) => Session { child, buffer: Vec::new() },
        Err(e) => {
            let d = ssh_diag::summarize("", false, Some(cold_timeout), "", &crate::util::os_error(&e, None));
            return Measured { status: if d.category == "unauthorized" { "unauthorized" } else { "failed" }.into(), error: d.reason, category: d.category, updated_at: now(), ..Default::default() };
        }
    };
    let result = (|| -> Result<Measured, Failure> {
        let cold = session.exchange(&format!("hf-latency-cold-{}", token_hex()), cold_timeout)?;
        if !detailed {
            return Ok(Measured { status: "normal".into(), cold_start_ms: Some(cold), updated_at: now(), ..Default::default() });
        }
        for i in 0..2 {
            session.exchange(&format!("hf-latency-warm-{i}"), 2.5)?;
        }
        let (mut samples, mut attempted, mut timeouts) = (Vec::new(), 0, 0);
        for i in 0..12 {
            std::thread::sleep(Duration::from_millis(50));
            attempted += 1;
            match session.exchange(&format!("hf-latency-sample-{i}"), 2.5) {
                Ok(ms) => samples.push(ms),
                Err(Failure::Timeout) => {
                    timeouts += 1;
                    if timeouts >= 3 {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let mut errors: Vec<String> = Vec::new();
        let (mut throughput, mut retrans) = (None, None);
        let band = (|| -> Result<f64, Failure> {
            let started = Instant::now();
            let stdin = session.child.stdin.as_mut().unwrap();
            stdin.write_all(format!("{BANDWIDTH_START}\n").as_bytes()).and_then(|_| stdin.flush()).map_err(|e| Failure::Os(crate::util::os_error(&e, None)))?;
            let deadline = started + Duration::from_secs(30);
            loop {
                if let Some(marker) = session.buffer.windows(BANDWIDTH_DONE.len()).position(|w| w == BANDWIDTH_DONE) {
                    let mut payload = session.buffer[..marker].to_vec();
                    while payload.last().is_some_and(|b| *b == b'\r' || *b == b'\n') {
                        payload.pop();
                    }
                    session.buffer.drain(..marker + BANDWIDTH_DONE.len());
                    let elapsed = started.elapsed().as_secs_f64().max(0.001);
                    return Ok(payload.len() as f64 / elapsed / 1024.0);
                }
                session.fill(deadline)?;
            }
        })();
        match band {
            Ok(kbps) => {
                throughput = Some(kbps);
                retrans = retransmits(session.child.id());
            }
            Err(Failure::Timeout) => errors.push("下行吞吐测量失败：".into()),
            Err(Failure::Eof) => errors.push("下行吞吐测量失败：".into()),
            Err(Failure::Os(e)) => errors.push(format!("下行吞吐测量失败：{e}")),
        }
        if samples.is_empty() && errors.is_empty() {
            errors.push("交互样本全部超时".into());
        }
        let have = !samples.is_empty();
        Ok(Measured {
            status: if !errors.is_empty() || !have { "partial" } else { "normal" }.into(),
            cold_start_ms: Some(cold),
            p50_ms: have.then(|| percentile(&samples, 50.0)),
            p95_ms: have.then(|| percentile(&samples, 95.0)),
            p99_ms: have.then(|| percentile(&samples, 99.0)),
            jitter_ms: have.then(|| jitter(&samples)),
            timeout_percent: (attempted > 0).then(|| timeouts as f64 / attempted as f64 * 100.0),
            retransmits: retrans,
            throughput_kbps: throughput,
            error: errors.join("；"),
            updated_at: now(),
            category: String::new(),
        })
    })();
    let outcome = match result {
        Ok(m) => m,
        Err(failure) => {
            session.terminate();
            let stderr = session.stderr();
            let (timed_out, fallback) = match &failure {
                Failure::Timeout => (true, String::new()),
                Failure::Eof => (false, String::new()),
                Failure::Os(e) => (false, e.clone()),
            };
            let d = ssh_diag::summarize(&stderr, timed_out, Some(cold_timeout), "", &fallback);
            let low = d.reason.to_lowercase();
            let unauthorized = d.category == "unauthorized"
                || ["permission denied", "publickey", "缺少探测私钥", "授权行数", "authorized_keys"].iter().any(|m| low.contains(m));
            Measured { status: if unauthorized { "unauthorized" } else { "failed" }.into(), error: d.reason, category: d.category, updated_at: now(), ..Default::default() }
        }
    };
    let running = matches!(session.child.try_wait(), Ok(None));
    if let Some(stdin) = session.child.stdin.as_mut().filter(|_| running) {
        let _ = stdin.write_all(format!("{EXIT_TOKEN}\n").as_bytes()).and_then(|_| stdin.flush());
    }
    session.terminate();
    outcome
}

fn emit(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", pyjson::dumps(value));
    let _ = out.flush();
}

fn run(source: &str) -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| crate::util::os_error(&e, None))?;
    let request: Value = serde_json::from_str(&line).map_err(|e| pyjson::loads_error(&line, &e))?;
    if request.get("schema").and_then(Value::as_i64) != Some(SCHEMA) || request.get("protocol").and_then(Value::as_i64) != Some(PROTOCOL_VERSION) {
        return Err("延迟工作器协议版本不匹配".into());
    }
    let raw: Map<String, Value> = request.get("fleet").and_then(Value::as_object).cloned().unwrap_or_default();
    let fleet = config::parse_fleet(raw, false)?;
    let mut paths = Vec::new();
    for row in request.get("paths").and_then(Value::as_array).into_iter().flatten() {
        paths.push(PathSpec::from_dict(row)?);
    }
    if paths.iter().any(|p| p.source != source) {
        return Err("工作器收到的路径来源与启动身份不符".into());
    }
    let detailed = request.get("detailed").is_some_and(config::truthy);
    emit(&json!({"type": "ready", "schema": SCHEMA, "protocol": PROTOCOL_VERSION, "source": source}));
    let policy = crate::ssh_access::runtime().ok().flatten();
    let items: Vec<PathSpec> = paths.into_iter().filter(|p| p.available).collect();
    let (tx, rx) = mpsc::channel::<Value>();
    let queue = std::sync::Arc::new(std::sync::Mutex::new(items.into_iter()));
    let fleet = std::sync::Arc::new(fleet);
    let policy = std::sync::Arc::new(policy);
    let workers = MAX_PATHS.min(1.max(queue.lock().unwrap().len()));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let (queue, tx, fleet, policy) = (queue.clone(), tx.clone(), fleet.clone(), policy.clone());
        handles.push(std::thread::spawn(move || {
            loop {
                let Some(path) = queue.lock().unwrap().next() else { return };
                let measured = match path_argv(&fleet, &path, policy.as_ref().as_ref()) {
                    Ok(argv) => measure(&argv, detailed, if path.jump.is_empty() { LIGHT_TIMEOUT } else { JUMP_TIMEOUT }),
                    Err(e) => {
                        let d = ssh_diag::summarize("", false, None, "", &e);
                        Measured { status: "failed".into(), error: d.reason, category: d.category, updated_at: now(), ..Default::default() }
                    }
                };
                let mut dict = result_dict(&measured, &path);
                dict["detailed"] = json!(false);
                let _ = tx.send(json!({"type": "result", "result": dict}));
            }
        }));
    }
    drop(tx);
    for message in rx {
        emit(&message);
    }
    for h in handles {
        let _ = h.join();
    }
    emit(&json!({"type": "done", "source": source}));
    Ok(())
}

pub fn main(args: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb latency-worker",
        description: "",
        args: vec![Arg::option(&["--source"], "source", "").required(), Arg::flag(&["--check"], "check", "")],
    };
    let matches = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    if matches.flag("check") {
        println!("{}", pyjson::dumps(&json!({"schema": SCHEMA, "protocol": PROTOCOL_VERSION})));
        return 0;
    }
    let source = matches.value("source").unwrap_or("").to_string();
    match run(&source) {
        Ok(()) => 0,
        Err(e) => {
            emit(&json!({"type": "error", "source": source, "error": e}));
            1
        }
    }
}
