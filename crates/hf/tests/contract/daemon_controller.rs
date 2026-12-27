//! 约定：控制端守护进程（`hb daemon` 的控制端主循环及其定时任务）。
//!
//! - 定时任务逐项运行：以 `HB_DAEMON_TICK=<名字> hb daemon` 单独运行一次选路探测（probe）、Clash 场景与受管规则
//!   （clash）、角色巡检（patrol）、VPS 流量与上游订阅刷新（traffic）、局域网网关（gateway）；
//!   外部依赖都是记账的假程序或测试线程里的
//!   假服务（见 daemon_fakes.rs）：假 SSH 服务（只说 SSH 标识，探测用）、假 Mihomo 控制接口（HTTP，记下全部请求）、假 nmcli、
//!   假 sh（认出网关的探测与部署脚本，记下参数与标准输入）、提供订阅的本地 HTTP 服务。
//!   比较退出码、日志（抹平时间后排序）、各调用记录与状态目录、配置目录下的文件（时间戳与测得的延迟抹平）。
//!   选路探测会按进程命令行结束经该节点的连接，只在 bwrap 隔离的 PID 命名空间里运行，没有可用的 bwrap 时跳过。
//! - 顶层 -v 与 daemon 子命令的用法错误。
//! - 主循环：有可用的 bwrap 时，在隔离的 PID 命名空间里运行控制端 `hb daemon` 约 20 秒后发送 SIGTERM，
//!   宿主上真实的守护进程不受影响。启动即到期的各定时任务与消费线程都会跑一轮；比较退出码、排序后的日志、
//!   各调用记录与状态目录文件。
//!
//! 用例在 cases/daemon_controller.json（Clash 受管规则按 [clash] 预先算好），
//! 期望值在 golden/snapshots/daemon_controller.json。

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use crate::daemon_fakes::{
    FAKE_SH, FakeCli, FakeHttp, FakeSshd, SubReply, bwrap, fake_hc, file_pairs, gateway_calls,
    hold_lock, load, normalize_log, py_dumps, py_dumps_sorted, sorted_lines,
};
use crate::daemon_loop::{git, run_isolated, state_config_files, tick_command, tick_logs};
use crate::harness::{Sandbox, Snapshots, hf_bin, run_command, testing_rust};

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

fn scrub_text(text: &str) -> String {
    static TIME: OnceLock<Regex> = OnceLock::new();
    static PROBED: OnceLock<Regex> = OnceLock::new();
    static BACKUP: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static N: OnceLock<Regex> = OnceLock::new();
    let t = re(
        &TIME,
        r#""(at|updated_at|retry_at|last_attempt|applied_at|checked|ts|queued_at|time|next_attempt|repaired_at|fetched_at|pulled)": [0-9.e+]+"#,
    )
    .replace_all(text, "\"$1\": <时间>");
    let t = re(&PROBED, r#""probed_at": "\d{4}-\d\d-\d\dT[^"]*""#).replace_all(&t, "\"probed_at\": \"<T>\"");
    let t = re(&BACKUP, r#""backup": "[^"]*""#).replace_all(&t, "\"backup\": \"<备份>\"");
    // 发布提交的时间随运行变化，提交号抹平（提交说明另行比较）。
    let t = re(&HEAD, r#""head": "[0-9a-f]{40}""#).replace_all(&t, "\"head\": \"<提交>\"");
    re(&N, r"(/backups/ctl-linux/)\d+").replace_all(&t, "${1}<N>").into_owned()
}

/// routes.json：测得的延迟随运行变化，只保留是否可达。
fn scrub_routes(text: &str) -> String {
    let Ok(mut data) = serde_json::from_str::<Value>(text) else { return text.to_string() };
    if let Some(map) = data.as_object_mut() {
        for entry in map.values_mut().filter_map(Value::as_object_mut) {
            if entry.contains_key("checked") {
                entry.insert("checked".into(), json!("<时间>"));
            }
            if let Some(hist) = entry.get_mut("history").and_then(Value::as_object_mut) {
                for v in hist.values_mut() {
                    let marked: Vec<Value> = v
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|x| if x.is_null() { Value::Null } else { json!("<ms>") })
                        .collect();
                    *v = json!(marked);
                }
            }
        }
    }
    py_dumps_sorted(&data)
}

/// 端口号换回占位符（{closed}、{sshd}、{http}）。
fn unport(text: &str, ports: &[(&str, String)]) -> String {
    let mut text = text.to_string();
    for (key, value) in ports {
        text = Regex::new(&format!(r"\b{value}\b")).unwrap().replace_all(&text, *key).into_owned();
    }
    text
}

fn tick_files(b: &Sandbox, ports: &[(&str, String)]) -> Vec<(String, String)> {
    state_config_files(b, |p: &Path, text| {
        // 被测程序的路径可能写成 -c（以解释器的 -c 运行时），写进 shell.sh 等处的 hb 路径抹平。
        let text = unport(&text.replace("<SANDBOX>/home/-c", "<HB_BIN>"), ports);
        if p.file_name().is_some_and(|n| n == "routes.json") { scrub_routes(&text) } else { scrub_text(&text) }
    })
}

/// Mihomo 回传的结构化规则：类型名按对照表反查。
fn loaded_rules(rules: &[Value]) -> Vec<Value> {
    rules
        .iter()
        .map(|r| {
            let parts: Vec<&str> = r.as_str().unwrap().split(',').collect();
            let kind = match parts[0] {
                "DOMAIN" => "Domain",
                "DOMAIN-SUFFIX" => "DomainSuffix",
                "DOMAIN-WILDCARD" => "DomainWildcard",
                "IP-CIDR" => "IPCIDR",
                "IP-CIDR6" => "IPCIDR6",
                k => k,
            };
            json!({"type": kind, "payload": parts[1], "proxy": parts[2]})
        })
        .collect()
}

fn gateway(text: &str, fleet: &str, template: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"\{gateway:([^}]*)\}")
        .replace_all(text, |c: &regex::Captures| fleet.replacen("[nodes.ctl-linux]\n", &template.replace("{address}", &c[1]), 1))
        .into_owned()
}

fn run_tick(bwrap: Option<&str>, scripts: &Value, case: &Value) -> Value {
    let services = &case["services"];
    let sshd = services.get("sshd").is_some().then(FakeSshd::start);
    let rules: Vec<Value> = case["rules"].as_array().cloned().unwrap_or_default();
    let http = services.get("http").is_some().then(|| {
        let sub = services.get("sub").map(|s| SubReply {
            code: s["code"].as_u64().unwrap() as u16,
            headers: s["headers"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect(),
            body: s["body"].as_str().unwrap().to_string(),
        });
        let served = if services.get("rules").and_then(Value::as_str) == Some("all") { loaded_rules(&rules) } else { vec![] };
        FakeHttp::start(served, sub)
    });
    let b = Sandbox::new();
    let fleet_text = std::fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap();
    let port = |p: Option<u16>| p.map_or("1".to_string(), |p| p.to_string());
    let values = [
        ("{root}", b.root_str()),
        ("{fleet}", fleet_text.clone()),
        ("{closed}", crate::harness::closed_port().to_string()),
        ("{sshd}", port(sshd.as_ref().map(|s| s.port))),
        ("{http}", port(http.as_ref().map(|h| h.port))),
    ];
    let template = scripts["gateway"].as_str().unwrap();
    for (rel, content) in file_pairs(case) {
        match content.as_deref() {
            None => {
                let _ = std::fs::remove_file(b.root.join(&rel));
            }
            Some("{rules}") => {
                b.write(&rel, &py_dumps(&json!({"version": "a".repeat(40), "digest": "d", "rules": rules})));
            }
            Some("{fake_sh}") => {
                b.write(&rel, FAKE_SH);
            }
            Some(text) => {
                let mut text = text.to_string();
                for (k, v) in &values {
                    text = text.replace(k, v);
                }
                b.write(&rel, &gateway(&text, &fleet_text, template));
            }
        }
    }
    let env: Vec<(String, String)> =
        case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
    let has = |k: &str| env.iter().any(|(n, _)| n == k);
    if has("HB_TICK_GIT") {
        for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-qm", "init"]] {
            git(&b, &env, args);
        }
    }
    let name = case["name"].as_str().unwrap();
    let mut argv = tick_command(scripts["ref_tick"].as_str().unwrap(), name, has("HB_TICK_VERBOSE"));
    if let Some(bwrap) = bwrap {
        // 选路变化时会按进程命令行结束经该节点的连接：放进隔离的 PID 命名空间，碰不到宿主上的进程。
        // 角色核对按进程命令行认守护进程：先放一个假的守护进程，结果就不取决于被测程序自己的命令行。
        let dummy = b.root.join("dummy/hf");
        crate::harness::write_exec(&dummy, "#!/bin/sh\nsleep 300\n");
        let mut wrapped: Vec<String> =
            ["--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--die-with-parent", "/bin/sh", "-c"].map(String::from).to_vec();
        wrapped.push(r#""$0" daemon & sleep 0.2; exec "$@""#.into());
        wrapped.push(dummy.display().to_string());
        wrapped.extend(argv);
        argv = std::iter::once(bwrap.to_string()).chain(wrapped).collect();
    }
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().envs(&b.env).current_dir(&b.home);
    for (k, v) in &env {
        c.env(k, v);
    }
    if crate::daemon_fakes::ref_python().is_none() {
        c.env("HB_DAEMON_TICK", name);
    }
    let out = run_command(&mut c, None, Duration::from_secs(180));
    let (log, rest) = tick_logs(&b, &out);
    let calls = gateway_calls(sorted_lines(&b.home.join("tick-calls")));
    let commits = if b.config.join("fleet/.git").exists() { git(&b, &env, &["log", "--format=%s"]) } else { String::new() };
    let requests = http.as_ref().map(|h| h.requests.lock().unwrap().clone()).unwrap_or_default();
    let ports: Vec<(&str, String)> = values[2..].iter().filter(|(_, v)| v != "1").map(|(k, v)| (*k, v.clone())).collect();
    let log: Vec<String> = log.iter().map(|l| unport(l, &ports)).collect();
    let files: Vec<Value> = tick_files(&b, &ports).into_iter().map(|(r, t)| json!([r, t])).collect();
    json!({
        "退出码": out.code, "日志": log, "报错": rest, "标准输出": b.normalize(&out.stdout), "本机调用": calls,
        "HTTP 请求": requests, "配置提交": commits, "文件": files,
    })
}

fn run_verbose(argv: &[String]) -> Value {
    let b = Sandbox::new();
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = b.run_bin(&hf_bin(), &argv, None, &[("COLUMNS", "80")], Duration::from_secs(30));
    let base = Path::new(&hf_bin()).file_name().unwrap().to_string_lossy().into_owned();
    json!([out.code, out.stdout, out.stderr.replace(&base, "hf")])
}

fn run_loop(bwrap: &str, seconds: u64, case: &Value) -> Value {
    let b = Sandbox::new();
    let cli = FakeCli::start(b.root.join("rpc"), fake_hc(b.home.clone()));
    let closed = crate::harness::closed_port().to_string();
    for (rel, content) in file_pairs(case) {
        let text = match content.as_deref().unwrap() {
            "{fake_hc}" => cli.stub("hc"),
            "{fake_sh}" => FAKE_SH.to_string(),
            t => t.replace("{root}", &b.root_str()).replace("{closed}", &closed),
        };
        b.write(&rel, &text);
    }
    let mut binary = hf_bin();
    if !testing_rust() {
        // 角色核对按进程名认守护进程（…/hf daemon）：被测程序是脚本时经名为 hf 的链接运行。
        let link = b.root.join("ref/hf");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&binary, &link).unwrap();
        binary = link.display().to_string();
    }
    let lock = b.home.join("hold-lock").exists().then(|| hold_lock(&b.state.join("daemon.lock")));
    let env = [("HB_NODE", "ctl-linux".to_string()), ("SECONDS_TO_RUN", seconds.to_string())];
    let out = run_isolated(bwrap, &b, &binary, &env, Duration::from_secs(seconds + 90));
    drop(lock);
    drop(cli);
    let mut listing: Vec<String> = crate::daemon_fakes::walk(&b.state)
        .into_iter()
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            !n.starts_with("work.sqlite") && n != "forward.jsonl"
        })
        .map(|p| p.strip_prefix(&b.state).unwrap().display().to_string())
        .collect();
    listing.sort();
    // 本机采样与盘点的是宿主的真实负载，不比较。
    let files: Vec<Value> = tick_files(&b, &[])
        .into_iter()
        .filter(|(n, _)| {
            n.starts_with("state/")
                && !n.starts_with("state/work.sqlite")
                && !n.contains("routes.json")
                && n != "state/monitor.json"
                && n != "state/residue.json"
        })
        .map(|(r, t)| json!([r, t]))
        .collect();
    let mut calls = gateway_calls(sorted_lines(&b.home.join("tick-calls")));
    calls.dedup();
    // 机器忙时这一轮会拖得更久，失败的任务可能来得及再试一次：相同的日志只算一条。
    let mut log = normalize_log(&b.normalize(&out.stderr));
    log.dedup();
    json!({
        "退出码": sorted_lines(&b.home.join("exit")), "日志": log,
        "标准输出": b.normalize(&out.stdout), "本机调用": calls, "文件列表": listing, "状态文件": files,
    })
}

#[test]
fn daemon_controller() {
    let data = load("daemon_controller");
    let bwrap = bwrap();
    let seconds = data["run_seconds"].as_u64().unwrap();
    let mut snap = Snapshots::open("daemon_controller");
    // 主循环每个场景要跑 20 秒，并行运行，期间依次运行定时任务与用法用例。
    let loops: Vec<_> = match bwrap {
        Some(bw) => data["loop_cases"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(|case| std::thread::spawn(move || (case["title"].as_str().unwrap().to_string(), run_loop(bw, seconds, &case))))
            .collect(),
        None => {
            eprintln!("跳过主循环与选路探测：需要可用的 bwrap（隔离 PID 命名空间，避免碰到宿主上的守护进程）");
            for case in data["loop_cases"].as_array().unwrap() {
                snap.skip(case["title"].as_str().unwrap());
            }
            vec![]
        }
    };
    for case in data["tick_cases"].as_array().unwrap() {
        let title = case["title"].as_str().unwrap();
        if case["name"] == "probe" && bwrap.is_none() {
            snap.skip(title); // 选路探测会结束宿主上匹配的连接进程，只在隔离的 PID 命名空间里运行
            continue;
        }
        snap.check(title, run_tick(bwrap, &data["scripts"], case));
    }
    for argv in data["verbose_cases"].as_array().unwrap() {
        let argv: Vec<String> = argv.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
        snap.check(&argv.join(" "), run_verbose(&argv));
    }
    for t in loops {
        let (title, record) = t.join().unwrap();
        snap.check(&title, record);
    }
    snap.finish();
}
