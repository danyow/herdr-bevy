//! 看板框架：图层栈、事件循环、通知、拖选复制与两级页签。
//!
//! - `Layer`：一个可绘制、可接收按键的图层（页签页面或弹层）。弹层压在栈顶，独占按键。
//! - `Cx`：图层处理事件时用来请求框架做事（压入/关闭弹层、退出、复制、切页签、通知）。
//! - `Host`：持有底层（看板或空白底）与弹层栈，负责事件循环、拖选复制和通知的绘制。
//! - `Board`：两级页签的看板底层；各子页签由 `Page` 实现，没有对应页面的子页签显示占位页。
//! 核心与扩展用同一份外框，扩展切到不属于自己的页签时交还终端。
//! - `Foreign`：能暂时接管终端的外部程序（扩展页签），由核心实现；交接过程在 `Host::hand_over`。

use std::io::{self, Write};
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::cursor::Hide;
use ratatui::crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use serde_json::{Value, json};

use super::control::{Leave, code};
use super::help;
use super::select::{self, Selection};
use super::tabs::{self, Table};
use super::ui::{self, put};

// ---- 图层与上下文 ----

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Info,
    Warn,
    Error,
}

pub struct Note {
    pub text: String,
    pub level: Level,
    pub until: Instant,
}

pub enum Act {
    Push(Box<dyn Layer>),
    /// 关闭栈顶弹层。
    Pop,
    Exit,
    Copy(String),
    /// 切换到子页签（看板底层处理）。
    Show(String),
    /// 回到上一个顶层页签。
    PrevTab,
    /// 占位页请求打开未知页签：退出后由 board::run 报错。
    ExecPy(Vec<String>),
    /// 命令面板的命令（看板底层处理：keys、maximize、minimize、quit、screenshot）。
    Command(String),
    /// 把终端交给提供这个子页签的外部程序（核心的扩展页签）。
    HandOver(&'static str),
    /// 交还终端（扩展一侧）。
    Leave(Leave),
}

#[derive(Default)]
pub struct Cx {
    pub acts: Vec<Act>,
    pub notes: Vec<Note>,
}

impl Cx {
    pub fn note(&mut self, text: impl Into<String>, level: Level, seconds: u64) {
        self.notes.push(Note { text: text.into(), level, until: Instant::now() + Duration::from_secs(seconds) });
    }
    pub fn notify(&mut self, text: impl Into<String>) {
        self.note(text, Level::Info, 5);
    }
    pub fn warn(&mut self, text: impl Into<String>) {
        self.note(text, Level::Warn, 5);
    }
    pub fn error(&mut self, text: impl Into<String>) {
        self.note(text, Level::Error, 10);
    }
    pub fn push(&mut self, layer: impl Layer + 'static) {
        self.acts.push(Act::Push(Box::new(layer)));
    }
    pub fn pop(&mut self) {
        self.acts.push(Act::Pop);
    }
    pub fn exit(&mut self) {
        self.acts.push(Act::Exit);
    }
    pub fn copy(&mut self, text: impl Into<String>) {
        self.acts.push(Act::Copy(text.into()));
    }
    /// 切到指定子页签；不属于本程序的由核心打开。
    pub fn show(&mut self, key: impl Into<String>) {
        self.acts.push(Act::Show(key.into()));
    }
    /// 扩展页签：回到进入扩展前所在的页签。
    pub fn back(&mut self) {
        self.acts.push(Act::Leave(Leave::code(code::BACK)));
    }
    /// 扩展页签：退出看板后执行命令，用于附着到终端。
    pub fn exec_after(&mut self, argv: Vec<String>) {
        self.acts.push(Act::Leave(Leave { exec: argv, ..Leave::code(code::EXEC) }));
    }
}

/// 当前打开的弹层数（看板底层据此判断用户是否正在别的弹层里操作）。
static LAYERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn layer_count() -> usize {
    LAYERS.load(std::sync::atomic::Ordering::Relaxed)
}

/// 看板顶部、页签之上的一行状态（舰队健康栏）：每个页签都显示，每轮事件循环 tick 一次。
pub trait Header {
    fn text(&self) -> String;
    /// active 是当前子页签。
    fn tick(&mut self, active: &str, cx: &mut Cx);
    /// r：立即重读。
    fn refresh(&mut self) {}
}

/// 看板退出后要执行的事（如 attach 到终端），返回退出码。
pub type AfterExit = Box<dyn FnOnce() -> i32 + Send>;

static AFTER_EXIT: std::sync::Mutex<Option<AfterExit>> = std::sync::Mutex::new(None);

pub fn after_exit(f: AfterExit) {
    *AFTER_EXIT.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

pub fn take_after_exit() -> Option<AfterExit> {
    AFTER_EXIT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// 能暂时接管终端的外部程序。核心把终端交出去之后只跑后台任务，不绘制、不读终端。
pub trait Foreign {
    /// 请对方接管终端并显示子页签；启动失败也从 `wait` 报告。
    fn show(&mut self, key: &'static str, context: &Value);
    /// 外框内容有变化。
    fn context(&mut self, context: &Value);
    /// 等对方交还终端，最多 timeout；仍未交还时返回 None。
    fn wait(&mut self, timeout: Duration) -> Option<Returned>;
    /// 核心持有终端时每轮调用：收取后台通知，并收走结束的进程。
    fn idle(&mut self, context: &Value);
    /// 后台操作产生的通知。
    fn notes(&mut self) -> Vec<(Level, String)>;
    /// 看板退出：通知对方退出并等待，超时终止。
    fn quit(&mut self);
}

/// 对方交还终端的方式。
pub struct Returned {
    pub leave: Leave,
    /// 对方进程已经结束，终端可能处在任何状态。
    pub ended: bool,
}

/// 扩展从控制通道得知看板以弹窗方式运行。
static POPUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_popup() {
    POPUP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 看板是否以弹窗方式运行（`--popup` 或 HB_BOARD_POPUP）：跳转到会话后关闭。
pub fn popup() -> bool {
    if POPUP.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    std::env::var_os("HB_BOARD_POPUP").is_some_and(|v| !v.is_empty())
}

pub trait Layer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect);
    /// 返回是否处理了这个键。
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool;
    /// 未拖动的左键单击（double 表示在同一位置的第二次单击），只用于定位；双击等同 Enter。
    fn click(&mut self, _x: u16, _y: u16, _double: bool, _cx: &mut Cx) {}
    fn wheel(&mut self, _down: bool) {}
    /// 每轮事件循环调用一次，用来收取后台任务的结果。
    fn tick(&mut self, _cx: &mut Cx) {}
    /// 正在输入文字（输入框有焦点）：全局按键不生效。
    fn typing(&self) -> bool {
        false
    }
}

/// 页签页面：在 Layer 之上增加视图切换与刷新。
pub trait Page: Layer {
    fn set_mode(&mut self, _mode: &str, _cx: &mut Cx) {}
    /// 切到本页时调用。
    fn focus(&mut self, _cx: &mut Cx) {}
    /// 看板定时刷新（每 3 秒）时调用。
    fn refresh(&mut self, _cx: &mut Cx) {}
    /// 启动后直接执行的页内操作（如 reclaim）。
    fn then(&mut self, _action: &str, _cx: &mut Cx) {}
    /// 当前视图的操作键（帮助页用）。
    fn keys(&self) -> String {
        String::new()
    }
    /// 页面内容由外部程序绘制（扩展页签）。
    fn foreign(&self) -> bool {
        false
    }
}

/// 底层：看板，或独立弹窗入口使用的空白底。
pub trait Base: Layer {
    fn show(&mut self, _key: &str, _cx: &mut Cx) {}
    fn prev_tab(&mut self, _cx: &mut Cx) {}
    /// 命令面板的命令；返回是否处理。
    fn command(&mut self, _name: &str, _cx: &mut Cx) -> bool {
        false
    }
    /// 交给外部程序的外框内容：页签表、各组所在的子页签、健康栏等。
    fn context(&self) -> Value {
        Value::Null
    }
    /// 外部程序交还了终端。
    fn returned(&mut self, _leave: &Leave, _cx: &mut Cx) {}
}

/// 独立弹窗入口（如挂载远程会话）的空白底。
pub struct Blank;

impl Layer for Blank {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
            cx.exit();
            return true;
        }
        false
    }
}

impl Base for Blank {}

// ---- 宿主：事件循环 ----

pub struct Host {
    pub base: Box<dyn Base>,
    pub layers: Vec<Box<dyn Layer>>,
    pub notes: Vec<Note>,
    pub sel: Selection,
    /// 弹层全部关闭后退出（独立弹窗入口）。
    pub exit_when_empty: bool,
    pub exit: bool,
    pub exec: Option<Vec<String>>,
    /// 等着写给终端的 OSC 52。
    pub osc: Vec<String>,
    /// 最近一次画好的屏幕，用于取选区文字。
    pub screen: Buffer,
    /// 扩展页签的管理者；没有扩展时为 None。
    pub foreign: Option<Box<dyn Foreign>>,
    /// 等着把终端交给外部程序去显示的子页签。
    pub handoff: Option<&'static str>,
    /// 本程序是扩展时：请求交还终端。
    pub leave: Option<Leave>,
    last_click: Option<(Instant, u16, u16)>,
}

impl Host {
    pub fn new(base: Box<dyn Base>) -> Host {
        Host {
            base,
            layers: Vec::new(),
            notes: Vec::new(),
            sel: Selection::default(),
            exit_when_empty: false,
            exit: false,
            exec: None,
            osc: Vec::new(),
            screen: Buffer::empty(Rect::default()),
            foreign: None,
            handoff: None,
            leave: None,
            last_click: None,
        }
    }

    /// 启动阶段（看板 start）产生的请求。
    pub fn apply_start(&mut self, cx: Cx) {
        self.apply(cx);
    }

    fn apply(&mut self, mut cx: Cx) {
        self.notes.append(&mut cx.notes);
        for act in cx.acts {
            match act {
                Act::Push(layer) => self.layers.push(layer),
                Act::Pop => {
                    self.layers.pop();
                    if self.layers.is_empty() && self.exit_when_empty {
                        self.exit = true;
                    }
                }
                Act::Exit => self.exit = true,
                Act::Copy(text) => self.copy(&text),
                Act::Show(key) => {
                    let mut sub = Cx::default();
                    self.layers.clear();
                    self.base.show(&key, &mut sub);
                    self.apply(sub);
                }
                Act::PrevTab => {
                    let mut sub = Cx::default();
                    self.base.prev_tab(&mut sub);
                    self.apply(sub);
                }
                Act::ExecPy(args) => {
                    self.exec = Some(args);
                    self.exit = true;
                }
                Act::Command(name) => {
                    let mut sub = Cx::default();
                    if name == "screenshot" {
                        self.screenshot();
                    } else if name == "quit" {
                        self.exit = true;
                    } else {
                        self.base.command(&name, &mut sub);
                    }
                    self.apply(sub);
                }
                Act::HandOver(key) => self.handoff = Some(key),
                Act::Leave(leave) => {
                    self.layers.clear();
                    self.leave = Some(leave);
                }
            }
        }
        LAYERS.store(self.layers.len(), std::sync::atomic::Ordering::Relaxed);
    }

    /// 命令面板的 Screenshot：把当前屏幕文字存到当前目录。
    fn screenshot(&mut self) {
        let name = format!("herdr-bevy_{}.txt", local_time("%Y-%m-%dT%H_%M_%S"));
        let area = self.screen.area;
        let mut lines = Vec::new();
        for y in area.top()..area.bottom() {
            let mut line = String::new();
            for x in area.left()..area.right() {
                line.push_str(self.screen[(x, y)].symbol());
            }
            lines.push(line.trim_end().to_string());
        }
        let path = std::env::current_dir().unwrap_or_default().join(&name);
        let (text, level) = match std::fs::write(&path, lines.join("\n") + "\n") {
            Ok(()) => (format!("截图已保存到 {}", path.display()), Level::Info),
            Err(e) => (format!("截图保存失败：{e}"), Level::Error),
        };
        self.notes.push(Note { text, level, until: Instant::now() + Duration::from_secs(5) });
    }

    fn copy(&mut self, text: &str) {
        let done = select::copy(text);
        if !done.osc.is_empty() {
            self.osc.push(done.osc);
        }
        if !done.note.is_empty() {
            self.notes.push(Note { text: done.note, level: Level::Info, until: Instant::now() + Duration::from_secs(5) });
        }
    }

    pub fn tick(&mut self) {
        // 有选区时暂停刷新，避免内容移动后选区错位。
        if self.sel.active() {
            return;
        }
        LAYERS.store(self.layers.len(), std::sync::atomic::Ordering::Relaxed);
        let mut cx = Cx::default();
        self.base.tick(&mut cx);
        for layer in self.layers.iter_mut() {
            layer.tick(&mut cx);
        }
        self.apply(cx);
        let now = Instant::now();
        self.notes.retain(|n| n.until > now);
    }

    pub fn draw(&mut self, buf: &mut Buffer) {
        let area = buf.area;
        self.base.draw(buf, area);
        for layer in self.layers.iter_mut() {
            layer.draw(buf, area);
        }
        draw_notes(buf, area, &self.notes);
        self.sel.highlight(buf);
        self.screen = buf.clone();
    }

    pub fn key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            if self.sel.active() {
                let text = self.sel.text(&self.screen);
                self.sel.clear();
                if !text.is_empty() {
                    self.copy(&text);
                }
            }
            return;
        }
        if ctrl && k.code == KeyCode::Char('q') {
            self.exit = true;
            return;
        }
        self.sel.clear();
        let mut cx = Cx::default();
        match self.layers.last_mut() {
            Some(top) => {
                top.key(&k, &mut cx);
            }
            None => {
                self.base.key(&k, &mut cx);
            }
        }
        self.apply(cx);
    }

    pub fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16) {
        match kind {
            MouseEventKind::Down(MouseButton::Left) => self.sel.down(x, y),
            MouseEventKind::Drag(MouseButton::Left) => self.sel.drag(x, y),
            MouseEventKind::Up(MouseButton::Left) => {
                if self.sel.up(x, y) {
                    // 拖选：只复制，不触发任何操作。
                    if select::in_herdr() && select::herdr_copy_on_select() {
                        let text = self.sel.text(&self.screen);
                        self.sel.clear();
                        if !text.is_empty() {
                            self.copy(&text);
                        }
                    }
                    return;
                }
                let now = Instant::now();
                let double = self.last_click.is_some_and(|(t, cx, cy)| cx == x && cy == y && now - t < Duration::from_millis(500));
                self.last_click = if double { None } else { Some((now, x, y)) };
                let mut cx = Cx::default();
                match self.layers.last_mut() {
                    Some(top) => top.click(x, y, double, &mut cx),
                    None => self.base.click(x, y, double, &mut cx),
                }
                self.apply(cx);
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = kind == MouseEventKind::ScrollDown;
                match self.layers.last_mut() {
                    Some(top) => top.wheel(down),
                    None => self.base.wheel(down),
                }
            }
            _ => {}
        }
    }

    pub fn event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) => self.key(k),
            Event::Mouse(m) => self.mouse(m.kind, m.column, m.row),
            _ => {}
        }
    }

    /// 在真实终端里运行，直到退出；返回占位页请求的页签参数（如有，调用方报错）。
    pub fn run(mut self) -> io::Result<Option<Vec<String>>> {
        self.run_mut()
    }

    pub fn run_mut(&mut self) -> io::Result<Option<Vec<String>>> {
        enable_raw_mode()?;
        crate::hangup::watch();
        // 运行期间标准错误改到 /dev/null：后台模块的警告（util::log）写到终端会弄乱界面。
        let saved_stderr = unsafe { libc::dup(2) };
        if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
            use std::os::fd::AsRawFd;
            unsafe { libc::dup2(null.as_raw_fd(), 2) };
        }
        let raw = termios();
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        terminal.hide_cursor()?;
        let result = self.event_loop(&mut terminal, raw.as_ref());
        let _ = disable_raw_mode();
        let _ = execute!(terminal.backend_mut(), DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal.show_cursor();
        if saved_stderr >= 0 {
            unsafe {
                libc::dup2(saved_stderr, 2);
                libc::close(saved_stderr);
            }
        }
        // 终端先恢复，再等扩展结束。
        if let Some(f) = self.foreign.as_mut() {
            f.quit();
        }
        result?;
        Ok(self.exec.take())
    }

    fn event_loop(&mut self, terminal: &mut Term, raw: Option<&libc::termios>) -> io::Result<()> {
        while !self.exit && self.leave.is_none() {
            self.tick();
            if self.exit || self.leave.is_some() {
                break;
            }
            if self.layers.is_empty() {
                if let Some(key) = self.handoff.take() {
                    self.hand_over(key, terminal, raw)?;
                    continue;
                }
            }
            self.paint(terminal)?;
            if let Some(f) = self.foreign.as_mut() {
                f.idle(&self.base.context());
                let notes = f.notes();
                self.add_notes(notes);
            }
            self.read_events(Duration::from_millis(100))?;
        }
        Ok(())
    }

    pub(crate) fn paint(&mut self, terminal: &mut Term) -> io::Result<()> {
        terminal.draw(|f| self.draw(f.buffer_mut()))?;
        self.paint_osc()
    }

    /// 写出排队的剪贴板请求。
    pub(crate) fn paint_osc(&mut self) -> io::Result<()> {
        if !self.osc.is_empty() {
            let mut out = io::stdout();
            for seq in self.osc.drain(..) {
                out.write_all(seq.as_bytes())?;
            }
            out.flush()?;
        }
        Ok(())
    }

    /// 等一个事件并处理；一次读完排队的事件，减少重绘。准备交出或交还终端时立即停止读取。
    pub(crate) fn read_events(&mut self, timeout: Duration) -> io::Result<()> {
        if event::poll(timeout)? {
            self.event(event::read()?);
            while !self.exit && self.handoff.is_none() && self.leave.is_none() && event::poll(Duration::ZERO)? {
                self.event(event::read()?);
            }
        }
        Ok(())
    }

    fn add_notes(&mut self, notes: Vec<(Level, String)>) {
        for (level, text) in notes {
            let seconds = if level == Level::Error { 10 } else { 5 };
            self.notes.push(Note { text, level, until: Instant::now() + Duration::from_secs(seconds) });
        }
    }

    /// 把终端交给外部程序，等它交还后恢复终端并按它的要求切换页签。
    fn hand_over(&mut self, key: &'static str, terminal: &mut Term, raw: Option<&libc::termios>) -> io::Result<()> {
        if self.foreign.is_none() {
            return Ok(());
        }
        // 已经读进本进程、还没处理的按键不能留到收回终端之后再生效。
        drop_pending()?;
        let mut context = self.base.context();
        let foreign = self.foreign.as_mut().unwrap();
        foreign.show(key, &context);
        let back = loop {
            let foreign = self.foreign.as_mut().unwrap();
            let done = foreign.wait(Duration::from_millis(100));
            let notes = foreign.notes();
            self.add_notes(notes);
            if let Some(back) = done {
                break back;
            }
            self.tick_background();
            if self.exit {
                // 后台任务要求退出看板：先让对方结束，再恢复终端。
                self.foreign.as_mut().unwrap().quit();
                break Returned { leave: Leave::code(code::QUIT), ended: true };
            }
            let now = self.base.context();
            if now != context {
                context = now;
                self.foreign.as_mut().unwrap().context(&context);
            }
        };
        reclaim(back.ended, raw)?;
        *terminal = fresh_terminal()?;
        // 对方持有终端期间的通知从现在起算显示时间。
        let shown = Instant::now() + Duration::from_secs(5);
        for note in &mut self.notes {
            note.until = note.until.max(shown);
        }
        self.handoff = None;
        match back.leave.code {
            code::QUIT => self.exit = true,
            code::EXEC if !back.leave.exec.is_empty() => {
                let argv = back.leave.exec;
                after_exit(Box::new(move || exec(&argv)));
                self.exit = true;
            }
            _ => {
                let mut cx = Cx::default();
                self.base.returned(&back.leave, &mut cx);
                self.apply(cx);
            }
        }
        Ok(())
    }

    /// 不持有终端时的一轮：只收后台任务的结果，通知不过期。
    pub(crate) fn tick_background(&mut self) {
        let mut cx = Cx::default();
        self.base.tick(&mut cx);
        for layer in self.layers.iter_mut() {
            layer.tick(&mut cx);
        }
        self.apply(cx);
    }
}

pub(crate) type Term = Terminal<CrosstermBackend<io::Stdout>>;

/// 丢掉已经解析好、还没处理的事件。
pub(crate) fn drop_pending() -> io::Result<()> {
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    Ok(())
}

/// 清屏并建立一份空白的前一帧，下一次绘制会画出全部内容。
/// 不用 Terminal::clear：它会向终端查询光标位置并等待回复。
pub(crate) fn fresh_terminal() -> io::Result<Term> {
    execute!(io::stdout(), Clear(ClearType::All), Hide)?;
    Terminal::new(CrosstermBackend::new(io::stdout()))
}

/// 标准输入当前的终端模式。
fn termios() -> Option<libc::termios> {
    // SAFETY: 只在成功时读取由内核填好的结构。
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(0, &mut t) == 0).then_some(t)
    }
}

/// 收回终端：对方可能改过终端模式、鼠标捕获，甚至切出了备用屏。
fn reclaim(ended: bool, raw: Option<&libc::termios>) -> io::Result<()> {
    if let Some(t) = raw {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
    }
    let mut out = io::stdout();
    if ended {
        execute!(out, EnterAlternateScreen)?;
    }
    execute!(out, EnableMouseCapture)
}

/// 退出看板后执行命令，替换当前进程；失败时说明原因。
fn exec(argv: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("hb: 无法执行 {}：{err}", argv[0]);
    1
}

/// 按格式输出本地时间。
fn local_time(format: &str) -> String {
    let Ok(format) = std::ffi::CString::new(format) else { return String::new() };
    // SAFETY: 结构由 localtime_r 填好后才使用，缓冲区长度如实传入。
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return String::new();
        }
        let mut buf = [0u8; 128];
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

/// 通知：右下角，最新的在下面；文字可拖选复制。
fn draw_notes(buf: &mut Buffer, area: Rect, notes: &[Note]) {
    if notes.is_empty() || area.height < 4 {
        return;
    }
    let width = (area.width / 2).clamp(20, 60).min(area.width);
    let x = area.right() - width;
    let mut bottom = area.bottom().saturating_sub(1);
    for note in notes.iter().rev() {
        let lines = ui::wrap(&note.text, width.saturating_sub(3) as usize);
        let h = lines.len() as u16;
        if bottom < area.y + h {
            break;
        }
        let top = bottom - h;
        let color = match note.level {
            Level::Info => Color::Green,
            Level::Warn => Color::Yellow,
            Level::Error => Color::Red,
        };
        let rect = Rect { x, y: top, width, height: h };
        ui::clear(buf, rect, Style::default().bg(Color::Indexed(236)));
        for (i, line) in lines.iter().enumerate() {
            let y = top + i as u16;
            put(buf, x, y, "▌ ", Style::default().fg(color).bg(Color::Indexed(236)), 2);
            put(buf, x + 2, y, line, Style::default().bg(Color::Indexed(236)), width as usize - 2);
        }
        bottom = top;
    }
}

// ---- 看板底层：两级页签 ----

/// 没有对应页面的子页签：显示说明，Enter 请求退出看板并执行 [`Act::ExecPy`] 里的参数。
struct Pending {
    key: &'static str,
    title: String,
}

impl Layer for Pending {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        let lines = [
            format!("“{}”暂时打不开。", self.title),
            String::new(),
            format!("Enter 另行打开（hb board --tab {}）  Tab 切换页签  Esc 返回", self.key),
        ];
        for (i, line) in lines.iter().enumerate() {
            put(buf, area.x + 1, area.y + i as u16, line, Style::default(), area.width.saturating_sub(1) as usize);
        }
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Enter => {
                let mut args = vec!["board".to_string(), "--tab".to_string(), self.key.to_string()];
                if popup() {
                    args.push("--popup".into());
                }
                cx.acts.push(Act::ExecPy(args));
                true
            }
            KeyCode::Esc => {
                cx.acts.push(Act::PrevTab);
                true
            }
            _ => false,
        }
    }
}

impl Page for Pending {
    fn keys(&self) -> String {
        "Enter 另行打开  Esc 返回".into()
    }
}

/// 中文输入法开着中文标点时，[ ] { } 会变成全角符号（fcitx、搜狗、ibus 出 【】｛｝，Rime 出 「」『』）。
/// 看板的快捷键把它们当作对应的半角符号；输入框里的文字不经过这里。
pub fn ascii_punct(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char('【' | '「' | '［' | '〔') => KeyCode::Char('['),
        KeyCode::Char('】' | '」' | '］' | '〕') => KeyCode::Char(']'),
        KeyCode::Char('｛' | '『' | '〖') => KeyCode::Char('{'),
        KeyCode::Char('｝' | '』' | '〗') => KeyCode::Char('}'),
        other => other,
    }
}

/// 构造某个组件的页面；返回 None 表示没有这个页面。
pub type Factory = fn(pane: &str) -> Option<Box<dyn Page>>;

/// 组件是否有对应的页面。
pub type Ported = fn(pane: &str) -> bool;

/// 帮助页的内容：当前子页签与它的页面。
pub type HelpBlocks = Box<dyn Fn(&'static str, &dyn Page) -> Vec<help::Block>>;

pub struct Board {
    group: usize,
    /// 每个顶层页签上次所在的子页签。
    current: Vec<&'static str>,
    panes: Vec<(&'static str, Box<dyn Page>)>,
    factory: Factory,
    ported: Ported,
    last_refresh: Instant,
    nav_area: Rect,
    tab_area: Rect,
    /// 页签之上的健康栏（总览汇总器）。
    pub header: Option<Box<dyn Header>>,
    /// 命令面板的 Maximize：当前页占满页签区与健康栏。
    pub maximized: bool,
    pub table: &'static Table,
    /// 标题行文字。
    pub title: String,
    pub help: HelpBlocks,
    /// 交给扩展的帮助内容，由核心设置。
    pub help_pages: Value,
    /// 本程序是扩展：切换顶层页签、切到别人的子页签时交还终端。
    guest: bool,
    /// 最近一次所在的、由本程序自己绘制的子页签（扩展要求返回时回到这里）。
    home: &'static str,
}

impl Board {
    pub fn new(table: &'static Table, factory: Factory, ported: Ported) -> Board {
        Board {
            group: table.group_index(table.initial),
            current: table.groups.iter().map(|g| g.subs[0].key).collect(),
            panes: Vec::new(),
            factory,
            ported,
            last_refresh: Instant::now(),
            nav_area: Rect::default(),
            tab_area: Rect::default(),
            header: None,
            maximized: false,
            table,
            title: String::new(),
            help: Box::new(move |key, page| help::page_help(&table.title(key), &page.keys())),
            help_pages: Value::Null,
            guest: false,
            home: "",
        }
    }

    /// 扩展一侧的外框：只有 factory 提供的页签由自己绘制。
    pub fn guest(table: &'static Table, factory: Factory) -> Board {
        Board { guest: true, ..Board::new(table, factory, |pane| !pane.is_empty()) }
    }

    /// 换上核心传来的外框内容（扩展一侧）；页签表在一次看板期间不变，只在首次设置。
    pub fn set_context(&mut self, context: &Value, own: &[tabs::SubTab]) {
        if context["tabs"].is_object() && self.panes.is_empty() {
            self.table = Table::from_json(&context["tabs"], own);
            self.current = self.table.groups.iter().map(|g| g.subs[0].key).collect();
            let table = self.table;
            let pages = help::Pages::from_json(&context["help"]);
            self.help = Box::new(move |key, page| match &pages {
                Some(pages) => pages.blocks(key, &table.title(key), &page.keys()),
                None => help::page_help(&table.title(key), &page.keys()),
            });
        }
        if let Some(title) = context["title"].as_str() {
            self.title = title.to_string();
        }
    }

    /// 接管终端时采用核心记录的位置。持有终端期间核心的记录是旧的，只更新健康栏时不能采用，否则会改掉用户刚切到的子页签。
    pub fn set_place(&mut self, context: &Value) {
        self.set_current(context["current"].as_object().into_iter().flatten().map(|(g, s)| (g.as_str(), s.as_str().unwrap_or(""))));
        self.maximized = context["maximized"] == true;
    }

    fn set_current<'a>(&mut self, current: impl Iterator<Item = (&'a str, &'a str)>) {
        for (group, key) in current {
            if let Some((i, g)) = self.table.group_of(key).filter(|(_, g)| g.key == group) {
                self.current[i] = g.subs.iter().find(|s| s.key == key).unwrap().key;
            }
        }
    }

    /// 交还终端时告诉核心各组所在的子页签。
    pub fn current_map(&self) -> std::collections::BTreeMap<String, String> {
        self.table.groups.iter().zip(&self.current).map(|(g, s)| (g.key.to_string(), s.to_string())).collect()
    }

    /// 本程序能否自己绘制这个子页签。
    fn owns(&self, key: &str) -> bool {
        self.table.find(key).is_some_and(|s| !s.pane.is_empty())
    }

    pub fn active(&self) -> &'static str {
        self.current[self.group]
    }

    fn pane_of(&mut self, key: &'static str) -> &mut Box<dyn Page> {
        let sub = self.table.find(key).unwrap();
        let pane = sub.pane;
        if !self.panes.iter().any(|(p, _)| *p == pane) {
            let made = if (self.ported)(pane) { (self.factory)(pane) } else { None };
            let title = self.table.title(key);
            let page: Box<dyn Page> = made.unwrap_or_else(|| Box::new(Pending { key, title }));
            self.panes.push((pane, page));
        }
        let index = self.panes.iter().position(|(p, _)| *p == pane).unwrap();
        &mut self.panes[index].1
    }

    /// 应用当前顶层页签的子页签：同一组件的多个视图交给组件切换，然后聚焦（重读数据）。
    fn activate(&mut self, cx: &mut Cx) {
        let key = self.active();
        let sub = self.table.find(key).unwrap();
        let ported = (self.ported)(sub.pane);
        let title = self.table.title(key);
        let page = self.pane_of(key);
        if !ported {
            // 占位页按子页签区分，同一组件的不同子页签各自说明。
            *page = Box::new(Pending { key, title });
        }
        if !sub.mode.is_empty() {
            page.set_mode(sub.mode, cx);
        }
        page.focus(cx);
        if !page.foreign() {
            self.home = key;
        }
    }

    fn cycle(&mut self, step: i32, cx: &mut Cx) {
        if self.guest {
            // 顶层页签的次序由核心决定。
            cx.acts.push(Act::Leave(Leave::code(if step > 0 { code::NEXT } else { code::PREV })));
            return;
        }
        let n = self.table.groups.len() as i32;
        self.group = (self.group as i32 + step).rem_euclid(n) as usize;
        self.activate(cx);
    }

    fn cycle_sub(&mut self, step: i32, cx: &mut Cx) {
        let group = &self.table.groups[self.group];
        if group.subs.len() < 2 {
            return;
        }
        let i = group.subs.iter().position(|s| s.key == self.active()).unwrap_or(0) as i32;
        let next = group.subs[(i + step).rem_euclid(group.subs.len() as i32) as usize].key;
        self.show(next, cx);
    }

    pub fn page(&mut self) -> &mut Box<dyn Page> {
        let key = self.active();
        self.pane_of(key)
    }

    fn open_help(&mut self, cx: &mut Cx) {
        let key = self.active();
        self.pane_of(key);
        let pane = self.table.find(key).unwrap().pane;
        let page = &self.panes.iter().find(|(p, _)| *p == pane).unwrap().1;
        cx.push(help::HelpLayer::new((self.help)(key, page.as_ref())));
    }
}

impl Layer for Board {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::clear(buf, area, Style::default());
        if area.height < 5 {
            return;
        }
        // 标题行：左上角 ⭘ 单击打开命令面板。
        let title = &self.title;
        let header = Style::default().bg(Color::Indexed(24));
        ui::clear(buf, Rect { height: 1, ..area }, header);
        put(buf, area.x + 1, area.y, "⭘", header, 2);
        let x = area.x + area.width.saturating_sub(ui::sw(title) as u16) / 2;
        put(buf, x, area.y, title, header, area.width as usize);
        let footer = area.bottom() - 1;
        let footer_text = "Tab 切换页签  [ ] 子页签  ? 帮助  g 总览  r 刷新  q 退出  ^p 命令面板";
        if self.maximized {
            self.tab_area = Rect::default();
            self.nav_area = Rect::default();
            let body = Rect { x: area.x, y: area.y + 1, width: area.width, height: footer.saturating_sub(area.y + 1) };
            self.page().draw(buf, body);
            ui::clear(buf, Rect { x: area.x, y: footer, width: area.width, height: 1 }, Style::default().bg(Color::Indexed(236)));
            put(buf, area.x + 1, footer, "已最大化  Esc 还原  ^p 命令面板", Style::default().bg(Color::Indexed(236)), area.width as usize - 1);
            return;
        }
        let mut row = area.y + 1;
        // 健康栏
        if let Some(h) = &self.header {
            put(buf, area.x + 1, row, &h.text(), ui::dim(), area.width.saturating_sub(2) as usize);
            row += 1;
        }
        // 顶层页签
        let mut x = area.x + 1;
        self.tab_area = Rect { x: area.x, y: row, width: area.width, height: 1 };
        for (i, g) in self.table.groups.iter().enumerate() {
            let style = if i == self.group { Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD) } else { Style::default() };
            x = put(buf, x, row, &format!(" {} ", g.label), style, area.right().saturating_sub(x) as usize);
            x = put(buf, x, row, " ", Style::default(), 1);
        }
        let group = &self.table.groups[self.group];
        let mut top = row + 1;
        // 子页签导航行
        if group.subs.len() > 1 {
            self.nav_area = Rect { x: area.x, y: top, width: area.width, height: 1 };
            let mut x = area.x + 1;
            for (i, s) in group.subs.iter().enumerate() {
                if i > 0 {
                    x = put(buf, x, top, "  ", Style::default(), 2);
                }
                let active = s.key == self.active();
                let style = if active {
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::UNDERLINED)
                };
                x = put(buf, x, top, &format!(" {} ", s.label), style, area.right().saturating_sub(x) as usize);
            }
            put(buf, x, top, "    [ ] 切换子页签", ui::dim(), area.right().saturating_sub(x) as usize);
            top += 1;
        } else {
            self.nav_area = Rect::default();
        }
        let body = Rect { x: area.x, y: top, width: area.width, height: footer.saturating_sub(top) };
        self.page().draw(buf, body);
        ui::clear(buf, Rect { x: area.x, y: footer, width: area.width, height: 1 }, Style::default().bg(Color::Indexed(236)));
        put(buf, area.x + 1, footer, footer_text, Style::default().bg(Color::Indexed(236)), area.width as usize - 1);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if k.code == KeyCode::Char('p') && k.modifiers.contains(KeyModifiers::CONTROL) {
            cx.push(help::Palette::new(self.maximized));
            return true;
        }
        if self.maximized && k.code == KeyCode::Esc {
            self.maximized = false;
            return true;
        }
        let typing = self.page().typing();
        // 不在输入状态时，把中文标点模式下的全角 【】「」 等换成 [ ] { }，页面按键与子页签切换一并生效。
        let ascii;
        let k = if typing {
            k
        } else {
            ascii = KeyEvent { code: ascii_punct(k.code), ..*k };
            &ascii
        };
        if !typing {
            match k.code {
                KeyCode::Tab => {
                    self.cycle(1, cx);
                    return true;
                }
                KeyCode::BackTab => {
                    self.cycle(-1, cx);
                    return true;
                }
                _ => {}
            }
        }
        if self.page().key(k, cx) {
            return true;
        }
        if typing {
            return false;
        }
        match k.code {
            KeyCode::Char('[') => self.cycle_sub(-1, cx),
            KeyCode::Char(']') => self.cycle_sub(1, cx),
            KeyCode::Char('q') => cx.exit(),
            KeyCode::Char('g') => self.show("overview", cx),
            KeyCode::Char('r') => {
                // 全局 r：重读当前页与舰队快照。
                if let Some(h) = self.header.as_mut() {
                    h.refresh();
                }
                self.page().refresh(cx);
            }
            KeyCode::Char('?') => self.open_help(cx),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        if y == 0 && (1..3).contains(&x) {
            cx.push(help::Palette::new(self.maximized));
            return;
        }
        if self.tab_area.height == 1 && y == self.tab_area.y {
            let mut cur = self.tab_area.x + 1;
            for (i, g) in self.table.groups.iter().enumerate() {
                let w = ui::sw(g.label) as u16 + 2;
                if x >= cur && x < cur + w {
                    if i != self.group {
                        let key = self.current[i];
                        self.show(key, cx);
                    }
                    return;
                }
                cur += w + 1;
            }
            return;
        }
        if self.nav_area.height == 1 && y == self.nav_area.y {
            let group = &self.table.groups[self.group];
            let mut cur = self.nav_area.x + 1;
            for s in group.subs.iter() {
                let w = ui::sw(s.label) as u16 + 2;
                if x >= cur && x < cur + w {
                    self.show(s.key, cx);
                    return;
                }
                cur += w + 2;
            }
            return;
        }
        self.page().click(x, y, double, cx);
    }

    fn wheel(&mut self, down: bool) {
        self.page().wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        let active = self.active();
        if let Some(h) = self.header.as_mut() {
            h.tick(active, cx);
        }
        if self.last_refresh.elapsed() >= Duration::from_secs(3) {
            self.last_refresh = Instant::now();
            self.page().refresh(cx);
        }
        for (_, page) in self.panes.iter_mut() {
            page.tick(cx);
        }
    }
}

impl Base for Board {
    /// 切到指定子页签（也接受旧的页签名），顶层页签一并切换。
    fn show(&mut self, key: &str, cx: &mut Cx) {
        let key = self.table.resolve(key);
        if key.is_empty() {
            return;
        }
        if self.guest && !self.owns(key) {
            cx.acts.push(Act::Leave(Leave { show: key.to_string(), ..Leave::code(code::SHOW) }));
            return;
        }
        let (gi, _) = self.table.group_of(key).unwrap();
        self.group = gi;
        self.current[gi] = key;
        self.activate(cx);
    }

    fn prev_tab(&mut self, cx: &mut Cx) {
        self.cycle(-1, cx);
    }

    fn command(&mut self, name: &str, cx: &mut Cx) -> bool {
        match name {
            "keys" => self.open_help(cx),
            "maximize" => self.maximized = true,
            "minimize" => self.maximized = false,
            _ => return false,
        }
        true
    }

    fn context(&self) -> Value {
        json!({
            "tabs": self.table.to_json(),
            "current": self.current_map(),
            "title": self.title,
            "header": self.header.as_ref().map(|h| h.text()),
            "maximized": self.maximized,
            "popup": popup(),
            "help": self.help_pages,
        })
    }

    fn returned(&mut self, leave: &Leave, cx: &mut Cx) {
        self.set_current(leave.current.iter().map(|(g, s)| (g.as_str(), s.as_str())));
        if let Some(on) = leave.maximized {
            self.maximized = on;
        }
        match leave.code {
            code::BACK => {
                let home = if self.home.is_empty() { self.table.groups[self.table.group_index(self.table.initial)].subs[0].key } else { self.home };
                self.show(home, cx);
            }
            code::PREV => self.cycle(-1, cx),
            code::NEXT => self.cycle(1, cx),
            code::SHOW if !self.table.resolve(&leave.show).is_empty() => self.show(&leave.show, cx),
            // 其他值：对方异常结束，留在这个页签显示错误页。
            _ => {}
        }
    }
}

impl Board {
    /// 启动参数：初始子页签与之后直接执行的操作。
    pub fn start(&mut self, tab: &str, then: &str, cx: &mut Cx) {
        if self.table.resolve(tab).is_empty() {
            self.activate(cx);
            return;
        }
        self.show(tab, cx);
        if !then.is_empty() {
            self.page().then(then, cx);
        }
    }
}

// ---- 通用弹层：只读文字 ----

/// 可拖选复制的文字弹层：顶部写明按键，↑↓/PgUp/PgDn 滚动，Esc 或 q 关闭（TextScreen）。
pub struct TextLayer {
    pub keys: String,
    pub body: ui::TextBox,
}

impl TextLayer {
    pub fn new(text: impl Into<String>, keys: impl Into<String>) -> TextLayer {
        let mut body = ui::TextBox::default();
        body.set(text);
        TextLayer { keys: keys.into(), body }
    }
}

impl Layer for TextLayer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let inner = ui::frame(buf, ui::centered(area, 96, 150, 90, 0));
        put(buf, inner.x, inner.y, &self.keys, ui::dim(), inner.width as usize);
        let body = Rect { y: inner.y + 1, height: inner.height.saturating_sub(1), ..inner };
        self.body.draw(buf, body, Style::default());
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
                cx.pop();
                true
            }
            _ => self.body.key(k),
        }
    }
    fn wheel(&mut self, down: bool) {
        self.body.wheel(down);
    }
}

// ---- 通用弹层：菜单 ----

pub type Chosen = Box<dyn FnOnce(String, &mut Cx)>;

/// 小菜单：↑↓/jk 选择，Enter 选定，Esc/q/← 取消；选定后先关闭自己再回调。
pub struct MenuLayer {
    pub menu: ui::Menu,
    pub hint: String,
    preview: String,
    on_pick: Option<Chosen>,
    area: Rect,
}

impl MenuLayer {
    pub fn new(items: Vec<ui::Item>, hint: impl Into<String>, on_pick: Chosen) -> MenuLayer {
        MenuLayer {
            menu: ui::Menu::new(items),
            hint: hint.into(),
            preview: String::new(),
            on_pick: Some(on_pick),
            area: Rect::default(),
        }
    }

    /// 在可选项上方显示按弹窗宽度换行的预览文字。
    pub fn with_preview(mut self, preview: String) -> Self {
        self.preview = preview;
        self
    }

    fn pick(&mut self, cx: &mut Cx) {
        let Some(key) = self.menu.current().map(str::to_string) else { return };
        cx.pop();
        if key == "cancel" {
            return;
        }
        if let Some(f) = self.on_pick.take() {
            f(key, cx);
        }
    }
}

impl Layer for MenuLayer {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let hints: Vec<&str> = if self.hint.is_empty() { vec![] } else { self.hint.split('\n').collect() };
        let popup = |height| ui::centered(area, 95, 110, 0, height);
        let preview = if self.preview.is_empty() {
            Vec::new()
        } else {
            // 左右边框和留白各占两列，按实际内容宽度换行。
            ui::wrap(&self.preview, usize::from(popup(0).width.saturating_sub(4)))
        };
        let height = (usize::from(self.menu.height()) + preview.len() + hints.len() + 4)
            .min(usize::from(area.height)) as u16;
        let rect = popup(height);
        let inner = ui::frame(buf, rect);
        let inner = Rect { y: inner.y + 1, height: inner.height.saturating_sub(2), ..inner };
        // 高度不足时优先保留操作项，鼠标定位也只使用操作项区域。
        let preview_rows = preview.len().min(usize::from(inner.height.saturating_sub(self.menu.height())));
        for (i, line) in preview.iter().take(preview_rows).enumerate() {
            put(buf, inner.x, inner.y + i as u16, line, ui::bold(), usize::from(inner.width));
        }
        let menu_area = Rect { y: inner.y + preview_rows as u16, height: inner.height - preview_rows as u16, ..inner };
        self.area = menu_area;
        self.menu.draw(buf, menu_area);
        let hint_rows = menu_area.height.saturating_sub(self.menu.height());
        for (i, line) in hints.iter().take(usize::from(hint_rows)).enumerate() {
            put(buf, menu_area.x, menu_area.y + self.menu.height() + i as u16, line, ui::dim(), usize::from(menu_area.width));
        }
    }
    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left => {
                cx.pop();
                true
            }
            KeyCode::Enter => {
                self.pick(cx);
                true
            }
            _ => self.menu.key(k),
        }
    }
    fn click(&mut self, _x: u16, y: u16, double: bool, cx: &mut Cx) {
        if let Some(i) = self.menu.row_at(self.area, y) {
            self.menu.cursor = i;
            if double {
                self.pick(cx);
            }
        }
    }
}

// ---- 后台任务 ----

/// 在线程里执行，结果经通道交回界面线程；界面在 tick 里收取。
pub struct Bg<T> {
    rx: std::sync::mpsc::Receiver<T>,
}

pub fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Bg<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    Bg { rx }
}

impl<T> Bg<T> {
    pub fn poll(&self) -> Option<T> {
        self.rx.try_recv().ok()
    }
}

/// 可多次发送进度的后台任务。
pub struct Stream<T> {
    rx: std::sync::mpsc::Receiver<T>,
}

pub fn stream<T: Send + 'static>(work: impl FnOnce(std::sync::mpsc::Sender<T>) + Send + 'static) -> Stream<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || work(tx));
    Stream { rx }
}

impl<T> Stream<T> {
    pub fn drain(&self) -> Vec<T> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static SEEN: RefCell<Vec<KeyCode>> = const { RefCell::new(Vec::new()) };
        static TYPING: Cell<bool> = const { Cell::new(false) };
    }

    /// 记录收到的按键；TYPING 为真时模拟输入框有焦点并吃掉按键。
    struct Probe;

    impl Layer for Probe {
        fn draw(&mut self, _buf: &mut Buffer, _area: Rect) {}
        fn key(&mut self, k: &KeyEvent, _cx: &mut Cx) -> bool {
            SEEN.with(|s| s.borrow_mut().push(k.code));
            TYPING.with(Cell::get)
        }
        fn typing(&self) -> bool {
            TYPING.with(Cell::get)
        }
    }

    impl Page for Probe {}

    fn probe(_pane: &str) -> Option<Box<dyn Page>> {
        Some(Box::new(Probe))
    }

    fn press(board: &mut Board, c: char) {
        board.key(&KeyEvent::from(KeyCode::Char(c)), &mut Cx::default());
    }

    fn seen() -> Vec<KeyCode> {
        SEEN.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }

    #[test]
    fn fullwidth_punct_maps_to_ascii() {
        for (from, to) in [('【', '['), ('「', '['), ('［', '['), ('】', ']'), ('」', ']'), ('］', ']'), ('｛', '{'), ('『', '{'), ('｝', '}'), ('』', '}')] {
            assert_eq!(ascii_punct(KeyCode::Char(from)), KeyCode::Char(to), "{from}");
        }
        assert_eq!(ascii_punct(KeyCode::Char('a')), KeyCode::Char('a'));
        assert_eq!(ascii_punct(KeyCode::Char('，')), KeyCode::Char('，'));
        assert_eq!(ascii_punct(KeyCode::Tab), KeyCode::Tab);
    }

    /// 中文标点模式下的 【】「」 也能切换子页签；输入框有焦点时原样交给页面。
    #[test]
    fn fullwidth_brackets_cycle_subtabs() {
        use tabs::{Group, sub};
        const TABLE: Table = Table {
            groups: &[
                Group { key: "tab-work", label: "会话", subs: &[sub("sessions", "会话", "pane-sessions", "")] },
                Group {
                    key: "tab-fleet",
                    label: "机器",
                    subs: &[sub("machines", "机器", "pane-machines", ""), sub("roles-matrix", "设备角色", "pane-roles", "matrix"), sub("roles-map", "功能对照", "pane-roles", "map"), sub("github", "GitHub", "pane-github", "")],
                },
            ],
            aliases: &[],
            initial: "tab-work",
        };
        let mut board = Board::new(&TABLE, probe, |_| true);
        board.start("machines", "", &mut Cx::default());
        for (c, want) in [('】', "roles-matrix"), ('」', "roles-map"), ('［', "roles-matrix"), ('【', "machines"), ('「', "github"), (']', "machines")] {
            press(&mut board, c);
            assert_eq!(board.active(), want, "按 {c}");
        }
        // 页面收到的也是半角符号（有页面用 { } 作按键）。
        seen();
        press(&mut board, '｛');
        press(&mut board, '』');
        assert_eq!(seen(), vec![KeyCode::Char('{'), KeyCode::Char('}')]);
        TYPING.with(|t| t.set(true));
        press(&mut board, '【');
        TYPING.with(|t| t.set(false));
        assert_eq!(board.active(), "machines");
        assert_eq!(seen(), vec![KeyCode::Char('【')]);
    }

    /// 扩展一侧：自己的子页签就地切换，其余的交还终端；核心一侧按交还的说明切换。
    #[test]
    fn guest_leaves_and_core_returns() {
        use tabs::{Group, sub};
        const TABLE: Table = Table {
            groups: &[
                Group { key: "tab-a", label: "甲", subs: &[sub("a1", "一", "pane-a", ""), sub("x1", "扩展一", "ext:x", "x1"), sub("x2", "扩展二", "ext:x", "x2")] },
                Group { key: "tab-b", label: "乙", subs: &[sub("b1", "乙一", "pane-b", "")] },
            ],
            aliases: &[],
            initial: "tab-a",
        };
        let mut core = Board::new(&TABLE, probe, |_| true);
        core.start("a1", "", &mut Cx::default());
        let mut guest = Board::guest(&TABLE, probe);
        guest.set_context(&core.context(), &[sub("x1", "", "mine", ""), sub("x2", "", "mine", "")]);
        guest.show("x1", &mut Cx::default());
        let leave = |board: &mut Board, code: KeyCode| {
            let mut cx = Cx::default();
            board.key(&KeyEvent::from(code), &mut cx);
            cx.acts.into_iter().find_map(|a| if let Act::Leave(l) = a { Some(l) } else { None })
        };
        assert_eq!(leave(&mut guest, KeyCode::Char(']')), None);
        assert_eq!(guest.active(), "x2");
        // 持有终端期间只更新健康栏，核心记着的旧位置不影响当前子页签。
        guest.set_context(&core.context(), &[]);
        assert_eq!(guest.active(), "x2");
        assert_eq!(leave(&mut guest, KeyCode::Tab), Some(Leave::code(code::NEXT)));
        let away = leave(&mut guest, KeyCode::Char(']')).unwrap();
        assert_eq!((away.code, away.show.as_str()), (code::SHOW, "a1"));
        core.returned(&Leave { current: guest.current_map(), ..Leave::code(code::NEXT) }, &mut Cx::default());
        assert_eq!(core.active(), "b1");
        core.cycle(-1, &mut Cx::default());
        assert_eq!(core.active(), "x2");
    }
}
