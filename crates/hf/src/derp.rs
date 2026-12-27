//! `hb derp status|snippet|sync`：自建 Tailscale DERP 的状态、derpMap 片段与准入白名单同步。
//! 守护进程的定时同步见 daemon_ticks::derp_tick，与这里写同一个 derp-allow.json。

use std::ffi::OsString;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::args::{Arg, Exit, Parser};
use crate::config::{self, Fleet, Node};
use crate::devcall::{self, Fail, py_int};
use crate::pyos::py_str;
use crate::{paths, pyjson, util};

pub const ROLE: &str = "tailnet-derp";
const DERPER_VERSION: &str = "1.104.6";
const REGION_BASE: i64 = 900;
const ALLOW_PATH: &str = "/etc/hf-derp/allow.json";
const CERTNAME_PATH: &str = "/etc/hf-derp/certname";

/// [role_params.<设备>.tailnet-derp]
pub struct Params {
    pub bind_ip: String,
    pub public_ip: String,
    pub derp_port: i64,
    pub stun_port: i64,
    pub admit_port: i64,
    pub region_id: i64,
    pub version: String,
}

fn parse_params(raw: Option<&Value>, name: &str) -> Result<Params, Fail> {
    let table = raw.and_then(Value::as_object);
    let field = |key: &str| table.and_then(|t| t.get(key)).filter(|v| config::truthy(v));
    let Some(table) = table.filter(|_| field("public_ip").is_some() || field("bind_ip").is_some()) else {
        return Err(Fail::Rt(format!("缺少 [role_params.{name}.{ROLE}] 的 public_ip")));
    };
    let public = py_str(field("public_ip").or(field("bind_ip")).unwrap());
    let bind = field("bind_ip").map(py_str).unwrap_or_else(|| public.clone());
    devcall::ipv4(&public).and_then(|_| devcall::ipv4(&bind)).map_err(|e| Fail::Rt(format!("{name} 的 DERP 地址无效：{e}")))?;
    let int = |key: &str, default: i64| table.get(key).map(py_int).unwrap_or(Ok(default));
    let derp_port = int("derp_port", 24380)?;
    let stun_port = int("stun_port", 3478)?;
    let admit_port = int("admit_port", 24381)?;
    let region_id = int("region_id", REGION_BASE)?;
    let version = table.get("version").map(py_str).unwrap_or_else(|| DERPER_VERSION.into());
    if !(REGION_BASE..=999).contains(&region_id) {
        return Err(Fail::Rt(format!("{name} 的 region_id 须在 900–999")));
    }
    if derp_port == stun_port || derp_port == admit_port || stun_port == admit_port {
        return Err(Fail::Rt(format!("{name} 的 DERP、STUN 与准入端口不能相同")));
    }
    Ok(Params { bind_ip: bind, public_ip: public, derp_port, stun_port, admit_port, region_id, version })
}

/// 声明了 tailnet-derp，或已登记参数、正在部署的设备（按登记名排序）。
pub fn holders(fleet: &Fleet) -> Vec<&Node> {
    let params = devcall::role_params(fleet);
    let mut out: Vec<&Node> = fleet
        .hosts()
        .filter(|node| {
            devcall::contains(node.raw.get("roles"), ROLE)
                || params.get(&node.name).and_then(Value::as_object).is_some_and(|t| t.contains_key(ROLE))
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

pub fn params_for(fleet: &Fleet, name: &str) -> Result<Params, Fail> {
    let params = devcall::role_params(fleet);
    let raw = params.get(name).and_then(Value::as_object).and_then(|t| t.get(ROLE));
    parse_params(raw, name)
}

fn tailnet_keys(status: &Value) -> Result<Vec<String>, Fail> {
    // 取 Self.PublicKey；没有 Self 时按空值处理。
    let mut keys = vec![match devcall::get(status, "Self")? {
        Value::Null if status.get("Self").is_none() => Value::Null,
        me => devcall::get(me, "PublicKey")?.clone(),
    }];
    match devcall::get(status, "Peer")? {
        Value::Object(peers) => {
            for peer in peers.values() {
                keys.push(devcall::get(peer, "PublicKey")?.clone());
            }
        }
        v if !config::truthy(v) => {}
        other => return Err(no_attr(other, "values")),
    }
    let mut out: Vec<String> = keys.iter().filter_map(Value::as_str).filter(|k| k.starts_with("nodekey:")).map(str::to_string).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

fn local_json(argv: &[&str], fail: &str) -> Result<Value, Fail> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    match devcall::run(&argv, 15, None) {
        Some(done) if done.code == 0 => {
            serde_json::from_str(&done.stdout).map_err(|e| Fail::Crash(pyjson::loads_error(&done.stdout, &e)))
        }
        _ => Err(Fail::Rt(fail.into())),
    }
}

fn allow_json(keys: &[String]) -> String {
    pyjson::dumps_indent(&json!(keys), 0) + "\n"
}

fn region(params: &Params, name: &str, certname: &str) -> Value {
    let code: String = format!("hf-{name}").chars().take(32).collect();
    json!({
        "RegionID": params.region_id,
        "RegionCode": code,
        "RegionName": format!("hb 自建 {name}"),
        "Nodes": [{
            "Name": format!("{}a", params.region_id), "RegionID": params.region_id, "HostName": params.public_ip,
            "IPv4": params.public_ip, "DERPPort": params.derp_port, "STUNPort": params.stun_port,
            "CertName": certname,
        }],
    })
}

/// 要并入 ACL 的 derpMap 段：以制表符缩进的 JSON 中，从 "derpMap" 到最后一个右括号之前，再加逗号。
fn snippet(regions: &[Value]) -> String {
    let mut table = Map::new();
    for item in regions {
        table.insert(item["RegionID"].to_string(), item.clone());
    }
    let body = json!({"derpMap": {"OmitDefaultRegions": false, "Regions": Value::Object(table)}});
    // indent=1 的每层一个空格换成制表符；JSON 字符串里没有换行，行首空白只来自缩进。
    let text: String = pyjson::dumps_indent(&body, 1)
        .lines()
        .map(|line| {
            let depth = line.len() - line.trim_start_matches(' ').len();
            format!("{}{}", "\t".repeat(depth), &line[depth..])
        })
        .collect::<Vec<_>>()
        .join("\n");
    let start = text.find("\"derpMap\"").unwrap_or(0);
    let end = text.rfind('}').unwrap_or(text.len());
    format!("{},", text[start..end].trim_end())
}

fn same(value: Option<&Value>, want: &Value) -> bool {
    match (value, want) {
        (Some(Value::Number(a)), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Some(Value::Bool(a)), Value::Number(b)) => Some(*a as i64 as f64) == b.as_f64(),
        (Some(a), b) => a == b,
        (None, _) => false,
    }
}

/// 对照本机收到的 derpMap，返回（状态，说明）。
fn registered(derp_map: &Value, params: &Params, certname: &str) -> Result<(String, String), Fail> {
    let regions = devcall::get(derp_map, "Regions")?;
    let items: Vec<(String, &Value)> = match regions {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
        v if !config::truthy(v) => vec![],
        other => return Err(Fail::Crash(format!("'{}' object has no attribute 'items'", devcall::py_type(other)))),
    };
    for (key, item) in items {
        let nodes = devcall::get(item, "Nodes")?;
        let list: Vec<&Value> = match nodes {
            Value::Array(a) => a.iter().collect(),
            v if !config::truthy(v) => vec![],
            _ => return Err(Fail::Crash("Nodes 不是列表".into())),
        };
        for node in list {
            if devcall::get(node, "HostName")?.as_str() != Some(params.public_ip.as_str()) {
                continue;
            }
            let checks = [("DERPPort", json!(params.derp_port)), ("STUNPort", json!(params.stun_port)), ("CertName", json!(certname))];
            let wrong: Vec<&str> = checks
                .iter()
                .filter(|(field, want)| config::truthy(want) && !same(node.get(*field), want))
                .map(|(field, _)| *field)
                .collect();
            if !wrong.is_empty() {
                return Ok(("drift".into(), format!("区域 {key} 的 {} 与部署不符", wrong.join("、"))));
            }
            let code = item.get("RegionCode").map(py_str).unwrap_or_default();
            return Ok(("ok".into(), format!("区域 {key}（{code}）")));
        }
    }
    Ok(("missing".into(), "ACL 的 derpMap 还没有登记这台 DERP".into()))
}

fn remote_certname(fleet: &Fleet, name: &str) -> Result<String, Fail> {
    let done = devcall::remote_sh(fleet, name, &format!("cat {CERTNAME_PATH} 2>/dev/null"), None, 30)?;
    Ok(if done.code == 0 { devcall::strip(&done.stdout).to_string() } else { String::new() })
}

fn push_allow(fleet: &Fleet, name: &str, keys: &[String]) -> Result<(), Fail> {
    let script = format!(
        "[ -d /etc/hf-derp ] || exit 3; t=$(mktemp {ALLOW_PATH}.XXXXXX) && cat > \"$t\" && chmod 0644 \"$t\" && mv -f \"$t\" {ALLOW_PATH}"
    );
    let done = devcall::remote_sh(fleet, name, &script, Some(&allow_json(keys)), 60)?;
    if done.code == 3 {
        return Err(Fail::Rt(format!("{name} 还没有部署 DERP")));
    }
    if done.code != 0 {
        return Err(Fail::Rt(format!("同步 {name} 的 DERP 白名单失败：{}", devcall::tail(devcall::strip(&done.stderr), 200))));
    }
    Ok(())
}

/// 把 tailnet 节点公钥同步到每台 DERP；内容未变时跳过。
pub(crate) fn sync(fleet: &Fleet, force: bool) -> Result<Vec<String>, Fail> {
    let nodes = holders(fleet);
    if nodes.is_empty() {
        return Ok(vec![]);
    }
    let status = local_json(&["tailscale", "status", "--json"], "读取本机 tailscale status 失败，控制端需要在 tailnet 中")?;
    let keys = tailnet_keys(&status)?;
    let digest: String = Sha256::digest(allow_json(&keys).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let path = paths::state_dir().join("derp-allow.json");
    let mut done = match std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(Value::Object(map)) => map,
        Some(other) => return Err(no_attr(&other, "get")),
        None => Map::new(),
    };
    let mut notes = Vec::new();
    for node in nodes {
        if !force && done.get(&node.name).and_then(Value::as_str) == Some(digest.as_str()) {
            continue;
        }
        push_allow(fleet, &node.name, &keys)?;
        done.insert(node.name.clone(), json!(digest));
        notes.push(format!("{} 的 DERP 白名单已同步（{} 个节点）", node.name, keys.len()));
    }
    let text = pyjson::dumps_indent(&Value::Object(done), 2) + "\n";
    util::atomic_write(&path, text.as_bytes(), 0o600).map_err(|e| Fail::Crash(util::os_error(&e, Some(&path))))?;
    Ok(notes)
}

fn no_attr(value: &Value, attr: &str) -> Fail {
    Fail::Crash(format!("'{}' object has no attribute '{attr}'", devcall::py_type(value)))
}

/// （检查项，状态，说明）：服务、证书、derpMap 登记。
pub(crate) fn status(fleet: &Fleet, name: &str) -> Result<Vec<(String, String, String)>, Fail> {
    let params = params_for(fleet, name)?;
    let mut rows = Vec::new();
    let done = devcall::remote_sh(fleet, name, "systemctl is-active hf-derper.service hf-derp-admit.service", None, 30)?;
    let states = devcall::split_ws(&done.stdout);
    let ok = states == ["active", "active"];
    rows.push((
        "服务".into(),
        if ok { "ok" } else { "missing" }.into(),
        format!("derper {}，准入 {}", states.first().unwrap_or(&"未知"), states.get(1).unwrap_or(&"未知")),
    ));
    let certname = remote_certname(fleet, name)?;
    rows.push(("证书".into(), if certname.is_empty() { "missing" } else { "ok" }.into(), if certname.is_empty() { "未生成".into() } else { certname.clone() }));
    let (state, detail) = match local_json(&["tailscale", "debug", "derp-map"], "读取本机 derpMap 失败") {
        Ok(map) => registered(&map, &params, &certname)?,
        // 读取失败与 JSON 解析错误都记为未知。
        Err(e) => ("unknown".into(), e.text().to_string()),
    };
    rows.push(("derpMap".into(), state, detail));
    Ok(rows)
}

fn regions(fleet: &Fleet) -> Result<Vec<Value>, Fail> {
    let mut items = Vec::new();
    for node in holders(fleet) {
        let certname = remote_certname(fleet, &node.name)?;
        if certname.is_empty() {
            return Err(Fail::Rt(format!("{} 还没有部署 DERP，先执行 hb role change {} --add {ROLE}", node.name, node.name)));
        }
        items.push(region(&params_for(fleet, &node.name)?, &node.name, &certname));
    }
    Ok(items)
}

const ACTIONS: [&str; 3] = ["status", "snippet", "sync"];
const HELPS: [&str; 3] = ["核对 DERP 服务、证书和 derpMap 登记", "输出要并入 Tailscale ACL 的 derpMap 段", "把 tailnet 节点公钥同步到各台 DERP"];

fn run(action: &str, m: &crate::args::Matches) -> Result<i32, Fail> {
    let fleet = config::load_fleet()?;
    if action == "snippet" {
        println!("{}", snippet(&regions(&fleet)?));
        return Ok(0);
    }
    if action == "sync" {
        let notes = sync(&fleet, m.flag("force"))?;
        for line in if notes.is_empty() { vec!["白名单无变化".to_string()] } else { notes } {
            println!("{line}");
        }
        return Ok(0);
    }
    let names: Vec<String> = match m.value("node") {
        Some(n) => vec![n.to_string()],
        None => holders(&fleet).iter().map(|n| n.name.clone()).collect(),
    };
    if names.is_empty() {
        println!("没有设备声明 {ROLE} 角色");
        return Ok(0);
    }
    let mut worst = false;
    for name in names {
        println!("{name}");
        for (check, state, detail) in status(&fleet, &name)? {
            worst = worst || state != "ok";
            let label = match state.as_str() {
                "ok" => "正常",
                "missing" => "缺失",
                "drift" => "偏差",
                "unknown" => "未知",
                other => other,
            };
            println!("  {check}  {label}  {detail}");
        }
    }
    Ok(if worst { 1 } else { 0 })
}

pub fn main(args: &[OsString]) -> i32 {
    let action = args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    if !ACTIONS.contains(&action.as_str()) {
        let top = Parser { prog: "hb derp", description: "", args: vec![Arg::subcommand("action", &ACTIONS).metavar("<操作>").subhelp(&HELPS)] };
        return match top.parse(args) {
            Ok(_) => 2,
            Err(Exit::Code(code)) => code,
        };
    }
    let sub = match action.as_str() {
        "status" => Parser { prog: "hb derp status", description: "", args: vec![Arg::positional("node", "").metavar("设备").optional()] },
        "snippet" => Parser { prog: "hb derp snippet", description: "", args: vec![] },
        _ => Parser { prog: "hb derp sync", description: "", args: vec![Arg::flag(&["--force"], "force", "内容未变也重新推送")] },
    };
    let m = match sub.parse(&args[1..]) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    match run(&action, &m) {
        Ok(code) => code,
        Err(e) => devcall::report(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_matches_python() {
        let p = Params { bind_ip: "1.2.3.4".into(), public_ip: "1.2.3.4".into(), derp_port: 24380, stun_port: 3478, admit_port: 24381, region_id: 900, version: "1".into() };
        let text = snippet(&[region(&p, "vps", "c.example")]);
        assert!(text.starts_with("\"derpMap\": {\n\t\t\"OmitDefaultRegions\": false,\n\t\t\"Regions\": {\n\t\t\t\"900\": {"));
        assert!(text.ends_with("\t\t}\n\t},"));
        assert_eq!(snippet(&[]), "\"derpMap\": {\n\t\t\"OmitDefaultRegions\": false,\n\t\t\"Regions\": {}\n\t},");
    }
}

// ---- 部署 ----

/// 在控制端编译静态 derper，按版本和架构缓存；目标机不需要 Go。
/// go build 不接受 pkg@version，交叉编译时 go install 又不能指定输出位置，
/// 所以用一个只引用 derper 的临时模块固定版本，再编译到缓存目录。
fn binary(version: &str, arch: &str) -> Result<std::path::PathBuf, Fail> {
    let goarch = match arch {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        _ => return Err(Fail::Rt(format!("不支持的架构 {arch}"))),
    };
    let folder = paths::state_dir().join("derper").join(format!("{version}-linux-{goarch}"));
    let target = folder.join("derper");
    if target.is_file() {
        return Ok(target);
    }
    let os_err = |e: std::io::Error, p: &std::path::Path| Fail::Crash(util::os_error(&e, Some(p)));
    std::fs::create_dir_all(&folder).map_err(|e| os_err(e, &folder))?;
    let module = folder.join("go.mod");
    std::fs::write(&module, "module hfderper\n").map_err(|e| os_err(e, &module))?;
    let pending = folder.join("derper.new");
    let steps: [Vec<String>; 2] = [
        vec!["go".into(), "get".into(), format!("tailscale.com/cmd/derper@v{version}")],
        vec!["go".into(), "build".into(), "-ldflags=-s -w".into(), "-o".into(), pending.to_string_lossy().into_owned(), "tailscale.com/cmd/derper".into()],
    ];
    for argv in steps {
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(&folder);
        for (key, value) in [("CGO_ENABLED", "0"), ("GOOS", "linux"), ("GOARCH", goarch), ("GOFLAGS", "-trimpath")] {
            command.env(key, value);
        }
        let limit = std::time::Duration::from_secs(900);
        let start = std::time::Instant::now();
        let done = crate::hc::run_command(command, limit, None);
        if done.is_none() && start.elapsed() >= limit {
            util::log("WARNING", &format!("命令超时（900s）：{}", argv.join(" ")));
        }
        match done {
            Some(out) if out.status.success() => {}
            other => {
                let detail = match other {
                    Some(out) => {
                        let text = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n").replace('\r', "\n");
                        devcall::tail(devcall::strip(&text), 200)
                    }
                    None => "未找到 go 或编译超时".into(),
                };
                return Err(Fail::Rt(format!("编译 derper {version} 失败：{detail}")));
            }
        }
    }
    std::fs::rename(&pending, &target).map_err(|e| os_err(e, &pending))?;
    Ok(target)
}

fn tailnet_command(action: &str, device: &str, params: &Params) -> String {
    let args: Vec<String> = vec![
        action.into(),
        params.bind_ip.clone(),
        params.public_ip.clone(),
        params.derp_port.to_string(),
        params.stun_port.to_string(),
        params.admit_port.to_string(),
    ];
    let locate = crate::internal::locate(&["derp-admit", "derp-certname"]);
    let firewall = crate::ext::firewall_vars(device, "tailnet-derp");
    format!("{locate}{firewall}sh \"$d/tailnet-derp/install.sh\" {}", devcall::shlex_join(&args))
}

/// 控制端编译 derper、带上当前 tailnet 白名单一起推送，部署后输出 derpMap 片段。
pub(crate) fn install(fleet: &Fleet, name: &str, log: &dyn Fn(&str)) -> Result<bool, Fail> {
    let params = params_for(fleet, name)?;
    let arch = crate::easytier::remote_arch(fleet, name)?;
    let built = binary(&params.version, &arch)?;
    let status = local_json(&["tailscale", "status", "--json"], "读取本机 tailscale status 失败，控制端需要在 tailnet 中")?;
    let allow = allow_json(&tailnet_keys(&status)?);
    let data = std::fs::read(&built).map_err(|e| Fail::Crash(util::os_error(&e, Some(&built))))?;
    let extra = vec![("tailnet-derp/derper".to_string(), data, 0o755), ("tailnet-derp/allow.json".to_string(), allow.into_bytes(), 0o644)];
    let bundle = crate::deploy_bundle::bundle(&["tailnet-derp", "firewall"], &extra).map_err(Fail::Rt)?;
    let script = crate::deploy_bundle::script(&tailnet_command("on", name, &params));
    if !crate::role_handlers::run_on_node_hf(fleet, name, &script, Some(&bundle), 300, log)? {
        return Ok(false);
    }
    let certname = remote_certname(fleet, name)?;
    log("DERP 已运行。把下面的 derpMap 段并入 Tailscale ACL 后，用 hb derp status 核对：");
    log(&snippet(&[region(&params, name, &certname)]));
    Ok(true)
}

pub(crate) fn remove(fleet: &Fleet, name: &str, log: &dyn Fn(&str)) -> Result<bool, Fail> {
    let params = params_for(fleet, name)?;
    let bundle = crate::deploy_bundle::bundle(&["tailnet-derp", "firewall"], &[]).map_err(Fail::Rt)?;
    let script = crate::deploy_bundle::script(&tailnet_command("off", name, &params));
    let ok = crate::role_handlers::run_on_node_hf(fleet, name, &script, Some(&bundle), 120, log)?;
    if ok {
        log(&format!("请同时从 Tailscale ACL 的 derpMap 删除区域 {}，否则设备仍会尝试连接它", params.region_id));
    }
    Ok(ok)
}
