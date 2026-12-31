//! 在伪终端里运行交互程序，并用一个最小的终端模拟器还原屏幕文字。
//!
//! 看板的约定测试用它驱动按键、发送 SGR 鼠标序列，读取屏幕上的文字与程序发出的 OSC 52 剪贴板请求。
//! 模拟器只实现 ratatui/crossterm 用到的那部分控制序列：光标定位、清屏清行、字符宽度；
//! 颜色等样式只记录“反显”，用于判断当前选中的行。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use unicode_width::UnicodeWidthChar;

fn char_width(ch: char) -> usize {
    if matches!(ch, '\u{200b}' | '\u{200d}' | '\u{fe0f}') {
        return 0;
    }
    ch.width().unwrap_or(0)
}

/// 字符网格：每格 (字符, 反显)；宽字符占两格，第二格为空串。
pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    grid: Vec<Vec<(String, bool)>>,
    x: usize,
    y: usize,
    reverse: bool,
    saved: (usize, usize),
    pub osc52: Vec<String>,
    pub osc: Vec<String>,
    pending: Vec<u8>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            grid: vec![vec![(" ".into(), false); cols]; rows],
            x: 0,
            y: 0,
            reverse: false,
            saved: (0, 0),
            osc52: vec![],
            osc: vec![],
            pending: vec![],
        }
    }

    // ---- 解析 ----

    pub fn feed(&mut self, data: &[u8]) {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(data);
        // 末尾不完整的 UTF-8 留到下次。
        let valid = match std::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => bytes.len(),
        };
        let tail = bytes.split_off(valid);
        let text: Vec<char> = String::from_utf8_lossy(&bytes).chars().collect();
        let mut i = 0;
        let n = text.len();
        while i < n {
            let ch = text[i];
            if ch == '\x1b' {
                match self.escape(&text, i) {
                    None => {
                        // 序列不完整，留到下次
                        let rest: String = text[i..].iter().collect();
                        self.pending = rest.into_bytes();
                        self.pending.extend_from_slice(&tail);
                        return;
                    }
                    Some(end) => {
                        i = end;
                        continue;
                    }
                }
            }
            match ch {
                '\r' => self.x = 0,
                '\n' => self.y = (self.y + 1).min(self.rows - 1),
                '\x08' => self.x = self.x.saturating_sub(1),
                '\t' => self.x = ((self.x / 8 + 1) * 8).min(self.cols - 1),
                c if c >= ' ' && c != '\x7f' => self.put(c),
                _ => {}
            }
            i += 1;
        }
        self.pending = tail;
    }

    fn escape(&mut self, text: &[char], i: usize) -> Option<usize> {
        if i + 1 >= text.len() {
            return None;
        }
        let kind = text[i + 1];
        match kind {
            '[' => {
                // CSI：参数 [0-?]*，中间 [ -/]*，结束 [@-~]
                let mut j = i + 2;
                let start = j;
                while j < text.len() && ('0'..='?').contains(&text[j]) {
                    j += 1;
                }
                let params: String = text[start..j].iter().collect();
                while j < text.len() && (' '..='/').contains(&text[j]) {
                    j += 1;
                }
                if j >= text.len() {
                    return if text.len() - i < 64 { None } else { Some(i + 2) };
                }
                if !('@'..='~').contains(&text[j]) {
                    return Some(i + 2);
                }
                self.csi(&params, text[j]);
                Some(j + 1)
            }
            ']' | 'P' | 'X' | '^' | '_' => {
                // OSC / DCS 等字符串序列，以 BEL 或 ST 结束
                let mut j = i + 2;
                while j < text.len() {
                    if text[j] == '\x07' {
                        self.string(kind, &text[i + 2..j]);
                        return Some(j + 1);
                    }
                    if text[j] == '\x1b' && j + 1 < text.len() && text[j + 1] == '\\' {
                        self.string(kind, &text[i + 2..j]);
                        return Some(j + 2);
                    }
                    j += 1;
                }
                None
            }
            '(' | ')' | '*' | '+' => (i + 2 < text.len()).then_some(i + 3),
            '7' => {
                self.saved = (self.x, self.y);
                Some(i + 2)
            }
            '8' => {
                (self.x, self.y) = self.saved;
                Some(i + 2)
            }
            _ => Some(i + 2),
        }
    }

    fn string(&mut self, kind: char, body: &[char]) {
        if kind != ']' {
            return;
        }
        let body: String = body.iter().collect();
        if let Some(rest) = body.strip_prefix("52;") {
            let payload = rest.split_once(';').map(|(_, p)| p).unwrap_or(rest);
            match base64::engine::general_purpose::STANDARD.decode(payload) {
                Ok(b) => self.osc52.push(String::from_utf8_lossy(&b).into_owned()),
                Err(_) => self.osc52.push("<无效>".into()),
            }
        }
        self.osc.push(body);
    }

    fn csi(&mut self, params: &str, fin: char) {
        // 个人选择器退出后组合面板再次进入备用屏，终端会清掉上一屏。
        if params == "?1049" && fin == 'h' {
            self.csi("2", 'J');
            self.csi("", 'H');
            return;
        }
        if params.starts_with(['?', '>', '<', '=']) {
            return;
        }
        let nums: Vec<usize> =
            if params.is_empty() { vec![] } else { params.split(';').map(|p| p.parse().unwrap_or(0)).collect() };
        let arg = |k: usize, default: usize| nums.get(k).copied().filter(|v| *v != 0).unwrap_or(default);
        let (cols, rows) = (self.cols, self.rows);
        match fin {
            'H' | 'f' => {
                self.y = (arg(0, 1) - 1).min(rows - 1);
                self.x = (arg(1, 1) - 1).min(cols - 1);
            }
            'A' => self.y = self.y.saturating_sub(arg(0, 1)),
            'B' => self.y = (self.y + arg(0, 1)).min(rows - 1),
            'C' => self.x = (self.x + arg(0, 1)).min(cols - 1),
            'D' => self.x = self.x.saturating_sub(arg(0, 1)),
            'G' => self.x = (arg(0, 1) - 1).min(cols - 1),
            'd' => self.y = (arg(0, 1) - 1).min(rows - 1),
            'J' => match arg(0, 0) {
                0 => {
                    self.clear_line(self.y, self.x, cols);
                    for y in self.y + 1..rows {
                        self.clear_line(y, 0, cols);
                    }
                }
                1 => {
                    for y in 0..self.y {
                        self.clear_line(y, 0, cols);
                    }
                    self.clear_line(self.y, 0, self.x + 1);
                }
                _ => {
                    for y in 0..rows {
                        self.clear_line(y, 0, cols);
                    }
                }
            },
            'K' => {
                let (start, stop) = match arg(0, 0) {
                    0 => (self.x, cols),
                    1 => (0, self.x + 1),
                    _ => (0, cols),
                };
                self.clear_line(self.y, start, stop);
            }
            'X' => self.clear_line(self.y, self.x, (self.x + arg(0, 1)).min(cols)),
            'm' => {
                let codes = if nums.is_empty() { vec![0] } else { nums.clone() };
                let mut k = 0;
                while k < codes.len() {
                    match codes[k] {
                        0 => self.reverse = false,
                        7 => self.reverse = true,
                        27 => self.reverse = false,
                        38 | 48 | 58 => k += if codes.get(k + 1) == Some(&2) { 4 } else { 2 },
                        _ => {}
                    }
                    k += 1;
                }
            }
            _ => {}
        }
    }

    fn clear_line(&mut self, y: usize, start: usize, stop: usize) {
        let row = &mut self.grid[y];
        for cell in row.iter_mut().take(stop.min(self.cols)).skip(start) {
            *cell = (" ".into(), false);
        }
    }

    fn put(&mut self, ch: char) {
        let w = char_width(ch);
        if w == 0 {
            return;
        }
        if self.x + w > self.cols {
            self.x = self.cols - w;
        }
        let (x, cols, rev) = (self.x, self.cols, self.reverse);
        let row = &mut self.grid[self.y];
        // 覆盖宽字符的一半时，把另一半也清掉
        if row[x].0.is_empty() && x > 0 {
            row[x - 1] = (" ".into(), false);
        }
        row[x] = (ch.to_string(), rev);
        if w == 2 && x + 1 < cols {
            row[x + 1] = (String::new(), rev);
        }
        // 新字符之后若是被覆盖的旧宽字符留下的后半格，清成空格
        if x + w < cols && row[x + w].0.is_empty() {
            row[x + w] = (" ".into(), false);
        }
        self.x = if x + w < cols { x + w } else { cols - 1 };
    }

    // ---- 读取 ----

    pub fn line(&self, y: usize) -> String {
        self.grid[y].iter().map(|(c, _)| c.as_str()).collect::<String>().trim_end().to_string()
    }

    pub fn lines(&self) -> Vec<String> {
        (0..self.rows).map(|y| self.line(y)).collect()
    }

    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    pub fn reversed_text(&self, y: usize) -> String {
        self.grid[y].iter().filter(|(_, r)| *r).map(|(c, _)| c.as_str()).collect::<String>().trim().to_string()
    }

    /// 返回文字所在的 (列, 行)，列按显示宽度计。
    pub fn find(&self, needle: &str) -> Option<(usize, usize)> {
        for (y, cells) in self.grid.iter().enumerate() {
            let mut text = String::new();
            let mut cols = vec![];
            for (x, (c, _)) in cells.iter().enumerate() {
                if !c.is_empty() {
                    text.push_str(c);
                    cols.push(x);
                }
            }
            if let Some(byte) = text.find(needle) {
                let k = text[..byte].chars().count();
                return Some((cols[k], y));
            }
        }
        None
    }
}

struct Shared {
    screen: Screen,
    raw: Vec<u8>,
}

/// 在伪终端中运行命令；后台线程持续读取输出并更新屏幕。
pub struct Pty {
    shared: Arc<Mutex<Shared>>,
    master: File,
    child: Child,
    size: (u16, u16),
    reader: Option<std::thread::JoinHandle<()>>,
    closing: Arc<std::sync::atomic::AtomicBool>,
}

fn set_size(fd: i32, rows: u16, cols: u16) {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

impl Pty {
    pub fn spawn(argv: &[&str], env: &BTreeMap<String, String>, cwd: &Path) -> Self {
        Self::spawn_sized(argv, env, cwd, 160, 45)
    }

    pub fn spawn_sized(argv: &[&str], env: &BTreeMap<String, String>, cwd: &Path, cols: u16, rows: u16) -> Self {
        let (mut master, mut slave) = (0, 0);
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(rc, 0, "openpty 失败");
        // 并行测试同时启动的子进程不能继承主端，否则这里关闭后终端仍算连着。
        for fd in [master, slave] {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        set_size(slave, rows, cols);
        let slave_fd = unsafe { OwnedFd::from_raw_fd(slave) };
        crate::attach::prepare(env.get("HB_CONFIG_DIR").map(std::ffi::OsStr::new));
        let mut cmd = Command::new(argv[0]);
        cmd.args(&argv[1..]).env_clear().envs(env).current_dir(cwd);
        cmd.stdin(Stdio::from(slave_fd.try_clone().unwrap()));
        cmd.stdout(Stdio::from(slave_fd.try_clone().unwrap()));
        cmd.stderr(Stdio::from(slave_fd.try_clone().unwrap()));
        let master_raw = master;
        unsafe {
            cmd.pre_exec(move || {
                libc::close(master_raw);
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap_or_else(|e| panic!("无法在伪终端中启动 {argv:?}：{e}"));
        drop(slave_fd);
        drop(cmd);
        let master = unsafe { File::from_raw_fd(master) };
        let shared = Arc::new(Mutex::new(Shared { screen: Screen::new(cols as usize, rows as usize), raw: vec![] }));
        let mut reader_file = master.try_clone().unwrap();
        let s = shared.clone();
        let closing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = closing.clone();
        let reader = std::thread::spawn(move || {
            use std::os::fd::AsRawFd;
            let mut buf = [0u8; 65536];
            loop {
                let mut p = libc::pollfd { fd: reader_file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                let ready = unsafe { libc::poll(&mut p, 1, 200) } > 0;
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                if !ready {
                    continue;
                }
                match reader_file.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut g = s.lock().unwrap();
                        g.raw.extend_from_slice(&buf[..n]);
                        g.screen.feed(&buf[..n]);
                    }
                }
            }
        });
        Self { shared, master, child, size: (rows, cols), reader: Some(reader), closing }
    }

    /// 断开终端：关闭主端，像终端窗口消失一样。之后不能再发按键。
    pub fn hang_up(&mut self) {
        // 读线程也持有主端，先让它退出：换成 /dev/null 后关闭原描述符。
        self.closing.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
        self.master = File::options().read(true).write(true).open("/dev/null").unwrap();
    }

    pub fn send(&mut self, data: impl AsRef<[u8]>, pause: f64) {
        self.master.write_all(data.as_ref()).unwrap();
        std::thread::sleep(Duration::from_secs_f64(pause));
    }

    /// 发送按键：名字见 [`key_bytes`]，其他原样发送。
    pub fn key(&mut self, name: &str) {
        self.key_pause(name, 0.25);
    }

    pub fn key_pause(&mut self, name: &str, pause: f64) {
        let data = key_bytes(name).unwrap_or(name).to_string();
        self.send(data, pause);
    }

    pub fn text(&self) -> String {
        self.shared.lock().unwrap().screen.text()
    }

    pub fn lines(&self) -> Vec<String> {
        self.shared.lock().unwrap().screen.lines()
    }

    pub fn reversed_text(&self, y: usize) -> String {
        self.shared.lock().unwrap().screen.reversed_text(y)
    }

    pub fn raw(&self) -> Vec<u8> {
        self.shared.lock().unwrap().raw.clone()
    }

    /// 等屏幕包含文字（状态行可能折行：也接受空白折叠后的匹配）；超时 panic 并附上当前屏幕。
    pub fn wait(&self, needle: &str) -> String {
        self.wait_timeout(needle, 15.0)
    }

    pub fn wait_timeout(&self, needle: &str, timeout: f64) -> String {
        let squashed = super::harness::squash(needle);
        self.wait_for(&format!("{needle:?}"), |t| t.contains(needle) || super::harness::squash(t).contains(&squashed), timeout)
    }

    /// 等屏幕满足条件；`what` 只用于超时报错。
    pub fn wait_for(&self, what: &str, check: impl Fn(&str) -> bool, timeout: f64) -> String {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            let text = self.text();
            if check(&text) {
                // 条件满足后再等输出稳定：慢机器上界面会分几次画完，紧接着发的按键或鼠标事件可能被吞掉。
                self.settle_with(0.3, 3.0);
                let now = self.text();
                return if check(&now) { now } else { text };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("等待屏幕超时：{what}\n{}", self.text());
    }

    /// 等输出停止变化。
    pub fn settle(&self) -> String {
        self.settle_with(0.4, 8.0)
    }

    pub fn settle_with(&self, quiet: f64, timeout: f64) -> String {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let (mut last, mut since) = (usize::MAX, Instant::now());
        while Instant::now() < deadline {
            let size = self.shared.lock().unwrap().raw.len();
            if size != last {
                (last, since) = (size, Instant::now());
            } else if since.elapsed().as_secs_f64() >= quiet {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.text()
    }

    pub fn find(&self, needle: &str) -> Option<(usize, usize)> {
        self.shared.lock().unwrap().screen.find(needle)
    }

    pub fn osc52(&self) -> Vec<String> {
        self.shared.lock().unwrap().screen.osc52.clone()
    }

    pub fn osc(&self) -> Vec<String> {
        self.shared.lock().unwrap().screen.osc.clone()
    }

    /// SGR 鼠标：左键在 start 按下，移动到 end 后松开（坐标从 0 开始）。
    pub fn drag(&mut self, start: (usize, usize), end: (usize, usize), release: bool) {
        let ((x0, y0), (x1, y1)) = (start, end);
        self.send(format!("\x1b[<0;{};{}M", x0 + 1, y0 + 1), 0.05);
        let steps = (x1.abs_diff(x0) / 4).max(1) as i64;
        for k in 1..=steps {
            let x = x0 as i64 + (x1 as i64 - x0 as i64) * k / steps;
            let y = y0 as i64 + (y1 as i64 - y0 as i64) * k / steps;
            self.send(format!("\x1b[<32;{};{}M", x + 1, y + 1), 0.03);
        }
        if release {
            self.send(format!("\x1b[<0;{};{}m", x1 + 1, y1 + 1), 0.3);
        }
    }

    pub fn click(&mut self, pos: (usize, usize)) {
        let (x, y) = pos;
        self.send(format!("\x1b[<0;{};{}M", x + 1, y + 1), 0.05);
        self.send(format!("\x1b[<0;{};{}m", x + 1, y + 1), 0.3);
    }

    /// 等进程退出，返回退出码；超时返回 None。
    pub fn exited(&mut self, timeout: f64) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if let Some(s) = self.child.try_wait().unwrap() {
                use std::os::unix::process::ExitStatusExt;
                return Some(s.code().unwrap_or_else(|| -s.signal().unwrap_or(0)));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// 改一下窗口大小再改回，发 SIGWINCH 促使程序整屏重画。
    pub fn redraw(&mut self) {
        let (rows, cols) = self.size;
        for c in [cols - 1, cols] {
            set_size(self.master.as_raw_fd(), rows, c);
            unsafe {
                libc::killpg(self.child.id() as i32, libc::SIGWINCH);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let pg = self.child.id() as i32;
            unsafe {
                libc::killpg(pg, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(50));
            }
            if self.child.try_wait().ok().flatten().is_none() {
                unsafe {
                    libc::killpg(pg, libc::SIGKILL);
                }
                let _ = self.child.wait();
            }
        }
        // 关闭主端后读线程会读到 EOF 或错误退出；不等它，避免被仍持有从端的孙进程卡住。
        drop(self.reader.take());
    }
}

/// 按键名 → 发送的字节。
pub fn key_bytes(name: &str) -> Option<&'static str> {
    Some(match name {
        "tab" => "\t",
        "shift+tab" => "\x1b[Z",
        "enter" => "\r",
        "escape" => "\x1b",
        "space" => " ",
        "up" => "\x1b[A",
        "down" => "\x1b[B",
        "right" => "\x1b[C",
        "left" => "\x1b[D",
        "pageup" => "\x1b[5~",
        "pagedown" => "\x1b[6~",
        "home" => "\x1b[H",
        "end" => "\x1b[F",
        "ctrl+c" => "\x03",
        "backspace" => "\x7f",
        _ => return None,
    })
}
