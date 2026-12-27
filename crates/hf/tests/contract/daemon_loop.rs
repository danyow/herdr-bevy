//! 约定：非控制端的守护进程主循环（仅桥接）与控制端的定时任务。
//!
//! 主循环：有可用的 bwrap 时，每个场景在 bwrap 新建的 PID 命名空间里运行 `hb daemon` 约 18 秒后发送 SIGTERM，
//! 宿主上真实的守护进程不受影响。外部依赖都是记账的假程序（见 daemon_fakes.rs）：
//! - hc：终端表在 home/hc/terminals.json，`hc events` 第一次先停 1 秒再输出快照，随后按 home/hc/events.json 的时间表
//!   修改终端表并输出事件；label、kill、rm 记入 home/hc-calls；
//! - herdr：`session list` 读 home/herdr/sessions.json；Herdr socket 由测试线程提供，快照来自 home/herdr/<会话>.snapshot.json，
//!   按 home/herdr/<会话>.events.json 推送 pane.closed，pane.get 带上 home/herdr/<会话>.official.json 里的会话归属，
//!   全部请求（去掉 seq）记入 home/herdr-requests；
//! - herdr-app：ls 读 home/app/layout.json，do 记入 home/app-calls。
//!
//! 比较退出码、日志（抹平时间后排序）、各记账文件（排序后）以及状态目录下的 naming.json、app-names.json 与文件列表。
//!
//! 控制端的定时任务经 HB_DAEMON_TICK=<名字> `hb daemon` 单独运行一次。
//! 比较退出码、日志、报错、hc 调用与状态、配置文件。
//!
//! 用例在 cases/daemon_loop.json，期望值在 golden/snapshots/daemon_loop.json。

use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::daemon_fakes::{
    FakeCli, HerdrServer, bwrap, fake_hc, file_pairs, hold_lock, load, log_line, normalize_log, ref_python, sorted_lines, traceback_line,
    walk,
};
use crate::harness::{Output, Sandbox, Snapshots, hf_bin, run_command};

/// 场景脚本：运行 hb daemon，到时发 SIGTERM，记下退出码。
pub const RUN: &str = r#"#!/bin/sh
HF="$1"; shift
"$HF" daemon &
pid=$!
i=0; while kill -0 $pid 2>/dev/null && [ $i -lt $((SECONDS_TO_RUN*10)) ]; do sleep 0.1; i=$((i+1)); done
kill -TERM $pid 2>/dev/null
wait $pid
echo "exit $?" > "$HOME/exit"
"#;

/// 在 bwrap 新建的 PID 命名空间里运行 run.sh。
pub fn run_isolated(bwrap: &str, b: &Sandbox, binary: &str, env: &[(&str, String)], timeout: Duration) -> Output {
    let script = b.write("run.sh", RUN);
    let mut c = Command::new(bwrap);
    // 残留扫描会统计 /opt 的大小，宿主的 /opt 可能很大（GitHub 的 Runner 上有几十 GB），用空目录盖住。
    c.args(["--dev-bind", "/", "/", "--tmpfs", "/opt", "--unshare-pid", "--proc", "/proc", "--die-with-parent", "/bin/sh"])
        .arg(&script)
        .arg(binary)
        .env_clear()
        .envs(&b.env)
        .current_dir(&b.home);
    for (k, v) in env {
        c.env(k, v);
    }
    run_command(&mut c, None, timeout)
}

/// 路径逐级比较排序。
pub fn sort_paths(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|p| p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>());
}

fn has_git(p: &Path) -> bool {
    p.components().any(|c| c == Component::Normal(".git".as_ref()))
}

/// 状态与配置目录下的文件（不含 .git、*.lock、forward.jsonl），按路径排序；内容经 map 处理。
pub fn state_config_files(b: &Sandbox, mut map: impl FnMut(&Path, String) -> String) -> Vec<(String, String)> {
    let mut paths = walk(&b.state);
    paths.extend(walk(&b.config));
    sort_paths(&mut paths);
    paths
        .into_iter()
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            !has_git(p) && p.extension().is_none_or(|e| e != "lock") && name != "forward.jsonl"
        })
        .map(|p| {
            let text = b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            (rel, map(&p, text))
        })
        .collect()
}

/// 配置目录 fleet 仓库里跑 git（固定作者与时间）。
pub fn git(b: &Sandbox, env: &[(String, String)], args: &[&str]) -> String {
    let mut c = Command::new("git");
    c.arg("-C").arg(b.config.join("fleet")).args(args).env_clear().envs(&b.env).current_dir(&b.home);
    for (k, v) in env {
        c.env(k, v);
    }
    for (k, v) in [
        ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"),
        ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
    ] {
        c.env(k, v);
    }
    run_command(&mut c, None, Duration::from_secs(60)).stdout
}

/// 运行一项定时任务的命令行：以 HB_DAEMON_TICK 运行 hb；被测程序是脚本时由它的解释器执行 ref_tick。
pub fn tick_command(ref_tick: &str, name: &str, verbose: bool) -> Vec<String> {
    match ref_python() {
        Some(python) => {
            let mut v = vec![python, "-c".into(), ref_tick.into(), name.into()];
            if verbose {
                v.push("verbose".into());
            }
            v
        }
        None => {
            let mut v = vec![hf_bin()];
            if verbose {
                v.push("-v".into());
            }
            v.push("daemon".into());
            v
        }
    }
}

/// 定时任务的日志、报错：非零退出时 traceback 折成一行；报错为非日志的 `hb: ` 行。
pub fn tick_logs(b: &Sandbox, out: &Output) -> (Vec<String>, Vec<String>) {
    let mut stderr = b.normalize(&out.stderr);
    if out.code != 0 {
        stderr = traceback_line(&stderr);
    }
    let mut rest: Vec<String> = stderr.lines().filter(|l| !log_line().is_match(l) && l.starts_with("hb: ")).map(str::to_string).collect();
    rest.sort();
    (normalize_log(&stderr), rest)
}

fn parse_or_null(b: &Sandbox, path: &Path) -> Value {
    std::fs::read_to_string(path).map(|t| serde_json::from_str(&b.normalize(&t)).unwrap()).unwrap_or(Value::Null)
}

fn run_case(bwrap: &str, binary: &str, run_seconds: u64, case: &Value) -> Value {
    let b = Sandbox::new();
    let fleet_text = std::fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap();
    let cli = FakeCli::start(b.root.join("rpc"), fake_hc(b.home.clone()));
    for (rel, content) in file_pairs(case) {
        let Some(text) = content else { continue }; // 保留 harness 放的失败桩
        let text =
            if text == "{fake_hc}" { cli.stub("hc") } else { text.replace("{root}", &b.root_str()).replace("{fleet}", &fleet_text) };
        b.write(&rel, &text);
    }
    let names: Vec<String> = b.read("home/herdr/names").unwrap_or_default().split_whitespace().map(str::to_string).collect();
    let herdr = HerdrServer::start(&b.home, &names);
    let lock = b.home.join("hold-lock").exists().then(|| hold_lock(&b.state.join("daemon.lock")));
    let env = [("HB_NODE", case["node"].as_str().unwrap().to_string()), ("SECONDS_TO_RUN", run_seconds.to_string())];
    let out = run_isolated(bwrap, &b, binary, &env, Duration::from_secs(run_seconds + 60));
    drop(lock);
    drop(herdr);
    drop(cli);
    let mut state = serde_json::Map::new();
    for name in ["naming.json", "app-names.json"] {
        state.insert(
            name.into(),
            std::fs::read_to_string(b.state.join(name)).map(|t| serde_json::from_str(&t).unwrap()).unwrap_or(Value::Null),
        );
    }
    let mut listing: Vec<String> = walk(&b.state)
        .into_iter()
        .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with("work.sqlite"))
        .map(|p| p.strip_prefix(&b.state).unwrap().display().to_string())
        .collect();
    listing.sort();
    let norm = |v: Vec<String>| v.into_iter().map(|l| b.normalize(&l)).collect::<Vec<_>>();
    json!({
        "退出码": sorted_lines(&b.home.join("exit")),
        "日志": normalize_log(&b.normalize(&out.stderr)),
        "标准输出": b.normalize(&out.stdout),
        "hc 调用": sorted_lines(&b.home.join("hc-calls")),
        "Herdr 请求": norm(sorted_lines(&b.home.join("herdr-requests"))),
        "herdr-app 调用": sorted_lines(&b.home.join("app-calls")),
        "herdr 调用": norm(sorted_lines(&b.home.join("herdr-calls"))),
        "状态文件": state,
        "文件列表": listing,
        "终端表": parse_or_null(&b, &b.home.join("hc/terminals.json")),
    })
}

// ---- 控制端的定时任务 ----

fn time_keys(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""(at|updated_at|retry_at|last_attempt|applied_at|checked|ts|queued_at)": [0-9.e+]+"#).unwrap())
        .replace_all(text, "\"$1\": <时间>")
        .into_owned()
}

fn via(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"--via \S+ via ").unwrap()).replace_all(text, "--via <hb> via ").into_owned()
}

fn run_tick(ref_tick: &str, case: &Value) -> Value {
    let b = Sandbox::new();
    let fleet_text = std::fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap();
    let targets = fleet_text.replace("targets = []", r#"targets = ["r2:hb"]"#);
    for (rel, content) in file_pairs(case) {
        let text = content.unwrap();
        b.write(&rel, &text.replace("{root}", &b.root_str()).replace("{fleet}", &fleet_text).replace("{targets}", &targets));
    }
    let patch = b.config.join("fleet/roles-patch");
    if patch.exists() {
        std::fs::remove_file(&patch).unwrap();
        let toml = b.config.join("fleet/fleet.toml");
        let text = std::fs::read_to_string(&toml).unwrap().replacen("[nodes.vps-a]\n", "[nodes.vps-a]\nroles = [\"tailnet-derp\"]\n", 1);
        std::fs::write(&toml, text).unwrap();
    }
    let env: Vec<(String, String)> =
        case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
    if env.iter().any(|(k, _)| k == "HB_TICK_GIT") {
        for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-qm", "init"]] {
            git(&b, &env, args);
        }
    }
    let name = case["name"].as_str().unwrap();
    let argv = tick_command(ref_tick, name, false);
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().envs(&b.env).current_dir(&b.home);
    for (k, v) in &env {
        c.env(k, v);
    }
    if ref_python().is_none() {
        c.env("HB_DAEMON_TICK", name);
    }
    let out = run_command(&mut c, None, Duration::from_secs(120));
    let (log, rest) = tick_logs(&b, &out);
    let calls: Vec<String> = sorted_lines(&b.home.join("tick-calls")).iter().map(|l| via(l)).collect();
    let files: Vec<Value> = state_config_files(&b, |_, text| time_keys(&text)).into_iter().map(|(r, t)| json!([r, t])).collect();
    json!({"退出码": out.code, "日志": log, "报错": rest, "标准输出": b.normalize(&out.stdout), "hc 调用": calls, "文件": files})
}

/// 主循环场景（需要 bwrap）与定时任务写进同一份快照：主循环每个场景要跑十几秒，各场景并行，期间依次运行定时任务。
#[test]
fn daemon_loop() {
    let data = load("daemon_loop");
    let seconds = data["run_seconds"].as_u64().unwrap();
    let titles: Vec<String> = data["cases"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap().to_string()).collect();
    let threads: Vec<_> = match bwrap() {
        Some(bwrap) => data["cases"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(|case| {
                std::thread::spawn(move || (case["title"].as_str().unwrap().to_string(), run_case(bwrap, &hf_bin(), seconds, &case)))
            })
            .collect(),
        None => {
            eprintln!("跳过主循环场景：需要可用的 bwrap（隔离 PID 命名空间，避免碰到宿主上的守护进程）");
            vec![]
        }
    };
    let skipped = threads.is_empty();
    let ref_tick = data["scripts"]["ref_tick"].as_str().unwrap();
    let mut ticks = vec![];
    for case in data["tick_cases"].as_array().unwrap() {
        ticks.push((case["title"].as_str().unwrap().to_string(), run_tick(ref_tick, case)));
    }
    let mut snap = Snapshots::open("daemon_loop");
    for t in threads {
        let (title, record) = t.join().unwrap();
        snap.check(&title, record);
    }
    for (title, record) in ticks {
        snap.check(&title, record);
    }
    if skipped {
        titles.iter().for_each(|t| snap.skip(t));
    }
    snap.finish();
}
