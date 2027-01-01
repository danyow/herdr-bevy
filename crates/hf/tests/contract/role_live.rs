//! 约定：角色在线核对。
//!
//! - 角色在线核对：沙盒里用假的 ssh、tailscale、systemctl、cat 代替设备：ssh 按远端命令回放 DERP 服务与证书名、
//!   EasyTier 服务与对端表、Docker 容器与 systemd 单元状态的回复，并把每次远程调用
//!   （主机与命令首行）记入 home/tick-calls。比较 `hb role check/audit/plan/patrol` 的 stdout、stderr、退出码、
//!   排序后的远程调用与 patrol.json（时间抹平）；另以 `HB_DAEMON_TICK=patrol hb daemon` 比较守护进程的巡检。
//! - 设了 tailnet_via 的手机订阅与局域网网关（clash compose/publish/gateways），比较输出与沙盒里的全部文件。
//!
//! 用例在 cases/role_live.json，期望值在 golden/snapshots/role_live*.json。守护进程巡检的私有实现见 [`run_tick`]
//! （不起假 SSH 服务和假 Mihomo）。

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, hf_bin, run_command};
use crate::replay::{Cases, check, expand_content, git_with, has_git, par_map, path_key, prepare, py_dumps, read_or, refs, rel_files, sort_keys, write_exec_file};
use crate::replay::{Case, load_cases};

fn at_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""at": [0-9.e+]+"#).unwrap()).replace_all(text, "\"at\": 0").into_owned()
}

fn sorted_lines(b: &Sandbox, rel: &str) -> Vec<String> {
    let mut lines: Vec<String> = read_or(b, rel, "").lines().map(str::to_string).collect();
    lines.sort();
    lines
}

/// 角色核对的一次运行：(退出码, stdout, stderr, 排序后的远程调用, patrol.json)。
fn run_role(case: &Case) -> (i32, String, String, Vec<String>, String) {
    let b = Sandbox::new();
    prepare(&b, &case.files);
    let mut c = b.command(&hf_bin(), &refs(&case.argv), &[]);
    let out = run_command(&mut c, None, Duration::from_secs(120));
    let state = b.read("state/patrol.json").map(|t| at_neutral(&t)).unwrap_or_default();
    (
        out.code,
        at_neutral(&b.normalize(&out.stdout)),
        argparse_neutral(&b.normalize(&out.stderr)),
        sorted_lines(&b, "home/tick-calls"),
        state,
    )
}

#[test]
fn role_live() {
    let cases = load_cases(&Cases::load("role_live"), "cases");
    let results = par_map(&cases, run_role);
    let mut snap = Snapshots::open("role_live");
    for (case, (code, out, err, calls, state)) in cases.iter().zip(results) {
        check(&mut snap, &case.title, json!([code, out, err, calls, state]));
    }
    snap.finish();
}

/// EasyTier 的 stun 写成数字时报错退出；只比较退出码、stdout、调用与报错的说明。
#[test]
fn role_live_crash() {
    let cases = load_cases(&Cases::load("role_live"), "crash_cases");
    let mut snap = Snapshots::open("role_live_crash");
    for case in &cases {
        let (code, out, err, calls, _) = run_role(case);
        let last = err.trim().lines().last().unwrap_or("").to_string();
        let last = last.split_once(": ").map_or(last.clone(), |(_, r)| r.to_string());
        check(&mut snap, &case.title, json!([code, out, calls, last]));
    }
    snap.finish();
}

// ---- clash compose/publish/gateways ----

/// traceback 随安装路径和版本变化，只保留异常所在的最后一行。
fn clash_traceback(text: &str) -> String {
    let mark = "Traceback (most recent call last):\n";
    let Some(i) = text.find(mark) else { return text.to_string() };
    let tail = &text[i + mark.len()..];
    format!("{}<traceback>\n{}\n", &text[..i], tail.trim_end_matches('\n').lines().last().unwrap_or(""))
}

fn mode_of(path: &Path) -> String {
    format!("0o{:o}", fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0))
}

fn set_time(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    let t = libc::timeval { tv_sec: 1700000000, tv_usec: 500000 };
    unsafe {
        libc::utimes(c.as_ptr(), [t, t].as_ptr());
    }
}

/// 退出码、输出，以及 home、config、state 下全部文件（路径、权限、内容）与 state/clash 下目录的权限。
fn clash_run(case: &Case) -> Value {
    static PULLED: OnceLock<Regex> = OnceLock::new();
    static FETCHED: OnceLock<Regex> = OnceLock::new();
    let b = Sandbox::new();
    prepare(&b, &case.files);
    let backups = b.state.join("clash/backups");
    let mut stack = vec![backups];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            set_time(&e.path());
            if e.path().is_dir() {
                stack.push(e.path());
            }
        }
    }
    // 记录里有文件权限：权限位不随宿主的 umask 变化，预置文件与被测程序都按 umask 022。
    let mut stack = vec![b.root.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(meta) = fs::symlink_metadata(e.path()) else { continue };
            if meta.is_dir() {
                stack.push(e.path());
            }
            if !meta.file_type().is_symlink() {
                let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(meta.permissions().mode() & 0o7755));
            }
        }
    }
    let mut c = b.command(&hf_bin(), &refs(&case.argv), &[]);
    unsafe {
        c.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    let out = run_command(&mut c, None, Duration::from_secs(60));
    let pulled = PULLED.get_or_init(|| Regex::new(r#""pulled": [0-9.e+]+"#).unwrap());
    let fetched = FETCHED.get_or_init(|| Regex::new(r#""fetched_at": [0-9.e+]+"#).unwrap());
    let mut snapshot: Vec<(String, String, String)> = vec![];
    for root in ["home", "config", "state"] {
        for rel in all_files(&b, root) {
            let name = rel.rsplit('/').next().unwrap();
            if name == "forward.jsonl" || name.ends_with(".lock") {
                continue;
            }
            if case.title.contains("转交") && rel == "home/tick-calls" {
                // 这类用例读取状态的次数不固定，不比较调用记录。
                continue;
            }
            let path = b.root.join(&rel);
            let text = b.normalize(&String::from_utf8_lossy(&fs::read(&path).unwrap_or_default()));
            // 订阅元数据里的 fetched_at 是准备文件时的当前时间。
            let text = fetched.replace_all(&pulled.replace_all(&text, "\"pulled\": 0"), "\"fetched_at\": <时间>").into_owned();
            snapshot.push((rel, mode_of(&path), text));
        }
    }
    snapshot.sort();
    let mut modes: Vec<(String, String)> = vec![];
    let mut stack = vec![b.state.join("clash")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                modes.push((e.path().strip_prefix(&b.root).unwrap().display().to_string(), mode_of(&e.path())));
                stack.push(e.path());
            }
        }
    }
    modes.sort_by_key(|(rel, _)| path_key(rel));
    let stderr = clash_traceback(&argparse_neutral(&b.normalize(&out.stderr)));
    json!([out.code, b.normalize(&out.stdout), stderr, snapshot, modes])
}

/// `dir` 下全部文件（含 .git 目录里的）。
fn all_files(b: &Sandbox, dir: &str) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![b.root.join(dir)];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                out.push(p.strip_prefix(&b.root).unwrap().display().to_string());
            }
        }
    }
    out
}

#[test]
fn role_live_clash() {
    let cases = load_cases(&Cases::load("role_live"), "clash_cases");
    let results = par_map(&cases, clash_run);
    let mut snap = Snapshots::open("role_live_clash");
    for (case, record) in cases.iter().zip(results) {
        check(&mut snap, &case.title, record);
    }
    snap.finish();
}

// ---- 守护进程巡检 ----

const CONTROLLER: &str = "name = \"ctl-linux\"\ncontroller = true\n";
/// 记账的 hc：只认 exec（远端命令），其余失败。
const TICK_HC: &str = r#"#!/bin/sh
echo "hc $*" | head -n 1 | cut -c1-600 >> "$HOME/tick-calls"
case "$1 $2" in
  "machine ls") echo '{"machines": []}'; exit 0 ;;
esac
echo "contract stub: hc $*" >&2
exit 127
"#;
const FAIL: &str = "#!/bin/sh\nexit 1\n";
/// 角色在线核对用 `pgrep -f …/h[bf] daemon` 判断守护进程。巡检本就在守护进程里执行，固定回答“在运行”，不看宿主进程。
const PGREP: &str = "#!/bin/sh\ncase \"$*\" in *'h[bf] daemon'*) exit 0;; esac\nexec /usr/bin/pgrep \"$@\"\n";
const GATEWAY: &str = "[nodes.ctl-linux]\ntailnet_gateway = { address = \"{address}\" }\n";

/// 被测程序是脚本时，由它的解释器执行的定时任务脚本（脚本实现没有 HB_DAEMON_TICK）。
const REF_TICK: &str = r#"
import sys
from hf.util import setup_logging, log
setup_logging(len(sys.argv) > 2)
name = sys.argv[1]
if name == 'patrol':
    from hb import patrol
    patrol.tick()
else:
    raise SystemExit('约定测试只用到 patrol')
"#;

/// 被测程序是脚本时，返回首行 shebang 里的解释器；否则为 None。
pub fn ref_python() -> Option<String> {
    let text = fs::read(hf_bin()).ok()?;
    let first = String::from_utf8_lossy(text.split(|c| *c == b'\n').next()?).to_string();
    let interp = first.strip_prefix("#!")?.trim().to_string();
    interp.contains("python").then_some(interp)
}

fn bwrap() -> Option<String> {
    static B: OnceLock<Option<String>> = OnceLock::new();
    B.get_or_init(|| {
        let path = std::env::var("PATH").unwrap_or_default();
        let bin = path.split(':').map(|d| Path::new(d).join("bwrap")).find(|p| p.is_file())?.display().to_string();
        let mut c = std::process::Command::new(&bin);
        c.args(["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--tmpfs", "/run", "true"]);
        let out = run_command(&mut c, None, Duration::from_secs(20));
        (out.code == 0).then_some(bin)
    })
    .clone()
}

fn log_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} (\w+) hb: (.*)$").unwrap())
}

/// 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
fn traceback_line(stderr: &str) -> String {
    let mark = "Traceback (most recent call last)";
    let last = stderr.trim().lines().last().unwrap_or("");
    let Some(i) = stderr.find(mark) else { return stderr.to_string() };
    if log_line().is_match(last) {
        return stderr.to_string();
    }
    let tail_last = stderr[i + mark.len()..].trim().lines().last().unwrap_or("");
    format!("{}hb: {}\n", &stderr[..i], tail_last.split_once(": ").map_or(tail_last, |(_, r)| r))
}

fn scrub_text(text: &str) -> String {
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        vec![
            (
                Regex::new(
                    r#""(at|updated_at|retry_at|last_attempt|applied_at|checked|ts|queued_at|time|next_attempt|repaired_at|fetched_at|pulled)": [0-9.e+]+"#,
                )
                .unwrap(),
                "\"$1\": <时间>",
            ),
            (Regex::new(r#""probed_at": "\d{4}-\d\d-\d\dT[^"]*""#).unwrap(), "\"probed_at\": \"<T>\""),
            (Regex::new(r#""backup": "[^"]*""#).unwrap(), "\"backup\": \"<备份>\""),
            (Regex::new(r#""head": "[0-9a-f]{40}""#).unwrap(), "\"head\": \"<提交>\""),
            (Regex::new(r"(/backups/ctl-linux/)\d+").unwrap(), "${1}<N>"),
        ]
    });
    let mut text = text.to_string();
    for (re, rep) in res {
        text = re.replace_all(&text, *rep).into_owned();
    }
    text
}

/// routes.json：测得的延迟随运行变化，只保留是否可达。
fn scrub_routes(text: &str) -> String {
    let Ok(mut data) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    if let Some(m) = data.as_object_mut() {
        for entry in m.values_mut() {
            let Some(e) = entry.as_object_mut() else { continue };
            if e.contains_key("checked") {
                e.insert("checked".into(), json!("<时间>"));
            }
            if let Some(h) = e.get_mut("history").and_then(Value::as_object_mut) {
                for hist in h.values_mut() {
                    if let Some(a) = hist.as_array_mut() {
                        for v in a.iter_mut() {
                            if !v.is_null() {
                                *v = json!("<ms>");
                            }
                        }
                    }
                }
            }
        }
    }
    py_dumps(&sort_keys(&data))
}

fn unport(text: &str, ports: &[(String, String)]) -> String {
    let mut text = text.to_string();
    for (key, value) in ports {
        text = Regex::new(&format!(r"\b{value}\b")).unwrap().replace_all(&text, key.as_str()).into_owned();
    }
    text
}

/// 状态目录与配置目录下的文件（不含 .git、锁文件与转发日志），时间戳与测得的延迟抹平。
fn tick_files(b: &Sandbox, ports: &[(String, String)]) -> Vec<(String, String)> {
    let mut rels = rel_files(b, "state");
    rels.extend(rel_files(b, "config"));
    rels.sort_by_key(|r| path_key(r));
    let mut out = vec![];
    for rel in rels {
        let name = rel.rsplit('/').next().unwrap();
        if name.ends_with(".lock") || name == "forward.jsonl" {
            continue;
        }
        let text = String::from_utf8_lossy(&fs::read(b.root.join(&rel)).unwrap_or_default()).into_owned();
        // 被测程序的路径可能写成 -c（以解释器的 -c 运行时），写进 shell.sh 等处的 hb 路径抹平。
        let text = unport(&b.normalize(&text).replace("<SANDBOX>/home/-c", "<HB_BIN>"), ports);
        let text = if name == "routes.json" { scrub_routes(&text) } else { scrub_text(&text) };
        out.push((rel, text));
    }
    out
}

/// 以 `HB_DAEMON_TICK=<名字> hb daemon` 单独运行一次定时任务，返回
/// [退出码, 日志, 报错, 标准输出, 本机调用, HTTP 请求, 配置提交, 文件]。
pub fn run_tick(name: &str, files: &[(String, String)], env: &[(String, String)]) -> Vec<Value> {
    let b = Sandbox::new();
    let fleet_text = read_or(&b, "config/fleet/fleet.toml", "");
    let closed = crate::harness::closed_port().to_string();
    let mut layout: Vec<(String, String)> = [
        ("config/node.toml", CONTROLLER),
        ("bin/hc", TICK_HC),
        ("bin/sudo", FAIL),
        ("bin/nmcli", FAIL),
        ("bin/resolvectl", FAIL),
        ("bin/pgrep", PGREP),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    for (rel, content) in files {
        layout.retain(|(r, _)| r != rel);
        layout.push((rel.clone(), content.clone()));
    }
    let values = [
        ("{root}", b.root_str()),
        ("{fleet}", fleet_text.clone()),
        ("{closed}", closed.clone()),
        ("{sshd}", "1".into()),
        ("{http}", "1".into()),
    ];
    let gateway = Regex::new(r"\{gateway:([^}]*)\}").unwrap();
    let mut prepared = vec![];
    for (rel, content) in layout {
        if content.starts_with("{stub:") {
            prepared.push((rel, content));
            continue;
        }
        let mut text = expand_content(&content);
        for (k, v) in &values {
            text = text.replace(k, v);
        }
        let text = gateway
            .replace_all(&text, |c: &regex::Captures| fleet_text.replacen("[nodes.ctl-linux]\n", &GATEWAY.replace("{address}", &c[1]), 1))
            .into_owned();
        prepared.push((rel, text));
    }
    prepare(&b, &prepared);
    let mut full: Vec<(String, String)> = env.to_vec();
    if env.iter().any(|(k, _)| k == "HB_TICK_GIT") {
        for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-qm", "init"]] {
            tick_git(&b, env, args);
        }
    }
    let bin = hf_bin();
    let mut argv: Vec<String> = match ref_python() {
        Some(python) => vec![python, "-c".into(), REF_TICK.into(), name.into()],
        None => {
            full.push(("HB_DAEMON_TICK".into(), name.into()));
            vec![bin.clone(), "daemon".into()]
        }
    };
    if let Some(bwrap) = bwrap() {
        // 角色核对按进程命令行认守护进程：先放一个假的守护进程，结果就不取决于被测程序自己的命令行。
        let dummy = write_exec_file(&b, "dummy/hf", "#!/bin/sh\nsleep 300\n");
        let mut wrapped: Vec<String> = ["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--die-with-parent", "/bin/sh", "-c"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        wrapped.insert(0, bwrap);
        wrapped.push(r#""$0" daemon & sleep 0.2; exec "$@""#.into());
        wrapped.push(dummy.display().to_string());
        wrapped.extend(argv);
        argv = wrapped;
    }
    let env_ref: Vec<(&str, &str)> = full.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut c = b.command(&argv[0], &refs(&argv[1..]), &env_ref);
    let out = run_command(&mut c, None, Duration::from_secs(180));
    let mut stderr = b.normalize(&out.stderr);
    if out.code != 0 {
        stderr = traceback_line(&stderr);
    }
    let ports = vec![("{closed}".to_string(), closed)];
    let mut log: Vec<String> =
        stderr.lines().filter_map(|l| log_line().captures(l).map(|m| format!("{} {}", &m[1], &m[2]))).map(|l| unport(&l, &ports)).collect();
    log.sort();
    let mut rest: Vec<String> = stderr.lines().filter(|l| !log_line().is_match(l) && l.starts_with("hb: ")).map(str::to_string).collect();
    rest.sort();
    let commits = if has_git(&b) { tick_git(&b, env, &["log", "--format=%s"]) } else { String::new() };
    let files: Vec<Value> = tick_files(&b, &ports).into_iter().map(|(r, t)| json!([r, t])).collect();
    vec![
        json!(out.code),
        json!(log),
        json!(rest),
        json!(b.normalize(&out.stdout)),
        json!(sorted_lines(&b, "home/tick-calls")),
        json!([]),
        json!(commits),
        json!(files),
    ]
}

fn tick_git(b: &Sandbox, _env: &[(String, String)], args: &[&str]) -> String {
    git_with(b, "2026-01-01T00:00:00Z", "t@example.invalid", args)
}

const LABELS: [&str; 8] = ["退出码", "日志", "报错", "标准输出", "本机调用", "HTTP 请求", "配置提交", "文件"];

pub fn labeled(out: Vec<Value>) -> Value {
    Value::Object(LABELS.iter().zip(out).map(|(k, v)| (k.to_string(), v)).collect())
}

/// 守护进程的巡检：在线核对涉及 DERP、EasyTier 与桌面服务时由守护进程自己执行。
#[test]
fn role_live_daemon_patrol() {
    let data = Cases::load("role_live");
    let items: Vec<(String, Vec<(String, String)>)> =
        data.list("daemon_patrol").iter().map(|c| (c["title"].as_str().unwrap().to_string(), data.files(&c["files"]))).collect();
    let results = par_map(&items, |(_, files)| labeled(run_tick("patrol", files, &[])));
    let mut snap = Snapshots::open("role_live_daemon");
    for ((title, _), record) in items.iter().zip(results) {
        check(&mut snap, title, record);
    }
    snap.finish();
}
