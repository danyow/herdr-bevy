//! 扩展 main 的便利分派。
//!
//! ```ignore
//! struct Hello;
//! impl Extension for Hello { … }
//! fn main() -> ! { hf_ext_sdk::app::run(Hello) }
//! ```

use std::ffi::OsString;
use std::io::{Read, Write};
use std::time::Duration;

use serde_json::{Value, json};

use crate::env::{Env, set_process_name};
use crate::lock::FileLock;
use crate::manifest::Manifest;
use crate::service::Stop;

/// 角色处理器的动作。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Install,
    Remove,
}

/// 扩展的实现。只需覆盖清单里声明了的部分，其余保持默认（报错退出）。
pub trait Extension {
    fn manifest(&self) -> Manifest;

    /// 顶层子命令，返回退出码。
    fn command(&self, _env: &Env, name: &str, _args: &[OsString]) -> i32 {
        unsupported("子命令", name)
    }
    /// 接管选 Key 的 agent；选好后执行 `$HB_BIN launch --relay-site <标识> <agent> <参数…>`。
    fn agent(&self, _env: &Env, name: &str, _args: &[OsString]) -> i32 {
        unsupported("agent", name)
    }
    /// 设备端命令。
    fn internal(&self, _env: &Env, name: &str, _args: &[OsString]) -> i32 {
        unsupported("设备端命令", name)
    }
    /// 角色处理器；失败原因会显示给用户，不能含机密。已经把原因打印出来时返回空串。
    fn role(&self, _env: &Env, _action: Action, handler: &str, _device: &str, _component: &str) -> Result<(), String> {
        Err(format!("没有处理器 {handler}"))
    }
    /// 一问一答的扩展点；失败原因不能含机密。
    fn hook(&self, _env: &Env, point: &str, _input: Value) -> Result<Value, String> {
        Err(format!("没有扩展点 {point}"))
    }
    /// 看板页签，通常直接调用 `hf_tui::ext::run`。
    fn board(&self, _env: &Env, tab: &str) -> i32 {
        unsupported("页签", tab)
    }
    /// 部署包的内容（见 [`crate::bundle::Tar`]）。
    fn bundle(&self, _env: &Env, name: &str) -> Result<Vec<u8>, String> {
        Err(format!("没有部署包 {name}"))
    }
    /// 定时任务。调用时已持有任务锁；返回的一行写进守护进程日志，空串不写。
    fn tick(&self, _env: &Env, name: &str) -> Result<String, String> {
        Err(format!("没有定时任务 {name}"))
    }
    /// 常驻服务：用 stop.wait 代替 sleep，返回真时收尾退出。
    fn service(&self, _env: &Env, name: &str, _stop: Stop) -> i32 {
        unsupported("常驻服务", name)
    }
}

fn unsupported(kind: &str, name: &str) -> i32 {
    eprintln!("扩展没有实现{kind} {name}");
    2
}

fn fail(why: &str) -> i32 {
    eprintln!("{}", why.replace('\n', " "));
    1
}

fn write_out(data: &[u8]) -> i32 {
    let mut out = std::io::stdout().lock();
    i32::from(out.write_all(data).and_then(|_| out.flush()).is_err())
}

/// 按命令行分派并退出进程。
pub fn run(ext: impl Extension) -> ! {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(dispatch(&ext, &args))
}

fn dispatch(ext: &dyn Extension, args: &[OsString]) -> i32 {
    let word = |i: usize| args.get(i).map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let rest = |i: usize| args.get(i..).unwrap_or(&[]);
    let first = word(0);
    let manifest = ext.manifest();
    set_process_name(&manifest.name);
    if first == "--hb-manifest" {
        return write_out(&serde_json::to_vec(&manifest).unwrap_or_default());
    }
    let env = Env::load();
    match first.as_str() {
        "" => {
            eprintln!("这是 hb 的扩展 {} {}，由 hb 调用。", manifest.name, manifest.version);
            2
        }
        "agent" => ext.agent(&env, &word(1), rest(2)),
        "internal" => ext.internal(&env, &word(1), rest(2)),
        "role" => {
            let action = match word(1).as_str() {
                "install" => Action::Install,
                "remove" => Action::Remove,
                other => return unsupported("角色动作", other),
            };
            let option = |name: &str| (3..args.len()).find(|i| word(*i) == name).map(|i| word(i + 1)).unwrap_or_default();
            match ext.role(&env, action, &word(2), &option("--device"), &option("--component")) {
                Ok(()) => 0,
                Err(why) => {
                    // 核心会显示结果里的原因，这里不再打印一遍。
                    if env.write_result(&json!({"error": why})) { 1 } else { fail(&why) }
                }
            }
        }
        "hook" => {
            let mut text = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut text) {
                return fail(&format!("无法读取输入：{e}"));
            }
            let input = match serde_json::from_str(if text.trim().is_empty() { "{}" } else { &text }) {
                Ok(v) => v,
                Err(_) => return fail("输入不是有效的 JSON"),
            };
            match ext.hook(&env, &word(1), input) {
                Ok(out) => write_out(out.to_string().as_bytes()),
                Err(why) => fail(&why),
            }
        }
        "board" => ext.board(&env, &if word(1) == "--tab" { word(2) } else { String::new() }),
        "bundle" => match ext.bundle(&env, &word(1)) {
            Ok(data) => write_out(&data),
            Err(why) => fail(&why),
        },
        "tick" => {
            let name = word(1);
            let Some(path) = env.tick_lock(&name) else { return fail("核心没有提供状态目录") };
            // 上一份（可能由重启前的守护进程启动）还在运行时直接退出。
            let _lock = match FileLock::try_acquire(&path) {
                Ok(Some(lock)) => lock,
                Ok(None) => return 0,
                Err(e) => return fail(&format!("无法取得任务锁：{e}")),
            };
            match ext.tick(&env, &name) {
                Ok(line) => {
                    if !line.is_empty() {
                        println!("{}", line.replace('\n', " "));
                    }
                    0
                }
                Err(why) => fail(&why),
            }
        }
        "service" => ext.service(&env, &word(1), Stop::watch(Duration::from_secs(10))),
        _ if manifest.commands.iter().any(|c| c.name == first) => ext.command(&env, &first, rest(1)),
        other => {
            eprintln!("扩展 {} 没有子命令 {other}", manifest.name);
            2
        }
    }
}
