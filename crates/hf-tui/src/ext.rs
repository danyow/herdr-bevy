//! 扩展一侧的页签程序：一次看板期间常驻，按控制通道接管和交还终端。
//!
//! 扩展在 `board --tab <页签>` 里调用 `run`，只需给出自己的子页签和页面构造函数；标题行、健康栏、页签栏、
//! 帮助、拖选复制都由本库绘制。没有控制通道时（直接在终端里运行）按“以退出码结束”的方式工作。

use std::cell::RefCell;
use std::io;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Duration;

use ratatui::crossterm::event::EnableMouseCapture;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::enable_raw_mode;
use serde_json::Value;

use crate::app::{Act, Base, Board, Cx, Factory, Header, Host, Level, Page, drop_pending, fresh_terminal};
use crate::control::{Channel, Got, Leave, ToCore, ToExt, code};
use crate::tabs::{Group, SubTab, Table, leak};

/// 核心传来的健康栏文字。
struct Line(Rc<RefCell<String>>);

impl Header for Line {
    fn text(&self) -> String {
        self.0.borrow().clone()
    }
    fn tick(&mut self, _active: &str, _cx: &mut Cx) {}
}

/// 运行扩展的页签，返回进程退出码。
///
/// own 的 key、label 与清单一致；pane 是扩展内部的组件名（不能为空），同一组件的多个视图用 mode 区分。
pub fn run(own: &'static [SubTab], factory: Factory, tab: &str) -> i32 {
    let done = match Channel::from_env() {
        Some(channel) => Guest::new(own, factory, channel).serve(),
        None => alone(own, factory, tab),
    };
    done.unwrap_or_else(|e| {
        eprintln!("看板页签出错：{e}");
        1
    })
}

/// 共享外框数据、由本进程绘制的看板。
struct Guest {
    host: Host,
    board: Shared,
    /// 健康栏文字。
    line: Rc<RefCell<String>>,
    own: &'static [SubTab],
    channel: Channel,
    context: Value,
}

// Host 只认 `Base`，这里需要在运行中改外框内容，所以把看板放在共享单元里。
type Shared = Rc<RefCell<Board>>;

struct Frame(Shared);

impl crate::app::Layer for Frame {
    fn draw(&mut self, buf: &mut ratatui::buffer::Buffer, area: ratatui::layout::Rect) {
        self.0.borrow_mut().draw(buf, area)
    }
    fn key(&mut self, k: &ratatui::crossterm::event::KeyEvent, cx: &mut Cx) -> bool {
        self.0.borrow_mut().key(k, cx)
    }
    fn click(&mut self, x: u16, y: u16, double: bool, cx: &mut Cx) {
        self.0.borrow_mut().click(x, y, double, cx)
    }
    fn wheel(&mut self, down: bool) {
        self.0.borrow_mut().wheel(down)
    }
    fn tick(&mut self, cx: &mut Cx) {
        self.0.borrow_mut().tick(cx)
    }
    fn typing(&self) -> bool {
        self.0.borrow().typing()
    }
}

impl Base for Frame {
    fn show(&mut self, key: &str, cx: &mut Cx) {
        self.0.borrow_mut().show(key, cx)
    }
    fn prev_tab(&mut self, cx: &mut Cx) {
        self.0.borrow_mut().prev_tab(cx)
    }
    fn command(&mut self, name: &str, cx: &mut Cx) -> bool {
        self.0.borrow_mut().command(name, cx)
    }
}

impl Guest {
    fn new(own: &'static [SubTab], factory: Factory, channel: Channel) -> Guest {
        let table: &'static Table = Box::leak(Box::new(Table { groups: &[], aliases: &[], initial: "" }));
        let shared: Shared = Rc::new(RefCell::new(Board::guest(table, factory)));
        Guest { host: Host::new(Box::new(Frame(shared.clone()))), board: shared, line: Rc::default(), own, channel, context: Value::Null }
    }

    fn apply_context(&mut self, context: Value) {
        if context == self.context {
            return;
        }
        let mut board = self.board.borrow_mut();
        board.set_context(&context, self.own);
        match context["header"].as_str() {
            Some(text) => {
                *self.line.borrow_mut() = text.to_string();
                board.header = Some(Box::new(Line(self.line.clone())));
            }
            None => board.header = None,
        }
        if context["popup"] == true {
            crate::app::set_popup();
        }
        drop(board);
        self.context = context;
    }

    /// 常驻循环：没有终端时收取后台任务的结果，把通知转给核心。
    fn serve(mut self) -> io::Result<i32> {
        loop {
            match self.channel.recv::<ToExt>(Duration::from_millis(100)) {
                Some(Got::Msg(ToExt::Show { tab, context })) => {
                    self.apply_context(context);
                    self.board.borrow_mut().set_place(&self.context);
                    let mut cx = Cx::default();
                    cx.acts.push(Act::Show(tab));
                    self.host.apply_start(cx);
                    match self.foreground()? {
                        Some(leave) => {
                            if self.channel.send(&ToCore::Leave(leave)).is_err() {
                                return Ok(0);
                            }
                        }
                        None => return Ok(0),
                    }
                }
                Some(Got::Msg(ToExt::Context { context })) => self.apply_context(context),
                Some(Got::Msg(ToExt::Quit) | Got::Closed) => return Ok(0),
                None => {}
            }
            // 还没显示过页签时没有页面，也就没有后台任务。
            if self.context.is_null() {
                continue;
            }
            self.host.tick_background();
            for note in std::mem::take(&mut self.host.notes) {
                let level = match note.level {
                    Level::Info => "info",
                    Level::Warn => "warn",
                    Level::Error => "error",
                };
                if self.channel.send(&ToCore::Notify { level: level.into(), text: note.text }).is_err() {
                    return Ok(0);
                }
            }
        }
    }

    /// 持有终端，直到需要交还（Some）或核心要求退出（None）。
    fn foreground(&mut self) -> io::Result<Option<Leave>> {
        enable_raw_mode()?;
        crate::hangup::watch();
        execute!(io::stdout(), EnableMouseCapture)?;
        let mut terminal = fresh_terminal()?;
        self.host.exit = false;
        loop {
            loop {
                match self.channel.recv::<ToExt>(Duration::ZERO) {
                    Some(Got::Msg(ToExt::Context { context })) => self.apply_context(context),
                    Some(Got::Msg(ToExt::Quit) | Got::Closed) => return Ok(None),
                    Some(Got::Msg(ToExt::Show { tab, .. })) => {
                        let mut cx = Cx::default();
                        cx.acts.push(Act::Show(tab));
                        self.host.apply_start(cx);
                    }
                    None => break,
                }
            }
            if self.host.leave.is_none() && !self.host.exit {
                self.host.tick();
            }
            if self.host.exit {
                self.host.leave = Some(Leave::code(code::QUIT));
            }
            if let Some(mut leave) = self.host.leave.take() {
                // 复制请求可能与离开在同一轮产生，先写完再交还。
                self.host.paint_osc()?;
                drop_pending()?;
                self.host.sel.clear();
                let board = self.board.borrow();
                leave.current = board.current_map();
                leave.maximized = Some(board.maximized);
                return Ok(Some(leave));
            }
            self.host.paint(&mut terminal)?;
            self.wait_input()?;
        }
    }

    /// 等键盘或控制通道，任一有动静就返回。
    fn wait_input(&mut self) -> io::Result<()> {
        // crossterm 可能已经读进了事件，先看一眼再等。
        self.host.read_events(Duration::ZERO)?;
        if self.host.leave.is_some() || self.host.exit {
            return Ok(());
        }
        let mut fds = [
            libc::pollfd { fd: io::stdin().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.channel.raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // 被信号打断（如窗口大小变化）同样返回，由下一轮重画。
        unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
        if fds[0].revents != 0 {
            self.host.read_events(Duration::ZERO)?;
        }
        Ok(())
    }
}

/// 没有控制通道：独占终端运行，离开时以退出码说明去向，细节写进 `HB_EXT_RESULT`。
fn alone(own: &'static [SubTab], factory: Factory, tab: &str) -> io::Result<i32> {
    let table: &'static Table = Box::leak(Box::new(Table {
        groups: Box::leak(Box::new([Group { key: "tab-ext", label: leak("扩展"), subs: own }])),
        aliases: &[],
        initial: "tab-ext",
    }));
    let mut board = Board::guest(table, factory);
    board.title = "扩展页签".into();
    let mut cx = Cx::default();
    board.start(tab, "", &mut cx);
    let mut host = Host::new(Box::new(board));
    host.apply_start(cx);
    host.run_mut()?;
    // 没有交还说明时就是按 q 退出。
    let leave = host.leave.take().unwrap_or(Leave::code(code::QUIT));
    if let Some(path) = std::env::var_os("HB_EXT_RESULT") {
        std::fs::write(path, serde_json::to_vec(&leave)?)?;
    }
    Ok(leave.code)
}

/// 只有一个组件时的页面构造。
pub fn boxed(page: impl Page + 'static) -> Option<Box<dyn Page>> {
    Some(Box::new(page))
}
