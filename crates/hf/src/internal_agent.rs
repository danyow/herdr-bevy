//! 设备端常驻代理（traffic-agent、punch-guard）共用的部分：参数与 JSON 回执、文件读写、文件锁、
//! systemctl、写进 systemd 单元的 hb 路径，以及识别和清理早期的脚本式安装（落盘 .py）。

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::pyjson;

/// 可直接展示给用户的错误。
#[derive(Debug)]
pub struct AgentError(pub String);

impl From<std::io::Error> for AgentError {
    fn from(e: std::io::Error) -> Self {
        AgentError(e.to_string())
    }
}

impl From<String> for AgentError {
    fn from(e: String) -> Self {
        AgentError(e)
    }
}

pub fn log(message: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

pub fn read(path: &str) -> Result<String, AgentError> {
    std::fs::read_to_string(path).map_err(|e| AgentError(format!("{e}: '{path}'")))
}

/// 读 JSON 对象；文件不存在、无法解析或不是对象时返回空对象。
pub fn load_json(path: &str) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| if let Value::Object(m) = v { Some(m) } else { None })
        .unwrap_or_default()
}

/// 先写同目录的 `.<名字>.tmp`、设好权限，再改名覆盖。
pub fn atomic_write(path: &str, text: &str, mode: u32) -> Result<(), AgentError> {
    use std::os::unix::fs::PermissionsExt;
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 独占文件锁（fcntl.flock LOCK_EX），离开作用域时释放。
pub struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    pub fn acquire(path: &str) -> Result<Lock, AgentError> {
        use std::os::fd::AsRawFd;
        if let Some(parent) = Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new().append(true).create(true).open(path)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Lock(file))
    }
}

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 执行命令并取得输出（文本）；命令不存在或超时返回 None。
pub fn run(argv: &[&str], timeout: u64) -> Option<Output> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let out = crate::hc::run(&argv, Duration::from_secs(timeout), None)?;
    Some(Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

pub fn systemctl(args: &[&str]) -> Option<Output> {
    let mut argv = vec!["systemctl"];
    argv.extend_from_slice(args);
    run(&argv, 60)
}

/// systemctl 失败时报 `systemctl <参数> 失败：<stderr>`。
pub fn systemctl_ok(args: &[&str]) -> Result<(), AgentError> {
    match systemctl(args) {
        Some(o) if o.code == 0 => Ok(()),
        other => Err(AgentError(format!(
            "systemctl {} 失败：{}",
            args.join(" "),
            other.map(|o| crate::devcall::strip(&o.stderr).to_string()).unwrap_or_default()
        ))),
    }
}

/// 设备上 hb 的绝对路径，写进 systemd 单元的 ExecStart。
///
/// 优先用调用时的 argv[0]（internal::script 经 hf_find 得到的绝对路径，如 ~/.local/bin/hb，hb upgrade 后不变），
/// 不是绝对路径时取 /proc/self/exe。
pub fn self_path() -> String {
    let arg0 = std::env::args().next().unwrap_or_default();
    if arg0.starts_with('/') {
        return arg0;
    }
    crate::paths::hf_exe().map(|p| p.display().to_string()).unwrap_or(arg0)
}

/// systemd ExecStart 里的可执行文件：含空白或引号时加双引号。
pub fn exec_path(path: &str) -> String {
    if path.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'') {
        format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        path.to_string()
    }
}

/// 命令行入口：`<prog> {动作} [--json]`。`--json` 时从标准输入读一行 JSON 任务，
/// 标准输出最后一行是 `{"ok": …, "result"|"message": …}`；否则出错时打印 `错误：…`。成功退出 0，出错 1，参数错 2。
pub fn main(
    prog: &str,
    choices: &[&str],
    args: &[String],
    act: impl FnOnce(&str, &Map<String, Value>, bool) -> Result<Value, AgentError>,
) -> i32 {
    let usage = format!("usage: {prog} [-h] [--json] {{{}}}", choices.join(","));
    let mut action: Option<&str> = None;
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{usage}");
                return 0;
            }
            "--json" => as_json = true,
            a if action.is_none() && !a.starts_with('-') => {
                if !choices.contains(&a) {
                    let quoted: Vec<String> = choices.iter().map(|c| format!("'{c}'")).collect();
                    eprintln!("{usage}\n{prog}: error: argument action: invalid choice: '{a}' (choose from {})", quoted.join(", "));
                    return 2;
                }
                action = Some(a);
            }
            a => {
                eprintln!("{usage}\n{prog}: error: unrecognized arguments: {a}");
                return 2;
            }
        }
    }
    let Some(action) = action else {
        eprintln!("{usage}\n{prog}: error: the following arguments are required: action");
        return 2;
    };
    let outcome = (|| {
        let task = if as_json {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => m,
                Ok(_) => Map::new(),
                Err(e) => return Err(AgentError(pyjson::loads_error(&text, &e))),
            }
        } else {
            Map::new()
        };
        act(action, &task, as_json)
    })();
    match outcome {
        Ok(result) => {
            if as_json {
                log(&pyjson::dumps(&json!({"ok": true, "result": result})));
            }
            0
        }
        Err(AgentError(message)) => {
            if as_json {
                log(&pyjson::dumps(&json!({"ok": false, "message": message})));
            } else {
                log(&format!("错误：{message}"));
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths() {
        assert_eq!(exec_path("/a/hf"), "/a/hf");
        assert_eq!(exec_path("/a b/hf"), "\"/a b/hf\"");
    }

    #[test]
    fn write_and_load() {
        let dir = std::env::temp_dir().join(format!("hf-agent-{}", std::process::id()));
        let path = dir.join("x/state.json");
        let p = path.to_str().unwrap();
        assert!(load_json(p).is_empty());
        atomic_write(p, "{\"a\": 1}", 0o644).unwrap();
        assert_eq!(load_json(p)["a"], 1);
        let _lock = Lock::acquire(dir.join("x/lock").to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_action() {
        assert_eq!(main("p", &["run"], &["nope".into()], |_, _, _| Ok(Value::Null)), 2);
        assert_eq!(main("p", &["run"], &[], |_, _, _| Ok(Value::Null)), 2);
        assert_eq!(main("p", &["run"], &["run".into()], |a, t, j| {
            assert_eq!((a, t.is_empty(), j), ("run", true, false));
            Ok(Value::Null)
        }), 0);
    }
}
