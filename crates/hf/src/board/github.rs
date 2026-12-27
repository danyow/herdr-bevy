//! 机器 › GitHub 页签：各设备 gh 的登录账号、令牌有效性、实际权限范围与过期时间，容器缩进在宿主机下。
//! 数据来自 `hb gh status` 的缓存 github.json；Enter 重新检查当前设备，s 检查全部，y 复制行，Y 复制全部，Esc 返回。
//! 打开页签时缓存缺失或超过一小时，自动检查全部设备。

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

use super::app::{self, Act, Bg, Cx, Layer, Page};
use super::ui::{self, cell};
use super::usage::{self, Sheet, c, level_style, usage_style};
use super::usage_monitor::{alias, title};
use crate::config::{self, Fleet};
use crate::gh_status::{self, Row, assess, expiry_text, kind_label, scopes_text, source_text};
use crate::monitor::ago;

pub const KEYS: &str = "↑↓ 选择  Enter 重新检查当前设备  s 检查全部  y 复制行  Y 复制全部  Esc 返回";
const COLS: [(&str, usize); 8] =
    [("设备", 24), ("gh", 9), ("账号", 12), ("状态", 14), ("权限范围", 36), ("过期", 18), ("凭据", 10), ("检查", 12)];
/// 缓存超过这么多秒时，打开页签自动重新检查。
const STALE: f64 = 3600.0;

struct Data {
    fleet: Option<Fleet>,
    at: f64,
    rows: Vec<Row>,
    error: String,
}

fn load() -> Data {
    match config::load_fleet() {
        Ok(fleet) => {
            let (at, rows) = gh_status::load_state();
            Data { fleet: Some(fleet), at, rows, error: String::new() }
        }
        Err(e) => Data { fleet: None, at: 0.0, rows: vec![], error: e },
    }
}

pub struct GithubPage {
    sheet: Sheet,
    names: Vec<String>,
    data: Data,
    busy: BTreeSet<String>,
    loading: Option<Bg<Data>>,
    again: bool,
    /// 本次打开后是否已按缓存新旧决定过自动检查。
    checked_stale: bool,
    jobs: Vec<Bg<(Vec<String>, String)>>,
}

impl GithubPage {
    pub fn new() -> GithubPage {
        let mut sheet = Sheet::new(KEYS, &COLS, 12);
        sheet.ellipsis = vec![4];
        GithubPage {
            sheet,
            names: vec![],
            data: Data { fleet: None, at: 0.0, rows: vec![], error: String::new() },
            busy: BTreeSet::new(),
            loading: None,
            again: false,
            checked_stale: false,
            jobs: vec![],
        }
    }

    /// 后台读取缓存，不连接设备。
    fn reload(&mut self) {
        if self.loading.is_some() {
            self.again = true;
            return;
        }
        self.loading = Some(app::spawn(load));
    }

    fn status(&mut self) {
        let d = &self.data;
        let mut text = if !d.error.is_empty() {
            format!("读取失败：{}", d.error)
        } else if d.at == 0.0 {
            "还没有检查结果，按 s 检查全部设备（命令行：hb gh status）".to_string()
        } else {
            format!("最近检查：{}  令牌在 {} 天内过期时提醒", ago(usage::now() - d.at), gh_status::EXPIRE_WARN_DAYS)
        };
        if !self.busy.is_empty() {
            text.push_str("  正在检查…");
        }
        let mut spans = vec![(text, ui::dim())];
        if d.at != 0.0 && d.error.is_empty() {
            spans.extend(usage::legend(
                "    状态：",
                [("green", "正常".into()), ("yellow", "需要关注".into()), ("bold red", "需要处理".into())],
            ));
        }
        self.sheet.status = spans;
    }

    fn render(&mut self) {
        self.status();
        self.names.clear();
        let Some(fleet) = self.data.fleet.as_ref() else {
            self.sheet.set_rows(vec![], vec![]);
            return;
        };
        let now = usage::now();
        let parents = crate::topology::parents(fleet);
        let order: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).collect();
        let key = |name: &str| order.iter().position(|n| n == name).unwrap_or(usize::MAX);
        let mut rows = Vec::new();
        let mut details = Vec::new();
        for (name, prefix) in crate::topology::tree_rows(&order, &parents, key) {
            let title = title(fleet, &parents, &name);
            let heading = if alias(fleet, &name) == name { title.clone() } else { format!("{title}（{name}）") };
            self.names.push(name.clone());
            let busy = self.busy.contains(&name);
            let Some(row) = self.data.rows.iter().find(|r| r.device == name) else {
                let note = if busy { "检查中…" } else { "还没有检查" };
                let mut cells = vec![cell(format!("{prefix}{title}"))];
                cells.extend((0..6).map(|_| cell("")));
                cells.push(c(note, "dim"));
                rows.push(cells);
                details.push(format!("{heading}\n{note}"));
                continue;
            };
            let (level, state, _) = assess(row, now);
            let missing = row.path.is_empty() && row.error.is_empty();
            let state_cell = if level.is_empty() { c(state, "dim") } else { ui::styled(state, usage_style(level)) };
            let when = if busy { c("检查中…", "dim") } else { c(ago(now - row.checked), "dim") };
            rows.push(vec![
                ui::styled(format!("{prefix}{title}"), level_style(level)),
                if missing { cell("") } else { cell(row.version.clone()) },
                cell(row.login.clone()),
                state_cell,
                cell(scopes_text(row)),
                cell(expiry_text(row, now)),
                cell(source_text(&row.source)),
                when,
            ]);
            details.push(detail(&heading, row, now));
        }
        self.sheet.set_rows(rows, details);
    }

    fn check(&mut self, names: Vec<String>) {
        let names: Vec<String> = names.into_iter().filter(|n| !self.busy.contains(n)).collect();
        if names.is_empty() {
            return;
        }
        self.busy.extend(names.iter().cloned());
        self.render();
        let wanted = names.clone();
        self.jobs.push(app::spawn(move || {
            let error = match config::load_fleet() {
                Ok(fleet) => gh_status::refresh(&fleet, &wanted).err().unwrap_or_default(),
                Err(e) => e,
            };
            (wanted, error)
        }));
    }

    fn copy_row(&self, cx: &mut Cx) {
        let Some(mut cells) = self.sheet.row_cells() else { return };
        cells[0] = cells[0].trim_start_matches(['│', '├', '└', '─', ' ']).to_string();
        cx.copy(cells.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  "));
        cx.notify("已复制当前行");
    }

    fn copy_all(&self, cx: &mut Cx) {
        let lines: Vec<String> = self
            .sheet
            .table
            .rows
            .iter()
            .map(|r| {
                let mut cells: Vec<String> = r.iter().map(|c| c.text.clone()).collect();
                cells[0] = cells[0].trim_start_matches(['│', '├', '└', '─', ' ']).to_string();
                cells.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  ")
            })
            .collect();
        cx.copy(lines.join("\n"));
        cx.notify(format!("已复制 {} 行", lines.len()));
    }
}

/// 详情区：状态与建议、gh 位置、令牌种类与凭据、权限范围、过期、在线验证，以及 gh auth status 原文。
fn detail(heading: &str, row: &Row, now: f64) -> String {
    let (level, state, hint) = assess(row, now);
    let mut lines = vec![format!("{heading}  检查于 {}{}", ago(now - row.checked), if row.has_role { "  有 github-cli 角色" } else { "" })];
    lines.push(if hint.is_empty() { format!("状态：{state}") } else { format!("状态：{state}  [{}] {hint}", usage::level_word(level)) });
    if !row.error.is_empty() || row.path.is_empty() {
        return lines.join("\n");
    }
    lines.push(format!("gh：{}  版本 {}", row.path, row.version));
    let mut token = vec![];
    if !kind_label(&row.kind).is_empty() {
        token.push(kind_label(&row.kind).to_string());
    }
    if !row.source.is_empty() {
        token.push(format!("凭据 {}", source_text(&row.source)));
    }
    if !row.protocol.is_empty() {
        token.push(format!("git 协议 {}", row.protocol));
    }
    if !token.is_empty() {
        lines.push(format!("令牌：{}", token.join("  ")));
    }
    let scopes = scopes_text(row);
    if !scopes.is_empty() {
        let recorded = row.status_scopes.join(", ");
        let note = if row.scopes.is_some() && !recorded.is_empty() && recorded != scopes { format!("（gh 本地记录：{recorded}）") } else { String::new() };
        lines.push(format!("权限范围：{scopes}{note}"));
    }
    let expiry = expiry_text(row, now);
    if !expiry.is_empty() {
        lines.push(format!("过期：{expiry}"));
    }
    match row.api.as_str() {
        "ok" => lines.push("在线验证：通过（GET /user）".into()),
        "invalid" => lines.push("在线验证：GitHub 拒绝了令牌（401）".into()),
        "error" => lines.push(format!("在线验证：失败，{}", row.api_error)),
        _ => {}
    }
    if !row.status_text.is_empty() {
        lines.push("gh auth status：".into());
        lines.extend(row.status_text.iter().map(|l| format!("  {}", l.trim_end())));
    }
    lines.join("\n")
}

impl Layer for GithubPage {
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
                if let Some(name) = self.names.get(self.sheet.table.cursor).cloned() {
                    self.check(vec![name]);
                }
            }
            KeyCode::Char('s') => self.check(self.names.clone()),
            KeyCode::Char('y') => self.copy_row(cx),
            KeyCode::Char('Y') => self.copy_all(cx),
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

    fn tick(&mut self, cx: &mut Cx) {
        if let Some(data) = self.loading.as_ref().and_then(Bg::poll) {
            self.loading = None;
            self.data = data;
            self.render();
            if !std::mem::replace(&mut self.checked_stale, true)
                && self.data.error.is_empty()
                && usage::now() - self.data.at > STALE
            {
                self.check(self.names.clone());
            }
            if std::mem::take(&mut self.again) {
                self.reload();
            }
        }
        let mut done = Vec::new();
        self.jobs.retain(|job| match job.poll() {
            Some(result) => {
                done.push(result);
                false
            }
            None => true,
        });
        for (names, error) in done {
            for n in &names {
                self.busy.remove(n);
            }
            if !error.is_empty() {
                cx.error(error);
            }
            self.reload();
        }
    }
}

impl Page for GithubPage {
    fn focus(&mut self, _cx: &mut Cx) {
        self.checked_stale = false;
        self.reload();
    }
    fn refresh(&mut self, _cx: &mut Cx) {
        self.reload();
    }
    fn keys(&self) -> String {
        KEYS.into()
    }
}

pub fn page() -> Box<dyn Page> {
    Box::new(GithubPage::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::app::Host;
    use crate::board::select::screen_text;

    fn fixture() -> GithubPage {
        let raw = config::parse_text(
            "[nodes.ctl-linux]\nuser = \"a\"\nroles = [\"github-cli\"]\n[nodes.mac]\nuser = \"a\"\n[nodes.box]\nuser = \"a\"\n\
             [node_aliases]\nctl-linux = \"ctl\"\n[container_hosts]\nbox = \"ctl-linux\"\n",
        )
        .unwrap();
        let fleet = config::parse_fleet(raw, false).unwrap();
        let now = usage::now();
        let ok = "gh\t/usr/bin/gh\nversion\t2.100.0\nkind\toauth\nstatus\tgithub.com\n\
                  status\t  ✓ Logged in to github.com account alice (keyring)\nstatus\t  - Active account: true\n\
                  status\t  - Token scopes: 'gist', 'repo'\napi_rc\t0\napi_status\tHTTP/2.0 200 OK\n\
                  header\tX-Oauth-Scopes: gist, repo\nlogin\talice\n";
        let invalid = "gh\t/usr/bin/gh\nversion\t2.90.0\nkind\toauth\nstatus\tgithub.com\n\
                       status\t  ✓ Logged in to github.com account alice (keyring)\nstatus\t  - Active account: true\n\
                       api_rc\t1\napi_status\tHTTP/2.0 401 Unauthorized\napi_error\tgh: Bad credentials (HTTP 401)\n";
        let mut page = GithubPage::new();
        page.checked_stale = true;
        page.data = Data {
            fleet: Some(fleet),
            at: now - 5.0,
            rows: vec![
                gh_status::parse("ctl-linux", ok, now - 5.0, true),
                gh_status::parse("mac", invalid, now - 5.0, false),
                gh_status::parse("box", "gh\t\n", now - 5.0, false),
            ],
            error: String::new(),
        };
        page.render();
        page
    }

    #[test]
    fn host_shows_states_and_details() {
        fn factory(pane: &str) -> Option<Box<dyn Page>> {
            (pane == "pane-github").then(|| Box::new(fixture()) as Box<dyn Page>)
        }
        let mut board = crate::board::new_board(factory, |p| p == "pane-github");
        let mut cx = Cx::default();
        board.start("github", "", &mut cx);
        let mut host = Host::new(Box::new(board));
        host.apply_start(cx);
        let draw = |host: &mut Host| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 160, 34));
            host.draw(&mut buf);
            screen_text(&buf)
        };
        let text = draw(&mut host);
        assert!(text.contains("机器    设备角色    功能对照    残留盘点    GitHub"), "{text}");
        assert!(text.contains(KEYS), "{text}");
        assert!(text.contains("状态：正常 需要关注 需要处理"), "{text}");
        assert!(text.contains("2.100.0"), "{text}");
        assert!(text.contains("gist, repo"), "{text}");
        assert!(text.contains("不过期"), "{text}");
        assert!(text.contains("└─ box（容器）"), "{text}");
        assert!(text.contains("令牌：OAuth 令牌（gh 登录）  凭据 密钥环"), "{text}");
        assert!(text.contains("在线验证：通过（GET /user）"), "{text}");
        // 下一行是 box（树里紧跟宿主机），再下一行是令牌失效的 mac。
        host.key(KeyEvent::from(KeyCode::Down));
        assert!(draw(&mut host).contains("状态：未安装"));
        host.key(KeyEvent::from(KeyCode::Down));
        let text = draw(&mut host);
        assert!(text.contains("令牌失效"), "{text}");
        assert!(text.contains("在 mac 上运行 gh auth login -h github.com（由人完成）"), "{text}");
        host.key(KeyEvent::from(KeyCode::Esc));
        assert!(!draw(&mut host).contains("在线验证"));
    }
}
