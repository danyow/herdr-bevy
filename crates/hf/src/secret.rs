//! 机密（age）：`hb secret {init,list,get,set,rm,escrow,recover}`。
//!
//! 机密用 age 加密成配置仓库内的 secrets.age，随配置一起提交与备份，私钥只在各节点本地（age.key）。
//! 调用 age / age-keygen 命令行；本机没有时从官方 GitHub Release 下载到 ~/.local/bin。

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::{config, config_cmd, fleetgit, hc, paths, pyjson, util};

const ACTIONS: [&str; 7] = ["init", "list", "get", "set", "rm", "escrow", "recover"];
pub const AGE_VERSION: &str = "v1.3.2";
/// 各平台压缩包的 SHA-256。换版本时一起改：从官方 Release 下载后计算，并与 GitHub 登记的摘要核对。
const AGE_SHA256: [(&str, &str); 4] = [
    ("linux-amd64", "cbe24006683f8eb669266162894b9a522a1af52f2665fbc63a4bb032ed26ac10"),
    ("linux-arm64", "6b8dc4333c53a5a57c9e5834e3a48f92605d7154014cd07269ff3327db5d37f4"),
    ("darwin-amd64", "1d1e4bc66e1427edad7739ae7616157de0e79db8b6d2a1497d7d9925fb06a539"),
    ("darwin-arm64", "e2020b073c44f692685a24d6abc378817eb81ffaaf49fd0531ef8565f767f2f5"),
];

fn parser() -> Parser {
    Parser {
        prog: "hb secret",
        description: "",
        args: vec![
            Arg::flag(&["--json"], "json", "list 时只输出名称和设置时间"),
            Arg::positional("action", "").choices(&ACTIONS),
            Arg::positional("name", "").optional(),
        ],
    }
}

pub fn key_file() -> PathBuf {
    paths::config_dir().join("age.key")
}

pub fn secrets_file() -> PathBuf {
    fleetgit::fleet_dir().join("secrets.age")
}

fn escrow_file() -> PathBuf {
    fleetgit::fleet_dir().join("age.key.age")
}

fn node_secret_file(node: &str) -> PathBuf {
    fleetgit::fleet_dir().join("node-secrets").join(format!("{node}.age"))
}

fn text(output: &std::process::Output, stderr: bool) -> String {
    String::from_utf8_lossy(if stderr { &output.stderr } else { &output.stdout }).into_owned()
}

fn ok(output: &Option<std::process::Output>) -> bool {
    output.as_ref().is_some_and(|o| o.status.success())
}

// ---- age 命令行 ----

/// age / age-keygen 的路径；没有时自动从官方 GitHub Release 下载到 ~/.local/bin（无需 sudo）。
pub fn age(name: &str) -> Result<String, String> {
    let local = paths::bin_dir().join(name);
    if let Some(found) = hc::which(name) {
        return Ok(found.to_string_lossy().into_owned());
    }
    if local.exists() {
        return Ok(local.to_string_lossy().into_owned());
    }
    install_age()?;
    if !local.exists() {
        return Err(format!("安装 age 后仍找不到 {name}"));
    }
    Ok(local.to_string_lossy().into_owned())
}

fn machine() -> String {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } != 0 {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(uts.machine.as_ptr()) }.to_string_lossy().into_owned()
}

fn install_age() -> Result<(), String> {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let os_name = match platform {
        "linux" | "darwin" => platform,
        _ => "",
    };
    let raw_machine = machine();
    let arch = match raw_machine.to_lowercase().as_str() {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        _ => "",
    };
    if os_name.is_empty() || arch.is_empty() {
        return Err(format!("不支持自动安装 age：{platform}/{raw_machine}，请手动安装"));
    }
    let url = format!("https://github.com/FiloSottile/age/releases/download/{AGE_VERSION}/age-{AGE_VERSION}-{os_name}-{arch}.tar.gz");
    let bin_dir = paths::bin_dir();
    fs::create_dir_all(&bin_dir).map_err(|e| util::os_error(&e, Some(&bin_dir)))?;
    let tmp = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let archive = tmp.0.join("age.tar.gz");
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let r = hc::run(&["curl".into(), "-fsSL".into(), url.clone(), "-o".into(), s(&archive)], Duration::from_secs(120), None);
    if !ok(&r) {
        return Err(format!("下载 age 失败：{url}"));
    }
    // age 用来解密全部机密：哈希不符时，在解压之前停下。
    let platform = format!("{os_name}-{arch}");
    let want = AGE_SHA256.iter().find(|(name, _)| *name == platform).map(|(_, sum)| *sum).unwrap_or_default();
    if crate::upgrade::sha256_file(&archive)? != want {
        return Err(format!("age 的 SHA-256 与登记的不符，没有安装：{url}"));
    }
    let r = hc::run(&["tar".into(), "-xzf".into(), s(&archive), "-C".into(), s(&tmp.0)], Duration::from_secs(60), None);
    if !ok(&r) {
        return Err("解压 age 失败".into());
    }
    for name in ["age", "age-keygen"] {
        let src = tmp.0.join("age").join(name);
        let dst = bin_dir.join(name);
        fs::copy(&src, &dst).map_err(|e| util::os_error(&e, Some(&src)))?;
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).map_err(|e| util::os_error(&e, Some(&dst)))?;
    }
    util::log("INFO", &format!("已安装 age {AGE_VERSION} 到 {}", bin_dir.display()));
    Ok(())
}

pub fn recipients() -> Result<Vec<String>, String> {
    let fleet = config::load_fleet()?;
    Ok(fleet
        .raw
        .get("secrets")
        .and_then(Value::as_object)
        .and_then(|s| s.get("recipients"))
        .and_then(Value::as_array)
        .map(|items| items.iter().map(py_str).collect())
        .unwrap_or_default())
}

/// 取值文本（机密取值与配置里的简单类型）。
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Null => "None".into(),
        Value::Number(n) if n.is_f64() => pyjson::float_repr(n.as_f64().unwrap_or(0.0)),
        other => other.to_string(),
    }
}

pub fn encrypt_text(text: &str, keys: &[String]) -> Result<String, String> {
    if keys.is_empty() {
        return Err("还没有机密接收者，先运行 hb secret init".into());
    }
    let mut argv = vec![age("age")?, "-a".into()];
    for key in keys {
        argv.push("-r".into());
        argv.push(key.clone());
    }
    match hc::run(&argv, Duration::from_secs(30), Some(text)) {
        Some(o) if o.status.success() && !o.stdout.is_empty() => Ok(self::text(&o, false)),
        Some(o) => Err(format!("加密失败：{}", self::text(&o, true).trim())),
        None => Err("加密失败：超时".into()),
    }
}

pub fn decrypt_text(input: &str) -> Result<String, String> {
    let path = key_file();
    if !path.exists() {
        return Err(format!("本机没有 age 私钥 {}；从密码管理器或其他节点复制过来", path.display()));
    }
    let argv = vec![age("age")?, "-d".into(), "-i".into(), path.to_string_lossy().into_owned()];
    match hc::run(&argv, Duration::from_secs(30), Some(input)) {
        Some(o) if o.status.success() => Ok(text(&o, false)),
        Some(o) => Err(format!("解密失败：{}", text(&o, true).trim())),
        None => Err("解密失败：超时".into()),
    }
}

/// 本机在舰队中声明了独立机密身份时返回节点名。
fn isolated_node() -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let name = config::load_node().name;
    Ok(match fleet.node(&name) {
        Some(node) if node.raw.get("secret_recipient").is_some_and(config::truthy) => name,
        _ => String::new(),
    })
}

fn parse_secrets(text: &str) -> Result<Map<String, Value>, String> {
    let text = if text.is_empty() { "{}" } else { text };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("机密内容不是 JSON 对象".into()),
        Err(e) => Err(pyjson::loads_error(text, &e)),
    }
}

pub fn load_secrets() -> Result<Map<String, Value>, String> {
    let isolated = isolated_node()?;
    if !isolated.is_empty() && node_secret_file(&isolated).exists() {
        let path = node_secret_file(&isolated);
        let data = fs::read_to_string(&path).map_err(|e| util::os_error(&e, Some(&path)))?;
        return parse_secrets(&decrypt_text(&data)?);
    }
    if !secrets_file().exists() {
        return Ok(Map::new());
    }
    if !key_file().exists() {
        return Err(format!("本机没有 age 私钥 {}；从密码管理器或其他节点复制过来", key_file().display()));
    }
    let argv = vec![age("age")?, "-d".into(), "-i".into(), key_file().to_string_lossy().into_owned(), secrets_file().to_string_lossy().into_owned()];
    match hc::run(&argv, Duration::from_secs(20), None) {
        Some(o) if o.status.success() => parse_secrets(&text(&o, false)),
        Some(o) => Err(format!("解密失败：{}", text(&o, true).trim())),
        None => Err("解密失败：超时".into()),
    }
}

/// 扩展登记的按节点存放的机密段；结构不符时报错，不能把整段发给隔离节点。
fn node_sections(fleet: &config::Fleet, data: &Map<String, Value>) -> Result<Vec<String>, String> {
    let sections = crate::ext::node_secrets(&fleet.raw);
    for name in &sections {
        if data.get(name).is_some_and(|v| !v.get("nodes").is_some_and(Value::is_object) || v.get("version").is_none()) {
            return Err(format!("机密段 {name} 登记在 node_secrets 里，结构应为 {{\"version\": …, \"nodes\": {{节点: …}}}}，已停止写入"));
        }
    }
    Ok(sections)
}

/// 按节点生成最小密文，隔离环境不需要也拿不到舰队主密文。
fn write_node_secrets(data: &Map<String, Value>) -> Result<(), String> {
    let fleet = config::load_fleet()?;
    let sections = node_sections(&fleet, data)?;
    for node in fleet.nodes {
        let Some(recipient) = node.raw.get("secret_recipient").filter(|v| config::truthy(v)) else { continue };
        let mut scoped = json!({});
        for name in &sections {
            let Some(section) = data.get(name) else { continue };
            let mut own = Map::new();
            own.extend(section["nodes"].get(&node.name).map(|v| (node.name.clone(), v.clone())));
            scoped[name.as_str()] = json!({"version": section["version"], "nodes": own});
        }
        let text = encrypt_text(&pyjson::dumps(&scoped), &[py_str(recipient)])?;
        let path = node_secret_file(&node.name);
        util::atomic_write(&path, text.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
    }
    Ok(())
}

/// 只用一次原子替换更新本地密文，不提交、不推送、不通知节点。
pub fn write_secrets(data: &Map<String, Value>) -> Result<(), String> {
    if !isolated_node()?.is_empty() {
        return Err("这台设备使用隔离机密，不能修改舰队机密；请在控制端操作".into());
    }
    let keys = recipients()?;
    if keys.is_empty() {
        return Err("还没有机密接收者，先运行 hb secret init".into());
    }
    // 写主密文之前先核对；配置警告由后面按节点写入时的读取给出，这里不重复。
    node_sections(&config::quietly(config::load_fleet)?, data)?;
    let mut argv = vec![age("age")?, "-a".into()];
    for key in &keys {
        argv.push("-r".into());
        argv.push(key.clone());
    }
    let payload = pyjson::dumps(&Value::Object(data.clone()));
    let out = match hc::run(&argv, Duration::from_secs(20), Some(&payload)) {
        Some(o) if o.status.success() && !o.stdout.is_empty() => text(&o, false),
        Some(o) => return Err(format!("加密失败：{}", text(&o, true).trim())),
        None => return Err("加密失败：超时".into()),
    };
    // age 先写到标准输出，再以 fsync + rename 原子替换，读方不会看到半个文件。
    util::atomic_write(&secrets_file(), out.as_bytes(), 0o644).map_err(|e| util::os_error(&e, None))?;
    write_node_secrets(data)
}

pub fn save_secrets(data: &Map<String, Value>) -> Result<Vec<String>, String> {
    write_secrets(data)?;
    Ok(config_cmd::publish("更新机密"))
}

fn init_key() -> Result<Vec<String>, String> {
    let path = key_file();
    let mut notes = Vec::new();
    let s = path.to_string_lossy().into_owned();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| util::os_error(&e, Some(dir)))?;
        }
        let r = hc::run(&[age("age-keygen")?, "-o".into(), s.clone()], Duration::from_secs(10), None);
        if !ok(&r) {
            return Err("生成 age 密钥失败".into());
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| util::os_error(&e, Some(&path)))?;
        notes.push(format!("已生成私钥 {s}，请把文件内容保存到密码管理器"));
    }
    let public = hc::run(&[age("age-keygen")?, "-y".into(), s], Duration::from_secs(10), None)
        .map(|o| text(&o, false).trim().to_string())
        .unwrap_or_default();
    if !public.is_empty() && !recipients()?.contains(&public) {
        let mut all: Vec<Value> = recipients()?.into_iter().map(Value::String).collect();
        all.push(Value::String(public.clone()));
        config_cmd::set_value("secrets.recipients", Some(&pyjson::dumps(&Value::Array(all))))?;
        notes.push(format!("已把公钥 {public} 加入 [secrets] recipients"));
        notes.extend(config_cmd::publish("添加机密接收者"));
    }
    Ok(notes)
}

/// 交互运行（继承终端），返回退出码；启动失败返回系统错误说明。
fn call(argv: &[String]) -> Result<i32, String> {
    std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map(|s| s.code().unwrap_or(-1))
        .map_err(|e| util::os_error(&e, Some(Path::new(&argv[0]))))
}

/// 用口令（age scrypt）加密本机私钥并提交到配置仓库；口令由 age 在终端中询问两次。
fn escrow() -> Result<Vec<String>, String> {
    if !key_file().exists() {
        return Err("本机还没有私钥，先运行 hb secret init".into());
    }
    let out = escrow_file();
    let tmp = out.with_extension("tmp");
    println!("请设置托管口令（至少 16 位或 4 个以上随机单词；遗失口令将无法从仓库恢复私钥）：");
    let argv = vec![age("age")?, "-p".into(), "-a".into(), "-o".into(), tmp.to_string_lossy().into_owned(), key_file().to_string_lossy().into_owned()];
    let rc = call(&argv)?;
    if rc != 0 || !tmp.exists() {
        let _ = fs::remove_file(&tmp);
        return Err("加密已取消或失败".into());
    }
    fs::rename(&tmp, &out).map_err(|e| util::os_error(&e, Some(&tmp)))?;
    fs::set_permissions(&out, fs::Permissions::from_mode(0o644)).map_err(|e| util::os_error(&e, Some(&out)))?;
    let mut notes = vec![format!("已用口令加密私钥：{}", out.display())];
    notes.extend(config_cmd::publish("托管 age 私钥（口令加密）"));
    Ok(notes)
}

/// 在新机器上用托管口令恢复私钥。
fn recover() -> Result<Vec<String>, String> {
    let src = escrow_file();
    if !src.exists() {
        return Err(format!("配置仓库中没有托管的私钥（{}）", src.display()));
    }
    let key = key_file();
    if key.exists() {
        return Err(format!("本机已有私钥 {}，如需覆盖请先手动移走", key.display()));
    }
    if let Some(dir) = key.parent() {
        fs::create_dir_all(dir).map_err(|e| util::os_error(&e, Some(dir)))?;
    }
    let tmp = key.with_extension("tmp");
    println!("请输入托管口令：");
    let argv = vec![age("age")?, "-d".into(), "-o".into(), tmp.to_string_lossy().into_owned(), src.to_string_lossy().into_owned()];
    let rc = call(&argv)?;
    if rc != 0 || !tmp.exists() {
        let _ = fs::remove_file(&tmp);
        return Err("解密失败（口令错误？）".into());
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| util::os_error(&e, Some(&tmp)))?;
    fs::rename(&tmp, &key).map_err(|e| util::os_error(&e, Some(&tmp)))?;
    load_secrets()?; // 校验能解开机密
    Ok(vec![format!("已恢复私钥 {}，机密可正常解密", key.display())])
}

fn names(data: &Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<String> = data.keys().filter(|k| !k.ends_with(".set_at")).cloned().collect();
    keys.sort();
    keys
}

fn run(action: &str, name: Option<&str>, as_json: bool) -> Result<i32, String> {
    // 没有给名称时：键写成 "null"，拼接时写成 "None"。
    let key = name.unwrap_or("null");
    let stamp_key = format!("{}.set_at", name.unwrap_or("None"));
    match action {
        "init" => config_cmd::print_notes(init_key()?),
        "escrow" => config_cmd::print_notes(escrow()?),
        "recover" => config_cmd::print_notes(recover()?),
        "list" => {
            let data = load_secrets()?;
            if as_json {
                let rows: Vec<Value> = names(&data)
                    .into_iter()
                    .map(|k| json!({"name": k, "set_at": data.get(&format!("{k}.set_at")).cloned().unwrap_or(Value::Null)}))
                    .collect();
                println!("{}", pyjson::dumps_indent(&Value::Array(rows), 2));
                return Ok(0);
            }
            for k in names(&data) {
                match data.get(&format!("{k}.set_at")).filter(|v| config::truthy(v)) {
                    Some(at) => println!("{k}  设置于 {}", util::strftime_local("%Y-%m-%d", at.as_f64().unwrap_or(0.0))),
                    None => println!("{k}"),
                }
            }
        }
        "get" => {
            let data = load_secrets()?;
            match data.get(key).filter(|v| !v.is_null()) {
                Some(value) if name.is_some() => println!("{}", py_str(value)),
                _ => return Ok(1),
            }
        }
        "set" => {
            let mut data = load_secrets()?;
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).map_err(|e| util::os_error(&e, None))?;
            data.insert(key.to_string(), Value::String(input.trim_end_matches('\n').to_string()));
            // 记录设置时间，用于判断 auth key 是否快过期。
            data.insert(stamp_key, json!(util::now() as i64));
            config_cmd::print_notes(save_secrets(&data)?);
        }
        "rm" => {
            let mut data = load_secrets()?;
            if name.is_some() {
                data.shift_remove(key);
            }
            config_cmd::print_notes(save_secrets(&data)?);
        }
        _ => unreachable!(),
    }
    Ok(0)
}

pub fn main(args: &[OsString]) -> i32 {
    let m = match parser().parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match run(m.value("action").unwrap_or(""), m.value("name"), m.flag("json")) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hb: {e}");
            1
        }
    }
}
