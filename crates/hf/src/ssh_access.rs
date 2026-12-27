//! 舰队 SSH 授权策略：读取本机已接受的签名策略、校验、判断连接方向。
//! 签发、投递和管理命令（hb ssh …）在 ssh_cmd.rs 与 ssh_ops.rs。

#![allow(dead_code)]

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::config::Fleet;
use crate::paths;

pub const POLICY_FILE: &str = "ssh-access.json";
pub const SCHEMA: i64 = 2;
pub const NAMESPACE: &str = "herdr-fleet-ssh";
pub const ALL: &str = "*";
pub const WORKSPACE_SOURCE: &str = "@workspace-source";
pub const EXTERNAL_ACCOUNT: &str = "external";
const EXTERNAL_DENY: &str = "外部发起端不接收登录";
const TOP_FIELDS: [&str; 10] = ["schema", "revision", "active", "devices", "grants", "forwarding", "isolation", "retired", "tunnels", "legacy"];

fn charset(value: &str, first: impl Fn(char) -> bool, rest: impl Fn(char) -> bool, max: usize) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(&first) && value.chars().count() <= max && chars.all(rest)
}

/// 整串符合设备名的写法。
pub fn name_ok(v: &str) -> bool {
    charset(v, |c| c.is_ascii_alphanumeric(), |c| c.is_ascii_alphanumeric() || "_.-".contains(c), 128)
}
fn account_ok(v: &str) -> bool {
    charset(v, |c| c.is_ascii_alphabetic() || c == '_', |c| c.is_ascii_alphanumeric() || "_.-".contains(c), 64)
}
/// SSH 目的地址。
pub fn address_ok(v: &str) -> bool {
    charset(v, |c| c.is_ascii_alphanumeric() || "_:.".contains(c), |c| c.is_ascii_alphanumeric() || "_.:%-".contains(c), 255)
}
fn token_ok(v: &str) -> bool {
    v.strip_prefix("SHA256:").is_some_and(|t| t.len() == 43 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/'))
}

fn s<'a>(v: &'a Value) -> Option<&'a str> {
    v.as_str()
}

fn string(v: Option<&Value>, check: fn(&str) -> bool) -> bool {
    v.and_then(Value::as_str).is_some_and(check)
}

fn is_int(v: Option<&Value>) -> bool {
    v.is_some_and(|x| x.is_i64() || x.is_u64())
}

fn fail(reason: impl Into<String>) -> String {
    format!("SSH 策略格式错误：{}", reason.into())
}

fn check(ok: bool, reason: impl Into<String>) -> Result<(), String> {
    if ok { Ok(()) } else { Err(fail(reason)) }
}

/// 公钥指纹 SHA256:…（无填充）。
pub fn fingerprint(key: &str) -> String {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    use sha2::{Digest, Sha256};
    let blob = key.split_whitespace().nth(1).and_then(|b| STANDARD.decode(b).ok()).unwrap_or_default();
    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob)))
}

/// 键按字典序重排。
pub fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&m[k]))).collect::<Map<_, _>>())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// 稳定的签名内容：键排序、紧凑分隔、末尾换行。写法要保持不变：
/// 各节点据此重新算出签名内容，差一个字节就验签失败。
pub fn to_json(data: &Value) -> String {
    crate::pyjson::dumps_sorted_compact(data) + "\n"
}

/// 便于阅读的写法：键排序、缩进 2。
pub fn to_json_pretty(data: &Value) -> String {
    crate::pyjson::dumps_indent(&sorted(data), 2) + "\n"
}

fn keys_ok(values: Option<&Value>, ed25519: bool) -> bool {
    values.and_then(Value::as_array).is_some_and(|keys| {
        keys.iter().all(|k| k.as_str().is_some_and(|k| crate::latency_auth::public_key(k, ed25519).ok().as_deref() == Some(k)))
    })
}

fn path_ok(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|p| {
        p.starts_with('/') && p.chars().count() <= 512 && !p.chars().any(|c| (c as u32) < 32) && !p.split('/').any(|x| x == "..")
    })
}

fn workspace_ok(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(x)) => name_ok(x),
        Some(Value::Array(items)) => {
            let set: HashSet<String> = items.iter().map(|i| i.to_string()).collect();
            items.len() >= 2 && set.len() == items.len() && items.iter().all(|i| i.as_str().is_some_and(name_ok))
        }
        _ => false,
    }
}

pub fn workspace_targets(row: &Value) -> Vec<String> {
    match row.get("workspace") {
        Some(Value::String(x)) => vec![x.clone()],
        Some(Value::Array(items)) => items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect(),
        _ => vec![],
    }
}

pub fn is_external(row: Option<&Value>) -> bool {
    row.and_then(|r| r.get("external")) == Some(&Value::Bool(true))
}

/// Whip 的附加公钥各自绑定一台接收端，独立于角色通用的轮换公钥。
pub fn whip_keys(row: &Value) -> impl Iterator<Item = (&str, &str)> {
    row["whip_keys"]["targets"].as_object().into_iter().flatten().flat_map(|(target, keys)| {
        keys.as_array().into_iter().flatten().filter_map(move |key| Some((target.as_str(), key.as_str()?)))
    })
}

/// 运维端撤销、去重和盘点时也要计算工作站专用公钥。
pub fn login_keys(row: &Value) -> impl Iterator<Item = &str> {
    row["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).chain(whip_keys(row).map(|(_, key)| key))
}

/// 早期的运维端隔离并恢复手机时会更换通用公钥。原身份消失后，专用公钥不能随之恢复。
pub fn whip_identity_current(row: &Value) -> bool {
    let identity = &row["whip_keys"]["identity"];
    identity.is_string() && row["keys"].as_array().is_some_and(|keys| keys.contains(identity))
}

fn device(name: &str, row: &Value) -> Result<(), String> {
    check(name_ok(name) && row.is_object(), "机器名称或配置无效")?;
    check(string(row.get("account"), account_ok), format!("{name} 的账户无效"))?;
    let roles = row.get("roles").and_then(Value::as_array);
    check(
        roles.is_some_and(|r| {
            let set: HashSet<String> = r.iter().map(|x| x.to_string()).collect();
            set.len() == r.len() && r.iter().all(|x| x.as_str().is_some_and(name_ok))
        }),
        format!("{name} 的角色无效"),
    )?;
    check(workspace_ok(row.get("workspace")), format!("{name} 的工作区来源无效"))?;
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
    check(matches!(kind, "hf" | "ssh" | "mount"), format!("{name} 的接入方式无效"))?;
    if row.get("external").is_some() {
        let alias_ok = row.get("alias").and_then(Value::as_str).is_some_and(|a| {
            !a.is_empty() && a.chars().count() <= 64 && !a.chars().any(|c| (c as u32) < 32)
        });
        check(
            row["external"] == Value::Bool(true) && kind == "hf" && row.get("account").and_then(Value::as_str) == Some(EXTERNAL_ACCOUNT),
            format!("{name} 的外部发起端标记无效"),
        )?;
        check(alias_ok, format!("{name} 的显示名无效"))?;
        let truthy = |k: &str| row.get(k).is_some_and(crate::config::truthy);
        check(
            !truthy("host_keys") && !truthy("network") && row.get("endpoint").is_none() && row.get("mount").is_none() && row.get("workspace").is_none(),
            format!("{name} 是外部发起端，只能登记公钥和角色"),
        )?;
    }
    check(
        keys_ok(row.get("keys"), true) && row["keys"].as_array().is_some_and(|k| k.len() <= 2),
        format!("{name} 的登录公钥无效"),
    )?;
    let has_keys = row["keys"].as_array().is_some_and(|k| !k.is_empty());
    check(kind != "ssh" || !has_keys, format!("{name} 是纯 SSH 接收端"))?;
    check(keys_ok(row.get("host_keys"), false), format!("{name} 的主机公钥无效"))?;
    let host_keys = row["host_keys"].as_array().is_some_and(|k| !k.is_empty());
    if let Some(endpoint) = row.get("endpoint").filter(|e| !e.is_null()) {
        let port_ok = endpoint.get("port").and_then(Value::as_i64).is_some_and(|p| (1..65536).contains(&p)) && is_int(endpoint.get("port"));
        check(
            endpoint.is_object() && string(endpoint.get("host"), address_ok) && port_ok && host_keys,
            format!("{name} 的独立管理端点需要地址、端口和已核对的主机公钥"),
        )?;
    }
    if kind == "ssh" {
        check(row.get("endpoint").is_some_and(|e| !e.is_null()), format!("{name} 需要独立的 SSH 管理端点"))?;
    }
    if kind == "mount" {
        let mount = row.get("mount");
        check(mount.is_some_and(Value::is_object), format!("{name} 缺少容器挂载配置"))?;
        let m = mount.unwrap();
        check(
            string(m.get("parent"), name_ok)
                && m["parent"].as_str() != Some(name)
                && string(m.get("container"), name_ok)
                && path_ok(m.get("path"))
                && path_ok(m.get("inside")),
            format!("{name} 的容器挂载无效"),
        )?;
    }
    let network = row.get("network").and_then(Value::as_object);
    check(network.is_some(), format!("{name} 的机外控制绑定无效"))?;
    for (label, binding) in network.unwrap() {
        let level = binding.get("level").and_then(Value::as_i64);
        check(
            name_ok(label)
                && binding.is_object()
                && string(binding.get("resource"), name_ok)
                && matches!(binding.get("kind").and_then(Value::as_str), Some("tailscale" | "external" | "manual"))
                && is_int(binding.get("level"))
                && matches!(level, Some(2 | 3)),
            format!("{name} 的线路 {label} 无效"),
        )?;
        match binding["kind"].as_str() {
            Some("tailscale") => check(
                level == Some(3)
                    && binding.get("approval_checked") == Some(&Value::Bool(true))
                    && !binding.get("complete").is_some_and(crate::config::truthy),
                format!("{name} 的 Tailnet 隔离需要核对设备审批及入网方式"),
            )?,
            Some("external") => check(string(binding.get("adapter"), name_ok), format!("{name} 的机外适配器无效"))?,
            _ => {}
        }
    }
    Ok(())
}

pub struct Decision {
    pub allowed: bool,
    pub reason: String,
}

#[derive(Clone)]
pub struct Policy {
    pub data: Value,
}

impl Policy {
    pub fn new(data: Value) -> Result<Self, String> {
        let policy = Policy { data };
        policy.validate()?;
        Ok(policy)
    }

    pub fn revision(&self) -> i64 {
        self.data["revision"].as_i64().unwrap_or(0)
    }
    pub fn active(&self) -> bool {
        self.data["active"] == Value::Bool(true)
    }
    pub fn devices(&self) -> &Map<String, Value> {
        self.data["devices"].as_object().expect("已校验")
    }
    pub fn device(&self, name: &str) -> Option<&Value> {
        self.devices().get(name)
    }
    pub fn level(&self, node: &str) -> i64 {
        self.data["isolation"].get(node).and_then(|r| r.get("level")).and_then(Value::as_i64).unwrap_or(0)
    }

    fn validate(&self) -> Result<(), String> {
        let data = &self.data;
        if data.get("schema").and_then(Value::as_i64) == Some(1) {
            return Err("SSH 策略是旧格式，请在运维端运行 hb ssh sync 预览，再加 --apply 升级".into());
        }
        let obj = data.as_object();
        check(
            obj.is_some_and(|o| o.len() == TOP_FIELDS.len() && TOP_FIELDS.iter().all(|f| o.contains_key(*f))),
            "顶层字段不符",
        )?;
        check(
            is_int(data.get("revision"))
                && data["revision"].as_i64().is_some_and(|r| r > 0)
                && data["active"].is_boolean()
                && is_int(data.get("schema"))
                && data["schema"].as_i64() == Some(SCHEMA),
            "版本或启用状态无效",
        )?;
        for field in ["devices", "grants", "forwarding", "isolation", "tunnels"] {
            check(data[field].is_object(), format!("{field} 应为表"))?;
        }
        for (role, targets) in data["grants"].as_object().unwrap() {
            check(
                name_ok(role)
                    && targets.as_array().is_some_and(|t| {
                        !t.is_empty() && t.iter().all(|x| x.as_str().is_some_and(|x| x == ALL || x == WORKSPACE_SOURCE || name_ok(x)))
                    }),
                format!("角色 {role} 的 SSH 授权无效"),
            )?;
        }
        for field in ["retired", "legacy"] {
            check(
                data[field].as_array().is_some_and(|l| l.iter().all(|k| k.as_str().is_some_and(token_ok))),
                format!("{field} 需要公钥指纹"),
            )?;
        }
        let mut seen: HashSet<String> = ["retired", "legacy"]
            .iter()
            .flat_map(|f| data[*f].as_array().unwrap().iter().filter_map(|k| k.as_str().map(str::to_string)))
            .collect();
        let mut mounts = HashSet::new();
        let mut resources = HashSet::new();
        for (name, row) in self.devices() {
            device(name, row)?;
            if let Some(whip) = row.get("whip_keys") {
                check(is_external(Some(row)) && whip["identity"].as_str().is_some_and(|key| {
                    crate::latency_auth::public_key(key, true).ok().as_deref() == Some(key)
                }), format!("{name} 的 Whip 设备身份无效"))?;
                let targets = whip["targets"].as_object().ok_or_else(|| fail(format!("{name} 的 Whip 授权目标无效")))?;
                for (target, keys) in targets {
                    check(
                        self.device(target).is_some_and(|receiver| receiver["kind"] == "hf" && !is_external(Some(receiver)))
                            && keys_ok(Some(keys), true) && keys.as_array().is_some_and(|keys| !keys.is_empty()),
                        format!("{name} 在 {target} 的 Whip 公钥无效"),
                    )?;
                }
            }
            if row["kind"] == "mount" {
                let mount = &row["mount"];
                let parent_kind = self.devices().get(mount["parent"].as_str().unwrap_or("")).and_then(|p| p.get("kind")).and_then(Value::as_str);
                check(matches!(parent_kind, Some("hf" | "ssh")), format!("{name} 的宿主机需要单独纳管"))?;
                let identity = (mount["parent"].to_string(), mount["path"].to_string());
                check(mounts.insert(identity), "多个节点使用同一个授权文件")?;
            }
            for key in login_keys(row) {
                let ident = fingerprint(key);
                check(!seen.contains(&ident), format!("{name} 的公钥已撤销、是旧控制端密钥或与其他机器重复"))?;
                seen.insert(ident);
            }
            for binding in row["network"].as_object().unwrap().values() {
                if binding["kind"] != "manual" {
                    let resource = (binding["kind"].to_string(), binding.get("adapter").map(|a| a.to_string()), binding["resource"].to_string(), binding["level"].to_string());
                    check(resources.insert(resource), "机外隔离资源重复登记")?;
                }
            }
        }
        for (source, targets) in data["forwarding"].as_object().unwrap() {
            check(self.devices().contains_key(source) && targets.is_object(), format!("{source} 未纳管"))?;
            for (target, value) in targets.as_object().unwrap() {
                check(self.devices().contains_key(target) && target != source, format!("{source} → {target} 无效"))?;
                check(
                    value.as_array().is_some_and(|v| {
                        !v.is_empty()
                            && v.iter().all(|e| {
                                e.as_array().is_some_and(|e| {
                                    e.len() == 2 && e[0].as_str().is_some_and(address_ok) && is_int(e.get(1)) && e[1].as_i64().is_some_and(|p| (1..65536).contains(&p))
                                })
                            })
                    }),
                    "跳板转发需要指定 SSH 地址和端口",
                )?;
            }
        }
        for (name, row) in data["isolation"].as_object().unwrap() {
            let level = row.get("level").and_then(Value::as_i64);
            check(
                self.devices().contains_key(name)
                    && row.is_object()
                    && is_int(row.get("level"))
                    && matches!(level, Some(1..=3))
                    && row.get("reason").and_then(Value::as_str).is_some_and(|r| !r.trim().is_empty())
                    && row.get("had_key").is_some_and(Value::is_boolean)
                    && is_int(row.get("since"))
                    && row["since"].as_i64().is_some_and(|s| s > 0 && s <= self.revision()),
                "隔离记录无效",
            )?;
        }
        for (name, row) in data["tunnels"].as_object().unwrap() {
            check(
                name_ok(name)
                    && row.get("owner").and_then(Value::as_str).is_some_and(|o| self.devices().contains_key(o))
                    && row.get("unit").and_then(Value::as_str).is_some_and(|u| name_ok(u) && u.ends_with(".service"))
                    && row.get("nodes").and_then(Value::as_array).is_some_and(|n| {
                        !n.is_empty() && n.iter().all(|x| x.as_str().is_some_and(|x| self.devices().contains_key(x)))
                    }),
                "反向隧道登记无效",
            )?;
        }
        Ok(())
    }

    pub fn granting_role(&self, source: &str, target: &str) -> Option<String> {
        let (src, dst) = (&self.devices()[source], &self.devices()[target]);
        let dst_roles: Vec<&str> = dst["roles"].as_array().unwrap().iter().filter_map(s).collect();
        for role in src["roles"].as_array().unwrap().iter().filter_map(s) {
            for spec in self.data["grants"].get(role).and_then(Value::as_array).into_iter().flatten().filter_map(s) {
                if spec == ALL || dst_roles.contains(&spec) || (spec == WORKSPACE_SOURCE && workspace_targets(src).iter().any(|w| w == target)) {
                    return Some(role.to_string());
                }
            }
        }
        None
    }

    /// 一台新登记的外部发起端用这些角色能登录的机器。
    pub fn role_targets(&self, roles: &[String]) -> Vec<String> {
        let specs: Vec<&str> = roles.iter().filter_map(|r| self.data["grants"].get(r)?.as_array()).flatten().filter_map(s).collect();
        let reachable = |row: &Value| {
            !is_external(Some(row)) && (specs.contains(&ALL) || row["roles"].as_array().into_iter().flatten().filter_map(s).any(|r| specs.contains(&r)))
        };
        self.devices().iter().filter(|(name, row)| self.level(name) == 0 && reachable(row)).map(|(name, _)| name.clone()).collect()
    }

    pub fn decide(&self, source: &str, target: &str) -> Decision {
        let no = |r: &str| Decision { allowed: false, reason: r.to_string() };
        if source == target {
            return no("本机");
        }
        if self.level(source) != 0 || self.level(target) != 0 {
            return no("机器隔离");
        }
        let (Some(src), Some(dst)) = (self.device(source), self.device(target)) else { return no("未纳管") };
        if is_external(Some(dst)) {
            return no(EXTERNAL_DENY);
        }
        let Some(role) = self.granting_role(source, target) else { return no("默认拒绝") };
        if src["keys"].as_array().is_none_or(Vec::is_empty) {
            return no("缺少发起方公钥");
        }
        Decision { allowed: true, reason: format!("{role} 角色") }
    }

    pub fn permits_forward(&self, jump: &str, target: &str, host: &str, port: i64) -> bool {
        self.data["forwarding"]
            .get(jump)
            .and_then(|t| t.get(target))
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|e| e[0].as_str() == Some(host) && e[1].as_i64() == Some(port)))
    }

    pub fn may_forward(&self, source: &str, jump: &str, target: &str, host: &str, port: i64) -> bool {
        self.decide(source, jump).allowed || (self.decide(source, target).allowed && self.permits_forward(jump, target, host, port))
    }
}

pub fn authority_path() -> PathBuf {
    paths::config_dir().join("ssh-authority.json")
}

pub fn accepted_path() -> PathBuf {
    paths::state_dir().join(POLICY_FILE)
}

fn read(path: &std::path::Path) -> Result<Option<Map<String, Value>>, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(crate::util::os_error(&e, Some(path))),
        Ok(bytes) => match String::from_utf8(bytes).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            Some(Value::Object(m)) => Ok(Some(m)),
            _ => Err(format!("{name} 内容无效")),
        },
    }
}

fn verify_signature(key: &str, payload: &str, signature: &str) -> bool {
    let Ok(dir) = tempdir() else { return false };
    let allowed = dir.join("allowed");
    let sig = dir.join("policy.sig");
    let ok = std::fs::write(&allowed, format!("hf-ops {key}\n")).is_ok() && std::fs::write(&sig, signature).is_ok();
    let result = ok
        && crate::hc::run(
            &[
                "ssh-keygen".into(), "-Y".into(), "verify".into(), "-f".into(), allowed.to_string_lossy().into_owned(), "-I".into(),
                "hf-ops".into(), "-n".into(), NAMESPACE.into(), "-s".into(), sig.to_string_lossy().into_owned(),
            ],
            std::time::Duration::from_secs(5),
            Some(payload),
        )
        .is_some_and(|o| o.status.success());
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// 用给定公钥核对签名（运维端解出托管私钥后核对仓库策略）。
pub fn verify_with(key: &str, payload: &str, signature: &str) -> bool {
    verify_signature(key, payload, signature)
}

/// 只核对签名，返回策略原文（旧格式升级时用）。
pub fn verified_policy_data(document: &Map<String, Value>) -> Result<Value, String> {
    let anchor = read(&authority_path())?.ok_or("请先核对并固定本机 SSH 运维签名公钥")?;
    verified_data(document, &anchor)
}

fn tempdir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for i in 0..100 {
        let dir = base.join(format!("hf-ssh-signature-{}-{i}", std::process::id()));
        if std::fs::create_dir(&dir).is_ok() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            return Ok(dir);
        }
    }
    Err(std::io::Error::other("无法创建临时目录"))
}

/// `ssh receive` 读到的 NaN/Infinity 的占位（JSON 字符串内容）：策略里出现即报“内容无效”。
pub const NONFINITE: &str = "hf-nonfinite-7f3a";

fn verified_data(document: &Map<String, Value>, anchor: &Map<String, Value>) -> Result<Value, String> {
    if document.len() != 2 || !document.contains_key("policy") || !document.contains_key("signature") {
        return Err("SSH 策略签名文件格式无效".into());
    }
    let key = crate::latency_auth::public_key(anchor.get("key").and_then(Value::as_str).unwrap_or(""), true)?;
    let payload = to_json(&document["policy"]);
    if payload.contains(NONFINITE) {
        return Err("SSH 策略内容无效".into());
    }
    let signature = document["signature"].as_str().filter(|s| s.len() <= 8192);
    match signature {
        Some(sig) if verify_signature(&key, &payload, sig) => Ok(document["policy"].clone()),
        _ => Err("SSH 策略签名无效".into()),
    }
}

/// 本机已接受的有效策略（runtime）：没有或未启用时返回 None；旧格式且启用时报错。
pub fn runtime() -> Result<Option<Policy>, String> {
    let Some(document) = read(&accepted_path())? else { return Ok(None) };
    let anchor = read(&authority_path())?.ok_or("请先核对并固定本机 SSH 运维签名公钥")?;
    if document.len() != 2 || !document.contains_key("policy") || !document.contains_key("signature") {
        return Err("SSH 策略签名文件格式无效".into());
    }
    let data = verified_data(&document, &anchor)?;
    if data.get("schema").and_then(Value::as_i64) == Some(1) {
        // 旧格式：只用于版本比对；启用时拒绝连接。
        if data.get("active") == Some(&Value::Bool(true)) {
            return Err("SSH 策略是旧格式，请在运维端运行 hb ssh sync 预览，再加 --apply 升级".into());
        }
        return Ok(None);
    }
    let policy = Policy::new(data).map_err(|e| if e.starts_with("SSH 策略") { e } else { "SSH 策略字段无效".into() })?;
    let minimum = anchor.get("minimum").and_then(Value::as_i64).unwrap_or(1);
    if policy.revision() < minimum {
        return Err(format!("SSH 策略低于本机登记版本 {minimum}"));
    }
    Ok(policy.active().then_some(policy))
}

pub fn identity_path(ident: &str) -> Result<PathBuf, String> {
    if !token_ok(ident) {
        return Err("SSH 公钥指纹无效".into());
    }
    let name = ident.trim_start_matches("SHA256:").replace('/', "_").replace('+', "-");
    Ok(paths::home().join(".ssh").join("hf-keys").join(name))
}

/// 根据已签名的公钥挑选本机私钥，轮换时优先使用新密钥。
pub fn identity(policy: &Policy, node: &str, ident: &str) -> Result<PathBuf, String> {
    let keys = policy.device(node).and_then(|d| d["keys"].as_array().cloned()).unwrap_or_default();
    for key in keys.iter().rev() {
        let actual = fingerprint(key.as_str().unwrap_or(""));
        if !ident.is_empty() && ident != actual {
            continue;
        }
        let path = identity_path(&actual)?;
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(format!("{node} 缺少已登记的 SSH 专用私钥"))
}

pub fn resolve(fleet: &Fleet, name: &str) -> Result<String, String> {
    fleet.host_by_name(name).map(|n| n.name.clone()).ok_or_else(|| format!("舰队中没有机器 {name}"))
}

pub fn jump_node<'a>(fleet: &'a Fleet, jump: &str) -> Option<&'a crate::config::Node> {
    let host = jump.rsplit('@').next().unwrap_or(jump);
    let host = if let Some(rest) = host.strip_prefix('[') { rest.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    fleet
        .host_by_name(host.strip_suffix(".hf").unwrap_or(host))
        .or_else(|| fleet.hosts().find(|n| !n.host.is_empty() && n.host == host))
}

/// 校验真实登录方向及途经节点，返回能用于断开会话的节点集合（check_connection）。
pub fn check_connection(
    fleet: &Fleet,
    target: &str,
    route: Option<&crate::routes::Route>,
    policy: Option<&Policy>,
    forward: Option<(&str, &str, i64)>,
) -> Result<BTreeSet<String>, String> {
    check_connection_forward(fleet, target, route, policy, forward, false)
}

/// forward_account：跳板的受限转发账号也视为受管账户。
pub fn check_connection_forward(
    fleet: &Fleet,
    target: &str,
    route: Option<&crate::routes::Route>,
    policy: Option<&Policy>,
    forward: Option<(&str, &str, i64)>,
    forward_account: bool,
) -> Result<BTreeSet<String>, String> {
    check_connection_full(fleet, target, route, policy, forward, forward_account, None)
}

/// 路由是否经过跳板、中转或命令（route_uses_jump）。
pub fn route_uses_jump(route: Option<&crate::routes::Route>) -> bool {
    route.is_some_and(|r| !r.jump.is_empty() || !r.transit.is_empty() || !r.proxy_argv.is_empty() || matches!(r.kind.as_str(), "hop" | "parent" | "command"))
}

/// service_port 表示只把目标回环上的该端口转发到本机：发起方是桌面使用方且目标上的这个端口
/// 已授权给它时，直连线路不要求登录权限（check_connection 的 service_port）。
pub fn check_connection_full(
    fleet: &Fleet,
    target: &str,
    route: Option<&crate::routes::Route>,
    policy: Option<&Policy>,
    forward: Option<(&str, &str, i64)>,
    forward_account: bool,
    service_port: Option<i64>,
) -> Result<BTreeSet<String>, String> {
    let Some(policy) = policy else { return Ok([target.to_string()].into()) };
    let source = crate::config::load_node().name;
    let mut nodes: BTreeSet<String> = [source.clone(), target.to_string()].into();
    if let Some(blocked) = nodes.iter().find(|n| policy.level(n) != 0) {
        return Err(format!("{blocked} 已隔离"));
    }
    let require = |src: &str, dst: &str| -> Result<(), String> {
        let d = policy.decide(src, dst);
        if src != dst && !d.allowed { Err(format!("SSH {src} → {dst}：{}", d.reason)) } else { Ok(()) }
    };
    let enrolled = policy.device(target).is_some();
    if !enrolled && fleet.node(target).is_some() {
        return Err(format!("{target} 尚未登记 SSH 授权"));
    }
    if enrolled {
        match forward {
            Some((via, host, port)) if policy.may_forward(&source, target, via, host, port) => {
                nodes.insert(via.to_string());
            }
            _ => {
                let desktop = service_port.is_some_and(|port| crate::desktop_access::permits(fleet, &source, target, port));
                if !desktop || route_uses_jump(route) {
                    require(&source, target)?;
                }
            }
        }
        if let Some(route) = route.filter(|r| !matches!(r.kind.as_str(), "parent" | "hop" | "command")) {
            let managed = policy.device(target).unwrap()["account"].as_str().unwrap_or("").to_string();
            let account = if route.user.is_empty() { managed.clone() } else { route.user.clone() };
            let relay_user = if forward_account {
                fleet.host(target).and_then(|h| h.jump.as_ref()).map(|j| j.relay_user.clone()).unwrap_or_default()
            } else {
                String::new()
            };
            if account != managed && !(!relay_user.is_empty() && relay_user == account) {
                return Err(format!("{target} 的 SSH 线路账户与受管账户不符"));
            }
        }
    }
    let Some(route) = route else { return Ok(nodes) };
    if route.kind == "hop" || route.kind == "parent" {
        let via = resolve(fleet, &route.host)?;
        nodes.insert(via.clone());
        if policy.level(&via) != 0 {
            return Err(format!("途经节点 {via} 已隔离"));
        }
        if enrolled || policy.device(&via).is_some() {
            require(&source, &via)?;
        }
        if enrolled && route.kind == "hop" {
            require(&via, target)?;
        }
    }
    let hops: Vec<String> = if !route.jump.is_empty() {
        route.jump.split(',').map(str::to_string).collect()
    } else if !route.transit.is_empty() {
        vec![route.transit.clone()]
    } else {
        vec![]
    };
    for hop in hops {
        let Some(jump) = jump_node(fleet, &hop) else {
            if enrolled {
                return Err(format!("{target} 的跳板 {hop} 未登记"));
            }
            continue;
        };
        nodes.insert(jump.name.clone());
        if policy.level(&jump.name) != 0 {
            return Err(format!("跳板 {} 已隔离", jump.display_name()));
        }
        if enrolled || policy.device(&jump.name).is_some() {
            if !policy.permits_forward(&jump.name, target, &route.host, route.port) {
                return Err(format!("跳板 {} 尚未获准转发到 {}:{}", jump.display_name(), route.host, route.port));
            }
            if !policy.may_forward(&source, &jump.name, target, &route.host, route.port) {
                require(&source, &jump.name)?;
            }
        }
    }
    if enrolled && route.jump.contains(',') {
        return Err("受管 SSH 线路请按目标登记单个 TCP 跳板".into());
    }
    Ok(nodes)
}

// ---- 接收端：授权条目、版本比对与仓库中的策略 ----

impl Policy {
    /// 能登录 target 的发起方公钥：[(名称, 公钥)]，按名称排序。
    pub fn incoming(&self, target: &str) -> Vec<(String, String)> {
        let mut names: Vec<&String> = self.devices().keys().collect();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            if self.decide(name, target).allowed {
                let row = &self.devices()[name];
                for key in row["keys"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    out.push((name.clone(), key.to_string()));
                }
                if whip_identity_current(row) {
                    out.extend(whip_keys(row).filter(|(host, _)| *host == target).map(|(_, key)| (name.clone(), key.to_string())));
                }
            }
        }
        out
    }

    /// 只经此跳板转发、不能登录它的发起方：(名称, 公钥, [(地址, 端口)])。
    pub fn forwards(&self, jump: &str) -> Vec<(String, String, Vec<(String, i64)>)> {
        let mut names: Vec<&String> = self.devices().keys().collect();
        names.sort();
        let mut result = Vec::new();
        for name in names {
            let row = &self.devices()[name];
            let keys: Vec<&str> = row["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if name == jump || keys.is_empty() || self.decide(name, jump).allowed || self.level(name) != 0 || self.level(jump) != 0 {
                continue;
            }
            let mut endpoints = Vec::new();
            if let Some(targets) = self.data["forwarding"].get(jump).and_then(Value::as_object) {
                let mut target_names: Vec<&String> = targets.keys().collect();
                target_names.sort();
                for target in target_names {
                    if target == name || !self.decide(name, target).allowed {
                        continue;
                    }
                    for e in targets[target].as_array().into_iter().flatten() {
                        endpoints.push((e[0].as_str().unwrap_or("").to_string(), e[1].as_i64().unwrap_or(0)));
                    }
                }
            }
            if !endpoints.is_empty() {
                for key in keys {
                    result.push((name.clone(), key.to_string(), endpoints.clone()));
                }
            }
        }
        result
    }

    pub fn fingerprints(&self) -> std::collections::BTreeSet<String> {
        let mut out: std::collections::BTreeSet<String> = ["retired", "legacy"]
            .iter()
            .flat_map(|f| self.data[*f].as_array().cloned().unwrap_or_default())
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        for row in self.devices().values() {
            for key in login_keys(row) {
                out.insert(fingerprint(key));
            }
        }
        out
    }
}

/// 已验签的策略：新格式（Policy）或旧格式（只用于版本比对）。
pub enum Verified {
    Current(Policy),
    Legacy(Value),
}

impl Verified {
    pub fn revision(&self) -> i64 {
        match self {
            Verified::Current(p) => p.revision(),
            Verified::Legacy(d) => d["revision"].as_i64().unwrap_or(0),
        }
    }
    pub fn active(&self) -> bool {
        match self {
            Verified::Current(p) => p.active(),
            Verified::Legacy(d) => d["active"] == Value::Bool(true),
        }
    }
    pub fn data(&self) -> &Value {
        match self {
            Verified::Current(p) => &p.data,
            Verified::Legacy(d) => d,
        }
    }
}

pub fn policy_path() -> PathBuf {
    paths::config_dir().join("fleet").join(POLICY_FILE)
}

pub fn read_document(path: &std::path::Path) -> Result<Option<Map<String, Value>>, String> {
    read(path)
}

/// 验签并解析（verify）；enforce_floor 时拒绝低于本机登记最低版本的策略。legacy 时旧格式也返回。
pub fn verify_document(document: &Map<String, Value>, enforce_floor: bool, legacy: bool) -> Result<Verified, String> {
    let anchor = read(&authority_path())?.ok_or("请先核对并固定本机 SSH 运维签名公钥")?;
    let data = verified_data(document, &anchor)?;
    if data.get("schema").and_then(Value::as_i64) == Some(1) {
        if legacy {
            return Ok(Verified::Legacy(data));
        }
        return Err("SSH 策略是旧格式，请在运维端运行 hb ssh sync 预览，再加 --apply 升级".into());
    }
    let policy = Policy::new(data).map_err(|e| if e.starts_with("SSH 策略") { e } else { "SSH 策略字段无效".into() })?;
    let minimum = anchor.get("minimum").and_then(Value::as_i64).unwrap_or(1);
    if enforce_floor && policy.revision() < minimum {
        return Err(format!("SSH 策略低于本机登记版本 {minimum}"));
    }
    Ok(Verified::Current(policy))
}

/// 本机已接受的策略（accepted）。
pub fn accepted(enforce_floor: bool, legacy: bool) -> Result<Option<Verified>, String> {
    match read(&accepted_path())? {
        None => Ok(None),
        Some(document) => verify_document(&document, enforce_floor, legacy).map(Some),
    }
}

/// 不允许回退：版本更低、同版本内容不同、或从启用变为停用。
pub fn check_revision(policy: &Verified, prior: Option<&Verified>) -> Result<(), String> {
    if let Some(prior) = prior {
        if policy.revision() < prior.revision()
            || (policy.revision() == prior.revision() && policy.data() != prior.data())
            || (prior.active() && !policy.active())
        {
            return Err(format!("SSH 策略回退或版本冲突，本机版本为 {}", prior.revision()));
        }
    }
    Ok(())
}

/// 共享仓库中的签名策略（desired）。
pub fn desired() -> Result<Option<(Policy, Map<String, Value>)>, String> {
    let Some(document) = read(&policy_path())? else {
        if accepted(true, true)?.is_some() {
            return Err("共享仓库缺少已登记的 SSH 策略，请恢复最新签名版本".into());
        }
        return Ok(None);
    };
    let verified = verify_document(&document, true, false)?;
    let prior = accepted(false, true)?;
    check_revision(&verified, prior.as_ref())?;
    match verified {
        Verified::Current(policy) => Ok(Some((policy, document))),
        Verified::Legacy(_) => unreachable!(),
    }
}

// ---- 运维端与本机密钥（hb ssh pin/key/status 等）----

pub const LEVELS: [(&str, i64); 3] = [("keys", 1), ("sessions", 2), ("network", 3)];

/// LEVEL_LABELS
pub fn level_label(level: i64) -> &'static str {
    match level {
        1 => "撤销授权",
        2 => "切断管理连接",
        _ => "整机断网",
    }
}

pub fn level_of(name: &str) -> i64 {
    LEVELS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l).unwrap_or(1)
}

/// 目标的显示名；没有对应名称时原样返回。
pub fn target_label(target: &str) -> &str {
    match target {
        ALL => "全部受管机器",
        WORKSPACE_SOURCE => "自己的工作区来源",
        other => other,
    }
}

pub fn new_policy() -> Value {
    serde_json::json!({
        "schema": SCHEMA, "revision": 1, "active": false, "devices": {}, "grants": {},
        "forwarding": {}, "isolation": {}, "retired": [], "tunnels": {}, "legacy": [],
    })
}

/// 设备有任一可发起 SSH 的角色时，需要登记发起方公钥（needs_key）。
pub fn needs_key(data: &Value, row: &Value) -> bool {
    row["kind"] != "ssh"
        && row["roles"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|role| {
            data["grants"].get(role).is_some_and(crate::config::truthy)
        })
}

pub fn signing_key() -> PathBuf {
    paths::config_dir().join("ssh-signing")
}

pub fn management_key() -> PathBuf {
    paths::config_dir().join("ssh-management")
}

impl Policy {
    pub fn externals(&self) -> Vec<(String, Value)> {
        self.devices().iter().filter(|(_, row)| is_external(Some(row))).map(|(n, r)| (n.clone(), r.clone())).collect()
    }

    /// 需要投递授权区块的设备：外部发起端没有接收端（按名称排序）。
    pub fn receivers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.devices().iter().filter(|(_, row)| !is_external(Some(row))).map(|(n, _)| n.clone()).collect();
        names.sort();
        names
    }
}

fn lock(path: &std::path::Path) -> Result<crate::util::Lock, String> {
    crate::util::lock_exclusive(path, false).map_err(|e| crate::util::os_error(&e, Some(path)))
}

fn io(e: std::io::Error, path: &std::path::Path) -> String {
    crate::util::os_error(&e, Some(path))
}

/// 在节点本地固定运维签名公钥，并记录这次登记的最低策略版本（pin）。
pub fn pin(key: &str, minimum: i64) -> Result<String, String> {
    let key = crate::latency_auth::public_key(key, true)?;
    if minimum < 1 {
        return Err("最低策略版本必须大于零".into());
    }
    let _lock = lock(&paths::state_dir().join("ssh-receive.lock"))?;
    let path = authority_path();
    let prior = read(&path)?;
    let mut floor = serde_json::json!(minimum);
    if let Some(prior) = &prior {
        if prior.get("key").and_then(Value::as_str) != Some(key.as_str()) {
            return Err("本机已固定另一把运维签名公钥".into());
        }
        // max(minimum, prior.get('minimum', 1))：已固定的值是浮点或布尔时按数值比较，取较大的那个原值。
        let old = prior.get("minimum").cloned().unwrap_or(serde_json::json!(1));
        let number = match &old {
            Value::Number(n) => n.as_f64(),
            Value::Bool(b) => Some(*b as i64 as f64),
            _ => None,
        };
        match number {
            Some(n) if n > minimum as f64 => floor = old,
            Some(_) => {}
            None => {
                let kind = match &old {
                    Value::Null => "NoneType",
                    Value::String(_) => "str",
                    Value::Array(_) => "list",
                    _ => "dict",
                };
                // 已登记的最低版本不是数字：报错，不改动文件。
                return Err(format!("{}'>' not supported between instances of '{kind}' and 'int'", crate::ssh_ops::TRACEBACK));
            }
        }
    }
    let text = to_json(&serde_json::json!({"key": key, "minimum": floor}));
    crate::util::atomic_write(&path, text.as_bytes(), 0o600).map_err(|e| io(e, &path))?;
    Ok(fingerprint(&key))
}

fn keygen(args: &[&str], timeout: u64) -> Option<std::process::Output> {
    let argv: Vec<String> = std::iter::once("ssh-keygen").chain(args.iter().copied()).map(str::to_string).collect();
    crate::hc::run(&argv, std::time::Duration::from_secs(timeout), None)
}

fn mkdir_private(dir: &std::path::Path) -> Result<(), String> {
    // 逐级创建目录：只有新建的末级目录用 0700。
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io(e, parent))?;
    }
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(_) if dir.is_dir() => Ok(()),
        Err(e) => Err(io(e, dir)),
    }
}

/// 初始化专用 SSH 密钥，已有私钥时从它恢复公钥（ensure_pair）。
pub fn ensure_pair(path: &std::path::Path, label: &str) -> Result<String, String> {
    let dir = path.parent().unwrap();
    mkdir_private(dir)?;
    let mut pub_path = path.to_path_buf();
    pub_path.set_extension("pub");
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let _lock = lock(&dir.join(format!(".{name}.lock")))?;
    let text = path.to_string_lossy().into_owned();
    if !path.exists() {
        if pub_path.exists() {
            return Err(format!("{label} 的私钥缺失，请从可信备份恢复"));
        }
        let made = keygen(&["-q", "-t", "ed25519", "-N", "", "-C", label, "-f", &text], 30);
        if made.is_none_or(|o| !o.status.success()) {
            return Err(format!("生成 {label} 密钥失败"));
        }
    }
    let output = keygen(&["-y", "-f", &text], 5).filter(|o| o.status.success()).ok_or_else(|| format!("读取 {label} 公钥失败"))?;
    let key = public_key_text(&String::from_utf8_lossy(&output.stdout))?;
    crate::util::atomic_write(&pub_path, format!("{key}\n").as_bytes(), 0o644).map_err(|e| io(e, &pub_path))?;
    Ok(key)
}

fn public_key_text(text: &str) -> Result<String, String> {
    crate::latency_auth::public_key(text, true)
}

pub fn key_folder() -> PathBuf {
    paths::home().join(".ssh").join("hf-keys")
}

/// 每一代登录私钥保留在发起设备本地，登记时仅输出公钥（device_key）。
pub fn device_key(fresh: bool) -> Result<String, String> {
    let folder = key_folder();
    mkdir_private(&folder)?;
    let latest = folder.join("latest.pub");
    let _lock = lock(&folder.join(".key.lock"))?;
    if latest.exists() && !fresh {
        let text = std::fs::read(&latest).map_err(|e| io(e, &latest))?;
        let prior = public_key_text(&String::from_utf8_lossy(&text))?;
        if identity_path(&fingerprint(&prior))?.is_file() {
            return Ok(prior);
        }
        return Err("本机专用登录私钥缺失，请用 --new 生成新密钥并重新登记".into());
    }
    let tmp = (0..100)
        .map(|i| folder.join(format!("tmp{}{}", std::process::id(), i)))
        .find(|p| {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(p).is_ok()
        })
        .ok_or("无法创建临时目录")?;
    let result = (|| {
        let path = tmp.join("key");
        let key = ensure_pair(&path, "herdr-bevy 登录")?;
        let target = identity_path(&fingerprint(&key))?;
        std::fs::rename(&path, &target).map_err(|e| io(e, &path))?;
        Ok::<String, String>(key)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    let key = result?;
    crate::util::atomic_write(&latest, format!("{key}\n").as_bytes(), 0o644).map_err(|e| io(e, &latest))?;
    Ok(key)
}

#[cfg(test)]
mod role_target_tests {
    use super::*;

    /// 批准提示列出的机器要与登记之后 decide 的结果一致。
    #[test]
    fn role_targets_match_decide() {
        let row = |roles: &[&str]| serde_json::json!({"kind": "hf", "roles": roles, "keys": ["k"]});
        let mut data = serde_json::json!({
            "devices": {"a": row(&["workstation"]), "b": row(&["transit"]), "c": row(&["workstation"]), "d": row(&["docker-host"])},
            "grants": {"mobile": ["workstation"], "ops": [ALL]},
            "isolation": {"c": {"level": 1}},
        });
        data["devices"]["pad"] = serde_json::json!({"kind": "hf", "external": true, "roles": ["workstation"], "keys": ["k"]});
        for (role, want) in [("mobile", vec!["a"]), ("ops", vec!["a", "b", "d"]), ("none", vec![])] {
            let roles = [role.to_string()];
            assert_eq!(Policy { data: data.clone() }.role_targets(&roles), want, "{role}");
            let mut after = data.clone();
            after["devices"]["phone"] = serde_json::json!({"kind": "hf", "external": true, "roles": [role], "keys": ["k"]});
            let after = Policy { data: after };
            let allowed: Vec<&String> = after.devices().keys().filter(|name| after.decide("phone", name).allowed).collect();
            assert_eq!(allowed, want, "{role}");
        }
    }
}
