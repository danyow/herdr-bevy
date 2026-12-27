//! 登录页签：各设备的 SSH 登录次数与内存占用，只读取和提醒，不限制登录。
//! 数据由控制端守护进程定时读取；Enter 重新读取当前行，s 读取全部，y 复制行，Esc 返回。

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::ui::{self, Cell, cell};
use super::usage::{self, Sheet, c, level_style, usage_style};
use crate::config::{self, Fleet};
use crate::monitor::ago;
use crate::ssh_logins::{self as logins, Names, Row, Settings};

pub const KEYS: &str = "↑↓ 选择  Enter 重新读取当前行  s 读取全部  y 复制行  Esc 返回";
const COLS: [(&str, usize); 9] =
    [("设备", 20), ("今日登录", 9), ("近1小时", 8), ("今日失败", 9), ("sshd", 9), ("会话程序", 9), ("Percpu", 9), ("残留", 7), ("更新", 12)];

struct Data {
    fleet: Fleet,
    names: Names,
    at: f64,
    rows: Vec<Row>,
}

fn load() -> Result<Data, String> {
    let fleet = config::load_fleet()?;
    let (at, rows) = logins::load_state();
    Ok(Data { names: Names::load(&fleet), fleet, at, rows })
}

pub struct LoginsPage {
    sheet: Sheet,
    devices: Vec<String>,
    data: Option<Data>,
    error: String,
    busy: BTreeSet<String>,
    loading: Option<Bg<Result<Data, String>>>,
    jobs: Vec<Bg<(Vec<String>, String)>>,
}

/// 一行的单元格（设备名除外）。
fn cells(row: &Row, level: &str, busy: bool, now: f64) -> Vec<Cell> {
    if row.at == 0.0 {
        let mut out: Vec<Cell> = (0..7).map(|_| cell("")).collect();
        out.push(c(if busy { "读取中…".into() } else { row.error.clone() }, "dim"));
        return out;
    }
    let u = &row.usage;
    let known = row.log_error().is_empty();
    let login = |v: &serde_json::Value| if known { cell(logins::count(v)) } else { c("无数据", "dim") };
    let when = if busy {
        c("读取中…", "dim")
    } else if !row.error.is_empty() {
        c(format!("失败 {}", ago(now - row.checked)), "yellow")
    } else {
        c(ago(now - row.at), "dim")
    };
    vec![
        login(&u["today"]["ok"]),
        if known { ui::styled(logins::count(&u["hour"]["ok"]), usage_style(level)) } else { c("无数据", "dim") },
        login(&u["today"]["failed"]),
        cell(logins::bytes(row.memory("sshd"))),
        cell(logins::bytes(row.memory("programs"))),
        cell(logins::bytes(row.memory("percpu"))),
        cell(logins::count(&u["memory"]["dying"])),
        when,
    ]
}

impl LoginsPage {
    pub fn new() -> LoginsPage {
        LoginsPage { sheet: Sheet::new(KEYS, &COLS, 16), devices: vec![], data: None, error: String::new(), busy: BTreeSet::new(), loading: None, jobs: vec![] }
    }

    fn reload(&mut self) {
        if self.loading.is_none() {
            self.loading = Some(app::spawn(load));
        }
    }

    fn render(&mut self) {
        self.devices.clear();
        let (mut rows, mut details) = (Vec::new(), Vec::new());
        let now = usage::now();
        let mut status = self.error.clone();
        if let Some(d) = &self.data {
            let config: Settings = logins::settings(&d.fleet);
            for name in logins::targets(&d.fleet) {
                let title = d.fleet.host(&name).map_or_else(|| name.clone(), |n| n.display_name().to_string());
                let blank = Row { device: name.clone(), error: "还没有读取".into(), ..Row::default() };
                let row = d.rows.iter().find(|r| r.device == name).unwrap_or(&blank);
                let level = usage::level_of(logins::findings(row, &config, &d.names).iter().map(|(l, _)| *l));
                let mut line = vec![ui::styled(title.clone(), level_style(level))];
                line.extend(cells(row, level, self.busy.contains(&name), now));
                rows.push(line);
                details.push(logins::detail(&title, row, &config, &d.names, logins::TREND_DAYS).join("\n"));
                self.devices.push(name);
            }
            if status.is_empty() {
                status = if !config.enabled {
                    "定时读取已关闭（fleet.toml [ssh_logins] enabled = false），仍可按 s 手动读取".into()
                } else if d.at == 0.0 {
                    "还没有定时读取的结果，可按 s 立即读取；未安装的设备用 hb ssh logins <设备> --install".into()
                } else {
                    format!("最近读取：{}  同一密钥每小时超过 {} 次或 Percpu 超过 {}% 时提醒，不限制登录", ago(now - d.at), config.per_hour, config.percpu)
                };
            }
        }
        if !self.busy.is_empty() {
            status.push_str("  正在读取…");
        }
        self.sheet.status = vec![(status, ui::dim())];
        self.sheet.set_rows(rows, details);
    }

    fn sample(&mut self, names: Vec<String>) {
        let names: Vec<String> = names.into_iter().filter(|n| !self.busy.contains(n)).collect();
        if names.is_empty() {
            return;
        }
        self.busy.extend(names.iter().cloned());
        self.render();
        self.jobs.push(app::spawn(move || {
            let error = config::load_fleet().and_then(|fleet| logins::refresh(&fleet, &names)).err().unwrap_or_default();
            (names, error)
        }));
    }
}

impl Layer for LoginsPage {
    fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        self.sheet.draw(buf, area);
    }

    fn key(&mut self, k: &KeyEvent, cx: &mut Cx) -> bool {
        if self.sheet.table.key(k) {
            self.sheet.show_detail();
            return true;
        }
        if !(k.modifiers.is_empty() || k.modifiers == KeyModifiers::SHIFT) {
            return false;
        }
        match k.code {
            KeyCode::Enter => {
                if let Some(name) = self.devices.get(self.sheet.table.cursor).cloned() {
                    self.sample(vec![name]);
                }
            }
            KeyCode::Char('s') => self.sample(self.devices.clone()),
            KeyCode::Char('y') => {
                if let Some(cells) = self.sheet.row_cells() {
                    cx.copy(cells.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  "));
                    cx.notify("已复制当前行");
                }
            }
            KeyCode::Esc => cx.acts.push(Act::PrevTab),
            _ => return false,
        }
        true
    }

    fn click(&mut self, x: u16, y: u16, _double: bool, _cx: &mut Cx) {
        self.sheet.click(x, y);
    }

    fn wheel(&mut self, down: bool) {
        self.sheet.wheel(down);
    }

    /// 切走后也会调用：只收取结果，不发起读取。
    fn tick(&mut self, cx: &mut Cx) {
        if let Some(result) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            match result {
                Ok(d) => {
                    self.data = Some(d);
                    self.error.clear();
                }
                Err(e) => self.error = format!("读取失败：{e}"),
            }
            self.render();
        }
        let mut done = Vec::new();
        self.jobs.retain(|job| match job.poll() {
            Some(r) => {
                done.push(r);
                false
            }
            None => true,
        });
        for (names, error) in done {
            self.busy.retain(|n| !names.contains(n));
            if !error.is_empty() {
                cx.error(format!("SSH 登录统计读取失败：{error}"));
            }
            self.render();
            self.reload();
        }
    }
}

impl Page for LoginsPage {
    fn focus(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    /// 只重读本机的状态文件，不连接设备。
    fn refresh(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(LoginsPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_logins_are_marked() {
        let text = |row: &Row| cells(row, "", false, usage::now()).iter().map(|c| c.text.clone()).collect::<Vec<_>>();
        let usage = json!({"today": {"ok": 3, "failed": 1}, "hour": {"ok": 2}, "memory": {"sshd": 2000000, "dying": 7}});
        let row = logins::sample_row("vc", usage.as_object().unwrap().clone());
        assert_eq!(&text(&row)[..3], ["3", "2", "1"]);
        assert_eq!(text(&row)[6], "7");
        let row = logins::sample_row("vb", json!({"log_error": "x", "today": {"ok": 0}}).as_object().unwrap().clone());
        assert_eq!(&text(&row)[..3], ["无数据", "无数据", "无数据"]);
        let row = Row { error: "未安装".into(), ..Row::default() };
        assert_eq!(text(&row)[7], "未安装");
    }
}
