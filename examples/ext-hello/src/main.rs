//! 示例扩展 `hb-x-hello`。说明见 docs/extensions.md。
//!
//! 每个扩展点各一个最小实现，状态只写在自己的目录 `<状态目录>/ext/hello/` 里。
//! 舰队配置里的 `[hello]` 段可选：`targets`（设备名数组）、`fail`（要模拟失败的扩展点）。

mod board;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use hf_ext_sdk::app::{Action, Extension};
use hf_ext_sdk::bundle::Tar;
use hf_ext_sdk::env::Env;
use hf_ext_sdk::manifest::{BoardHelp, Command, Handler, Manifest, On, Service, Tab, Tick};
use hf_ext_sdk::serde_json::{Value, json};
use hf_ext_sdk::service::Stop;

struct Hello;

fn main() -> ! {
    hf_ext_sdk::app::run(Hello)
}

fn text(e: std::io::Error) -> String {
    e.to_string()
}

fn write(path: PathBuf, data: &str) -> Result<(), String> {
    std::fs::write(&path, data).map_err(|e| format!("{}：{e}", path.display()))
}

/// 角色处理器在这台设备上留下的标记，代表“服务已安装”。
fn greeter(env: &Env, device: &str) -> Result<PathBuf, String> {
    Ok(env.own_state().map_err(text)?.join(format!("greeter-{device}")))
}

impl Extension for Hello {
    fn manifest(&self) -> Manifest {
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Manifest {
            name: "hello".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            interface: 1,
            commands: vec![Command { name: "hello".into(), help: "示例扩展：问候".into(), subcommands: names(&["greet", "env", "on"]) }],
            agents: names(&["grok"]),
            agent_help: [("grok".to_string(), "示例扩展启动 Grok".to_string())].into(),
            internal: names(&["hello-device"]),
            internal_aliases: [("hello-device".to_string(), names(&["hello-old"]))].into(),
            handlers: vec![Handler { name: "greeter".into(), install: true, remove: true }, Handler { name: "poster".into(), install: true, remove: false }],
            tabs: vec![Tab { key: "hello".into(), label: "问候".into(), group: "tab-hello".into(), group_label: "示例".into(), aliases: names(&["greetings"]), keys: "↑↓ 选择  Enter 问候  Esc 返回".into(), ..Default::default() }],
            board_help: vec![BoardHelp { command: "hb hello".into(), text: "示例扩展的问候".into(), after: "hb doctor".into() }],
            bundles: names(&["hello-kit"]),
            patrol: names(&["greeting"]),
            ticks: vec![Tick { name: "beat".into(), every: 30, on: On::All }],
            services: vec![Service { name: "echo".into(), on: On::All }],
            hooks: names(&["launch-env", "role-check", "role-preflight", "patrol", "overview", "devices", "inventory", "config-check", "subscription", "skill"]),
        }
    }

    fn command(&self, env: &Env, _name: &str, args: &[OsString]) -> i32 {
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            [] => println!("你好，{}", if env.node.is_empty() { "本机" } else { &env.node }),
            ["greet", names @ ..] => println!("你好，{}", names.join("、")),
            // 核心约定的环境变量。
            ["env"] => {
                let mut all: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with("HB_")).collect();
                all.sort();
                all.iter().for_each(|(k, v)| println!("{k}={v}"));
            }
            // 在另一台设备上执行，选路由核心负责。
            ["on", node] => match env.node_exec(node, "echo 你好，$(uname -s)", Duration::from_secs(30)) {
                Ok(out) => {
                    print!("{}", String::from_utf8_lossy(&out.stdout));
                    eprint!("{}", String::from_utf8_lossy(&out.stderr));
                    return out.status.code().unwrap_or(1);
                }
                Err(e) => {
                    eprintln!("hb hello：{e}");
                    return 1;
                }
            },
            _ => {
                eprintln!("用法：hb hello [greet <名字>… | env | on <设备>]");
                return 2;
            }
        }
        0
    }

    fn agent(&self, env: &Env, name: &str, args: &[OsString]) -> i32 {
        // 这里可以先让用户选择站点，再带着标识回到核心启动 agent。
        match env.hf(&["launch", "--relay-site", "demo", name]).args(args).status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("hb {name}：{e}");
                1
            }
        }
    }

    fn internal(&self, _env: &Env, name: &str, args: &[OsString]) -> i32 {
        println!("{name} 收到 {} 个参数", args.len());
        args.first().and_then(|a| a.to_str()?.parse().ok()).unwrap_or(0)
    }

    fn role(&self, env: &Env, action: Action, handler: &str, device: &str, component: &str) -> Result<(), String> {
        if handler != "greeter" {
            return Err(format!("没有处理器 {handler}"));
        }
        let mark = greeter(env, device)?;
        match action {
            Action::Install => {
                println!("在 {device} 上安装问候服务（组件 {component}）");
                write(mark, component)
            }
            Action::Remove => {
                println!("停用 {device} 上的问候服务");
                std::fs::remove_file(mark).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(text(e)) })
            }
        }
    }

    fn hook(&self, env: &Env, point: &str, input: Value) -> Result<Value, String> {
        let own = env.fleet()?.get("hello").cloned().unwrap_or(Value::Null);
        if own["fail"].as_array().is_some_and(|l| l.iter().any(|v| v == point)) {
            return Err("按配置模拟失败".into());
        }
        Ok(match point {
            "launch-env" => json!({"args": input["args"], "env": {"HELLO_SITE": input["site"], "HELLO_REMOVED": null}}),
            "role-check" => {
                let mut found = Vec::new();
                for device in input["devices"].as_array().into_iter().flatten() {
                    if !device["roles"].as_array().is_some_and(|r| r.iter().any(|r| r == "greeter")) {
                        continue;
                    }
                    let name = device["name"].as_str().unwrap_or("");
                    let ok = greeter(env, name)?.exists();
                    found.push(json!({
                        "device": name, "role": "greeter", "check": "service", "state": if ok { "ok" } else { "missing" },
                        "detail": if ok { "" } else { "问候服务没有安装" }, "level": if ok { "" } else { "confirm" },
                        "step": if ok { "" } else { "hb role init <设备> --apply --confirm" },
                        "init": {"id": "greeter", "label": "安装问候服务", "level": "confirm"},
                    }));
                }
                json!({"findings": found})
            }
            "role-preflight" => {
                let busy = own["busy"].as_array().is_some_and(|l| l.contains(&input["device"]));
                json!({"blockers": if busy { vec!["问候服务正在使用中"] } else { vec![] }})
            }
            "patrol" => {
                let beats = std::fs::read_to_string(env.own_state().map_err(text)?.join("beats")).unwrap_or_default();
                json!({
                    "findings": [],
                    "title": "问候",
                    "alerts": [{"level": "warn", "source": "hello", "title": "问候无人回应", "detail": format!("已问候 {} 次", beats.trim()), "step": "hb hello", "tab": "hello"}],
                    "maintained": ["整理了问候名单"],
                    // 需要长期保留在巡检快照里的数据；核心自己的键不会被覆盖。
                    "state": {"hello": beats.trim(), "summary": "忽略"},
                })
            }
            "overview" => json!({"issues": [{"level": "info", "title": "示例扩展已启用", "detail": "", "tab": "hello", "step": "查看示例页签"}]}),
            "devices" => json!({"devices": [{"name": "tablet", "alias": "平板", "summary": "在线", "lines": ["由示例扩展报告"]}]}),
            "inventory" => json!({"protected": ["container:hello-*"], "inventory": ["path:/opt/hello"]}),
            "config-check" => {
                let bad = input["fleet"].get("hello").and_then(|h| h.get("targets")).is_some_and(|t| !t.is_array());
                json!({"errors": if bad { vec!["hello.targets 应为设备名数组"] } else { vec![] }})
            }
            "subscription" => match input["op"].as_str().unwrap_or("") {
                "provider" => json!({"text": json!({"proxies": [{"name": "示例节点", "type": "http", "server": "192.0.2.10", "port": 8080}]}).to_string()}),
                "source" => json!({"text": input["source"].as_str().filter(|s| !s.is_empty()).unwrap_or(&env.node)}),
                "url" => json!({"text": "https://example.com/hello"}),
                "list" => json!({"text": "{}"}),
                "put" => json!({"text": format!("https://example.com/hello/{}", input["name"].as_str().unwrap_or(""))}),
                "remove" => json!({"text": ""}),
                "import" | "import-raw" => json!({"text": format!("已把示例订阅交给 {}", input["target"].as_str().unwrap_or(""))}),
                op => return Err(format!("示例扩展没有实现 {op}")),
            },
            "skill" => json!({"rows": ["| 示例 | `hb hello` | 示例扩展的问候 |"], "rules": ["示例扩展：无需确认的操作只有问候。"],
                "commands": [{"name": "hello", "help": "示例扩展的问候", "subcommands": [{"name": "greet", "help": "向每个名字问候一次"}]}]}),
            _ => return Err(format!("没有扩展点 {point}")),
        })
    }

    fn board(&self, env: &Env, tab: &str) -> i32 {
        board::run(env, tab)
    }

    fn bundle(&self, _env: &Env, name: &str) -> Result<Vec<u8>, String> {
        if name != "hello-kit" {
            return Err(format!("没有部署包 {name}"));
        }
        Ok(Tar::new(name).file("install.sh", b"#!/bin/sh\necho hello\n", true).file("conf/hello.toml", b"port = 8080\n", false).finish())
    }

    fn tick(&self, env: &Env, _name: &str) -> Result<String, String> {
        let file = env.own_state().map_err(text)?.join("beats");
        let count = std::fs::read_to_string(&file).ok().and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0) + 1;
        write(file, &count.to_string())?;
        // 任务成功时，标准错误逐行写进守护进程日志。
        eprintln!("问候名单已更新");
        Ok(format!("第 {count} 次问候"))
    }

    fn service(&self, env: &Env, _name: &str, stop: Stop) -> i32 {
        let Ok(dir) = env.own_state() else { return 1 };
        let mark = dir.join("echo.pid");
        if write(mark.clone(), &std::process::id().to_string()).is_err() {
            return 1;
        }
        // 标准错误的每一行都会进入守护进程日志，不要写机密。
        eprintln!("问候服务已就绪");
        while !stop.wait(Duration::from_secs(5)) {}
        let _ = std::fs::remove_file(mark);
        0
    }
}
