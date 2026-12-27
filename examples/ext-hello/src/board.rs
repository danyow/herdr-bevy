//! 示例页签：上方输入框，下方列表。标题行、页签栏、帮助、拖选复制都由 hf-tui 处理。

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use hf_ext_sdk::env::Env;
use hf_tui::app::{self, Bg, Cx, Layer, Page};
use hf_tui::tabs::{SubTab, sub};
use hf_tui::ui;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;

const TABS: &[SubTab] = &[sub("hello", "问候", "main", "")];
const KEYS: &str = "↑↓ 选择  / 输入名字  y 复制行  w 后台写入  m 打开机器页  X 模拟崩溃  Esc 返回";

/// 后台写入的结果放在这里。
static STATE: OnceLock<PathBuf> = OnceLock::new();

pub fn run(env: &Env, tab: &str) -> i32 {
    if let Ok(dir) = env.own_state() {
        let _ = STATE.set(dir);
    }
    hf_tui::ext::run(TABS, |_| hf_tui::ext::boxed(Hello::new()), tab)
}

struct Hello {
    names: Vec<String>,
    table: ui::Table,
    input: ui::Input,
    editing: bool,
    job: Option<Bg<Result<(), String>>>,
}

impl Hello {
    fn new() -> Hello {
        let mut page = Hello {
            names: vec!["alice".into(), "vps-east".into(), "ctl-a".into()],
            table: ui::Table::new(ui::columns(&[("名字", 16), ("问候", 32)])),
            input: ui::Input::default(),
            editing: false,
            job: None,
        };
        page.fill();
        page
    }

    fn fill(&mut self) {
        self.table.set_rows(self.names.iter().map(|n| vec![ui::cell(n), ui::cell(format!("你好，{n}"))]).collect());
    }
}

/// 写操作放在后台线程：切走页签后进程仍在，操作继续，结果以通知显示。
fn slow_write() -> Result<(), String> {
    std::thread::sleep(Duration::from_secs(1));
    let dir = STATE.get().ok_or("没有状态目录")?;
    std::fs::write(dir.join("written"), "完成").map_err(|e| e.to_string())
}

impl Layer for Hello {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        ui::put(buf, area.x, area.y, KEYS, ui::dim(), area.width as usize);
        let input = Rect { y: area.y + 1, height: 3.min(area.height.saturating_sub(1)), ..area };
        self.input.draw(buf, input, if self.editing { "输入名字，Enter 加入" } else { "按 / 输入名字" });
        let top = input.bottom();
        self.table.draw(buf, Rect { y: top, height: area.bottom().saturating_sub(top), ..area });
        if self.names.is_empty() {
            ui::put(buf, area.x, top, "还没有名字", Style::default(), area.width as usize);
        }
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.editing {
            match k.code {
                KeyCode::Esc => self.editing = false,
                KeyCode::Enter => {
                    let name = self.input.value.trim().to_string();
                    if !name.is_empty() {
                        self.names.push(name);
                        self.fill();
                        self.table.move_to(self.names.len() - 1);
                    }
                    self.input.set("");
                    self.editing = false;
                }
                _ => {
                    self.input.key(k);
                }
            }
            return true;
        }
        match k.code {
            KeyCode::Char('/') => self.editing = true,
            KeyCode::Char('y') => {
                if let Some(name) = self.names.get(self.table.cursor) {
                    cx.copy(format!("你好，{name}"));
                    cx.notify("已复制当前行");
                }
            }
            KeyCode::Char('w') if self.job.is_none() => {
                self.job = Some(app::spawn(slow_write));
                cx.notify("开始写入");
            }
            KeyCode::Char('m') => cx.show("machines"),
            KeyCode::Char('X') => {
                eprintln!("示例扩展按 X 模拟崩溃");
                std::process::exit(3);
            }
            KeyCode::Esc => cx.back(),
            _ => return self.table.key(k),
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        if let Some(row) = self.table.row_at(x, y) {
            self.table.move_to(row);
        }
    }

    fn wheel(&mut self, down: bool) {
        self.table.wheel(down);
    }

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(done) = self.job.as_ref().and_then(Bg::poll) {
            self.job = None;
            match done {
                Ok(()) => cx.notify("后台写入完成"),
                Err(e) => cx.error(e),
            }
        }
    }

    fn typing(&self) -> bool {
        self.editing
    }
}

impl Page for Hello {
    fn keys(&self) -> String {
        KEYS.into()
    }
}
