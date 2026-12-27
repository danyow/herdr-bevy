//! 机器页与机器设置的操作编排，日志逐行交回界面并写入 ops.log。
//!
//! 接入、装 Herdr、tailscale、升级、清理旧工具、提权/取消控制端与重装都由子进程 `hb …`（本程序）执行，
//! 标准输出与标准错误合并后逐行进日志；重装时“输入 yes 确认：”的提示转成看板的指纹确认。
//! 本机的升级与提权/取消（与 `hb fleet upgrade/promote` 不带机器时的含义不同）
//! 经环境变量 `HB_FLEET_LOCAL=1` 让 `hb fleet upgrade/promote/demote` 按本机执行。
//! 维护、跳板策略、开关（改 fleet.toml 并发布）与钉选线路在本进程内完成。

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::app::{self, Stream};
use crate::pyos::py_str;

pub enum Msg {
    Log(String),
    Ask { title: String, steps: Vec<String> },
    Done(bool),
    /// 没有正常结束：说明文字。
    Fail(String),
}

type Answers = Arc<Mutex<Option<Sender<bool>>>>;

pub struct PyRun {
    pub stream: Stream<Msg>,
    answers: Answers,
}

impl PyRun {
    pub fn drain(&self) -> Vec<Msg> {
        self.stream.drain()
    }

    pub fn answerer(&self) -> Answers {
        self.answers.clone()
    }
}

/// 回答 Ask。
pub fn answer_with(answers: &Answers, yes: bool) {
    if let Some(tx) = answers.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.send(yes);
    }
}

fn append_ops_log(line: &str) {
    let path = crate::paths::state_dir().join("ops.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {line}", crate::pyos::strftime_local("%Y-%m-%d %H:%M:%S", crate::pyos::now()));
    }
}

struct Runner<'a> {
    prefix: String,
    tx: &'a Sender<Msg>,
    answers: &'a Receiver<bool>,
}

impl Runner<'_> {
    fn log(&self, line: &str) {
        append_ops_log(&format!("{}{line}", self.prefix));
        let _ = self.tx.send(Msg::Log(line.to_string()));
    }

    /// 运行 `hb <argv>`：输出逐行进日志；给了 title 时把“输入 yes 确认：”的提示转成确认。
    fn hf(&self, argv: &[String], env: &[(&str, &str)], title: &str) -> bool {
        let exe = crate::paths::hf_exe().unwrap_or_else(|_| "hb".into());
        let mut command = Command::new("sh");
        command.arg("-c").arg("exec \"$0\" \"$@\" 2>&1").arg(&exe).args(argv);
        for (k, v) in env {
            command.env(k, v);
        }
        let mut child = match command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
            Ok(c) => c,
            Err(e) => {
                self.log(&format!("✘ 无法启动 {}：{e}", exe.display()));
                return false;
            }
        };
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let prompt = "输入 yes 确认：".as_bytes();
        let (mut buf, mut fps, mut header) = (Vec::<u8>::new(), Vec::<String>::new(), false);
        let mut chunk = [0u8; 4096];
        loop {
            let n = match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&raw[..raw.len() - 1]).into_owned();
                if line.contains("的主机密钥指纹") {
                    header = true;
                } else if header && line.starts_with("  ") {
                    fps.push(line.trim().to_string());
                }
                if !line.trim().is_empty() {
                    self.log(&line);
                }
            }
            if !title.is_empty() && buf.ends_with(prompt) {
                buf.clear();
                let mut steps: Vec<String> = fps.iter().map(|fp| format!("指纹 {fp}")).collect();
                steps.push("请对照服务商控制台，或在 VPS 上执行 ssh-keygen -lf /etc/ssh/ssh_host_*.pub 核对".into());
                steps.push("指纹一致时按 Enter 确认。按 Esc 取消".into());
                let _ = self.tx.send(Msg::Ask { title: title.to_string(), steps });
                let yes = self.answers.recv().unwrap_or(false);
                if !yes {
                    self.log("已取消：指纹未确认");
                }
                if let Some(pipe) = stdin.as_mut() {
                    let _ = pipe.write_all(if yes { b"yes\n" } else { b"no\n" }).and_then(|_| pipe.flush());
                }
            }
        }
        if !String::from_utf8_lossy(&buf).trim().is_empty() {
            self.log(&String::from_utf8_lossy(&buf));
        }
        stdin.take();
        child.wait().is_ok_and(|s| s.success())
    }

    fn publish_notes(&self, message: &str) {
        for note in crate::config_cmd::publish(message) {
            self.log(&format!("  {note}"));
        }
    }

    fn step(&self, op: &Value) -> Result<bool, String> {
        let kind = op.get("kind").and_then(Value::as_str).unwrap_or("");
        let text = |k: &str| op.get(k).filter(|v| !v.is_null()).map(py_str).unwrap_or_default();
        let m = text("machine");
        let with = |base: &[&str], machine: &str| -> Vec<String> {
            let mut argv: Vec<String> = base.iter().map(|s| s.to_string()).collect();
            if !machine.is_empty() {
                argv.push(machine.to_string());
            }
            argv
        };
        let flag = |k: &str| op.get(k).is_some_and(crate::config::truthy);
        Ok(match kind {
            "provision" | "join" => {
                let mut argv = with(&["fleet", "provision"], &m);
                if kind == "provision" {
                    if flag("herdr") {
                        argv.push("--herdr".into());
                    }
                    if flag("promote") {
                        argv.push("--promote".into());
                    }
                }
                self.hf(&argv, &[], "")
            }
            "herdr" => self.hf(&with(&["fleet", "install-herdr"], &m), &[], ""),
            "tailscale" => {
                let mut argv = with(&["tailscale", "up"], &m);
                argv.extend(["--node".to_string(), text("node")]);
                self.hf(&argv, &[], "")
            }
            "upgrade" if !m.is_empty() => self.hf(&with(&["fleet", "upgrade"], &m), &[], ""),
            "upgrade" => self.hf(&with(&["fleet", "upgrade"], ""), &[("HB_FLEET_LOCAL", "1")], ""),
            "promote" | "demote" => self.hf(&with(&["fleet", kind], &m), if m.is_empty() { &[("HB_FLEET_LOCAL", "1")] } else { &[] }, ""),
            // 临时控制端开关：检查与步骤都在 hb role temp 里，看板只负责确认和传参。
            "temp" => {
                let mut argv: Vec<String> = ["role", "temp", if flag("want") { "on" } else { "off" }, &text("node"), "--apply"].map(String::from).to_vec();
                if flag("want") {
                    argv.extend([format!("--reason={}", text("reason")), format!("--until={}", text("until"))]);
                }
                self.hf(&argv, &[], "")
            }
            "maintenance" => {
                let (n, want) = (text("node"), flag("want"));
                crate::config_cmd::set_value(&format!("nodes.{n}.maintenance"), if want { Some("on") } else { None })?;
                self.publish_notes(&format!("{n} {}维护", if want { "进入" } else { "结束" }));
                true
            }
            "reinstall" => {
                let n = text("node");
                self.hf(&["fleet".to_string(), "reinstall".into(), n.clone()], &[], &format!("核对 {n} 的新主机指纹"))
            }
            "route" => {
                let (n, choice) = (text("node"), text("choice"));
                let mut state = crate::routes::State::load();
                state.node(&n)["pinned"] = if choice.is_empty() { Value::Null } else { Value::String(choice.clone()) };
                state.save().map_err(|e| crate::util::os_error(&e, Some(&crate::routes::State::path())))?;
                let count = crate::route_cmd::reconnect_via(&n);
                self.log(&format!("已{}，重连 {count} 条连接", if choice.is_empty() { "恢复自动选择".to_string() } else { format!("钉住 {choice}") }));
                true
            }
            "jump" | "switches" => {
                let target = if kind == "jump" { text("node") } else { text("target") };
                let pairs: Vec<(String, String)> = op
                    .get("changes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        let key = p.get(0).map(py_str).unwrap_or_default();
                        let value = match p.get(1) {
                            Some(Value::Bool(b)) => (if *b { "on" } else { "off" }).to_string(),
                            Some(v) => py_str(v),
                            None => String::new(),
                        };
                        (key, value)
                    })
                    .collect();
                for (key, value) in &pairs {
                    let path = if kind == "jump" { format!("nodes.{target}.jump.{key}") } else { format!("nodes.{target}.{key}") };
                    crate::config_cmd::set_value(&path, Some(value))?;
                }
                let desc: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
                let message = if kind == "jump" { format!("看板：{target} 跳板 {}", desc.join(" ")) } else { format!("看板：{target} {}", desc.join(" ")) };
                self.publish_notes(&message);
                true
            }
            other => return Err(format!("未知操作 {other}")),
        })
    }
}

/// 依次执行 args['ops']；某一步失败即停止。args：{ops, prefix, final}。
pub fn start(args: &Value) -> PyRun {
    let (answer_tx, answer_rx) = channel::<bool>();
    let answers: Answers = Arc::new(Mutex::new(Some(answer_tx)));
    let args = args.clone();
    let stream = app::stream(move |tx| {
        let runner = Runner { prefix: args.get("prefix").map(py_str).unwrap_or_default(), tx: &tx, answers: &answer_rx };
        let mut ok = true;
        for op in args.get("ops").and_then(Value::as_array).into_iter().flatten() {
            ok = match runner.step(op) {
                Ok(v) => v,
                Err(e) => {
                    runner.log(&format!("✘ {e}"));
                    false
                }
            };
            if !ok {
                break;
            }
        }
        if args.get("final").is_some_and(crate::config::truthy) {
            runner.log(if ok { "全部完成，可以关闭" } else { "有步骤失败，已停止（y 复制日志）" });
        }
        let _ = tx.send(Msg::Done(ok));
    });
    PyRun { stream, answers }
}
