//! 树形页签的公共部分（顶部操作键、树、详情区、日志区、
//! 底部输入框），以及后台任务交回界面线程的消息。会话、桌面页共用。

use std::sync::mpsc::{Receiver, Sender, channel};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::app::Level;
use super::tree::Tree;
use super::ui::{self, put};

/// 后台任务交回界面线程的消息。
pub enum Msg {
    Note(String, Level, u64),
    /// 重新扫描 Herdr 会话。
    Rescan,
    /// 重读 hc 快照等。
    Refresh,
    /// 追加一行日志（log_line）。
    Log(String),
    /// 弹出“打开本机窗口”菜单：窗口、摘要。
    Offer(String, String),
    /// 复制文字（打开终端失败时复制命令等）。
    Copy(String),
    /// 页面自定义的消息。
    Custom(Box<dyn std::any::Any + Send>),
}

#[derive(Clone)]
pub struct Tx(pub Sender<Msg>);

impl Tx {
    pub fn note(&self, text: impl Into<String>, level: Level, secs: u64) {
        let _ = self.0.send(Msg::Note(text.into(), level, secs));
    }
    pub fn info(&self, text: impl Into<String>, secs: u64) {
        self.note(text, Level::Info, secs);
    }
    pub fn error(&self, text: impl Into<String>, secs: u64) {
        self.note(text, Level::Error, secs);
    }
    pub fn send(&self, m: Msg) {
        let _ = self.0.send(m);
    }
}

pub fn bus() -> (Tx, Receiver<Msg>) {
    let (tx, rx) = channel();
    (Tx(tx), rx)
}

/// 底部输入框（#ask）。
pub struct Ask {
    pub input: ui::Input,
    pub placeholder: String,
    /// 在哪台机器上启动（None 为本机）。
    pub machine: Option<String>,
}

pub struct Shell<D> {
    pub keys: &'static str,
    pub tree: Tree<D>,
    pub detail: ui::TextBox,
    pub detail_text: String,
    pub log: Vec<String>,
    pub log_shown: bool,
    pub log_box: ui::TextBox,
    pub ask: Option<Ask>,
}

impl<D> Shell<D> {
    pub fn new(keys: &'static str) -> Shell<D> {
        Shell {
            keys,
            tree: Tree::new(),
            detail: ui::TextBox::default(),
            detail_text: String::new(),
            log: Vec::new(),
            log_shown: false,
            log_box: ui::TextBox::default(),
            ask: None,
        }
    }

    pub fn log_line(&mut self, line: String) {
        self.log.push(line);
        self.log_shown = true;
    }

    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        if area.height < 3 {
            return;
        }
        let mut lines = ui::wrap(self.keys, area.width.saturating_sub(2) as usize);
        lines.truncate(2);
        for (i, line) in lines.iter().enumerate() {
            put(buf, area.x + 1, area.y + i as u16, line, ui::dim(), area.width.saturating_sub(2) as usize);
        }
        let top = area.y + lines.len() as u16;
        let mut bottom = area.bottom();
        if let Some(ask) = &self.ask {
            let h = 3.min(bottom.saturating_sub(top));
            bottom -= h;
            ask.input.draw(buf, Rect { x: area.x, y: bottom, width: area.width, height: h }, &ask.placeholder);
        }
        if self.log_shown {
            let h = 10.min(bottom.saturating_sub(top) / 2);
            if h >= 2 {
                bottom -= h;
                ui::rule(buf, area.x, bottom, area.width);
                // 滚到底。
                self.log_box.set(self.log.join("\n"));
                let body = Rect { x: area.x + 1, y: bottom + 1, width: area.width.saturating_sub(2), height: h - 1 };
                let total = ui::wrap(&self.log_box.text, body.width as usize).len();
                self.log_box.top = total.saturating_sub(body.height as usize);
                self.log_box.draw(buf, body, Style::default());
            }
        }
        if !self.detail_text.trim().is_empty() {
            let h = 5.min(bottom.saturating_sub(top) / 2);
            if h >= 2 {
                bottom -= h;
                ui::rule(buf, area.x, bottom, area.width);
                self.detail.set(self.detail_text.clone());
                self.detail.draw(buf, Rect { x: area.x + 1, y: bottom + 1, width: area.width.saturating_sub(2), height: h - 1 }, Style::default());
            }
        }
        self.tree.draw(buf, Rect { x: area.x, y: top, width: area.width, height: bottom.saturating_sub(top) });
    }

    /// 输入框有焦点时处理按键；返回 Some(提交的文字) 表示按了 Enter。
    pub fn ask_key(&mut self, k: &KeyEvent) -> Option<Option<(String, Option<String>)>> {
        let ask = self.ask.as_mut()?;
        match k.code {
            KeyCode::Enter => {
                let ask = self.ask.take().unwrap();
                Some(Some((ask.input.value, ask.machine)))
            }
            KeyCode::Esc => {
                self.ask = None;
                Some(None)
            }
            _ => {
                ask.input.key(k);
                Some(None)
            }
        }
    }

    pub fn toggle_log(&mut self) {
        self.log_shown = !self.log_shown;
    }
}

/// 在 PATH 上找可执行文件；带斜杠时检查该路径。
pub fn which(name: &str) -> Option<String> {
    if name.contains('/') {
        return crate::util::is_executable(std::path::Path::new(name)).then(|| name.to_string());
    }
    crate::hc::which(name).map(|p| p.to_string_lossy().into_owned())
}

const TERMINALS: [(&str, &[&str]); 8] = [
    ("ghostty", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("konsole", &["-e"]),
    ("xterm", &["-e"]),
    ("x-terminal-emulator", &["-e"]),
];

/// 在本机新终端中执行命令。
pub fn open_argv_in_terminal(argv: &[String], label: &str) -> String {
    use std::process::{Command, Stdio};
    let joined = crate::devcall::shlex_join(argv);
    if cfg!(target_os = "macos") {
        let script = format!("tell application \"Terminal\" to do script {}", crate::pyjson::dumps_ascii_sorted(&serde_json::json!(joined)));
        let r = crate::hc::run(
            &["osascript".into(), "-e".into(), script, "-e".into(), "tell application \"Terminal\" to activate".into()],
            std::time::Duration::from_secs(15),
            None,
        );
        return if r.is_some_and(|o| o.status.success()) { format!("已在“终端”新窗口中打开 {label}") } else { "打开“终端”失败".into() };
    }
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL") {
        if !term.is_empty() && which(&term).is_some() {
            candidates.push((term, vec!["-e".into()]));
        }
    }
    for (t, pre) in TERMINALS {
        if which(t).is_some() {
            candidates.push((t.to_string(), pre.iter().map(|s| s.to_string()).collect()));
        }
    }
    let Some((term, pre)) = candidates.into_iter().next() else {
        return format!("没有找到终端程序；请复制命令：{joined}");
    };
    let mut command = Command::new(&term);
    command.args(&pre).args(argv).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("HERDR_") || k.starts_with("HC_") {
            command.env_remove(&key);
        }
    }
    crate::session_write::detach(&mut command);
    let _ = command.spawn();
    format!("已用 {term} 新开窗口打开 {label}")
}

const SPACE_NAME: &str = "Herdr 会话";

pub fn herdr_app() -> Option<String> {
    crate::hc::find_tool("herdr-app").map(|p| p.to_string_lossy().into_owned())
}

fn local_space(app: &str) -> Option<String> {
    use serde_json::Value;
    let out = crate::hc::run(&[app.into(), "ls".into()], std::time::Duration::from_secs(10), None);
    let spaces = match out.filter(|o| o.status.success()) {
        Some(o) => match serde_json::from_slice::<Value>(&o.stdout) {
            Ok(v) => v.get("spaces").cloned().unwrap_or(serde_json::json!([])),
            Err(_) => return None,
        },
        None => serde_json::json!([]),
    };
    spaces
        .as_array()?
        .iter()
        .find(|sp| !sp.get("machine").is_some_and(crate::config::truthy) && sp.get("name").and_then(Value::as_str) == Some(SPACE_NAME))
        .map(|sp| sp.get("id").map(crate::pyos::py_str).unwrap_or_default())
}

/// 在 herdr-app 新标签中执行命令；没有 herdr-app 时返回要执行的命令。
pub fn open_in_app(argv: &[String], key: &str) -> String {
    if let Some(app) = herdr_app() {
        let name = format!("⎈ {key}");
        let encoded = crate::pyjson::dumps_ascii_sorted(&serde_json::json!(argv));
        let cmd: Vec<String> = match local_space(&app) {
            Some(space) => vec![app.clone(), "do".into(), "tab.new".into(), "--space".into(), space, "--name".into(), name, "--argv".into(), encoded],
            None => vec![
                app.clone(), "do".into(), "space.new".into(), "--name".into(), SPACE_NAME.into(), "--machine".into(), String::new(), "--tab".into(), name,
                "--argv".into(), encoded,
            ],
        };
        if let Some(o) = crate::hc::run(&cmd, std::time::Duration::from_secs(15), None) {
            if o.status.success() && !String::from_utf8_lossy(&o.stdout).contains("\"error\"") {
                return format!("已在 herdr-app（本机 space “{SPACE_NAME}”）新标签中打开 {key}");
            }
        }
    }
    format!("在终端中执行：{}", crate::devcall::shlex_join(argv))
}
