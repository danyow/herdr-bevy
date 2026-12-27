//! 扩展页签的核心一侧：每个扩展一个常驻进程，经控制通道交接终端。
//!
//! 交接过程在 `hf_tui::app::Host`；这里负责启动、问答、退出判断和错误页。扩展程序的约定见 docs/extensions.md。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hf_ext_sdk::{exec, vars};
use hf_tui::control::{self, Channel, Got, Leave, ToCore, ToExt, code};
use hf_tui::tabs::Insert;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::Value;

use super::app::{Act, Cx, Foreign, Layer, Level, Page, Returned};
use super::{tabs, ui};
use crate::ext::Set;
use crate::{config, util};

/// 扩展页签的组件名前缀，后面是扩展名。
const PANE: &str = "ext:";
/// 看板退出时等扩展自己结束的时间。
const QUIT_WAIT: Duration = Duration::from_secs(1);
const TAIL: usize = 8192;

thread_local! {
    /// 各扩展最近一次的错误，由 `Hub` 写入、`ExtPage` 显示；两者都在界面线程。
    static ERRORS: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
}

fn set_error(ext: &str, text: Option<String>) {
    ERRORS.with_borrow_mut(|all| match text {
        Some(t) => {
            all.insert(ext.into(), t);
        }
        None => {
            all.remove(ext);
        }
    });
}

/// 把扩展的页签合并进页签表；没有扩展页签时什么也不做。返回是否有扩展页签。
pub fn install() -> bool {
    let exts = config::quietly(|| Set::load().map(|s| s.all().0)).unwrap_or_default();
    let all: Vec<Insert> = exts
        .iter()
        .flat_map(|e| e.manifest.tabs.iter().map(move |t| (e.name(), t)))
        .map(|(ext, t)| Insert {
            key: t.key.clone(),
            label: t.label.clone(),
            pane: format!("{PANE}{ext}"),
            mode: t.key.clone(),
            group: t.group.clone(),
            group_label: t.group_label.clone(),
            after: t.after.clone(),
            aliases: t.aliases.clone(),
            keys: t.keys.clone(),
        })
        .collect();
    // 两个扩展用同一个 key 时都不生效，hb doctor 会说明。
    let unique: Vec<Insert> = all.iter().filter(|t| all.iter().filter(|o| o.key == t.key).count() == 1).cloned().collect();
    super::help::extend(&unique, exts.iter().flat_map(|e| e.manifest.board_help.clone()).collect());
    if unique.is_empty() {
        return false;
    }
    tabs::install(tabs::BUILTIN.merge(&unique));
    true
}

pub fn is_ext(pane: &str) -> bool {
    pane.starts_with(PANE)
}

pub fn page(pane: &str) -> Box<dyn Page> {
    Box::new(ExtPage { ext: pane.trim_start_matches(PANE).to_string(), key: "", body: ui::TextBox::default() })
}

/// 页签 key 对应的扩展名。
fn ext_of(key: &str) -> Option<&'static str> {
    tabs::table().find(key)?.pane.strip_prefix(PANE)
}

// ---- 占位页与错误页 ----

struct ExtPage {
    ext: String,
    key: &'static str,
    body: ui::TextBox,
}

impl Layer for ExtPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let text = ERRORS.with_borrow(|all| all.get(&self.ext).cloned());
        match text {
            Some(t) => {
                self.body.set(format!("{t}\n\nEnter 重试  Tab 切换页签  Esc 返回"));
                self.body.draw(buf, area, Style::default());
            }
            None => {
                ui::put(buf, area.x, area.y, "正在打开…", ui::dim(), area.width as usize);
            }
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter => {
                self.focus(cx);
                true
            }
            KeyCode::Esc => {
                cx.show("overview");
                true
            }
            _ => self.body.key(k),
        }
    }

    fn wheel(&mut self, down: bool) {
        self.body.wheel(down);
    }
}

impl Page for ExtPage {
    fn set_mode(&mut self, mode: &str, _cx: &mut Cx) {
        self.key = tabs::table().find(mode).map(|s| s.key).unwrap_or("");
    }
    fn focus(&mut self, cx: &mut Cx) {
        cx.acts.push(Act::HandOver(self.key));
    }
    fn foreign(&self) -> bool {
        true
    }
}

// ---- 常驻进程 ----

struct Process {
    child: Child,
    channel: Channel,
    sha256: String,
    /// 标准错误的末尾。
    tail: Arc<Mutex<Vec<u8>>>,
    /// 放 HB_EXT_RESULT 的目录，随进程一起删除。
    dir: util::TempDir,
}

impl Process {
    fn start(set: &Set, name: &str, key: &str) -> Result<Process, String> {
        let ext = set.open(name).map_err(|p| p.why)?;
        if !ext.manifest.tabs.iter().any(|t| t.key == key) {
            return Err(format!("扩展 {name} 的当前版本 {} 没有页签 {key}，重新打开看板后更新", ext.manifest.version));
        }
        let io = |e: std::io::Error| util::os_error(&e, None);
        let (mine, theirs) = UnixStream::pair().map_err(io)?;
        let dir = util::TempDir::new().map_err(io)?;
        let fd = theirs.as_raw_fd();
        let mut c = ext.command()?;
        c.args(["board", "--tab", key]).env(control::ENV, fd.to_string()).env(vars::RESULT, dir.0.join("result.json")).stderr(Stdio::piped());
        // SAFETY: fork 之后只调用 fcntl；让扩展继承它那一端，核心这一端保持 CLOEXEC。
        unsafe {
            c.pre_exec(move || if libc::fcntl(fd, libc::F_SETFD, 0) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let mut child = c.spawn().map_err(|e| format!("扩展 {name} 无法启动：{}", io(e)))?;
        let tail: Arc<Mutex<Vec<u8>>> = Arc::default();
        if let Some(mut err) = child.stderr.take() {
            let tail = Arc::clone(&tail);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n @ 1..) = err.read(&mut buf) {
                    let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                    tail.extend_from_slice(&buf[..n]);
                    let extra = tail.len().saturating_sub(TAIL);
                    tail.drain(..extra);
                }
            });
        }
        Ok(Process { child, channel: Channel::new(mine).map_err(io)?, sha256: ext.file.sha256.clone(), tail, dir })
    }

    /// 等进程结束，超时终止。
    fn finish(&mut self, wait: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + wait;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                _ => break,
            }
        }
        let _ = self.child.kill();
        self.child.wait().ok()
    }

    /// 结束后的去向：约定的退出码照办，其余写成错误页的文字。
    fn outcome(&mut self, name: &str, status: Option<ExitStatus>) -> Result<Leave, String> {
        let known = status.and_then(|s| s.code()).filter(|c| matches!(*c, code::BACK | code::QUIT | code::PREV | code::NEXT | code::SHOW | code::EXEC));
        if let Some(code) = known {
            let written = std::fs::read(self.dir.0.join("result.json")).ok().and_then(|b| serde_json::from_slice::<Leave>(&b).ok());
            return Ok(Leave { code, ..written.unwrap_or_default() });
        }
        // 读标准错误的线程可能还没收完最后几行。
        std::thread::sleep(Duration::from_millis(30));
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        let text = String::from_utf8_lossy(&tail).into_owned();
        let lines: Vec<String> = text.lines().map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>()).filter(|l| !l.trim().is_empty()).collect();
        let last = lines[lines.len().saturating_sub(8)..].join("\n");
        let why = status.map(exec::describe).unwrap_or_else(|| "没有响应".into());
        Err(format!("扩展 {name} 异常结束（{why}）{}{last}", if last.is_empty() { "" } else { "\n\n" }))
    }
}

/// 全部扩展的常驻进程。
#[derive(Default)]
pub struct Hub {
    running: BTreeMap<String, Process>,
    /// 当前持有终端的扩展。
    active: String,
    notes: Vec<(Level, String)>,
}

impl Hub {
    /// 正在运行的进程仍可用时沿用，否则启动。每次进入都重新核对登记，撤销后立即停用。
    fn ready(&mut self, name: &str, key: &str) -> Result<(), String> {
        let set = Set::load().map_err(|e| format!("扩展登记读不了：{e}"))?;
        if let Some(p) = self.running.get_mut(name) {
            let allowed = set.registry.entries.get(name).is_some_and(|e| e.sha256.contains(&p.sha256));
            if allowed && matches!(p.child.try_wait(), Ok(None)) {
                return Ok(());
            }
            let mut old = self.running.remove(name).unwrap();
            let _ = old.channel.send(&ToExt::Quit);
            old.finish(QUIT_WAIT);
        }
        let process = Process::start(&set, name, key)?;
        self.running.insert(name.into(), process);
        Ok(())
    }

    /// 收下不持有终端的扩展的通知，回收已结束的进程；下次进入时重新启动。
    fn sweep(&mut self) {
        let mut gone = Vec::new();
        for (name, p) in &mut self.running {
            if *name == self.active {
                continue;
            }
            loop {
                match p.channel.recv::<ToCore>(Duration::ZERO) {
                    Some(Got::Msg(ToCore::Notify { level, text })) => self.notes.push((level_of(&level), text)),
                    Some(Got::Msg(ToCore::Leave(_))) => {}
                    Some(Got::Closed) => {
                        gone.push(name.clone());
                        break;
                    }
                    None => break,
                }
            }
        }
        for name in gone {
            let Some(mut p) = self.running.remove(&name) else { continue };
            let status = p.finish(QUIT_WAIT);
            if let Err(why) = p.outcome(&name, status) {
                self.notes.push((Level::Error, why.replace('\n', " ")));
            }
        }
    }
}

fn level_of(text: &str) -> Level {
    match text {
        "error" => Level::Error,
        "warn" => Level::Warn,
        _ => Level::Info,
    }
}

impl Foreign for Hub {
    fn show(&mut self, key: &'static str, context: &Value) {
        let name = ext_of(key).unwrap_or("");
        self.active = name.to_string();
        set_error(name, None);
        let shown = self.ready(name, key).and_then(|_| {
            let p = self.running.get_mut(name).unwrap();
            // 发送失败说明进程刚结束，由 wait 读出原因。
            let _ = p.channel.send(&ToExt::Show { tab: key.into(), context: context.clone() });
            Ok(())
        });
        if let Err(why) = shown {
            set_error(name, Some(why));
        }
    }

    fn context(&mut self, context: &Value) {
        if let Some(p) = self.running.get_mut(&self.active) {
            let _ = p.channel.send(&ToExt::Context { context: context.clone() });
        }
    }

    fn wait(&mut self, timeout: Duration) -> Option<Returned> {
        self.sweep();
        let name = self.active.clone();
        let Some(p) = self.running.get_mut(&name) else {
            // 没有启动成功，终端没有交出去过。
            self.active.clear();
            return Some(Returned { leave: Leave::code(1), ended: false });
        };
        let ended = match p.channel.recv::<ToCore>(timeout) {
            Some(Got::Msg(ToCore::Notify { level, text })) => {
                self.notes.push((level_of(&level), text));
                false
            }
            Some(Got::Msg(ToCore::Leave(leave))) => {
                self.active.clear();
                return Some(Returned { leave, ended: false });
            }
            Some(Got::Closed) => true,
            // 扩展的子进程可能继承了套接字，不能只看它有没有关闭。
            None => !matches!(p.child.try_wait(), Ok(None)),
        };
        if !ended {
            return None;
        }
        self.active.clear();
        let mut p = self.running.remove(&name).unwrap();
        let status = p.finish(QUIT_WAIT);
        let leave = p.outcome(&name, status).unwrap_or_else(|why| {
            set_error(&name, Some(why));
            Leave::code(1)
        });
        Some(Returned { leave, ended: true })
    }

    fn idle(&mut self, _context: &Value) {
        self.sweep();
    }

    fn notes(&mut self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.notes)
    }

    fn quit(&mut self) {
        for p in self.running.values_mut() {
            let _ = p.channel.send(&ToExt::Quit);
        }
        let deadline = Instant::now() + QUIT_WAIT;
        for p in self.running.values_mut() {
            p.finish(deadline.saturating_duration_since(Instant::now()));
        }
        self.running.clear();
    }
}
