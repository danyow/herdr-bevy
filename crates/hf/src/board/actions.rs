//! 工作台的会话操作。
//!
//! hb 下的 agent 跑在 hc 终端里，Herdr 标签通过 hc attach 显示；原生 Herdr 窗格直接聚焦。
//! 恢复历史会话经 `hb spawn`开一个看得见的会话。

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::truthy;
use crate::pyos::py_str;
use crate::{agents, config, hc, pane, sessions, work_scan as scan};

const HERDR_TIMEOUT: Duration = Duration::from_secs(10);

fn text(v: &Value, k: &str) -> String {
    v.get(k).filter(|x| truthy(x)).map(py_str).unwrap_or_default()
}

/// 调用 herdr 命令行；失败时返回其输出的前 300 个字符。
fn herdr(args: &[&str], socket: &str) -> Result<(), String> {
    let exe = crate::apply::herdr_bin().ok_or("找不到 herdr")?;
    let mut argv = vec![exe.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let extra = [("HERDR_SOCKET_PATH", socket.to_string())];
    let out = hc::run_env(&argv, HERDR_TIMEOUT, None, "", if socket.is_empty() { &[] } else { &extra }).ok_or("herdr 调用超时")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
        let err: String = err.chars().take(300).collect();
        return Err(if err.is_empty() { "herdr 调用失败".into() } else { err });
    }
    Ok(())
}

fn snapshot(socket: &str) -> Result<Value, String> {
    let res = pane::herdr_call(socket, "session.snapshot", json!({}), Duration::from_secs(5))?;
    Ok(res.get("snapshot").cloned().unwrap_or(res))
}

/// 聚焦 Herdr 窗格：先切工作区和标签页，再聚焦代理。
fn focus_pane(socket: &str, pane_id: &str) -> Result<(), String> {
    let snap = snapshot(socket)?;
    let found = snap
        .get("panes")
        .and_then(Value::as_array)
        .and_then(|ps| ps.iter().find(|p| p.get("pane_id").map(py_str).as_deref() == Some(pane_id)).cloned())
        .ok_or("窗格已不存在")?;
    herdr(&["workspace", "focus", &py_str(&found["workspace_id"])], socket)?;
    herdr(&["tab", "focus", &py_str(&found["tab_id"])], socket)?;
    if found.get("agent").is_some_and(truthy) {
        let _ = herdr(&["agent", "focus", pane_id], socket);
    }
    Ok(())
}

/// 已经 attach 到这个 hc 终端的 Herdr 窗格（socket, 窗格）。
fn attached_pane(address: &str) -> Option<(String, String)> {
    let running: Vec<sessions::HerdrSession> = sessions::herdr_sessions().unwrap_or_default().into_iter().filter(|s| s.running).collect();
    for s in &running {
        let Ok(snap) = snapshot(&s.socket_path) else { continue };
        for p in snap.get("panes").and_then(Value::as_array).into_iter().flatten() {
            let attach = p.get("env").and_then(|e| e.get("HB_ATTACH")).and_then(Value::as_str) == Some(address);
            let title = p.get("terminal_title_stripped").map(py_str).unwrap_or_default();
            if attach || title.split_whitespace().any(|w| w == address) {
                return Some((s.socket_path.clone(), p.get("pane_id").map(py_str).unwrap_or_default()));
            }
        }
    }
    let info = hc::get(address).unwrap_or(json!({}));
    for (key, value) in info.get("labels").and_then(Value::as_object).into_iter().flatten() {
        let value = py_str(value);
        if key.starts_with("hf.pane.") && value.contains(':') {
            let (name, pane_id) = value.split_once(':').unwrap();
            if let Some(s) = running.iter().find(|s| s.name == name) {
                return Some((s.socket_path.clone(), pane_id.to_string()));
            }
        }
    }
    None
}

/// 活动会话跳到所在位置；没有窗格时在当前 Herdr 会话新开标签 attach。返回给人看的说明。
pub fn open_session(s: &Value) -> Result<String, String> {
    if s.get("socket").is_some_and(truthy) && s.get("pane").is_some_and(truthy) {
        focus_pane(&text(s, "socket"), &text(s, "pane"))?;
        return Ok("已切换到会话所在窗格".into());
    }
    let address = text(s, "terminal");
    if address.is_empty() {
        return Err("会话没有可跳转的终端或窗格".into());
    }
    if let Some((socket, pane_id)) = attached_pane(&address) {
        focus_pane(&socket, &pane_id)?;
        return Ok(format!("已切换到 {address} 所在窗格"));
    }
    let title = Some(text(s, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| address.clone());
    let label: String = title.chars().take(30).collect();
    let (session, _, tab) = crate::spawn::open_tab(&address, &label, None, None, true)?;
    if tab.is_empty() {
        return Err("不在 Herdr 中，无法打开标签".into());
    }
    Ok(format!("已在 Herdr 会话 {session} 新开标签 attach 到 {address}"))
}

fn native_id_ok(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// 原生会话的启动目录：Claude 只能在启动目录里按编号恢复，Codex 取状态库记录的目录。
fn start_cwd(agent: &str, sid: &str) -> Option<String> {
    if agent == "claude" {
        let root = crate::paths::home().join(".claude/projects");
        let mut dirs: Vec<_> = std::fs::read_dir(&root).ok()?.filter_map(Result::ok).map(|e| e.path()).collect();
        dirs.sort();
        let file = dirs.into_iter().map(|d| d.join(format!("{sid}.jsonl"))).find(|f| f.is_file())?;
        let known = crate::work::connect().ok().and_then(|c| scan::cached(&c, "claude_cwd")).unwrap_or(json!({}));
        let key = file.to_string_lossy().into_owned();
        let cwd = known.get(&key).filter(|v| truthy(v)).cloned().unwrap_or_else(|| scan::claude_cwd(&file));
        return cwd.as_str().map(str::to_string);
    }
    scan::codex_sessions().into_iter().find(|s| s.id == sid).map(|s| s.cwd)
}

fn fleet_agents() -> Vec<agents::Agent> {
    config::load_fleet().map(|f| f.agents).unwrap_or_else(|_| agents::defaults())
}

/// 按舰队 agent 定义的恢复参数组成命令。
fn resume_command(agent: &str, native_id: &str) -> Result<Vec<String>, String> {
    let all = fleet_agents();
    let found = agents::find(&all, agent).filter(|a| !a.resume.is_empty()).ok_or_else(|| format!("{agent} 没有恢复参数"))?;
    let mut argv = vec![agent.to_string()];
    argv.extend(found.resume.iter().map(|p| p.replace("{id}", native_id)));
    Ok(argv)
}

/// 经 `hb spawn --json` 开一个看得见的会话，返回其结果。
pub fn spawn(args: &[String]) -> Result<Value, String> {
    let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?;
    let out = Command::new(&exe)
        // 看板开的都是 agent 会话，以命令形式传入，要显式保留终端才能在中断后恢复。
        .args(["spawn", "--json", "--keep"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("无法启动 hb spawn：{e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let err = err.strip_prefix("hb spawn：").unwrap_or(&err).to_string();
        return Err(if err.is_empty() { "hb spawn 失败".into() } else { err });
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("无法解析 hb spawn 的输出：{e}"))
}

/// 在会话的启动目录恢复历史会话（Claude 只认启动目录下的记录），在 hc 中运行并在 Herdr 开标签。
pub fn resume_session(s: &Value) -> Result<String, String> {
    let id = s.get("id").map(py_str).unwrap_or_default();
    let (agent, native_id) = id.split_once(':').unwrap_or((&id, ""));
    if !matches!(agent, "claude" | "codex") || !native_id_ok(native_id) {
        return Err("这个会话没有可恢复的原生记录".into());
    }
    let cwd = start_cwd(agent, native_id).filter(|c| !c.is_empty()).or_else(|| Some(text(s, "cwd")).filter(|c| !c.is_empty()));
    let Some(cwd) = cwd.filter(|c| Path::new(c).is_dir()) else {
        let shown = start_cwd(agent, native_id).filter(|c| !c.is_empty()).or_else(|| Some(text(s, "cwd")).filter(|c| !c.is_empty()));
        return Err(format!("会话的启动目录不存在：{}", shown.unwrap_or_else(|| "未知".into())));
    };
    let command = resume_command(agent, native_id)?;
    let title = Some(text(s, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| native_id.to_string());
    let name: String = title.chars().take(30).collect();
    // 会话标题含中文和空格，hc 终端名不接受，只作 Herdr 标签名。
    let mut args = vec!["--cwd".to_string(), cwd, "--label".into(), name, "--focus".into(), "--".into()];
    args.push(crate::ssh_manage::stable_hf());
    args.push("launch".into());
    args.push("--in-hc".into());
    args.extend(command);
    let result = spawn(&args)?;
    let note = text(&result, "note");
    Ok(format!("已在 {} 恢复会话{}", text(&result, "address"), if note.is_empty() { String::new() } else { format!("（{note}）") }))
}

/// 本机装有的 agent（舰队定义里有命令在 PATH 上的）。
pub fn installed_agents() -> Vec<String> {
    fleet_agents()
        .into_iter()
        .filter(|a| {
            let commands = if a.commands.is_empty() { vec![a.name.clone()] } else { a.commands.clone() };
            commands.iter().any(|c| hc::which(c).is_some())
        })
        .map(|a| a.name)
        .collect()
}

// ---- 询问之前的会话（work/actions.ask 与 prefill）----

/// native.transcript：原生会话记录文件，供新会话读取上下文。
fn transcript(agent: &str, sid: &str) -> Option<String> {
    if agent == "claude" {
        let root = crate::paths::home().join(".claude/projects");
        let dirs: Vec<_> = std::fs::read_dir(&root).ok()?.filter_map(Result::ok).map(|e| e.path()).collect();
        return dirs.into_iter().map(|d| d.join(format!("{sid}.jsonl"))).find(|f| f.is_file()).map(|f| f.to_string_lossy().into_owned());
    }
    let database = scan::codex_database()?;
    let c = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = c.busy_timeout(Duration::from_secs(1));
    let row: Option<String> = c.query_row("SELECT rollout_path FROM threads WHERE id=?", [sid], |r| r.get(0)).ok();
    row.filter(|p| !p.is_empty())
}

/// actions.write_manifest：多个会话写成清单（代理、编号、会话记录、工作树及其未提交与未推送情况）。
fn write_manifest(picks: &[Value], paths: &[Option<String>]) -> Result<String, String> {
    let trees = crate::work::connect().map(|c| scan::records(&c, "trees")).unwrap_or_default();
    let now = crate::pyos::now();
    let mut lines = vec![
        format!("# 待处理的会话（{} 个）", picks.len()),
        String::new(),
        format!("生成于 {}。会话记录是 JSONL 文件，可以直接读取了解之前做了什么。", crate::pyos::strftime_local("%Y-%m-%d %H:%M", now)),
        String::new(),
    ];
    for (i, (p, path)) in picks.iter().zip(paths).enumerate() {
        let tree_path = text(p, "tree");
        let empty = json!({});
        let t = trees.iter().rev().find(|t| t.get("path").map(py_str).as_deref() == Some(tree_path.as_str())).unwrap_or(&empty);
        let get = |k: &str| t.get(k).map(py_str).unwrap_or_else(|| "-".into());
        let files: Vec<Value> = t.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
        let session = p.get("session").map(py_str).unwrap_or_default();
        let title = Some(text(p, "title")).filter(|s| !s.is_empty()).unwrap_or_else(|| session.clone());
        let live = if p.get("live").is_some_and(truthy) { "运行中" } else { "已关闭" };
        lines.push(format!("## {}. {title}", i + 1));
        lines.push(String::new());
        lines.push(format!("- 代理：{}（{live}，最后操作 {}）", py_str(&p["agent"]), crate::work_report::ago(p.get("last"), now)));
        lines.push(format!("- 编号：{}", session.split_once(':').map(|(_, b)| b).unwrap_or("")));
        lines.push(format!("- 会话记录：{}", path.as_deref().unwrap_or("未找到")));
        let target = t.get("target").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| "-".into());
        lines.push(format!("- 工作树：{tree_path}（分支 {}，目标 {target}，建议 {}，未推送 {}）", get("branch"), get("advice"), get("unpushed")));
        if !files.is_empty() {
            let shown: Vec<String> = files.iter().take(20).map(|f| format!("{} {}", py_str(&f["status"]), py_str(&f["path"]))).collect();
            lines.push(format!("- 未提交 {} 个：{}{}", files.len(), shown.join("、"), if files.len() > 20 { " 等" } else { "" }));
        }
        lines.push(String::new());
    }
    let folder = crate::paths::state_dir().join("work").join("asks");
    std::fs::create_dir_all(&folder).map_err(|e| crate::util::os_error(&e, Some(&folder)))?;
    let target = folder.join(format!("{}.md", crate::pyos::strftime_local("%Y%m%d-%H%M%S", now)));
    std::fs::write(&target, lines.join("\n")).map_err(|e| crate::util::os_error(&e, Some(&target)))?;
    Ok(target.to_string_lossy().into_owned())
}

/// 是否都是可显示字符：不含控制字符与换行等。
fn printable(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() || (c.is_whitespace() && c != ' '))
}

/// actions.ask：新开 agent，就绪后在输入框键入（不发送）之前会话的引用，等用户补充要它做的事。
/// picks：{session, agent, tree, title, live, last}。单个会话直接引用编号与记录文件，多个写成清单。
pub fn ask(picks: &[Value], agent: &str) -> Result<String, String> {
    let id_of = |p: &Value| p.get("session").map(py_str).unwrap_or_default().split_once(':').map(|(_, b)| b.to_string()).unwrap_or_default();
    let valid: Vec<&Value> = picks.iter().filter(|p| matches!(p.get("agent").and_then(Value::as_str), Some("claude" | "codex")) && native_id_ok(&id_of(p))).collect();
    if valid.is_empty() {
        return Err("所选会话没有可引用的原生记录".into());
    }
    let trees: Vec<String> = valid.iter().map(|p| p.get("tree").map(py_str).unwrap_or_default()).collect();
    let cwd = if valid.len() == 1 { trees[0].clone() } else { crate::pyos::commonpath(&trees) };
    if !Path::new(&cwd).is_dir() {
        return Err(format!("目录不存在：{cwd}"));
    }
    let paths: Vec<Option<String>> = valid.iter().map(|p| transcript(&py_str(&p["agent"]), &id_of(p))).collect();
    let (text_line, label) = if valid.len() == 1 {
        let a = py_str(&valid[0]["agent"]);
        let capital = format!("{}{}", a[..1].to_uppercase(), &a[1..]);
        let id = id_of(valid[0]);
        let record = paths[0].as_ref().map(|p| format!("，会话记录 {p}")).unwrap_or_default();
        let title = Some(text(valid[0], "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| id.clone());
        (format!("参考之前在这个目录工作的 {capital} 会话（编号 {id}{record}）："), format!("询问 {}", title.chars().take(24).collect::<String>()))
    } else {
        // 换行会被 agent 当作回车发送，多个会话写进清单文件，输入框只键入一行。
        let owned: Vec<Value> = valid.iter().map(|v| (*v).clone()).collect();
        let manifest = write_manifest(&owned, &paths)?;
        (format!("请先阅读 {manifest}，其中列出了 {} 个之前的会话及其工作树：", valid.len()), format!("询问 {} 个会话", valid.len()))
    };
    if !printable(&text_line) {
        return Err("会话引用含控制字符，请手动引用".into());
    }
    let result = spawn(&["--cwd".into(), cwd, "--label".into(), label, "--focus".into(), "--".into(), agent.to_string()])?;
    let address = result.get("address").map(py_str).unwrap_or_default();
    let tab = result.get("tab").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    if tab.is_empty() {
        return Ok(format!("已在 {address} 启动 {agent}；不在 Herdr 中，草稿未键入：{text_line}"));
    }
    let session = result.get("session").map(py_str).unwrap_or_default();
    let sock = sessions::herdr_sessions().unwrap_or_default().into_iter().find(|s| s.name == session).map(|s| s.socket_path).unwrap_or_default();
    // 后台等 agent 就绪再键入，看板可以先关闭：以新会话运行本程序的 prefill 模式。
    let exe = crate::paths::hf_exe().map_err(|e| e.to_string())?;
    let payload = json!([address, sock, tab, text_line]).to_string();
    let mut command = Command::new(exe);
    command.env(PREFILL_ENV, payload).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid 在 fork 之后、exec 之前调用，是异步信号安全的。
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map_err(|e| format!("无法启动后台键入：{e}"))?;
    Ok(format!("已在 {address} 启动 {agent}，就绪后在输入框键入引用（不发送）"))
}

/// 后台键入草稿的进程由这个环境变量进入（值为 JSON 数组 [地址, socket, 标签页, 草稿]，见 main.rs）。
pub const PREFILL_ENV: &str = "HB_WORK_PREFILL";

/// actions.prefill：等 hc 终端里的 agent 空闲后，向 attach 它的 Herdr 窗格键入草稿（不按回车）。
fn prefill(address: &str, socket: &str, tab: &str, text: &str) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    while std::time::Instant::now() < deadline {
        let info = hc::call(&["get", address], Duration::from_secs(5)).ok().filter(Value::is_object).unwrap_or(json!({}));
        if let Some(state) = info.get("state").filter(|s| !s.is_null()) {
            if state.as_str() != Some("live") {
                return Err(format!("hc 终端 {address} 已退出"));
            }
        }
        let status = info.get("status").cloned().unwrap_or(Value::Null);
        let state = if status.is_object() { status.get("state").cloned().unwrap_or(Value::Null) } else { status };
        if matches!(state.as_str(), Some("idle" | "done")) {
            let snap = snapshot(socket)?;
            let pane = snap
                .get("panes")
                .and_then(Value::as_array)
                .and_then(|ps| ps.iter().find(|p| p.get("tab_id").map(py_str).as_deref() == Some(tab)).map(|p| py_str(&p["pane_id"])))
                .ok_or("询问标签页已关闭")?;
            return herdr(&["pane", "send-text", &pane, text], socket);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("hc 终端 {address} 等待 agent 就绪超时"))
}

/// `HB_WORK_PREFILL` 模式的入口：失败时在 Herdr 里提示草稿内容。
pub fn prefill_main(payload: &str) -> i32 {
    let v: Value = serde_json::from_str(payload).unwrap_or(json!([]));
    let item = |i: usize| v.get(i).map(py_str).unwrap_or_default();
    let (address, socket, tab, text) = (item(0), item(1), item(2), item(3));
    if let Err(error) = prefill(&address, &socket, &tab, &text) {
        let _ = herdr(&["notification", "show", "询问草稿未键入", "--body", &format!("{error}；草稿：{text}")], &socket);
        return 1;
    }
    0
}
