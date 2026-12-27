//! 在舰队中的机器上探测与执行安装步骤。
//!
//! 安装 hb、provision、upgrade <机器> 与重装后重新接入见 node_install.rs（节点从发布仓库下载）。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::config;
use crate::role_catalog::py_str;
use crate::{hc, roles, ssh_manage};

/// 非交互环境（hc exec）里 PATH 很短，按常见位置找二进制。
pub const FIND: &str = r#"
hf_find() {
  for p in "$HOME/.local/bin/$1" "$HOME/.cargo/bin/$1" /opt/homebrew/bin/$1 /usr/local/bin/$1 /usr/bin/$1; do
    if [ -x "$p" ]; then echo "$p"; return 0; fi
  done
  command -v "$1" 2>/dev/null
}
hf_ver() { p=$(hf_find "$1") && [ -n "$p" ] && "$p" --version 2>/dev/null | head -1 | tr -d '"\\'; }
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
"#;

/// 设备上的 hb。用在没有 FIND 的脚本里。
pub const CLI: &str = r#""$HOME/.local/bin/hb""#;

const INVENTORY_BODY: &str = r#"
node_name=$(sed -n 's/^name = "\(.*\)"$/\1/p' "$HOME/.config/hb/node.toml" 2>/dev/null)
controller=$(sed -n 's/^controller = \(.*\)$/\1/p' "$HOME/.config/hb/node.toml" 2>/dev/null)
gitv=""; if [ "$(uname -s)" != Darwin ] || xcode-select -p >/dev/null 2>&1; then gitv=$(hf_ver git); fi
printf '{"user":"%s","os":"%s","arch":"%s","home":"%s","herdr":"%s","hc":"%s","hf":"%s","uv":"%s","git":"%s","curl":"%s","node":"%s","controller":"%s"}\n' \
  "$(id -un)" "$(uname -s)" "$(uname -m)" "$HOME" "$(hf_ver herdr)" "$(hf_ver hc)" "$(hf_ver hb)" "$(hf_ver uv)" \
  "$gitv" "$(command -v curl >/dev/null && echo yes)" "$node_name" "$controller"
"#;

/// 先下载到临时文件再执行：`curl | sh </dev/null` 会让 sh 读不到脚本，且管道退出码掩盖下载失败。
pub fn fetch_run(url: &str, env: &str) -> String {
    format!(
        "t=$(mktemp) || exit 1; if ! curl -fLsS \"{url}\" -o \"$t\"; then rm -f \"$t\"; echo \"下载失败：{url}\"; exit 1; fi; \
         {env} sh \"$t\" </dev/null; rc=$?; rm -f \"$t\"; exit $rc"
    )
}

pub struct Inventory {
    pub ok: bool,
    pub error: String,
    pub data: Map<String, Value>,
}

impl Inventory {
    pub fn has(&self, tool: &str) -> bool {
        self.data.get(tool).is_some_and(config::truthy)
    }

    pub fn controller(&self) -> bool {
        self.data.get("controller").and_then(Value::as_str) == Some("true")
    }

    pub fn summary(&self) -> String {
        if !self.ok {
            return format!("不可用：{}", self.error);
        }
        let short = |tool: &str| match self.data.get(tool).filter(|v| config::truthy(v)) {
            Some(v) => py_str(v).split_whitespace().last().unwrap_or("").to_string(),
            None => "—".into(),
        };
        let role = if self.controller() {
            "控制端"
        } else if self.has("hf") && self.data.get("node").is_some_and(config::truthy) {
            "已接入"
        } else {
            "未接入"
        };
        format!("{role}  herdr {}  hc {}  hb {}", short("herdr"), short("hc"), short("hf"))
    }
}

/// 取最后一行。
fn last_line(text: &str) -> &str {
    text.lines().last().unwrap_or("")
}

/// 远程机器每次都重新读取舰队配置（配置有误时每次都会警告）。
fn offline_reason(machine: &str) -> Result<Option<String>, String> {
    if machine.is_empty() {
        return Ok(None);
    }
    Ok(roles::offline_reason(&config::load_fleet()?, machine))
}

/// provision.sh：machine 为空表示本机。返回（退出码，合并输出）。
pub fn sh(machine: &str, script: &str, timeout: u64) -> Result<(i32, String), String> {
    if let Some(why) = offline_reason(machine)? {
        return Ok((255, why));
    }
    let output = if machine.is_empty() {
        match hc::run(&["sh".into(), "-c".into(), script.into()], Duration::from_secs(timeout), None) {
            Some(o) => o,
            None => return Ok((255, "超时".into())),
        }
    } else {
        match roles::hc_exec(machine, script, timeout) {
            Ok(o) => o,
            Err(e) => return Ok((255, e)),
        }
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    Ok((roles::exit_code(&output.status), text.trim().to_string()))
}

/// provision.sh（可带标准输入）：machine 为空表示本机。返回（退出码，合并输出）。
pub fn sh_input(machine: &str, script: &str, input: Option<&str>, timeout: u64) -> Result<(i32, String), String> {
    if let Some(why) = offline_reason(machine)? {
        return Ok((255, why));
    }
    let output = if machine.is_empty() {
        match hc::run(&["sh".into(), "-c".into(), script.into()], Duration::from_secs(timeout), input) {
            Some(o) => o,
            None => return Ok((255, "超时".into())),
        }
    } else {
        match crate::fleet_ops::hc_exec_input(machine, script, timeout, input) {
            Ok(o) => o,
            Err(e) => return Ok((255, e)),
        }
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    Ok((roles::exit_code(&output.status), text.trim().to_string()))
}

pub fn inventory(machine: &str) -> Result<Inventory, String> {
    let (rc, out) = sh(machine, &format!("{FIND}{INVENTORY_BODY}"), 40)?;
    let mut inv = Inventory { ok: false, error: String::new(), data: Map::new() };
    if rc != 0 {
        inv.error = if out.is_empty() { format!("退出码 {rc}") } else { last_line(&out).to_string() };
        return Ok(inv);
    }
    match serde_json::from_str::<Value>(last_line(&out)) {
        Ok(Value::Object(data)) if !out.is_empty() => {
            inv.data = data;
            inv.ok = true;
        }
        _ => inv.error = format!("无法解析：{}", out.chars().take(120).collect::<String>()),
    }
    Ok(inv)
}

/// 本机（''）加上 hc 已知的机器。
pub fn machines() -> Vec<String> {
    let mut out = vec![String::new()];
    if let Ok(items) = ssh_manage::hc_machines() {
        for m in items {
            if m.get("temporary").is_some_and(config::truthy) {
                continue;
            }
            if let Some(name) = m.get("name") {
                out.push(py_str(name));
            }
        }
    }
    out
}

pub fn log(line: &str) {
    println!("{line}");
}

/// 按通用换行（\n、\r\n、\r）切分输出，逐行送出；最后不完整的一行在结束时送出。
fn read_lines(mut reader: impl Read, tx: mpsc::Sender<String>) {
    let mut buf = [0u8; 8192];
    let mut line: Vec<u8> = Vec::new();
    let mut after_cr = false;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if after_cr {
                after_cr = false;
                if b == b'\n' {
                    continue;
                }
            }
            if b == b'\n' || b == b'\r' {
                after_cr = b == b'\r';
                let _ = tx.send(String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned());
            } else {
                line.push(b);
            }
        }
    }
    if !line.is_empty() {
        let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
    }
}

/// 执行命令并逐行回调输出（stderr 合并到 stdout）；每隔 10 秒没有输出时回调一次进度提示。
/// 返回退出码；命令不存在返回 127，超时返回 124（并结束进程）。
pub fn stream(argv: &[String], on_line: &mut dyn FnMut(&str), timeout: u64, input: Option<&str>) -> i32 {
    const HEARTBEAT: u64 = 10;
    let (reader, writer) = match std::io::pipe() {
        Ok(p) => p,
        Err(_) => return 127,
    };
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    match writer.try_clone() {
        Ok(w) => command.stdout(w).stderr(writer),
        Err(_) => return 127,
    };
    let spawned = command.spawn();
    drop(command);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            on_line(&format!("命令不存在：{}", argv[0]));
            return 127;
        }
        Err(_) => return 127,
    };
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let data = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&data);
        });
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || read_lines(reader, tx));
    let start = Instant::now();
    let mut last = start;
    let mut killed = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(line) => {
                last = Instant::now();
                on_line(&line);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if killed {
                    continue;
                }
                let now = Instant::now();
                if now.duration_since(start).as_secs_f64() > timeout as f64 {
                    let _ = child.kill();
                    killed = true;
                    continue;
                }
                if now.duration_since(last).as_secs() >= HEARTBEAT {
                    last = now;
                    on_line(&format!("… 进行中，已用 {} 秒", now.duration_since(start).as_secs()));
                }
            }
        }
    }
    let rc = child.wait().map(|s| roles::exit_code(&s)).unwrap_or(-1);
    if start.elapsed().as_secs_f64() > timeout as f64 && rc != 0 { 124 } else { rc }
}

/// 执行一步并实时输出日志（远程经 hc exec），返回是否成功。
pub fn step(title: &str, machine: &str, script: &str, timeout: u64, input: Option<&str>) -> Result<bool, String> {
    log(&format!("▶ {title}"));
    if let Some(why) = offline_reason(machine)? {
        log(&format!("✘ {title}：{why}"));
        return Ok(false);
    }
    let body = format!("{FIND}{script}");
    let argv: Vec<String> = if machine.is_empty() {
        vec!["sh".into(), "-c".into(), body]
    } else {
        let hc_bin = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
        let mut argv = vec![hc_bin.to_string_lossy().into_owned(), "exec".into(), "--on".into(), machine.into(), "--timeout".into(), timeout.min(600).to_string()];
        if input.is_some() {
            argv.push("-i".into());
        }
        argv.extend(["sh".into(), "-c".into(), body]);
        argv
    };
    let rc = stream(
        &argv,
        &mut |line| {
            if !line.trim().is_empty() {
                log(&format!("  {line}"));
            }
        },
        timeout + 15,
        input,
    );
    let tail = if rc == 0 { String::new() } else { format!("（退出码 {rc}）") };
    log(&format!("{} {title}{tail}", if rc == 0 { "✔" } else { "✘" }));
    Ok(rc == 0)
}

fn found(machine: &str, tool: &str) -> Result<bool, String> {
    Ok(sh(machine, &format!("{FIND}p=$(hf_find {tool}) && [ -n \"$p\" ]"), 30)?.0 == 0)
}

pub fn install_herdr(machine: &str) -> Result<bool, String> {
    let script = format!(
        "if hf_find herdr >/dev/null; then echo \"已安装 $(hf_ver herdr)\"; exit 0; fi; {}",
        fetch_run("https://herdr.dev/install.sh", "")
    );
    let ok = step("安装 Herdr TUI", machine, &script, 600, None)?;
    if ok && !found(machine, "herdr")? {
        log("✘ 安装脚本结束了，但没有找到 herdr");
        return Ok(false);
    }
    Ok(ok)
}
