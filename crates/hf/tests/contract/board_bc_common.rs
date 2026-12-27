//! 看板 B、C 两组约定测试（board_b_*.rs、board_c.rs）共用的私有设施。
//!
//! 包括 BoardCase（沙盒、记账的 hc、
//! 剪贴板桩、在伪终端里打开看板）、inside、table_rows；另加用例数据读取、轮询等待与 git 调用。

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::harness::{Sandbox, data_dir, hf_bin, hf_version, squash};
use crate::ptyscreen::Pty;

pub const COLS: u16 = 160;
pub const ROWS: u16 = 45;

/// 记账的 hc：ls 没有终端；run 返回固定地址；其余失败。
pub const RECORDING_HC: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HB_STATE_DIR/hc.log"
case "$1" in
ls) echo '{"terminals": []}';;
machine) echo '{"machines": []}';;
run) echo '{"address": "t-9"}';;
*) exit 1;;
esac
"#;
/// 本机剪贴板工具的桩：记下收到的文字。
pub const FAKE_WL_COPY: &str = "#!/bin/sh\ncat > \"$HB_STATE_DIR/clipboard.txt\"\n";

/// 读取 cases/<名>.json（桩数据）。
pub fn cases(name: &str) -> &'static Value {
    static B: OnceLock<Value> = OnceLock::new();
    static C: OnceLock<Value> = OnceLock::new();
    let cell = match name {
        "board_b" => &B,
        "board_c" => &C,
        _ => panic!("未知用例文件 {name}"),
    };
    cell.get_or_init(|| {
        let path = data_dir().join("cases").join(format!("{name}.json"));
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    })
}

pub fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("不是字符串：{v}"))
}

pub fn strs(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

/// 把导出的文件表写进沙盒（相对 root；`bin/` 下设为可执行；`{version}` 换成被测程序的版本号）。
pub fn write_files(b: &Sandbox, files: &Value) {
    for (rel, content) in files.as_object().unwrap() {
        b.write(rel, &s(content).replace("{version}", &hf_version()));
    }
}

/// 弹层边框之间的文字；没有边框时原样返回（边框字符换成空格）。
pub fn inside(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let marks: Vec<usize> = chars.iter().enumerate().filter(|(_, c)| matches!(c, '┃' | '█')).map(|(i, _)| i).collect();
    if marks.len() >= 2 {
        return chars[marks[0] + 1..marks[marks.len() - 1]].iter().collect();
    }
    line.chars().map(|c| if matches!(c, '┃' | '█' | '▌' | '▏') { ' ' } else { c }).collect()
}

/// 目录占用随文件系统不同，大小一律折成 <S>（前面不是字母数字下划线或点，后面不是字母数字下划线）。
fn size_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?[KMG]").unwrap());
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        if before.is_some_and(|c| word(c) || c == '.') || after.is_some_and(word) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str("<S>");
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// 表头之后到第一个空行（或边框）之间的行，空白折叠；只取弹层边框内的文字。
pub fn table_rows(text: &str, header: &str) -> Vec<String> {
    let mut out = vec![];
    let mut started = false;
    for line in text.split('\n').map(inside) {
        if !started {
            started = line.contains(header);
            continue;
        }
        let t = line.trim();
        if t.is_empty() || t.starts_with(['─', '━', '▄', '┗']) {
            break;
        }
        out.push(size_neutral(&squash(&line)));
    }
    out
}

/// 轮询直到条件成立或超时，返回最后一次的结果。
pub fn poll(timeout: f64, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn sleep(secs: f64) {
    std::thread::sleep(Duration::from_secs_f64(secs));
}

/// 等 OSC 52 条数达到 count，返回全部。
pub fn wait_osc(p: &Pty, count: usize, timeout: f64) -> Vec<String> {
    poll(timeout, || p.osc52().len() >= count);
    p.osc52()
}

/// 看板用例的沙盒：记账的 hc 与剪贴板桩。
pub struct Board {
    pub b: Sandbox,
}

impl Board {
    pub fn new() -> Self {
        let b = Sandbox::new();
        b.write("bin/hc", RECORDING_HC);
        b.write("bin/wl-copy", FAKE_WL_COPY);
        Self { b }
    }

    /// 不加 hc 与剪贴板桩的沙盒。
    pub fn bare() -> Self {
        Self { b: Sandbox::new() }
    }

    /// 被测输出 → 快照：沙盒路径、被测程序路径与版本号换成占位符（对 JSON 里的全部字符串）。
    pub fn neutral(&self, v: &Value) -> Value {
        serde_json::from_str(&self.b.normalize(&serde_json::to_string(v).unwrap())).unwrap()
    }

    /// 在伪终端中打开被测程序（160×45）。
    pub fn open(&self, argv: &[&str], env: &[(&str, &str)]) -> Pty {
        self.open_sized(argv, env, COLS, ROWS)
    }

    pub fn open_sized(&self, argv: &[&str], env: &[(&str, &str)], cols: u16, rows: u16) -> Pty {
        let mut full = self.b.env.clone();
        full.insert("TERM".into(), "xterm-256color".into());
        full.insert("COLORTERM".into(), "truecolor".into());
        for (k, v) in env {
            full.insert(k.to_string(), v.to_string());
        }
        let bin = hf_bin();
        let mut cmd = vec![bin.as_str()];
        cmd.extend_from_slice(argv);
        Pty::spawn_sized(&cmd, &full, &self.b.home, cols, rows)
    }

    /// 读沙盒内文件（相对 root），不存在时为空串。
    pub fn text(&self, rel: &str) -> String {
        self.b.read(rel).unwrap_or_default()
    }

    pub fn fleet_path(&self) -> std::path::PathBuf {
        self.b.config.join("fleet/fleet.toml")
    }

    pub fn append_fleet(&self, extra: &str) {
        let path = self.fleet_path();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text + extra).unwrap();
    }
}

/// 在 dir 里运行 git（固定作者与时间），失败时 panic；返回 stdout。
pub fn git(dir: &Path, args: &[&str], env: &BTreeMap<String, String>) -> String {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args);
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@x"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@x"),
    ] {
        c.env(k, v);
    }
    c.envs(env);
    let out = c.output().expect("无法运行 git");
    assert!(out.status.success(), "git {args:?} 失败：{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 本机有没有某个命令。
pub fn have(cmd: &str) -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| !d.is_empty() && Path::new(d).join(cmd).is_file())
}

/// 被测程序是不是本机可执行文件（ELF），而不是脚本。
pub fn native_binary() -> bool {
    std::fs::read(hf_bin()).map(|b| b.starts_with(b"\x7fELF")).unwrap_or(false)
}

/// 当前 Unix 时间（秒）。
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// UTC 时间 `%Y-%m-%dT%H:%M:%SZ`。
pub fn iso(at: f64) -> String {
    let secs = at.floor() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // 公历换算（Howard Hinnant 的 civil_from_days）。
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}
