//! `hb keep <名字> -- <命令…>`：把常驻命令放进 hc 持久终端。
//! 终端被重建后由会话恢复机制（restore 的 hf.cmd 分支）自动重新运行。

use std::ffi::OsString;
use std::time::Duration;

use serde_json::Value;

use crate::{hc, pyjson};

fn find(name: &str) -> Result<Option<String>, String> {
    let data = hc::call(&["ls", "--label", &format!("{}={name}", hc::L_KEEP)], Duration::from_secs(20))?;
    Ok(data.get("terminals").and_then(Value::as_array).and_then(|ts| {
        ts.iter().find(|t| t.get("state").and_then(Value::as_str) == Some("live")).and_then(|t| t["address"].as_str().map(str::to_string))
    }))
}

fn start(name: &str, argv: &[String]) -> Result<String, String> {
    if let Some(existing) = find(name)? {
        return Ok(existing);
    }
    let exe = hc::find_tool("hc").ok_or("找不到 hc，请先安装 herdr-core")?;
    let cmd = pyjson::dumps(&Value::Array(argv.iter().cloned().map(Value::String).collect()));
    let mut run: Vec<String> = vec![exe.to_string_lossy().into_owned(), "run".into(), "--bg".into(), "--json".into(), "--no-parent".into(), "--keep".into(), "--name".into(), name.into()];
    run.extend(["--label".into(), format!("{}={name}", hc::L_KEEP), "--label".into(), format!("{}={cmd}", hc::L_CMD)]);
    if !argv.is_empty() {
        run.push("--".into());
        run.extend(argv.iter().cloned());
    }
    let address = match hc::run(&run, Duration::from_secs(30), None) {
        Some(o) if o.status.success() => serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v["address"].as_str().map(str::to_string)).ok_or("hc run 返回格式无效")?,
        Some(o) => return Err(format!("hc run 失败：{}", String::from_utf8_lossy(&o.stderr).trim())),
        None => return Err("hc run 失败：超时".into()),
    };
    if let Some(pid) = hc::get(&address).and_then(|i| i.get("pid").cloned()).filter(crate::config::truthy) {
        let pid = match pid {
            Value::Number(n) => n.to_string(),
            other => other.as_str().unwrap_or("").to_string(),
        };
        hc::label(&address, &[(hc::L_ROOT, pid)])?;
    }
    Ok(address)
}

const USAGE: &str = "usage: hb keep [-h] name ...";

pub fn main(args: &[OsString]) -> i32 {
    // 名字之后的全部参数（含选项）原样作为命令。这里单独处理，不经参数解析器。
    let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    match words.first().map(String::as_str) {
        None => {
            eprintln!("{USAGE}\nhb keep: error: the following arguments are required: name, argv");
            return 2;
        }
        Some("-h" | "--help") => {
            println!("{USAGE}\n\npositional arguments:\n  name\n  argv\n\noptions:\n  -h, --help  show this help message and exit");
            return 0;
        }
        Some(w) if w.starts_with('-') && w != "-" => {
            eprintln!("{}\nhb: error: unrecognized arguments: {w}", crate::args::ROOT_USAGE);
            return 2;
        }
        _ => {}
    }
    let name = words[0].clone();
    let mut argv: Vec<String> = words[1..].to_vec();
    if argv.first().is_some_and(|a| a == "--") {
        argv.remove(0);
    }
    match start(&name, &argv) {
        Ok(address) => {
            println!("{address}");
            0
        }
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
