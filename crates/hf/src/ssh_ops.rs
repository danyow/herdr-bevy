//! hb ssh 运维端的写操作。
//!
//! 签名策略的生成（ssh-keygen -Y sign）、版本递增、提交配置仓库、经独立管理端点投递 `hb ssh receive`
//! 或写入端的 `hb internal ssh-keyfiles`、回执记账都在这里。回执日志的结构异常时，
//! 在任何副作用之前停下（[`Run`] 为 Ok(None)）。机外线路的 Tailscale 管理 API 经 pyhttp 调用（固定端点、不跟随重定向）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Fleet};
use crate::pyos::py_str;
use crate::ssh_access::{self, Policy};
use crate::ssh_derive::{self, MANUAL, VERIFIED, WAITING};
use crate::{fleetgit, hc, paths, pyjson, routes, secret, util};

pub const FAILED: &str = "失败";
pub const NO_INIT: &str = "请先用 hb ssh init 初始化运维签名和管理密钥";
pub const NO_OPERATOR: &str = "请在持有 SSH 策略签名私钥的运维端操作；带 secrets 角色的设备会自动获得";
pub const LEGACY: &str = "SSH 策略是旧格式，请在运维端运行 hb ssh sync 预览，再加 --apply 升级";
pub const REMOTE_HF: &str = r#"h="$HOME/.local/bin/hb"; [ -x "$h" ] || h=hb; exec "$h" "$@""#;
const KEYS_FILE: &str = "ssh-keys.age";
const SECRETS_FILE: &str = "ssh-ops.age";
const UNREACHABLE_HINTS: [&str; 6] =
    ["timed out", "connection refused", "no route to host", "could not resolve hostname", "network is unreachable", "connection reset"];

/// 说明前的标记：带这个标记的错误按 `hb: 说明` 输出并退出 1，不加命令前缀。
pub const TRACEBACK: &str = "\u{1}traceback\u{1}";

pub fn traceback(message: &str) -> String {
    format!("{TRACEBACK}{message}")
}

pub struct Res {
    pub lines: Vec<String>,
    pub ok: bool,
}

impl Res {
    pub fn new(lines: Vec<String>) -> Res {
        Res { lines, ok: true }
    }
    pub fn with(lines: Vec<String>, ok: bool) -> Res {
        Res { lines, ok }
    }
}

/// Ok(None) 表示回执日志结构异常，尚未产生副作用；调用方以 LEDGER_UNUSUAL 报错。
pub type Run = Result<Option<Res>, String>;

fn run(argv: &[String], timeout: u64, input: Option<&str>) -> Option<std::process::Output> {
    hc::run(argv, Duration::from_secs(timeout), input)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn code(output: &std::process::Output) -> i32 {
    crate::roles::exit_code(&output.status)
}

fn strings(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|s| s.to_string()).collect()
}

pub fn lock(path: &Path) -> Result<util::Lock, String> {
    util::lock_exclusive(path, false).map_err(|e| util::os_error(&e, Some(path)))
}

fn write(path: &Path, data: &str, mode: u32) -> Result<(), String> {
    util::atomic_write(path, data.as_bytes(), mode).map_err(|e| util::os_error(&e, Some(path)))
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| util::os_error(&e, Some(path)))?;
    let text = String::from_utf8(bytes).map_err(|e| {
        let at = e.utf8_error().valid_up_to();
        let byte = e.as_bytes()[at];
        format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: invalid start byte")
    })?;
    // 统一换行。
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// 逐级创建目录，末级目录用 0700；已存在时不改动。
fn mkdir_private(dir: &Path) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| util::os_error(&e, Some(parent)))?;
    }
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(_) if dir.is_dir() => Ok(()),
        Err(e) => Err(util::os_error(&e, Some(dir))),
    }
}

/// 临时目录：随返回值删除。
struct Tmp(PathBuf);

impl Tmp {
    fn new(prefix: &str) -> Result<Tmp, String> {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir();
        for i in 0..100u32 {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
            let path = base.join(format!("{prefix}{:x}{i}", nanos ^ std::process::id()));
            if std::fs::DirBuilder::new().mode(0o700).create(&path).is_ok() {
                return Ok(Tmp(path));
            }
        }
        Err("无法创建临时目录".into())
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn me() -> String {
    config::load_node().name
}

fn account() -> String {
    crate::ssh_keyfiles::account_name()
}

fn py_true(value: Option<&Value>) -> bool {
    value.is_some_and(config::truthy)
}

fn pub_path(path: &Path) -> PathBuf {
    path.with_extension("pub")
}

// ---- 运维端身份 ----

pub fn operator() -> bool {
    ssh_access::signing_key().is_file() && ssh_access::authority_path().is_file()
}

fn keys_path() -> PathBuf {
    fleetgit::fleet_dir().join(KEYS_FILE)
}

const OPERATOR_KEYS: [(&str, fn() -> PathBuf, &str); 2] = [
    ("signing", ssh_access::signing_key, "herdr-bevy 运维签名"),
    ("management", ssh_access::management_key, "herdr-bevy 运维连接"),
];

/// SSH 运维私钥归 secrets 角色：只有持有舰队 age 私钥的设备能托管和解出。
fn fleet_age_key() -> Result<bool, String> {
    Ok(secret::key_file().is_file() && !secret::recipients()?.is_empty())
}

fn stored_keys() -> Result<Map<String, Value>, String> {
    let plain = secret::decrypt_text(&read_text(&keys_path())?)?;
    let plain = if plain.is_empty() { "{}".to_string() } else { plain };
    let data: Value = serde_json::from_str(&plain).map_err(|e| pyjson::loads_error(&plain, &e))?;
    match data {
        Value::Object(m) if OPERATOR_KEYS.iter().all(|(name, _, _)| m.get(*name).is_some_and(Value::is_string)) => Ok(m),
        _ => Err("托管的运维私钥格式无效".into()),
    }
}

/// 用舰队 age 接收者加密两把运维私钥并提交，任一 secrets 设备都能解开。
fn store_keys() -> Result<String, String> {
    let mut payload = Map::new();
    for (name, path, _) in OPERATOR_KEYS {
        payload.insert(name.into(), json!(read_text(&path())?));
    }
    let encrypted = secret::encrypt_text(&ssh_access::to_json(&Value::Object(payload)), &secret::recipients()?)?;
    let _lock = fleetgit::config_lock()?;
    write(&keys_path(), &encrypted, 0o644)?;
    commit("托管 SSH 运维私钥（舰队 age 加密）", &[KEYS_FILE])?;
    Ok("已用舰队 age 加密托管运维私钥，带 secrets 角色的设备会自动获得运维能力".into())
}

/// 解出托管的运维私钥，核对它能验证仓库中的策略后固定签名公钥。
fn restore_keys() -> Result<(String, String), String> {
    let mut present = Vec::new();
    for (_, path, _) in OPERATOR_KEYS {
        for item in [path(), pub_path(&path())] {
            if item.exists() {
                present.push(item.display().to_string());
            }
        }
    }
    if !present.is_empty() {
        return Err(format!("本机已有部分运维密钥，请核对后移走：{}", present.join("、")));
    }
    let data = stored_keys()?;
    let mut written: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<(String, String), String> {
        for (name, path, _) in OPERATOR_KEYS {
            let target = path();
            mkdir_private(target.parent().unwrap())?;
            written.push(target.clone());
            write(&target, data[name].as_str().unwrap_or(""), 0o600)?;
        }
        let signing = ssh_access::ensure_pair(&ssh_access::signing_key(), OPERATOR_KEYS[0].2)?;
        let management = ssh_access::ensure_pair(&ssh_access::management_key(), OPERATOR_KEYS[1].2)?;
        if let Some(document) = ssh_access::read_document(&ssh_access::policy_path())? {
            let payload = ssh_access::to_json(document.get("policy").unwrap_or(&Value::Null));
            let signature = document.get("signature").map(py_str).unwrap_or_default();
            if !ssh_access::verify_with(&signing, &payload, &signature) {
                return Err("托管的签名私钥与配置仓库中的 SSH 策略不符".into());
            }
        }
        ssh_access::pin(&signing, 1)?;
        Ok((signing, management))
    })();
    if result.is_err() {
        for path in &written {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(pub_path(path));
        }
    }
    result
}

/// secrets 设备缺少本机运维私钥时，从配置仓库自动解出。
pub fn ensure_operator() -> Result<bool, String> {
    if operator() {
        return Ok(true);
    }
    if ssh_access::signing_key().exists() || !keys_path().is_file() || !fleet_age_key()? {
        return Ok(false);
    }
    restore_keys()?;
    Ok(operator())
}

fn op_lock() -> Result<util::Lock, String> {
    if !ensure_operator()? {
        return Err(NO_OPERATOR.into());
    }
    lock(&paths::state_dir().join("ssh-operator.lock"))
}

fn desired() -> Result<(Policy, Map<String, Value>), String> {
    ssh_access::desired()?.ok_or_else(|| NO_INIT.to_string())
}

// ---- 配置仓库：签名、提交、推送 ----

fn require_repo() -> Result<(), String> {
    if fleetgit::is_repo() { Ok(()) } else { Err("请先接入舰队配置仓库".into()) }
}

/// 只提交这次操作涉及的文件，保留其他配置和暂存修改。
fn commit(message: &str, files: &[&str]) -> Result<(), String> {
    let mut add = vec!["add", "--"];
    add.extend_from_slice(files);
    fleetgit::git(&add, true, 60)?;
    let mut diff = vec!["diff", "--cached", "--quiet", "--"];
    diff.extend_from_slice(files);
    let checked = fleetgit::git(&diff, false, 60)?;
    if checked.code == 1 {
        let user = format!("user.name=hb@{}", me());
        let mut argv = vec!["-c", &user, "-c", "user.email=hb@localhost", "commit", "-q", "-m", message, "--"];
        argv.extend_from_slice(files);
        fleetgit::git(&argv, true, 60)?;
    } else if checked.code != 0 {
        return Err("无法检查 SSH 配置的 Git 变更".into());
    }
    Ok(())
}

fn envelope(policy: &Policy) -> Result<Map<String, Value>, String> {
    let key = ssh_access::signing_key().to_string_lossy().into_owned();
    let argv = strings(&["ssh-keygen", "-Y", "sign", "-n", ssh_access::NAMESPACE, "-f", &key]);
    match run(&argv, 10, Some(&ssh_access::to_json(&policy.data))) {
        Some(o) if o.status.success() && text(&o.stdout).starts_with("-----BEGIN SSH SIGNATURE-----") => {
            let mut document = Map::new();
            document.insert("policy".into(), policy.data.clone());
            document.insert("signature".into(), json!(text(&o.stdout)));
            Ok(document)
        }
        _ => Err("无法签署 SSH 策略，请在可信运维端配置签名私钥".into()),
    }
}

fn save(policy: &Policy, message: &str, retire_legacy: bool) -> Result<Map<String, Value>, String> {
    require_repo()?;
    let document = envelope(policy)?;
    ssh_access::verify_document(&document, true, false)?;
    let _lock = fleetgit::config_lock()?;
    let mut files = vec![ssh_access::POLICY_FILE];
    if retire_legacy {
        if fleetgit::git(&["diff", "--quiet", "HEAD", "--", "fleet.toml"], false, 60)?.code != 0 {
            return Err("fleet.toml 有未提交变更，请先保存现有变更".into());
        }
        let mut doc = crate::config_cmd::load_doc()?;
        if let Some(nodes) = doc.get_mut("nodes").and_then(|n| n.as_table_like_mut()) {
            for (_, node) in nodes.iter_mut() {
                if let Some(table) = node.as_table_like_mut() {
                    table.remove("ssh_key");
                }
            }
        }
        crate::config_cmd::save_doc(&doc.to_string())?;
        files.push("fleet.toml");
    }
    write(&ssh_access::policy_path(), &ssh_access::to_json_pretty(&Value::Object(document.clone())), 0o644)?;
    commit(message, &files)?;
    Ok(document)
}

fn push() -> String {
    let attempt = || -> Result<String, String> {
        if !fleetgit::has_remote() {
            return Ok("SSH 策略已保存在本机配置仓库".into());
        }
        Ok(fleetgit::push_version(&fleetgit::head(), &fleetgit::branch_ref())?.0)
    };
    attempt().unwrap_or_else(|e| format!("配置仓库推送失败，可用 hb ssh retry 重试：{e}"))
}

// ---- 回执日志 ----

pub struct Ledger {
    path: PathBuf,
    pub data: Map<String, Value>,
}

impl Ledger {
    fn path() -> PathBuf {
        paths::state_dir().join("ssh-operations.json")
    }

    fn default() -> Map<String, Value> {
        let mut data = Map::new();
        for key in ["receipts", "previous", "manual"] {
            data.insert(key.into(), json!({}));
        }
        data
    }

    /// 读取回执日志；文件不是 JSON 对象时报错。
    pub fn load() -> Result<Ledger, String> {
        let data = match ssh_access::read_document(&Self::path())? {
            Some(d) if !d.is_empty() => d,
            _ => Self::default(),
        };
        Ok(Ledger { path: Self::path(), data })
    }

    /// 内容是 JSON 对象但结构异常（缺字段、类型不符）时返回真。
    /// 读不到或不是 JSON 对象时返回假：由 [`Ledger::load`] 报错。
    pub fn unusual() -> bool {
        let Ok(Some(d)) = ssh_access::read_document(&Self::path()) else { return false };
        if d.is_empty() {
            return false;
        }
        let objects = |key: &str, check: fn(&Value) -> bool| d.get(key).and_then(Value::as_object).is_some_and(|m| m.values().all(check));
        !(objects("receipts", Value::is_object)
            && objects("previous", |v| v.as_object().is_some_and(|r| r.contains_key("isolated")))
            && objects("manual", Value::is_string))
    }

    fn save(&self) -> Result<(), String> {
        write(&self.path, &ssh_access::to_json_pretty(&Value::Object(self.data.clone())), 0o600)
    }

    pub fn report(&mut self, key: &str, marker: i64, status: &str, detail: Value) -> Result<Value, String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let row = json!({"revision": marker, "status": status, "detail": detail, "at": now});
        self.data["receipts"].as_object_mut().unwrap().insert(key.into(), row.clone());
        self.save()?;
        Ok(row)
    }

    pub fn get(&self, key: &str, marker: i64) -> Value {
        match self.data["receipts"].get(key) {
            Some(row) if ssh_derive::py_eq_int(row.get("revision"), marker) => row.clone(),
            _ => json!({"status": WAITING, "detail": "等待回读"}),
        }
    }

    fn manual(&self, phase: &str) -> Option<String> {
        self.data["manual"].get(phase).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }
}

// ---- 运维凭据 ----

fn age_identity() -> PathBuf {
    paths::config_dir().join("ssh-ops.age.key")
}

/// 机外令牌使用独立 age 身份，收件人从运维端本机密钥派生。
pub fn secret_recipient(create: bool) -> Result<String, String> {
    let path = age_identity();
    if create && !path.exists() {
        match run(&[secret::age("age-keygen")?], 15, None) {
            Some(o) if o.status.success() => write(&path, &text(&o.stdout), 0o600)?,
            _ => return Err("生成运维 age 身份失败".into()),
        }
    }
    if !path.is_file() {
        return Err("请从密码管理器恢复运维 age 解密密钥，或初始化独立身份".into());
    }
    let argv = vec![secret::age("age-keygen")?, "-y".into(), path.to_string_lossy().into_owned()];
    match run(&argv, 10, None) {
        Some(o) if o.status.success() && text(&o.stdout).trim().starts_with("age1") => Ok(text(&o.stdout).trim().to_string()),
        _ => Err("运维 age 身份无效".into()),
    }
}

pub fn secrets() -> Result<Map<String, Value>, String> {
    let path = fleetgit::fleet_dir().join(SECRETS_FILE);
    if !path.is_file() {
        return Ok(Map::new());
    }
    let identity = age_identity();
    if !identity.is_file() {
        return Err("本机缺少运维 age 解密密钥".into());
    }
    let argv = vec![secret::age("age")?, "-d".into(), "-i".into(), identity.to_string_lossy().into_owned(), path.to_string_lossy().into_owned()];
    let output = match run(&argv, 15, None) {
        Some(o) if o.status.success() => text(&o.stdout),
        _ => return Err("无法解密运维凭据".into()),
    };
    match serde_json::from_str::<Value>(&output) {
        Ok(Value::Object(m)) if m.values().all(Value::is_string) => Ok(m),
        _ => Err("运维密文内容无效".into()),
    }
}

/// 只将加密后的令牌写入配置仓库，令牌通过标准输入传给 age。
fn encrypt_secret(name: &str, value: &str) -> Result<(), String> {
    if !ssh_access::name_ok(name) || value.trim().is_empty() {
        return Err("需要凭据名称和非空令牌".into());
    }
    let recipient = secret_recipient(false)?;
    let mut data = secrets()?;
    data.insert(name.into(), json!(value.trim()));
    let argv = vec![secret::age("age")?, "-a".into(), "-r".into(), recipient];
    match run(&argv, 15, Some(&ssh_access::to_json(&Value::Object(data)))) {
        Some(o) if o.status.success() && text(&o.stdout).starts_with("-----BEGIN AGE ENCRYPTED FILE-----") => {
            write(&fleetgit::fleet_dir().join(SECRETS_FILE), &text(&o.stdout), 0o600)
        }
        _ => Err("加密运维凭据失败".into()),
    }
}

pub fn set_secret(name: &str, token: &str) -> Run {
    {
        let _op = op_lock()?;
        let _config = fleetgit::config_lock()?;
        encrypt_secret(name, token)?;
        commit("更新 SSH 隔离运维密文", &[SECRETS_FILE])?;
    }
    Ok(Some(Res::new(vec![format!("运维凭据 {name} 已加密"), push()])))
}

pub fn credentials_init() -> Run {
    Ok(Some(Res::new(vec![format!("已初始化独立的运维 age 收件人 {}", secret_recipient(true)?)])))
}

// ---- init ----

/// 生成运维签名与管理连接密钥并创建未启用的策略，私钥用舰队 age 托管到配置仓库。
pub fn init() -> Run {
    require_repo()?;
    let _lock = lock(&paths::state_dir().join("ssh-operator.lock"))?;
    if !ssh_access::signing_key().exists() && keys_path().is_file() {
        if !fleet_age_key()? {
            return Err("舰队已托管运维私钥，请在带 secrets 角色、持有舰队 age 私钥的设备上运行".into());
        }
        let (signer, management) = restore_keys()?;
        return Ok(Some(Res::new(vec![
            "已从配置仓库解出运维 SSH 私钥".into(),
            format!("运维签名公钥 {signer}"),
            format!("独立管理连接公钥 {management}"),
        ])));
    }
    if ssh_access::policy_path().exists() && !ssh_access::signing_key().is_file() {
        return Err("舰队已有 SSH 策略，但配置仓库没有托管的运维私钥，请在原运维端运行 hb ssh init 补存".into());
    }
    let signer = ssh_access::ensure_pair(&ssh_access::signing_key(), OPERATOR_KEYS[0].2)?;
    ssh_access::pin(&signer, 1)?;
    let management = ssh_access::ensure_pair(&ssh_access::management_key(), OPERATOR_KEYS[1].2)?;
    if ssh_access::desired()?.is_none() {
        let mut data = ssh_access::new_policy();
        data["grants"] = Value::Object(ssh_derive::catalog_grants()?);
        save(&Policy::new(data)?, "初始化舰队 SSH 策略", false)?;
    }
    let mut lines = vec!["已初始化运维 SSH 密钥".to_string(), format!("运维签名公钥 {signer}"), format!("独立管理连接公钥 {management}")];
    if !fleet_age_key()? {
        lines.push("未托管运维私钥：本机没有舰队 age 私钥，请在带 secrets 角色的设备上运行 hb ssh init".into());
    } else if !keys_path().is_file() {
        lines.push(store_keys()?);
    } else if stored_keys()?["signing"].as_str() != Some(read_text(&ssh_access::signing_key())?.as_str()) {
        return Err("配置仓库中托管的运维私钥与本机不一致，请先核对".into());
    }
    lines.push(push());
    Ok(Some(Res::new(lines)))
}

// ---- 投递与回读 ----

pub enum CallError {
    /// 独立端点暂时不可达，后续可以重试。
    Unavailable(String),
    Failed(String),
}

impl CallError {
    pub fn message(&self) -> &str {
        match self {
            CallError::Unavailable(m) | CallError::Failed(m) => m,
        }
    }
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        CallError::Failed(message)
    }
}

/// 经签名中登记的独立管理端点执行 argv 的 ssh 命令行；known_hosts 写在调用方提供的临时目录。
pub fn management_ssh(policy: &Policy, node: &str, argv: &[String], tmp: &Path) -> Result<Vec<String>, String> {
    let row = policy.device(node).unwrap();
    let endpoint = row.get("endpoint").filter(|e| config::truthy(e));
    let Some(endpoint) = endpoint.filter(|_| ssh_access::management_key().is_file()) else {
        return Err(format!("{node} 缺少独立管理端点或运维私钥"));
    };
    let known = tmp.join("known_hosts");
    let alias = format!("hf-ops-{node}");
    let lines: String = row["host_keys"].as_array().into_iter().flatten().map(|k| format!("{alias} {}\n", py_str(k))).collect();
    std::fs::write(&known, lines).map_err(|e| util::os_error(&e, Some(&known)))?;
    let quoted: Vec<String> = argv.iter().map(|a| crate::work::shell_quote(a)).collect();
    let mut out = strings(&["ssh", "-F", "/dev/null", "-T", "-i"]);
    out.push(ssh_access::management_key().to_string_lossy().into_owned());
    out.extend(strings(&[
        "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none", "-o", "ForwardAgent=no", "-o", "ControlPath=none", "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=8", "-o", "StrictHostKeyChecking=yes", "-o", "GlobalKnownHostsFile=/dev/null", "-o",
    ]));
    out.push(format!("UserKnownHostsFile={}", known.display()));
    out.push("-o".into());
    out.push(format!("HostKeyAlias={alias}"));
    out.push("-p".into());
    out.push(py_str(&endpoint["port"]));
    out.push("--".into());
    out.push(format!("{}@{}", py_str(&row["account"]), py_str(&endpoint["host"])));
    out.push(quoted.join(" "));
    Ok(out)
}

/// 经签名中登记的独立管理端点执行，严格核对 SSH 主机公钥。
pub fn call(policy: &Policy, node: &str, argv: &[String], input: Option<&str>, timeout: u64, recovery: bool) -> Result<String, CallError> {
    let row = policy.device(node).unwrap();
    if policy.level(node) != 0 && !recovery {
        return Err(CallError::Failed(format!("{node} 已隔离，请使用带外入口")));
    }
    let result = if node == me() {
        if account() != py_str(&row["account"]) {
            return Err(CallError::Failed(format!("本机账户与 {node} 的受管账户不符")));
        }
        run(argv, timeout, input)
    } else {
        let tmp = Tmp::new("hf-ssh-management-")?;
        run(&management_ssh(policy, node, argv, &tmp.0)?, timeout, input)
    };
    let Some(result) = result else {
        return Err(CallError::Unavailable(format!("{node} 的独立管理连接超时或不可用")));
    };
    let rc = code(&result);
    let stdout = text(&result.stdout);
    if rc != 0 {
        let stderr = text(&result.stderr);
        let lower = stderr.to_lowercase();
        if rc == 255 && UNREACHABLE_HINTS.iter().any(|h| lower.contains(h)) {
            return Err(CallError::Unavailable(format!("{node} 的独立管理端点当前不可达")));
        }
        let message = match serde_json::from_str::<Value>(&stdout) {
            Ok(Value::Object(m)) if m.contains_key("error") => py_str(&m["error"]),
            _ => stderr.trim().lines().last().map(str::to_string).unwrap_or_else(|| format!("退出码 {rc}")),
        };
        return Err(CallError::Failed(format!("{node}：{message}")));
    }
    Ok(stdout)
}

fn json_result(value: &str, revision: i64) -> Result<Map<String, Value>, String> {
    let failure = || "SSH 接收端回读的策略版本缺失或不符".to_string();
    let last = value.lines().last().ok_or_else(failure)?;
    match serde_json::from_str::<Value>(last) {
        Ok(Value::Object(m)) if ssh_derive::py_eq_int(m.get("revision"), revision) => Ok(m),
        _ => Err(failure()),
    }
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn values(value: Option<&Value>) -> Result<Vec<Value>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(other) => Err(traceback(&format!("接收端回执字段类型不符：{}", py_str(other)))),
    }
}

/// 纯 SSH 与容器挂载接收端：在写入端执行 `hb internal ssh-keyfiles`（标准输入为请求 JSON，回执在标准输出最后一行）。
/// 写入端是本机时直接调用实现；写入端没有可用的 hb（如未装 hb 的纯 SSH 主机）时经同一独立管理连接从发布仓库安装后重试一次。
fn keyfiles(policy: &Policy, writer: &str, request: &Value) -> Result<String, CallError> {
    let input = ssh_access::to_json(request);
    if writer == me() {
        // 与 call() 相同的前置核对：隔离状态与本机账户。
        let row = policy.device(writer).unwrap();
        if policy.level(writer) != 0 {
            return Err(CallError::Failed(format!("{writer} 已隔离，请使用带外入口")));
        }
        if account() != py_str(&row["account"]) {
            return Err(CallError::Failed(format!("本机账户与 {writer} 的受管账户不符")));
        }
        return match crate::ssh_keyfiles::reconcile(request) {
            Ok(v) => Ok(pyjson::dumps(&v)),
            Err(e) => Err(CallError::Failed(format!("{writer}：{e}"))),
        };
    }
    let argv = crate::internal::argv("ssh-keyfiles", &[], false);
    match call(policy, writer, &argv, Some(&input), 50, false) {
        Err(CallError::Failed(message)) if message.contains(crate::internal::MISSING_MARK) => {
            crate::internal::ensure_hf(writer, |script| {
                call(policy, writer, &strings(&["sh", "-c", script]), None, 300, false).map_err(|e| e.message().to_string())
            })?;
            call(policy, writer, &argv, Some(&input), 50, false)
        }
        other => other,
    }
}

/// Ok(Err(..)) 是投递失败（记入回执）；Err(..) 让整条命令中断。
fn deliver(fleet: &Fleet, policy: &Policy, document: &Map<String, Value>, node: &str, mode: &str) -> Result<Result<Map<String, Value>, CallError>, String> {
    let row = policy.device(node).unwrap();
    let request = crate::ssh_manage::request(policy, node, mode);
    let result = if row["kind"] == "hf" {
        if node == me() {
            match crate::ssh_manage::receive(document, mode, fleet, "") {
                Ok(r) => r,
                Err(e) => return Ok(Err(CallError::Failed(e))),
            }
        } else {
            let argv = strings(&["sh", "-c", REMOTE_HF, "hf", "ssh", "receive", mode, "--node", node]);
            let input = ssh_access::to_json(&Value::Object(document.clone()));
            match call(policy, node, &argv, Some(&input), 120, false).and_then(|out| json_result(&out, policy.revision()).map_err(CallError::Failed)) {
                Ok(r) => r,
                Err(e) => return Ok(Err(e)),
            }
        }
    } else {
        let writer = if row["kind"] == "mount" { py_str(&row["mount"]["parent"]) } else { node.to_string() };
        let mut result = match keyfiles(policy, &writer, &request)
            .and_then(|out| json_result(&out, policy.revision()).map_err(CallError::Failed))
        {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        if row["kind"] == "mount" && policy.level(node) == 0 {
            let mount = &row["mount"];
            let home = r#"HOME=$(getent passwd "$(id -un)" | cut -d: -f6); export HOME; "#;
            let command = vec![
                "docker".into(), "exec".into(), "-i".into(), "-u".into(), py_str(&row["account"]), py_str(&mount["container"]), "sh".into(),
                "-c".into(), format!("{home}{REMOTE_HF}"), "hf".into(), "ssh".into(), "receive".into(), mode.into(), "--node".into(), node.into(),
            ];
            let input = ssh_access::to_json(&Value::Object(document.clone()));
            let remote = match call(policy, &writer, &command, Some(&input), 120, false)
                .and_then(|out| json_result(&out, policy.revision()).map_err(CallError::Failed))
            {
                Ok(r) => r,
                Err(e) => return Ok(Err(e)),
            };
            let mut issues = match result.get("issues") {
                Some(Value::Array(a)) => a.clone(),
                _ => return Err(traceback("接收端回执缺少 issues")),
            };
            issues.extend(values(remote.get("issues"))?);
            if remote.get("error").is_some_and(config::truthy) {
                issues.push(remote["error"].clone());
            }
            result.insert("issues".into(), Value::Array(issues));
            result.insert("sessions".into(), remote.get("sessions").cloned().unwrap_or(json!([])));
        }
        result
    };
    let expected = digest(request["block"].as_str().unwrap_or(""));
    if mode != "check" && !result.get("error").is_some_and(config::truthy) && result.get("block") != Some(&json!(expected)) {
        return Ok(Err(CallError::Failed("回读的 SSH 管理区块摘要与当前策略不符".into())));
    }
    Ok(Ok(result))
}

fn adopt_hint(name: &str, detail: &str) -> String {
    if detail.contains("固定本机 SSH 运维签名公钥") || detail.contains("Permission denied") || detail.contains("缺少独立管理端点或运维私钥") {
        return format!("运行 hb ssh adopt {name} 预览，确认后加 --apply 补齐");
    }
    if detail.contains("独立管理端点当前不可达") {
        return format!("换一个运维端可直达的地址：hb ssh enroll {name} --host <地址> --port <端口>");
    }
    String::new()
}

pub fn hint(name: &str, detail: &str) -> String {
    adopt_hint(name, detail)
}

fn join_values(items: &[Value]) -> Result<String, String> {
    let mut parts = Vec::new();
    for item in items {
        match item {
            Value::String(s) => parts.push(s.clone()),
            other => return Err(traceback(&format!("sequence item: expected str instance, {} found", crate::role_catalog::py_type(other)))),
        }
    }
    Ok(parts.join("、"))
}

type Outcome = (String, &'static str, Value, Vec<Value>);

fn deliver_one(fleet: &Fleet, policy: &Policy, document: &Map<String, Value>, ledger: &Ledger, name: &str, mode: &str) -> Result<Outcome, String> {
    let row = policy.device(name).unwrap();
    let mount_parent = || py_str(&row["mount"]["parent"]);
    if policy.level(name) != 0 && (row["kind"] != "mount" || policy.level(&mount_parent()) != 0) {
        return Ok((name.into(), MANUAL, json!("使用可信接收端和机外隔离回执"), vec![]));
    }
    let existing = ledger.get(&format!("keys/{name}"), policy.revision());
    if policy.level(name) == 3 && row["kind"] == "mount" && existing["status"] == VERIFIED {
        return Ok((name.into(), VERIFIED, existing["detail"].clone(), vec![]));
    }
    match deliver(fleet, policy, document, name, mode)? {
        Ok(result) => {
            let sessions = values(result.get("sessions"))?;
            if result.get("error").is_some_and(config::truthy) {
                return Ok((name.into(), FAILED, result["error"].clone(), sessions));
            }
            let issues = values(result.get("issues"))?;
            let joined = join_values(&issues)?;
            let detail = if joined.is_empty() { "授权已回读".to_string() } else { joined };
            Ok((name.into(), if issues.is_empty() { VERIFIED } else { MANUAL }, json!(detail), sessions))
        }
        Err(CallError::Unavailable(m)) => Ok((name.into(), WAITING, json!(m), vec![json!(m)])),
        Err(CallError::Failed(m)) => Ok((name.into(), FAILED, json!(m), vec![json!(m)])),
    }
}

/// 并行投递到各接收端（线程池 8），按名称顺序记账和输出。
fn deliver_all(fleet: &Fleet, policy: &Policy, document: &Map<String, Value>, ledger: &mut Ledger, mode: &str, selected: &str) -> Result<Res, String> {
    let names: Vec<String> = policy.receivers().into_iter().filter(|n| selected.is_empty() || n == selected).collect();
    let mut outcomes: Vec<Result<Outcome, String>> = Vec::new();
    {
        let shared: &Ledger = ledger;
        for chunk in names.chunks(8) {
            let batch: Vec<Result<Outcome, String>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk.iter().map(|name| scope.spawn(move || deliver_one(fleet, policy, document, shared, name, mode))).collect();
                handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("投递线程异常退出".into()))).collect()
            });
            outcomes.extend(batch);
        }
    }
    let mut lines = Vec::new();
    let mut ok = true;
    for outcome in outcomes {
        let (name, status, detail, sessions) = outcome?;
        let row = policy.device(&name).unwrap();
        if mode == "apply" {
            ledger.report(&format!("keys/{name}"), policy.revision(), status, detail.clone())?;
            if policy.level(&name) == 0 && row["kind"] != "ssh" {
                let session_status = if status == WAITING {
                    WAITING
                } else if !sessions.is_empty() {
                    FAILED
                } else {
                    VERIFIED
                };
                let note = if sessions.is_empty() { "已核对本机受管连接".to_string() } else { join_values(&sessions)? };
                ledger.report(&format!("sessions/{name}"), policy.revision(), session_status, json!(note))?;
            }
        }
        let detail_text = py_str(&detail);
        lines.push(format!("{name} · {status} · {detail_text}"));
        if status != VERIFIED {
            let advice = adopt_hint(&name, &detail_text);
            if !advice.is_empty() {
                lines.push(format!("{name} · 下一步 · {advice}"));
            }
        }
        lines.extend(sessions.iter().map(|issue| format!("{name} · 会话 · {}", py_str(issue))));
        if policy.level(&name) == 0 {
            ok &= status == VERIFIED && sessions.is_empty();
        }
    }
    Ok(Res::with(lines, ok))
}

// ---- 机外隔离线路 ----

fn since(policy: &Policy, node: &str) -> i64 {
    policy.data["isolation"][node]["since"].as_i64().unwrap_or(0)
}

// ---- Tailscale 管理 API ----

/// 表单编码：键值里空格写成 `+`，其余保留字符写成 %XX。
fn urlencode(pairs: &[(&str, String)]) -> String {
    let quote = |text: &str| {
        let mut out = String::new();
        for b in text.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out += &format!("%{b:02X}"),
            }
        }
        out
    };
    pairs.iter().map(|(k, v)| format!("{}={}", quote(k), quote(v))).collect::<Vec<_>>().join("&")
}

/// 调用 Tailscale API：只发往 Tailscale 的固定 HTTPS 端点，不跟随重定向；回复须为 JSON 对象。
fn tailscale_api(path: &str, method: &str, token: &str, payload: Option<&Value>, form: Option<&[(&str, String)]>) -> Result<Map<String, Value>, String> {
    use crate::pyhttp::{Error, Request, urlopen};
    let mut headers: Vec<(String, String)> = Vec::new();
    if token.starts_with("tskey-api-") {
        use base64::Engine;
        headers.push(("Authorization".into(), format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{token}:")))));
    } else if !token.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }
    let mut body = None;
    if let Some(pairs) = form {
        body = Some(urlencode(pairs).into_bytes());
        headers.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    } else if let Some(payload) = payload {
        body = Some(ssh_access::to_json(payload).into_bytes());
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    let request = Request {
        method: method.into(),
        url: format!("https://api.tailscale.com/api/v2/{path}"),
        headers,
        data: body,
        timeout: 12.0,
        env_proxy: true,
        follow_redirects: false,
    };
    // 无法识别的响应也按连接失败处理。
    let text = match urlopen(&request) {
        Ok(mut response) => match response.read(262144) {
            Ok(t) => t,
            Err(_) => return Err("无法连接 Tailscale 管理 API".into()),
        },
        Err(Error::Http(r)) => return Err(format!("Tailscale API 返回 HTTP {}，请核对令牌和设备权限", r.status)),
        Err(_) => return Err("无法连接 Tailscale 管理 API".into()),
    };
    if text.is_empty() {
        return Ok(Map::new());
    }
    match std::str::from_utf8(&text).ok().and_then(|t| serde_json::from_str::<Value>(t).ok()) {
        Some(Value::Object(m)) => Ok(m),
        _ => Err("Tailscale API 返回无效数据".into()),
    }
}

/// 取得访问令牌：运维令牌优先，否则用 OAuth 客户端凭据换取。
fn tailscale_token(creds: &Map<String, Value>) -> Result<String, String> {
    let get = |k: &str| creds.get(k).filter(|v| config::truthy(v)).map(py_str);
    if let Some(token) = get("tailscale") {
        return Ok(token);
    }
    if let (Some(client), Some(secret)) = (get("tailscale-client-id"), get("tailscale-client-secret")) {
        let form = [
            ("grant_type", "client_credentials".to_string()),
            ("client_id", client),
            ("client_secret", secret),
            ("scope", "devices:core".to_string()),
        ];
        let data = tailscale_api("oauth/token", "POST", "", None, Some(&form))
            .map_err(|e| format!("用 OAuth 凭据换取 Tailscale 令牌失败：{e}"))?;
        if let Some(Value::String(t)) = data.get("access_token").filter(|t| config::truthy(t)) {
            return Ok(t.clone());
        }
        return Err("用 OAuth 凭据换取 Tailscale 令牌失败：返回结果里没有 access_token，请核对客户端 ID、密钥和 devices:core 权限".into());
    }
    Err("请先配置 Tailscale 运维令牌或设备管理 OAuth 凭据".into())
}

/// 保守预判：随后的签名投递（apply、sync、enroll）会不会遇到结构异常的回执日志。
/// 供在副作用之后才投递的命令（fleet trust/hostkey/promote/demote、role 的角色写入与执行）在任何副作用之前报错退出。
pub fn may_defer() -> bool {
    Ledger::unusual()
}

/// 舰队角色写入后，运维端只同步这台设备；其他机器只提示。失败不影响角色写入。
/// Err 是中途出错的说明，命令以它结束并退出 1。
pub fn sync_after_roles(device: &str) -> Result<Vec<String>, String> {
    if !ssh_access::policy_path().is_file() {
        return Ok(vec![]);
    }
    let failed = |e: &str| vec![format!("SSH 授权同步失败：{e}；可稍后运行 hb ssh sync {device} --apply")];
    match ensure_operator() {
        Ok(false) => return Ok(vec![format!("SSH 授权未同步：请在 SSH 运维端运行 hb ssh sync {device} --apply")]),
        Ok(true) => {}
        Err(e) if e.starts_with(TRACEBACK) => return Err(e[TRACEBACK.len()..].to_string()),
        Err(e) => return Ok(failed(&e)),
    }
    match sync(true, device) {
        Ok(Some(res)) => Ok(res.lines.into_iter().map(|l| format!("SSH 授权同步：{l}")).collect()),
        // 调用方已用 may_defer 预判并报错退出，这里不应出现。
        Ok(None) => Ok(failed("SSH 回执日志结构异常")),
        Err(e) if e.starts_with(TRACEBACK) => Err(e[TRACEBACK.len()..].to_string()),
        Err(e) => Ok(failed(&e)),
    }
}

/// 回读设备，ID 与批准状态须与登记一致；返回 authorized。
fn tailscale_state(path: &str, resource: &str, token: &str) -> Result<bool, String> {
    let data = tailscale_api(path, "GET", token, None, None)?;
    let id = |k: &str| data.get(k).map(py_str).unwrap_or_else(|| "None".into());
    match data.get("authorized") {
        Some(Value::Bool(b)) if resource == id("id") || resource == id("nodeId") => Ok(*b),
        _ => Err("Tailscale 回读的设备 ID 或批准状态与登记不符".into()),
    }
}

fn adapter(binding: &Value, action: &str, token: &str, previous: Option<&Value>) -> Result<Value, String> {
    let adapters = ssh_access::read_document(&paths::config_dir().join("ssh-adapters.json"))?.unwrap_or_default();
    let name = py_str(&binding["adapter"]);
    let value = adapters.get(&name).and_then(Value::as_str).filter(|v| {
        let path = Path::new(v);
        path.is_absolute() && std::ffi::CString::new(v.as_bytes()).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
    });
    let Some(value) = value else { return Err(format!("运维端未登记可执行的机外适配器 {name}")) };
    let input = json!({"action": action, "resource": binding["resource"], "level": binding["level"], "token": token,
                       "previous": previous.cloned().unwrap_or(Value::Null)});
    let output = match run(&[value.to_string()], 30, Some(&ssh_access::to_json(&input))) {
        Some(o) if o.status.success() => text(&o.stdout),
        _ => return Err(format!("机外适配器 {name} 执行失败或超时")),
    };
    let response: Value = serde_json::from_str(&output).map_err(|_| format!("机外适配器 {name} 回执无效"))?;
    if !response.is_object() || response.get("resource") != Some(&binding["resource"]) || !response.get("isolated").is_some_and(Value::is_boolean) {
        return Err(format!("机外适配器 {name} 回执资源或状态不符"));
    }
    Ok(response)
}

fn inspect_container(policy: &Policy, mount: &Value) -> Result<Value, String> {
    let template = r#"{"id":{{json .Id}},"running":{{json .State.Running}},"mounts":{{json .Mounts}}}"#;
    let argv = vec![
        "docker".into(), "inspect".into(), "--type".into(), "container".into(), "--format".into(), template.into(), py_str(&mount["container"]),
    ];
    let output = call(policy, &py_str(&mount["parent"]), &argv, None, 65, false).map_err(|e| e.message().to_string())?;
    let bad = || "宿主机回读的容器身份或授权挂载不符".to_string();
    let container: Value = serde_json::from_str(&output).map_err(|_| bad())?;
    let mounts = container.get("mounts").and_then(Value::as_array).ok_or_else(bad)?;
    let mut matched = false;
    for m in mounts {
        let field = |k: &str| m.get(k).ok_or_else(bad);
        if *field("Type")? == "bind" && *field("Source")? == mount["path"] && *field("Destination")? == mount["inside"] {
            matched = true;
            break;
        }
    }
    let (Some(id), Some(running)) = (container.get("id"), container.get("running")) else { return Err(bad()) };
    if !matched {
        return Err(bad());
    }
    Ok(json!({"id": id, "isolated": !config::truthy(running)}))
}

/// 修改机外状态后单独回读。只恢复本次隔离实际变更的资源。
fn run_binding(policy: &Policy, node: &str, name: &str, binding: &Value, ledger: &mut Ledger, restore: bool, new_device: &str) -> Result<Value, String> {
    let marker = since(policy, node);
    let record = format!("{node}/{marker}/{name}");
    let key = format!("{}{node}/{name}", if restore { "restore/" } else { "network/" });
    let phase = format!("{record}{}", if restore { "/restore" } else { "/isolate" });
    let kind = py_str(&binding["kind"]);
    if let Some(manual) = ledger.manual(&phase) {
        if !(kind == "tailscale" && restore && !new_device.is_empty()) {
            return ledger.report(&key, marker, VERIFIED, json!(format!("运维人工回读：{manual}")));
        }
    }
    if kind == "manual" {
        let note = binding.get("note").filter(|n| config::truthy(n)).cloned().unwrap_or(json!("请从独立管理入口核对这条线路"));
        return ledger.report(&key, marker, MANUAL, note);
    }
    if kind == "tailscale" && restore && new_device.is_empty() {
        return ledger.report(&key, marker, MANUAL, json!("核对新的 Tailnet 设备 ID 并批准入网，保留旧身份的隔离"));
    }
    let attempt = |ledger: &mut Ledger| -> Result<Result<Value, String>, String> {
        let state: Value;
        let get: Box<dyn Fn(&Ledger) -> Result<Value, String> + '_>;
        let mutate: Box<dyn Fn(&Ledger, bool) -> Result<(), String> + '_>;
        if kind == "tailscale" {
            let token = match secrets().and_then(|c| tailscale_token(&c)) {
                Ok(t) => t,
                Err(e) => return Ok(Err(e)),
            };
            let resource = py_str(&binding["resource"]);
            let path = format!("device/{resource}");
            if restore {
                let result = (|| -> Result<(), String> {
                    if new_device == resource || !ssh_access::name_ok(new_device) {
                        return Err("恢复需要已核对的新 Tailnet 设备 ID".into());
                    }
                    if tailscale_state(&path, &resource, &token)? {
                        return Err("旧 Tailnet 设备仍获批准，请先重试隔离".into());
                    }
                    let new_path = format!("device/{new_device}");
                    if !tailscale_state(&new_path, new_device, &token)? {
                        tailscale_api(&format!("{new_path}/authorized"), "POST", &token, Some(&json!({"authorized": true})), None)?;
                    }
                    if !tailscale_state(&new_path, new_device, &token)? {
                        return Err("新 Tailnet 设备尚未回读到入网批准".into());
                    }
                    Ok(())
                })();
                return match result {
                    Ok(()) => ledger.report(&key, marker, VERIFIED, json!(format!("已批准并回读新 Tailnet 设备 {new_device}"))).map(Ok),
                    Err(e) => Ok(Err(e)),
                };
            }
            let (p1, r1, t1) = (path.clone(), resource.clone(), token.clone());
            get = Box::new(move |_| tailscale_state(&p1, &r1, &t1).map(|authorized| json!({"isolated": !authorized})));
            mutate = Box::new(move |_, isolated| {
                tailscale_api(&format!("{path}/authorized"), "POST", &token, Some(&json!({"authorized": !isolated})), None).map(|_| ())
            });
        } else if kind == "container" {
            let mount = policy.device(node).unwrap()["mount"].clone();
            if policy.level(&py_str(&mount["parent"])) != 0 {
                return ledger.report(&key, marker, MANUAL, json!("从可信宿主机或服务商控制台核对容器状态")).map(Ok);
            }
            let m2 = mount.clone();
            get = Box::new(move |_| inspect_container(policy, &m2));
            let record2 = record.clone();
            mutate = Box::new(move |ledger, isolated| {
                let id = py_str(&ledger.data["previous"][&record2]["id"]);
                let argv = vec!["docker".into(), if isolated { "stop" } else { "start" }.into(), id];
                call(policy, &py_str(&mount["parent"]), &argv, None, 65, false).map(|_| ()).map_err(|e| e.message().to_string())
            });
        } else {
            let token = match secrets() {
                Ok(s) => s.get(&py_str(&binding["adapter"])).map(py_str).unwrap_or_default(),
                Err(e) => return Ok(Err(e)),
            };
            let (b1, t1) = (binding.clone(), token.clone());
            get = Box::new(move |_| adapter(&b1, "read", &t1, None));
            let record2 = record.clone();
            let b2 = binding.clone();
            mutate = Box::new(move |ledger, isolated| {
                adapter(&b2, if isolated { "isolate" } else { "restore" }, &token, ledger.data["previous"].get(&record2)).map(|_| ())
            });
        }
        state = match get(ledger) {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        let saved = ledger.data["previous"].get(&record).is_some();
        if restore && !saved {
            return ledger.report(&key, marker, MANUAL, json!("缺少隔离前状态，请从外部控制台恢复并回读")).map(Ok);
        }
        if !saved {
            let mut previous = Map::new();
            previous.insert("isolated".into(), state["isolated"].clone());
            if kind == "container" {
                previous.insert("id".into(), state["id"].clone());
            }
            // 适配器只在本机记录原配置标识，机密本身不属于回执。
            if kind == "external" {
                if let Some(id) = state.get("restore_id").and_then(Value::as_str).filter(|id| ssh_access::name_ok(id)) {
                    previous.insert("restore_id".into(), json!(id));
                }
            }
            ledger.data["previous"].as_object_mut().unwrap().insert(record.clone(), Value::Object(previous));
            ledger.save()?;
        }
        if kind == "container" && state["id"] != ledger.data["previous"][&record]["id"] {
            return Ok(Err("容器实例已更换，请人工核对后恢复".into()));
        }
        let expected = if restore { ledger.data["previous"][&record]["isolated"].clone() } else { json!(true) };
        if state["isolated"] != expected {
            if let Err(e) = mutate(ledger, config::truthy(&expected)) {
                return Ok(Err(e));
            }
        }
        let actual = match get(ledger) {
            Ok(a) => a,
            Err(e) => return Ok(Err(e)),
        };
        if actual["isolated"] != expected {
            return Ok(Err("实际机外状态尚未达到预期".into()));
        }
        if !restore && kind == "external" && actual.get("sessions_closed") != Some(&json!(true)) {
            return ledger.report(&key, marker, MANUAL, json!("阻断已回读，现有连接仍需核对")).map(Ok);
        }
        ledger.report(&key, marker, VERIFIED, json!("已从机外管理接口回读")).map(Ok)
    };
    match attempt(ledger)? {
        Ok(row) => Ok(row),
        Err(message) => ledger.report(&key, marker, FAILED, json!(message)),
    }
}

fn network_all(fleet: &Fleet, policy: &Policy, ledger: &mut Ledger, selected: &str, restore: bool, new_device: &str) -> Result<Res, String> {
    let mut lines = Vec::new();
    let mut ok = true;
    let mut nodes: Vec<String> = policy.data["isolation"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    nodes.sort();
    for node in nodes {
        if !selected.is_empty() && selected != node {
            continue;
        }
        for (name, binding) in ssh_derive::bindings(fleet, policy, &node) {
            let row = run_binding(policy, &node, &name, &binding, ledger, restore, new_device)?;
            lines.push(format!("{node}/{name} · {} · {}", py_str(&row["status"]), py_str(&row["detail"])));
            ok &= row["status"] == VERIFIED;
        }
    }
    Ok(Res::with(lines, ok))
}

/// 启用时：运维端先接收签名策略，再并行投递、生成本机 ssh 配置、执行机外线路，同时推送配置仓库。
fn apply_policy(policy: &Policy, document: &Map<String, Value>, selected: &str, network_node: &str) -> Result<Res, String> {
    let fleet = config::load_fleet()?;
    let mut ledger = Ledger::load()?;
    if policy.active() && policy.device(&me()).is_none() {
        crate::ssh_manage::receive(document, "apply", &fleet, "")?;
    }
    let selected = if policy.level(selected) != 0 { "" } else { selected };
    std::thread::scope(|scope| {
        let pushing = scope.spawn(push);
        let outcome = (|| -> Result<Res, String> {
            let mut result = deliver_all(&fleet, policy, document, &mut ledger, "apply", selected)?;
            if policy.active() {
                let runtime = ssh_access::runtime()?;
                result.lines.extend(crate::sshconfig::install(&fleet, runtime.as_ref(), &routes::hf_bin())?);
                let external = network_all(&fleet, policy, &mut ledger, network_node, false, "")?;
                result.lines.extend(external.lines);
                result.ok &= external.ok;
            }
            Ok(result)
        })();
        let note = pushing.join().unwrap_or_else(|_| "配置仓库推送失败，可用 hb ssh retry 重试".into());
        let mut result = outcome?;
        result.lines.push(note);
        Ok(result)
    })
}

/// 修改签名策略。未启用时只保存草稿，启用后立即分发并回读（change）。
fn change(description: &str, edit: impl FnOnce(&mut Value) -> Result<(), String>) -> Run {
    change_at(description, edit, 0, "")
}

/// expected 用于核对确认时的版本。只改动一台接收端的授权时，回读该接收端即可。
fn change_at(description: &str, edit: impl FnOnce(&mut Value) -> Result<(), String>, expected: i64, selected: &str) -> Run {
    if Ledger::unusual() {
        return Ok(None);
    }
    let _lock = op_lock()?;
    let (previous, mut document) = desired()?;
    if expected != 0 && previous.revision() != expected {
        return Err("策略已更新，请刷新并重新预览".into());
    }
    let mut data = previous.data.clone();
    edit(&mut data)?;
    let changed = data != previous.data;
    let policy = if changed {
        data["revision"] = json!(previous.revision() + 1);
        Policy::new(data)?
    } else {
        previous
    };
    if changed {
        document = save(&policy, description, false)?;
    }
    if policy.active() {
        return apply_policy(&policy, &document, selected, selected).map(Some);
    }
    Ok(Some(Res::new(vec![format!("已保存 SSH 草稿 {}", policy.revision()), push()])))
}

// ---- 登记与修改 ----

fn public_key(text: &str, ed25519: bool) -> Result<String, String> {
    crate::latency_auth::public_key(text, ed25519)
}

fn resolve(fleet: &Fleet, name: &str) -> Result<String, String> {
    ssh_access::resolve(fleet, name)
}

fn obj(value: &mut Value) -> &mut Map<String, Value> {
    value.as_object_mut().expect("已校验的策略")
}

/// 回执日志（ssh-ledger）结构异常时的说明，这时不做任何改动。
pub const LEDGER_UNUSUAL: &str = "SSH 回执日志结构异常（receipts/previous/manual 不是预期的表），未做改动；请检查运维端状态目录中的 SSH 回执日志";

/// device_name（不传快照）。
pub fn device_name_of(fleet: &Fleet, name: &str) -> Result<String, String> {
    device_name(fleet, name, None)
}

fn device_name(fleet: &Fleet, name: &str, data: Option<&Value>) -> Result<String, String> {
    if fleet.host_by_name(name).is_some() {
        return resolve(fleet, name);
    }
    let loaded;
    let data = match data {
        Some(d) => d,
        None => {
            loaded = match ssh_access::desired() {
                Ok(Some((p, _))) => p.data,
                _ => json!({"devices": {}}),
            };
            &loaded
        }
    };
    for (key, row) in data["devices"].as_object().into_iter().flatten() {
        if ssh_access::is_external(Some(row)) && (key == name || row["alias"] == name) {
            return Ok(key.clone());
        }
    }
    Err(format!("舰队中没有机器或外部发起端 {name}"))
}

#[allow(clippy::too_many_arguments)]
pub fn enroll(name: &str, account: &str, public: &str, host: &str, port: i64, host_keys: Option<Vec<String>>, inside: &str) -> Run {
    let fleet = config::load_fleet()?;
    let name = resolve(&fleet, name)?;
    let node = fleet.host(&name).unwrap().clone();
    let me = me();
    let actual = account_name_of_process();
    let account = account.to_string();
    let public = public.to_string();
    let host = host.to_string();
    let inside = inside.to_string();
    let target = name.clone();
    let edit = move |data: &mut Value| -> Result<(), String> {
        let name = target;
        let previous = data["devices"].get(&name).cloned().unwrap_or(json!({}));
        if data["isolation"].get(&name).is_some() {
            return Err("隔离节点请通过恢复流程登记新身份".into());
        }
        let mount = node.raw.get("host_authorized_keys").filter(|m| config::truthy(m)).cloned();
        let kind = if mount.is_some() {
            "mount"
        } else if fleet.ssh_hosts.iter().any(|h| h.name == name) {
            "ssh"
        } else {
            "hf"
        };
        let first = |items: &[Option<Value>]| items.iter().flatten().find(|v| config::truthy(v)).cloned();
        let account = first(&[
            Some(json!(account)),
            previous.get("account").cloned(),
            node.raw.get("container_user").cloned(),
            Some(json!(node.user)),
            Some(json!(if name == me { actual.clone() } else { String::new() })),
        ])
        .unwrap_or(json!(""));
        let source = match &host_keys {
            Some(keys) if !keys.is_empty() => json!(keys),
            _ => first(&[previous.get("host_keys").cloned(), node.raw.get("host_keys").cloned()]).unwrap_or(json!([])),
        };
        let mut checked = Vec::new();
        for key in source.as_array().into_iter().flatten() {
            checked.push(json!(public_key(&py_str(key), false)?));
        }
        let mut keys = previous.get("keys").cloned().unwrap_or(json!([]));
        if !public.is_empty() {
            let key = public_key(&public, true)?;
            let list = keys.as_array().cloned().unwrap_or_default();
            if !list.is_empty() && !list.contains(&json!(key)) {
                return Err("请用轮换登记新公钥".into());
            }
            keys = json!([key]);
        }
        let mut row = json!({"kind": kind, "roles": [], "account": account, "host_keys": checked, "keys": keys,
                             "network": previous.get("network").cloned().unwrap_or(json!({}))});
        let routes = routes::routes_for(&fleet, &node);
        let direct = routes.iter().find(|r| (r.kind == "ssh" || r.kind == "tailscale") && !r.host.is_empty() && r.proxy.is_empty() && r.jump.is_empty());
        if (!host.is_empty() || routes.iter().any(|r| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump"))) && checked.is_empty() {
            return Err(format!("{name} 需要从可信入口核对 SSH 主机公钥"));
        }
        let prev_obj = previous.as_object().filter(|m| !m.is_empty());
        if let Some(mount) = mount {
            let parent = resolve(&fleet, &node.raw.get("parent").map(py_str).unwrap_or_default())?;
            obj(&mut row).insert(
                "mount".into(),
                json!({"parent": parent, "container": node.raw.get("container").cloned().unwrap_or(Value::Null), "path": py_str(&mount), "inside": inside}),
            );
        } else if !host.is_empty() || port != 0 || (prev_obj.is_none() && name != me) {
            let endpoint = previous.get("endpoint").cloned().unwrap_or(json!({}));
            let host_value = first(&[Some(json!(host)), endpoint.get("host").cloned(), Some(json!(direct.map(|d| d.host.clone()).unwrap_or_default()))])
                .unwrap_or(json!(""));
            let port_value = first(&[Some(json!(port)), endpoint.get("port").cloned(), Some(json!(direct.map(|d| d.port).unwrap_or(22)))]).unwrap_or(json!(0));
            obj(&mut row).insert("endpoint".into(), json!({"host": host_value, "port": port_value}));
        } else if previous.get("endpoint").is_some_and(config::truthy) {
            obj(&mut row).insert("endpoint".into(), previous["endpoint"].clone());
        }
        // 角色按已签名的授权表从舰队角色推导，不接受手动指定。
        let grants = data["grants"].as_object().cloned().unwrap_or_default();
        ssh_derive::apply_fields(&mut row, ssh_derive::device_fields(&fleet, &name, &grants));
        obj(&mut data["devices"]).insert(name, row);
        Ok(())
    };
    change(&format!("登记 SSH 机器 {name}"), edit)
}

fn account_name_of_process() -> String {
    account()
}

/// 外部发起端可选的角色：有固定登录目标，mobile、workstation 在前（external_roles）。
pub(crate) fn external_roles(grants: &Map<String, Value>) -> Vec<String> {
    let mut usable: Vec<String> = grants
        .iter()
        .filter(|(role, targets)| {
            *role != "temp-controller" && targets.as_array().into_iter().flatten().any(|t| !py_str(t).starts_with('@'))
        })
        .map(|(role, _)| role.clone())
        .collect();
    let rank = |role: &str| ["mobile", "workstation"].iter().position(|p| *p == role).unwrap_or(2);
    usable.sort_by(|a, b| (rank(a), a).cmp(&(rank(b), b)));
    usable
}

/// 登记外部发起端（手机、平板等）：签入公钥和角色，按角色授权投递给各接收端。
pub fn add_external(name: &str, alias: &str, public: &str, roles: &[String]) -> Run {
    let fleet = config::load_fleet()?;
    let name = name.trim().to_string();
    let alias = (if alias.is_empty() { name.as_str() } else { alias }).trim().to_string();
    if !ssh_access::name_ok(&name) {
        return Err("名称只能用字母、数字、点、下划线和连字符".into());
    }
    if fleet.host_by_name(&name).is_some() || fleet.host_by_name(&alias).is_some() {
        return Err(format!("{name} 与舰队机器重名，请换一个名称"));
    }
    let mut wanted: Vec<String> = Vec::new();
    for role in roles {
        let role = role.trim();
        if !role.is_empty() && !wanted.iter().any(|r| r == role) {
            wanted.push(role.to_string());
        }
    }
    if wanted.is_empty() {
        return Err("请至少指定一个舰队角色".into());
    }
    let catalog = crate::role_catalog::load()?;
    let unknown: Vec<String> = wanted.iter().filter(|r| catalog.role(r).is_none()).cloned().collect();
    if !unknown.is_empty() {
        return Err(format!("角色目录中没有：{}", unknown.join("、")));
    }
    let key = public_key(public, true)?;
    let edit = |data: &mut Value| -> Result<(), String> {
        let previous = data["devices"].get(&name).cloned();
        if let Some(previous) = &previous {
            if !ssh_access::is_external(Some(previous)) {
                return Err(format!("{name} 已作为舰队机器纳管"));
            }
            if data["isolation"].get(&name).is_some() {
                return Err("隔离中的外部发起端请通过恢复流程登记新公钥".into());
            }
            if !previous["keys"].as_array().is_some_and(|k| k.contains(&json!(key))) {
                return Err("已登记的外部发起端请用轮换登记新公钥".into());
            }
        }
        if data["devices"].as_object().unwrap().iter().any(|(other, row)| other != &name && ssh_access::is_external(Some(row)) && row["alias"] == alias) {
            return Err(format!("显示名 {alias} 已被其他外部发起端使用"));
        }
        let usable = external_roles(data["grants"].as_object().unwrap());
        let unusable: Vec<String> = wanted.iter().filter(|r| !usable.contains(r)).cloned().collect();
        if !unusable.is_empty() {
            return Err(format!("外部发起端不能使用这些角色（没有固定登录目标或是临时控制端）：{}", unusable.join("、")));
        }
        let mut row = json!({"kind": "hf", "external": true, "alias": alias, "account": ssh_access::EXTERNAL_ACCOUNT, "roles": wanted,
                             "keys": [key], "host_keys": [], "network": {}});
        if let Some(previous) = previous.filter(|row| row.get("whip_keys").is_some()) {
            row["whip_keys"] = previous["whip_keys"].clone();
            if ssh_access::whip_identity_current(&previous) {
                row["whip_keys"]["identity"] = json!(key);
            }
        }
        obj(&mut data["devices"]).insert(name.clone(), row);
        Ok(())
    };
    change(&format!("登记外部发起端 {name}"), edit)
}

/// 批准已登记手机的新 Whip 公钥。签名前在运维锁内重新核对设备状态和角色。
pub(crate) fn add_whip_key(name: &str, target: &str, key: &str, expected: i64) -> Run {
    let key = public_key(key, true)?;
    change_at(&format!("登记 {name} 在 {target} 的 Whip 公钥"), |data| {
        let policy = Policy { data: data.clone() };
        if !policy.active()
            || !ssh_access::is_external(policy.device(name))
            || !policy.device(target).is_some_and(|r| r["kind"] == "hf" && !ssh_access::is_external(Some(r)))
            || !policy.decide(name, target).allowed
        {
            return Err("手机或目标工作站的授权已变更，请重新开启配对".into());
        }
        let row = &mut data["devices"][name];
        if !ssh_access::whip_identity_current(row) {
            let retired: Vec<Value> = ssh_access::whip_keys(row).map(|(_, key)| json!(ssh_access::fingerprint(key))).collect();
            row["whip_keys"] = json!({"identity": row["keys"][0], "targets": {}});
            data["retired"].as_array_mut().unwrap().extend(retired);
        }
        let keys = obj(&mut data["devices"][name]["whip_keys"]["targets"]).entry(target.to_string()).or_insert(json!([])).as_array_mut().unwrap();
        if !keys.iter().any(|known| known == &key) {
            keys.push(json!(key));
        }
        Ok(())
    }, expected, target)
}

/// 对已登记的公钥配对时回读目标的受管区块，避免待同步时提前告诉 Whip 成功。
pub(crate) fn read_whip_target(policy: &Policy, document: &Map<String, Value>, target: &str) -> Result<(), String> {
    let fleet = config::load_fleet()?;
    let report = deliver(&fleet, policy, document, target, "read")?.map_err(|error| error.message().to_string())?;
    if report.get("error").is_some_and(config::truthy) {
        return Err(py_str(&report["error"]));
    }
    let issues = values(report.get("issues"))?;
    if !issues.is_empty() {
        return Err(join_values(&issues)?);
    }
    Ok(())
}

/// 撤销外部发起端：删除登记，公钥指纹记入已撤销名单，不能再次登记。
pub fn remove_external(name: &str) -> Run {
    let fleet = config::load_fleet()?;
    let edit = |data: &mut Value| -> Result<(), String> {
        let resolved = device_name(&fleet, name, Some(data))?;
        let row = data["devices"].get(&resolved).cloned();
        if !ssh_access::is_external(row.as_ref()) {
            return Err(format!("{resolved} 不是外部发起端；舰队机器请用隔离或撤销公钥"));
        }
        let retired = data["retired"].as_array().cloned().unwrap_or_default();
        let row = row.unwrap();
        let added: Vec<Value> = ssh_access::login_keys(&row).map(|k| json!(ssh_access::fingerprint(k))).filter(|f| !retired.contains(f)).collect();
        data["retired"].as_array_mut().unwrap().extend(added);
        obj(&mut data["devices"]).shift_remove(&resolved);
        obj(&mut data["isolation"]).shift_remove(&resolved);
        Ok(())
    };
    change(&format!("撤销外部发起端 {name}"), edit)
}

pub fn rotate(name: &str, public: &str, revoke: &str) -> Run {
    let name = device_name(&config::load_fleet()?, name, None)?;
    let edit = |data: &mut Value| -> Result<(), String> {
        let isolated = data["isolation"].get(&name).is_some();
        let row = data["devices"].get_mut(&name).filter(|r| config::truthy(r));
        let Some(row) = row.filter(|_| !isolated) else { return Err("请先登记机器，隔离中的机器请通过恢复流程换钥".into()) };
        if !revoke.is_empty() {
            let retired = revoke_key(row, revoke)?;
            data["retired"].as_array_mut().unwrap().extend(retired);
        } else {
            let key = json!(public_key(public, true)?);
            let keys = row["keys"].as_array_mut().unwrap();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Ok(())
    };
    change(&format!("{} SSH 公钥 {name}", if revoke.is_empty() { "轮换" } else { "撤销" }), edit)
}

/// 可逐把撤销工作站专用公钥。轮换通用公钥时，专用公钥继续绑定在仍有效的设备身份上。
fn revoke_key(row: &mut Value, fingerprint: &str) -> Result<Vec<Value>, String> {
    let current = ssh_access::whip_identity_current(row);
    let matches = |key: &Value| ssh_access::fingerprint(key.as_str().unwrap_or("")) == fingerprint;
    let keys = row["keys"].as_array_mut().unwrap();
    let mut retired = vec![json!(fingerprint)];
    if let Some(index) = keys.iter().position(matches) {
        let removed = keys.remove(index);
        if current && removed == row["whip_keys"]["identity"] {
            if let Some(identity) = row["keys"].get(0).cloned() {
                row["whip_keys"]["identity"] = identity;
            } else {
                retired.extend(ssh_access::whip_keys(row).map(|(_, key)| json!(ssh_access::fingerprint(key))));
                obj(row).shift_remove("whip_keys");
            }
        }
    } else {
        let Some(targets) = row.get_mut("whip_keys").and_then(|keys| keys["targets"].as_object_mut()) else {
            return Err("找不到该公钥指纹".into());
        };
        let Some(keys) = targets.values_mut().filter_map(Value::as_array_mut).find(|keys| keys.iter().any(matches)) else {
            return Err("找不到该公钥指纹".into());
        };
        keys.retain(|key| !matches(key));
        targets.retain(|_, keys| keys.as_array().is_some_and(|keys| !keys.is_empty()));
        if targets.is_empty() {
            obj(row).shift_remove("whip_keys");
        }
    }
    Ok(retired)
}

pub fn bind(name: &str, label: &str, binding: Value) -> Run {
    let name = resolve(&config::load_fleet()?, name)?;
    if matches!(label, "container" | "other-networks" | "other-management") {
        return Err("请为这条机外线路使用不同的名称".into());
    }
    let edit = |data: &mut Value| -> Result<(), String> {
        if data["devices"].get(&name).is_none() || data["isolation"].get(&name).is_some() {
            return Err("只可修改健康受管设备的机外线路".into());
        }
        obj(&mut data["devices"][&name]["network"]).insert(label.to_string(), binding);
        Ok(())
    };
    change(&format!("登记 SSH 隔离线路 {name}/{label}"), edit)
}

pub fn tunnel(label: &str, owner: &str, unit: &str, nodes: &[String]) -> Run {
    let fleet = config::load_fleet()?;
    let owner = resolve(&fleet, owner)?;
    let mut resolved = Vec::new();
    for node in nodes {
        resolved.push(resolve(&fleet, node)?);
    }
    resolved.sort();
    resolved.dedup();
    let edit = |data: &mut Value| -> Result<(), String> {
        obj(&mut data["tunnels"]).insert(label.to_string(), json!({"owner": owner, "unit": unit, "nodes": resolved}));
        Ok(())
    };
    change(&format!("登记反向隧道 {label}"), edit)
}

fn isolate_data(data: &mut Value, name: &str, level: i64, reason: &str) -> Result<(), String> {
    if !(1..=3).contains(&level) || reason.trim().is_empty() {
        return Err("需要有效的隔离级别与原因".into());
    }
    let previous = data["isolation"].get(name).cloned().filter(config::truthy);
    if let Some(prev) = &previous {
        if prev["level"].as_i64().unwrap_or(0) > level {
            return Err("当前等级更高，请通过恢复流程处理".into());
        }
    }
    let keys: Vec<Value> = ssh_access::login_keys(&data["devices"][name]).map(|key| json!(ssh_access::fingerprint(key))).collect();
    data["retired"].as_array_mut().unwrap().extend(keys.iter().cloned());
    data["devices"][name]["keys"] = json!([]);
    obj(&mut data["devices"][name]).shift_remove("whip_keys");
    let had_key = !keys.is_empty() || previous.as_ref().is_some_and(|p| py_true(p.get("had_key")));
    let since = match &previous {
        Some(p) => p["since"].clone(),
        None => json!(data["revision"].as_i64().unwrap_or(0) + 1),
    };
    obj(&mut data["isolation"]).insert(name.into(), json!({"level": level, "reason": reason.trim(), "had_key": had_key, "since": since}));
    Ok(())
}

pub fn isolate(name: &str, level: i64, reason: &str) -> Run {
    isolate_expected(name, level, reason, 0)
}

/// manage.isolate(..., expected=版本)：看板确认时的策略版本，变化后拒绝执行。
pub fn isolate_expected(name: &str, level: i64, reason: &str, expected: i64) -> Run {
    let name = device_name(&config::load_fleet()?, name, None)?;
    let edit = |data: &mut Value| -> Result<(), String> {
        if data["active"] != true || data["devices"].get(&name).is_none() {
            return Err("请先启用策略并纳管该机器".into());
        }
        if ssh_access::is_external(data["devices"].get(&name)) && level != 1 {
            return Err("外部发起端只能撤销授权（1 级）；彻底移除请撤销外部发起端".into());
        }
        if name == me() {
            return Err("请从另一台健康的运维电脑隔离本机".into());
        }
        isolate_data(data, &name, level, reason)
    };
    change_at(&format!("隔离 SSH 机器 {name} · {}", reason.trim()), edit, expected, "")
}

pub fn acknowledge(name: &str, label: &str, evidence: &str, restored: bool) -> Run {
    let fleet = config::load_fleet()?;
    let name = resolve(&fleet, name)?;
    if Ledger::unusual() {
        return Ok(None);
    }
    let _lock = op_lock()?;
    let (policy, _) = desired()?;
    if policy.data["isolation"].get(&name).is_none() || !ssh_derive::bindings(&fleet, &policy, &name).iter().any(|(l, _)| l == label) {
        return Err("这条线路没有待回读的隔离操作".into());
    }
    if evidence.trim().is_empty() {
        return Err("请记录从可信入口观察到的状态".into());
    }
    let marker = since(&policy, &name);
    let mut ledger = Ledger::load()?;
    let action = if restored { "restore" } else { "isolate" };
    ledger.data["manual"].as_object_mut().unwrap().insert(format!("{name}/{marker}/{label}/{action}"), json!(evidence.trim()));
    ledger.report(
        &format!("{}/{name}/{label}", if restored { "restore" } else { "network" }),
        marker,
        VERIFIED,
        json!(format!("运维人工回读：{}", evidence.trim())),
    )?;
    Ok(Some(Res::new(vec![format!("已记录 {name}/{label} 的人工回读")])))
}

pub fn recover(name: &str, public: &str, host_keys: &[String], verified: bool, new_device: &str) -> Run {
    let fleet = config::load_fleet()?;
    let name = device_name(&fleet, name, None)?;
    if Ledger::unusual() {
        return Ok(None);
    }
    let _lock = op_lock()?;
    let (policy, _) = desired()?;
    let record = policy.data["isolation"].get(&name).cloned().filter(config::truthy);
    let Some(record) = record.filter(|_| verified) else { return Err("请先从可信入口核对恢复设备的身份".into()) };
    let mut data = policy.data.clone();
    data["revision"] = json!(policy.revision() + 1);
    if !public.is_empty() {
        data["devices"][&name]["keys"] = json!([public_key(public, true)?]);
    }
    let row = data["devices"][&name].clone();
    if (py_true(record.get("had_key")) || ssh_access::needs_key(&data, &row)) && row["keys"].as_array().is_none_or(Vec::is_empty) {
        return Err("恢复发起方前需要登记新公钥".into());
    }
    if !host_keys.is_empty() {
        let mut checked = Vec::new();
        for key in host_keys {
            checked.push(json!(public_key(key, false)?));
        }
        data["devices"][&name]["host_keys"] = json!(checked);
    }
    let row = data["devices"][&name].clone();
    // 新身份先与隔离状态一起签署。外部恢复失败时仍保持拒绝授权。
    let pending = Policy::new(data)?;
    let mut last = pending.data.clone();
    let tailnet: Vec<(String, Value)> = row["network"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, b)| b["kind"] == "tailscale" && record["level"].as_i64() == Some(3))
        .map(|(l, b)| (l.clone(), b.clone()))
        .collect();
    if !new_device.is_empty() && (tailnet.len() != 1 || tailnet.iter().any(|(_, b)| b["resource"] == new_device)) {
        return Err("自动恢复需要一条已登记的 Tailnet 线路，以及另外一个新设备 ID".into());
    }
    for (label, _) in &tailnet {
        let bindings = obj(&mut last["devices"][&name]["network"]);
        if !new_device.is_empty() {
            bindings.get_mut(label).unwrap()["resource"] = json!(new_device);
        } else {
            bindings.shift_remove(label);
        }
    }
    obj(&mut last["isolation"]).shift_remove(&name);
    last["revision"] = json!(pending.revision() + 1);
    let recovered = Policy::new(last)?;
    let pending_doc = save(&pending, &format!("核对并登记恢复身份 {name}"), false)?;
    let mut ledger = Ledger::load()?;
    let refreshed = deliver_all(&fleet, &pending, &pending_doc, &mut ledger, "apply", "")?;
    if !refreshed.ok {
        let mut lines = vec!["健康接收端仍有旧授权需要核对".to_string()];
        lines.extend(refreshed.lines);
        return Ok(Some(Res::with(lines, false)));
    }
    let external = network_all(&fleet, &pending, &mut ledger, &name, true, new_device)?;
    if !external.ok {
        let mut lines = vec!["恢复线路待确认，SSH 隔离仍在执行".to_string()];
        lines.extend(external.lines);
        return Ok(Some(Res::with(lines, false)));
    }
    let document = save(&recovered, &format!("恢复 SSH 机器 {name}"), false)?;
    drop(ledger);
    let result = apply_policy(&recovered, &document, "", "")?;
    let mut lines = external.lines;
    lines.extend(result.lines);
    Ok(Some(Res::with(lines, result.ok)))
}

/// 暂存或应用签名策略并回读；activate 时回读全部暂存区块后启用（apply）。
pub fn apply(activate: bool, selected: &str) -> Run {
    if Ledger::unusual() {
        return Ok(None);
    }
    let _lock = op_lock()?;
    apply_locked(activate, selected)
}

fn apply_locked(activate: bool, selected: &str) -> Run {
    let (mut policy, mut document) = match desired() {
        Ok(found) => (found.0, Some(found.1)),
        Err(e) => match ssh_access::runtime()? {
            Some(p) => (p, None),
            None => return Err(e),
        },
    };
    let mut selected = selected.to_string();
    if document.is_none() {
        // 普通 Git 回滚后以运维端最后接受的签名策略恢复仓库。
        document = Some(save(&policy, "恢复当前 SSH 策略", true)?);
    }
    let mut document = document.unwrap();
    let fleet = config::load_fleet()?;
    if !selected.is_empty() {
        selected = resolve(&fleet, &selected)?;
        if policy.device(&selected).is_none() {
            return Err(format!("{selected} 尚未纳管"));
        }
    }
    if activate && !policy.active() {
        let mut missing: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).filter(|n| policy.device(n).is_none()).collect();
        missing.sort();
        missing.dedup();
        if !missing.is_empty() || policy.devices().is_empty() {
            return Err(format!("请先纳管舰队节点：{}", missing.join("、")));
        }
        let mut no_keys: Vec<String> = policy
            .devices()
            .iter()
            .filter(|(_, row)| ssh_access::needs_key(&policy.data, row) && row["keys"].as_array().is_none_or(Vec::is_empty))
            .map(|(n, _)| n.clone())
            .collect();
        no_keys.sort();
        if !no_keys.is_empty() {
            return Err(format!("发起方缺少专用公钥：{}", no_keys.join("、")));
        }
        let mut ledger = Ledger::load()?;
        let checked = deliver_all(&fleet, &policy, &document, &mut ledger, "read", "")?;
        if !checked.ok {
            let mut lines = vec!["启用需要先完成暂存授权回读".to_string()];
            lines.extend(checked.lines);
            return Ok(Some(Res::with(lines, false)));
        }
        let mut data = policy.data.clone();
        data["revision"] = json!(policy.revision() + 1);
        data["active"] = json!(true);
        for node in &fleet.nodes {
            let Some(key) = node.raw.get("ssh_key").filter(|k| config::truthy(k)) else { continue };
            let Ok(key) = public_key(&py_str(key), false) else { continue };
            let ident = json!(ssh_access::fingerprint(&key));
            let legacy = data["legacy"].as_array_mut().unwrap();
            if !legacy.contains(&ident) {
                legacy.push(ident);
            }
        }
        policy = Policy::new(data)?;
        document = save(&policy, "启用舰队 SSH 授权矩阵", true)?;
        selected.clear();
    }
    apply_policy(&policy, &document, &selected, &selected).map(Some)
}

/// 旧格式策略转成新格式骨架。缺字段时报错。
fn upgrade(legacy: &Value) -> Result<Value, String> {
    let missing = |field: &str| format!("旧格式 SSH 策略缺少字段 {field}");
    let mut data = ssh_access::new_policy();
    for field in ["revision", "active", "isolation", "retired", "tunnels", "legacy"] {
        data[field] = legacy.get(field).ok_or_else(|| missing(field))?.clone();
    }
    let devices = legacy.get("devices").ok_or_else(|| missing("devices"))?.as_object().ok_or("旧格式 SSH 策略的 devices 不是对象")?;
    for (name, row) in devices {
        let row = row.as_object().ok_or_else(|| format!("旧格式 SSH 策略中 {name} 的登记不是对象"))?;
        let mut kept: Map<String, Value> =
            row.iter().filter(|(k, _)| !matches!(k.as_str(), "role" | "roles" | "pinned")).map(|(k, v)| (k.clone(), v.clone())).collect();
        kept.insert("roles".into(), json!([]));
        obj(&mut data["devices"]).insert(name.clone(), Value::Object(kept));
    }
    Ok(data)
}

/// 还没有回读到当前策略版本的接收端。
fn unverified(policy: &Policy, ledger: &Ledger, names: &[String]) -> Vec<String> {
    names.iter().filter(|n| ledger.get(&format!("keys/{n}"), policy.revision())["status"] != VERIFIED).cloned().collect()
}

/// 按舰队角色和角色目录重算策略，预览差异；execute 时签名并下发（sync）。
pub fn sync(execute: bool, selected: &str) -> Run {
    let fleet = config::load_fleet()?;
    let selected = if selected.is_empty() { String::new() } else { resolve(&fleet, selected)? };
    if execute && Ledger::unusual() {
        return Ok(None);
    }
    let (policy, mut lines, result) = {
        let _lock = op_lock()?;
        if ssh_access::read_document(&ssh_access::policy_path())?.is_none() {
            return Err(NO_INIT.into());
        }
        let (before, legacy) = match ssh_access::desired() {
            Ok(Some((p, _))) => (p.data, false),
            Ok(None) => return Err(NO_INIT.into()),
            Err(e) if e == LEGACY => {
                let document = ssh_access::read_document(&ssh_access::policy_path())?.ok_or(NO_INIT)?;
                (ssh_access::verified_policy_data(&document)?, true)
            }
            Err(e) => return Err(e),
        };
        if legacy && !selected.is_empty() {
            return Err("SSH 策略是旧格式，请先运行 hb ssh sync 预览并 --apply 升级".into());
        }
        let base = if legacy {
            upgrade(&before).map_err(|e| traceback(&e))?
        } else {
            before.clone()
        };
        if !selected.is_empty() && base["devices"].get(&selected).is_none() {
            return Ok(Some(Res::new(vec![format!("{selected} 尚未纳管 SSH 授权")])));
        }
        let mut after = ssh_derive::target(&fleet, &base, &selected)?;
        let mut lines: Vec<String> = if legacy { vec!["升级为按舰队角色授权的新格式".into()] } else { vec![] };
        lines.extend(ssh_derive::describe_changes(&fleet, &before, &after));
        if lines.is_empty() {
            let mut lines = vec!["SSH 授权与舰队角色一致".to_string()];
            let policy = Policy::new(before)?;
            let ledger = Ledger::load()?;
            let behind = unverified(&policy, &ledger, &policy.receivers());
            if policy.active() && !behind.is_empty() {
                lines.push(format!("这些机器还没有回读到当前策略，旧授权可能仍然有效：{}；下一步：hb ssh apply", behind.join("、")));
            }
            return Ok(Some(Res::new(lines)));
        }
        if !execute {
            lines.push("预览完成，加 --apply 签名并下发".into());
            return Ok(Some(Res::new(lines)));
        }
        let Some(revision) = before.get("revision").and_then(Value::as_i64) else { return Ok(None) };
        after["revision"] = json!(revision + 1);
        let policy = Policy::new(after)?;
        let message = if selected.is_empty() { "按舰队角色同步 SSH 授权".to_string() } else { format!("按舰队角色同步 {selected} 的 SSH 授权") };
        let document = save(&policy, &message, false)?;
        // 一台机器的角色也决定它能登录哪些机器：那些机器的授权有变化时必须一起下发，否则旧公钥在那里仍然有效。
        let old = if legacy { None } else { Some(Policy::new(before.clone())?) };
        let moved = |n: &String| old.as_ref().is_none_or(|o| o.incoming(n) != policy.incoming(n));
        let scope = if policy.receivers().iter().any(|n| *n != selected && moved(n)) { "" } else { selected.as_str() };
        let result = if policy.active() {
            let mut result = apply_policy(&policy, &document, scope, &selected)?;
            let lost: Vec<String> = match &old {
                Some(o) => policy.receivers().into_iter().filter(|n| o.incoming(n).iter().any(|k| !policy.incoming(n).contains(k))).collect(),
                None => vec![],
            };
            let behind = unverified(&policy, &Ledger::load()?, &lost);
            if !behind.is_empty() {
                result.ok = false;
                result.lines.push(format!("⚠ 没有确认收回，旧公钥在这些机器上可能仍能登录：{}；连通后执行 hb ssh apply", behind.join("、")));
            }
            Some(result)
        } else {
            None
        };
        (policy, lines, result)
    };
    let result = match result {
        Some(r) => r,
        // 准备阶段也立即暂存，接收端的区块与签名版本保持一致。
        None => match apply(false, &selected)? {
            Some(r) => r,
            None => return Err("SSH 回执日志结构异常".into()),
        },
    };
    let mut names: Vec<&String> = policy.devices().keys().collect();
    names.sort();
    let missing: Vec<String> = names
        .into_iter()
        .filter(|n| selected.is_empty() || **n == selected)
        .filter(|n| {
            let row = &policy.devices()[*n];
            ssh_access::needs_key(&policy.data, row) && row["keys"].as_array().is_none_or(Vec::is_empty)
        })
        .map(|n| format!("{n} · 需要发起方公钥：在该机器运行 hb ssh key，再登记 --public-key"))
        .collect();
    lines.extend(result.lines);
    lines.extend(missing);
    Ok(Some(Res::with(lines, result.ok)))
}

// ---- adopt：经已有 hc 连接接入 SSH 授权 ----

const OK: &str = "已就绪";
const TODO: &str = "待处理";
const SKIP: &str = "不需要";
const BLOCKED: &str = "需人工";
const PROBE: &str = r#"export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

key_body=$1
base=${XDG_CONFIG_HOME:-$HOME/.config}; cfg=${HB_CONFIG_DIR:-$base/hb}
anchor=$(sed -n 's/.*"key": *"\([^"]*\)".*/\1/p' "$cfg/ssh-authority.json" 2>/dev/null)
mgmt=no
if [ -n "$key_body" ] && grep -qF -- "$key_body" "$HOME/.ssh/authorized_keys" 2>/dev/null; then mgmt=yes; fi
printf 'user=%s\nanchor=%s\nmgmt=%s\nhf=%s\n' "$(id -un)" "$anchor" "$mgmt" "$(command -v hb 2>/dev/null)"
"#;
const PIN: &str = r#"export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

[ "$(id -un)" = "$1" ] || { echo "登录账户 $(id -un) 与受管账户 $1 不符"; exit 3; }
t=$(mktemp) || exit 1
trap 'rm -f "$t"' EXIT
printf '%s\n' "$2" > "$t"
fp=$(ssh-keygen -lf "$t" | cut -d' ' -f2)
[ "$fp" = "$3" ] || { echo "目标端收到的公钥指纹 $fp 与预期 $3 不符"; exit 4; }
hb ssh pin "$t" --minimum "$4"
"#;
const HOST_KEY: &str = r#"cat /etc/ssh/ssh_host_ed25519_key.pub"#;
const INSTALL: &str = r#"export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

[ "$(id -un)" = "$1" ] || { echo "登录账户 $(id -un) 与受管账户 $1 不符"; exit 3; }
f="$HOME/.ssh/authorized_keys"
mkdir -p "$HOME/.ssh" && chmod 700 "$HOME/.ssh" && touch "$f" || exit 1
if grep -qF -- "$3" "$f"; then echo 已存在; exit 0; fi
last=$(grep -E '^# (>>>|<<<) herdr-fleet' "$f" | tail -1)
case "$last" in '# >>>'*) echo "授权文件末尾的 HB 区块没有结束标记"; exit 5;; esac
cp -p "$f" "$f.bak-hf-ops-$(date +%Y%m%d%H%M%S)" || exit 1
if [ -s "$f" ] && [ -n "$(tail -c1 "$f")" ]; then echo >> "$f"; fi
printf '%s\n' "$2" >> "$f"
chmod 600 "$f"
grep -qF -- "$3" "$f" && echo 已追加
"#;
const MANAGEMENT_LABEL: &str = r#"hf-ops:management"#;
const MANAGEMENT_OPTIONS: &str = r#"no-agent-forwarding,no-port-forwarding,no-X11-forwarding,no-pty"#;

struct AdoptStep {
    label: &'static str,
    status: &'static str,
    detail: String,
}

impl AdoptStep {
    fn new(label: &'static str, status: &'static str, detail: impl Into<String>) -> AdoptStep {
        AdoptStep { label, status, detail: detail.into() }
    }
    fn line(&self, alias: &str) -> String {
        let tail = if self.detail.is_empty() { String::new() } else { format!(" · {}", self.detail) };
        format!("{alias} · {} · {}{tail}", self.label, self.status)
    }
}

struct AdoptContext {
    name: String,
    alias: String,
    hc: String,
    row: Value,
    signer: String,
    management: String,
    revision: i64,
    direct: Option<routes::Route>,
}

fn runner(machine: &str, script: &str) -> Result<(i32, String), String> {
    crate::provision::sh(machine, script, 90)
}

/// sh -c 只接收一段命令行，位置参数用 set -- 传入。
fn script(body: &str, args: &[String]) -> String {
    let quoted: Vec<String> = args.iter().map(|a| crate::work::shell_quote(a)).collect();
    format!("set -- {}\n{body}", quoted.join(" "))
}

fn tail_chars(text: &str, count: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(count)..].iter().collect()
}

fn key_body(key: &str) -> String {
    key.split_whitespace().nth(1).unwrap_or("").to_string()
}

fn direct_route(fleet: &Fleet, node: &config::Node) -> (Option<routes::Route>, bool) {
    let all = routes::routes_for(fleet, node);
    let direct = all.iter().find(|r| (r.kind == "ssh" || r.kind == "tailscale") && !r.host.is_empty() && r.proxy.is_empty() && r.jump.is_empty()).cloned();
    let needs = all.iter().any(|r| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump"));
    (direct, needs)
}

fn scan(host: &str, port: i64) -> Result<String, String> {
    let argv = strings(&["ssh-keyscan", "-T", "8", "-t", "ed25519", "-p", &port.to_string(), host]);
    let output = run(&argv, 20, None).map(|o| text(&o.stdout)).unwrap_or_default();
    let lines: Vec<String> = crate::roles::splitlines(&output)
        .into_iter()
        .filter(|l| !l.is_empty() && !l.starts_with('#') && l.split_whitespace().count() >= 3)
        .map(|l| l.trim_start().split_once(char::is_whitespace).map(|(_, rest)| rest.trim_start().to_string()).unwrap_or_default())
        .collect();
    match lines.first() {
        Some(line) => public_key(line, true),
        None => Ok(String::new()),
    }
}

/// 经 hc 读到的主机公钥与从管理端点扫描到的一致，才作为已核对的主机公钥。
fn verified_host_key(ctx: &AdoptContext) -> Result<String, String> {
    let (rc, output) = runner(&ctx.hc, HOST_KEY)?;
    if rc != 0 {
        return Err(format!("经 hc 读取主机公钥失败：{}", tail_chars(output.trim(), 200)));
    }
    let last = crate::roles::splitlines(output.trim()).last().map(|s| s.to_string()).ok_or("经 hc 读到的主机公钥为空")?;
    let local = public_key(&last, true)?;
    let route = ctx.direct.as_ref().unwrap();
    let scanned = scan(&route.host, route.port)?;
    if scanned.is_empty() {
        return Err(format!("无法从 {}:{} 扫描到主机公钥", route.host, route.port));
    }
    if scanned != local {
        return Err(format!(
            "{}:{} 的主机公钥 {} 与经 hc 读到的 {} 不符，可能被中间人替换",
            route.host,
            route.port,
            ssh_access::fingerprint(&scanned),
            ssh_access::fingerprint(&local)
        ));
    }
    Ok(local)
}

/// 只读核对节点接入 SSH 授权的各项前提（plan）。
fn adopt_plan(name: &str) -> Result<(Vec<AdoptStep>, AdoptContext), String> {
    if !ensure_operator()? {
        return Err(NO_OPERATOR.into());
    }
    let fleet = config::load_fleet()?;
    let name = resolve(&fleet, name)?;
    let node = fleet.host(&name).unwrap();
    let (policy, _) = desired()?;
    let anchor = ssh_access::read_document(&ssh_access::authority_path())?.unwrap_or_default();
    let signer = public_key(&anchor.get("key").map(py_str).unwrap_or_default(), true)?;
    let management = public_key(&read_text(&pub_path(&ssh_access::management_key()))?, true)?;
    let enrolled = policy.device(&name).is_some();
    let row = match policy.device(&name) {
        Some(r) => r.clone(),
        None => {
            let kind = if node.raw.get("host_authorized_keys").is_some_and(config::truthy) {
                "mount"
            } else if fleet.ssh_hosts.iter().any(|h| h.name == name) {
                "ssh"
            } else {
                "hf"
            };
            let account = node.raw.get("container_user").filter(|v| config::truthy(v)).map(py_str).unwrap_or_else(|| node.user.clone());
            json!({"kind": kind, "account": account})
        }
    };
    let mut ctx = AdoptContext {
        name: name.clone(),
        alias: node.display_name().to_string(),
        hc: node.hc().to_string(),
        row: row.clone(),
        signer: signer.clone(),
        management: management.clone(),
        revision: policy.revision(),
        direct: None,
    };
    let account = py_str(&row["account"]);
    let kind = py_str(&row["kind"]);
    let mut steps = vec![if enrolled {
        AdoptStep::new("登记", OK, format!("{kind} / {}", if config::truthy(&row["account"]) { account.as_str() } else { "账户待定" }))
    } else {
        AdoptStep::new("登记", TODO, "按舰队清单登记")
    }];
    if !enrolled && !node.raw.get("host_keys").is_some_and(config::truthy) {
        let (direct, needs) = direct_route(&fleet, node);
        ctx.direct = direct.clone();
        match direct {
            _ if needs && (ctx.direct.is_none() || kind == "mount") => {
                steps.push(AdoptStep::new("主机公钥", BLOCKED, format!("没有可扫描的直连线路，请先用 hb fleet hostkey {} 核对", node.hc())))
            }
            Some(d) if needs => steps.push(AdoptStep::new("主机公钥", TODO, format!("经 hc 读取并与 {}:{} 的扫描结果比对", d.host, d.port))),
            _ => {}
        }
    }
    if name == me() {
        steps.push(AdoptStep::new("签名公钥", OK, "运维端本机"));
        steps.push(AdoptStep::new("运维连接", SKIP, "运维端本机直接执行"));
        return Ok((steps, ctx));
    }
    let needs_pin = kind == "hf" || kind == "mount";
    let needs_management = kind == "hf" || kind == "ssh";
    let (rc, output) = runner(node.hc(), &script(PROBE, &[key_body(&management)]))?;
    if rc != 0 {
        steps.push(AdoptStep::new("连接", BLOCKED, format!("无法经 hc {} 核对：{}", node.hc(), tail_chars(output.trim(), 200))));
        return Ok((steps, ctx));
    }
    let mut facts: Map<String, Value> = Map::new();
    for line in crate::roles::splitlines(&output) {
        if let Some((k, v)) = line.split_once('=') {
            facts.insert(k.to_string(), json!(v));
        }
    }
    let fact = |k: &str| facts.get(k).and_then(Value::as_str).map(str::to_string);
    if config::truthy(&row["account"]) && fact("user").as_deref() != Some(account.as_str()) {
        let user = fact("user").unwrap_or_else(|| "None".into());
        steps.push(AdoptStep::new("连接", BLOCKED, format!("hc 登录账户 {user} 与受管账户 {account} 不符")));
        return Ok((steps, ctx));
    }
    let truthy = |k: &str| fact(k).is_some_and(|v| !v.is_empty());
    if !needs_pin {
        steps.push(AdoptStep::new("签名公钥", SKIP, "纯 SSH 接收端不运行 hb"));
    } else if !truthy("hf") {
        steps.push(AdoptStep::new("签名公钥", BLOCKED, "目标没有可用的 hb，请先 hb fleet provision"));
    } else if !truthy("anchor") {
        steps.push(AdoptStep::new("签名公钥", TODO, format!("固定 {}，最低版本 {}", ssh_access::fingerprint(&signer), policy.revision())));
    } else if public_key(&fact("anchor").unwrap(), true)? == signer {
        steps.push(AdoptStep::new("签名公钥", OK, ssh_access::fingerprint(&signer)));
    } else {
        steps.push(AdoptStep::new("签名公钥", BLOCKED, "已固定另一把运维签名公钥，请核对后人工处理"));
    }
    if !needs_management {
        steps.push(AdoptStep::new("运维连接", SKIP, "容器授权由宿主机写入"));
    } else if fact("mgmt").as_deref() == Some("yes") {
        steps.push(AdoptStep::new("运维连接", OK, "公钥已在手工条目中"));
    } else {
        steps.push(AdoptStep::new("运维连接", TODO, format!("把 {} 追加到 ~/.ssh/authorized_keys 手工条目", ssh_access::fingerprint(&management))));
    }
    Ok((steps, ctx))
}

fn inner(found: Run) -> Result<Res, String> {
    found?.ok_or_else(|| "SSH 回执日志结构异常，接入没有完成".to_string())
}

pub fn adopt(name: &str, apply: bool) -> Run {
    if apply {
        // 先确认后面的登记、投递不会因回执日志结构异常而中途停下。
        if Ledger::unusual() {
            return Ok(None);
        }
        ensure_operator()?;
    }
    adopt_run(name, apply).map(Some)
}

fn adopt_run(name: &str, apply: bool) -> Result<Res, String> {
    let (steps, ctx) = adopt_plan(name)?;
    let name = ctx.name.clone();
    let alias = ctx.alias.clone();
    let lines: Vec<String> = steps.iter().map(|s| s.line(&alias)).collect();
    let blocked = steps.iter().any(|s| s.status == BLOCKED);
    if !apply {
        let pending = steps.iter().any(|s| s.status == TODO);
        let mut lines = lines;
        lines.push(
            if blocked {
                "有需人工处理的项，处理后再预览"
            } else if pending {
                "预览完成，加 --apply 执行"
            } else {
                "各项已就绪，加 --apply 重新暂存投递并回读"
            }
            .into(),
        );
        return Ok(Res::with(lines, !blocked));
    }
    let mut out = lines;
    if blocked {
        out.push("已停止：先处理需人工的项".into());
        return Ok(Res::with(out, false));
    }
    for step in &steps {
        if step.status != TODO || step.label == "主机公钥" {
            continue;
        }
        if step.label == "登记" {
            let mut keys = None;
            if steps.iter().any(|s| s.label == "主机公钥" && s.status == TODO) {
                match verified_host_key(&ctx) {
                    Ok(key) => {
                        out.push(format!("{alias} · 主机公钥 · 完成 · {} 与扫描结果一致", ssh_access::fingerprint(&key)));
                        keys = Some(vec![key]);
                    }
                    Err(e) => {
                        out.push(format!("{alias} · 主机公钥 · 失败 · {e}"));
                        out.push("已停止：上一步失败".into());
                        return Ok(Res::with(out, false));
                    }
                }
            }
            out.extend(inner(enroll(&name, "", "", "", 0, keys, "/run/keys/authorized_keys"))?.lines);
            // 登记后按策略中的实际行重新核对，再继续后面的步骤。
            let again = adopt_run(&name, true)?;
            out.extend(again.lines);
            return Ok(Res::with(out, again.ok));
        }
        let account = py_str(&ctx.row["account"]);
        let body = if step.label == "签名公钥" {
            script(PIN, &[account, ctx.signer.clone(), ssh_access::fingerprint(&ctx.signer), ctx.revision.to_string()])
        } else {
            let line = format!("{MANAGEMENT_OPTIONS} {} {MANAGEMENT_LABEL}", ctx.management);
            script(INSTALL, &[account, line, key_body(&ctx.management)])
        };
        let (rc, output) = runner(&ctx.hc, &body)?;
        let detail = if output.trim().is_empty() {
            format!("退出码 {rc}")
        } else {
            crate::roles::splitlines(output.trim()).last().map(|s| s.to_string()).unwrap_or_default()
        };
        out.push(format!("{alias} · {} · {} · {detail}", step.label, if rc == 0 { "完成" } else { "失败" }));
        if rc != 0 {
            out.push("已停止：上一步失败".into());
            return Ok(Res::with(out, false));
        }
    }
    let (policy, _) = desired()?;
    let row = policy.device(&name).ok_or_else(|| format!("{name} 尚未纳管"))?.clone();
    if (row["kind"] == "hf" || row["kind"] == "ssh") && name != me() {
        match call(&policy, &name, &["true".to_string()], None, 30, false) {
            Ok(_) => out.push(format!(
                "{alias} · 运维连接 · 已用运维私钥登录 {}:{}",
                py_str(&row["endpoint"]["host"]),
                py_str(&row["endpoint"]["port"])
            )),
            Err(CallError::Unavailable(m)) => {
                out.push(format!("{alias} · 运维连接 · 失败 · {m}"));
                out.push(hint(&name, &m));
                return Ok(Res::with(out, false));
            }
            Err(CallError::Failed(m)) => {
                out.push(format!("{alias} · 运维连接 · 失败 · {m}"));
                return Ok(Res::with(out, false));
            }
        }
    }
    let delivered = inner(self::apply(false, &name))?;
    out.extend(delivered.lines);
    Ok(Res::with(out, delivered.ok))
}

// ---- test：用专用密钥建立新 SSH 连接 ----

pub fn test(node: &str, via: &str, fingerprint: &str) -> Run {
    let policy = match ssh_access::desired() {
        Ok(found) => found.map(|(p, _)| p),
        Err(e) => match ssh_access::accepted(true, false) {
            Ok(Some(ssh_access::Verified::Current(p))) => Some(p),
            Ok(_) => return Err(e),
            Err(e2) => return Err(e2),
        },
    };
    let Some(policy) = policy else { return Err("请先登记并暂存受管 SSH 公钥".into()) };
    let fleet = config::load_fleet()?;
    let name = resolve(&fleet, node)?;
    let host = fleet.host(&name).unwrap();
    if policy.device(&name).is_none() {
        return Err(format!("{name} 尚未纳管"));
    }
    let route = if via.is_empty() {
        let runtime = ssh_access::runtime()?;
        Some(routes::pick(&fleet, host, &routes::State::load(), runtime.as_ref())?)
    } else {
        routes::ssh_endpoint(&fleet, host)
    };
    let Some(mut route) = route.filter(|r| !matches!(r.kind.as_str(), "parent" | "hop" | "command")) else {
        return Err(format!("{name} 的选中线路没有端到端 OpenSSH 登录"));
    };
    if !via.is_empty() {
        let jump = resolve(&fleet, via)?;
        route.kind = "jump".into();
        route.jump = format!("{jump}.hf");
        route.transit = jump;
    }
    let mut argv = routes::ssh_base(&route, Some(host), Some(&fleet), Some(&policy), fingerprint, None)?;
    argv.push("true".into());
    match run(&argv, 30, None) {
        Some(o) if o.status.success() => Ok(Some(Res::new(vec![format!("{name} · 已用专用公钥建立全新 SSH 连接")]))),
        other => {
            let error = other.map(|o| text(&o.stderr).trim().to_string()).unwrap_or_else(|| "连接超时".into());
            Ok(Some(Res::with(vec![format!("{name} · SSH 验证失败 · {error}")], false)))
        }
    }
}

// ---- inventory：只读盘点各设备现有的 SSH 登录授权 ----

const KEY_TYPES: [&str; 8] = [
    "ssh-ed25519", "ssh-rsa", "ssh-dss", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];
const LIMITING_OPTIONS: [&str; 3] = ["restrict", "command=", "permitopen="];
const AUTHORIZED_SCRIPT: &str = r#"cat "$HOME/.ssh/authorized_keys" 2>/dev/null; exit 0"#;

struct AuthorizedKey {
    fingerprint: String,
    key_type: String,
    comment: String,
    limited: bool,
    known_device: String,
}

struct DeviceKeys {
    device: String,
    error: String,
    keys: Vec<AuthorizedKey>,
}

fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// 按空白切分授权行；只有选项里的双引号成对，备注中的单引号不参与解析。
fn auth_fields(line: &str) -> Vec<String> {
    let (mut parts, mut current, mut quoted, mut escaped) = (Vec::new(), String::new(), false, false);
    for c in line.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' && quoted {
            current.push(c);
            escaped = true;
        } else if c == '"' {
            current.push(c);
            quoted = !quoted;
        } else if py_space(c) && !quoted {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// base64.b64decode(validate=True)：只接受标准字母表和正确的填充。
fn b64_strict(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    if text.len() % 4 != 0 {
        return None;
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    engine.decode(text).ok()
}

fn parse_authorized(text: &str, devices: &[String]) -> Vec<AuthorizedKey> {
    use base64::Engine;
    let mut by_length: Vec<&String> = devices.iter().collect();
    by_length.sort_by_key(|d| std::cmp::Reverse(d.chars().count()));
    let mut rows = Vec::new();
    for raw in crate::roles::splitlines(text) {
        let line = raw.trim_matches(py_space);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts = auth_fields(line);
        let Some(index) = parts.iter().position(|p| KEY_TYPES.contains(&p.as_str())) else { continue };
        if index + 1 >= parts.len() {
            continue;
        }
        let Some(blob) = b64_strict(&parts[index + 1]) else { continue };
        let digest = base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob));
        let options = parts[..index].join(" ");
        let comment = parts[index + 2..].join(" ");
        let known = by_length.iter().find(|name| comment.contains(name.as_str())).map(|s| s.to_string()).unwrap_or_default();
        rows.push(AuthorizedKey {
            fingerprint: format!("SHA256:{digest}"),
            key_type: parts[index].clone(),
            limited: LIMITING_OPTIONS.iter().any(|o| options.contains(o)),
            comment,
            known_device: known,
        });
    }
    rows
}

pub fn inventory(as_json: bool) -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let connected = crate::roles::connected_machines();
    let local = me();
    let names: Vec<String> = fleet.hosts().map(|n| n.name.clone()).collect();
    let mut rows: Vec<DeviceKeys> = Vec::new();
    for chunk in names.chunks(6) {
        let batch: Vec<DeviceKeys> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|name| {
                    let (fleet, connected, local, names) = (&fleet, &connected, &local, &names);
                    scope.spawn(move || {
                        let (text, error) = crate::residue::read(fleet, name, AUTHORIZED_SCRIPT, connected, local, 20);
                        let keys = if error.is_empty() { parse_authorized(&text, names) } else { Vec::new() };
                        DeviceKeys { device: name.clone(), error, keys }
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("盘点线程")).collect()
        });
        rows.extend(batch);
    }
    // 同一指纹只要有一处带 hb:设备 备注，其他位置的旧备注也归到该设备。
    let mut owners: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for key in rows.iter().flat_map(|r| &r.keys) {
        if !key.known_device.is_empty() && key.comment.starts_with("hf:") {
            owners.insert(key.fingerprint.clone(), key.known_device.clone());
        }
    }
    for key in rows.iter_mut().flat_map(|r| &mut r.keys) {
        if let Some(owner) = owners.get(&key.fingerprint) {
            key.known_device = owner.clone();
        }
    }
    if as_json {
        let data: Vec<Value> = rows
            .iter()
            .map(|r| {
                let keys: Vec<Value> = r
                    .keys
                    .iter()
                    .map(|k| {
                        let mut m = Map::new();
                        m.insert("fingerprint".into(), json!(k.fingerprint));
                        m.insert("key_type".into(), json!(k.key_type));
                        m.insert("comment".into(), json!(k.comment));
                        m.insert("limited".into(), json!(k.limited));
                        m.insert("known_device".into(), json!(k.known_device));
                        Value::Object(m)
                    })
                    .collect();
                let mut m = Map::new();
                m.insert("device".into(), json!(r.device));
                m.insert("error".into(), json!(r.error));
                m.insert("keys".into(), Value::Array(keys));
                Value::Object(m)
            })
            .collect();
        return Ok(pyjson::dumps_indent(&Value::Array(data), 2));
    }
    let mut lines = vec!["SSH 登录授权盘点（只读，当前账户）".to_string()];
    for row in &rows {
        if !row.error.is_empty() {
            lines.push(format!("{}：无法读取 · {}", row.device, row.error));
            continue;
        }
        let full: Vec<&AuthorizedKey> = row.keys.iter().filter(|k| !k.limited).collect();
        lines.push(format!("{}：共 {} 把 · 完整登录 {} · 受限 {}", row.device, row.keys.len(), full.len(), row.keys.len() - full.len()));
        for key in full {
            let source = if key.known_device.is_empty() { "未识别来源" } else { &key.known_device };
            let comment = if key.comment.is_empty() { "（无备注）" } else { &key.comment };
            lines.push(format!("  完整登录  {source}  {comment}  {}", key.fingerprint));
        }
    }
    Ok(lines.join("\n"))
}
