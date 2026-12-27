//! `hb tailscale status [机器]` 与 `hb tailscale up [机器] --node 节点`。
//! up 经 tomlkit.rs 改写 fleet.toml；写法超出它的范围或 [tailscale] 的取值无法换算时，
//! 在任何操作之前报错。

use std::ffi::OsString;

use serde_json::{Value, json};

use crate::args::{Arg, Exit, Parser};
use crate::{config, config_cmd, fleetgit, provision, pyjson, pyos, roles, secret, ssh_access};

const STATE: &str = "$HOME/.local/state/tailscale";

/// 查询 tailscale 状态的脚本（不含查找 hb 的前缀）。
fn status_script() -> String {
    let sock = format!("{STATE}/tailscaled.sock");
    format!(
        r#"
mode=system; ts=$(hf_find tailscale)
[ -z "$ts" ] && [ -x /Applications/Tailscale.app/Contents/MacOS/Tailscale ] && ts=/Applications/Tailscale.app/Contents/MacOS/Tailscale
if [ -S "{sock}" ]; then mode=userspace; ts="$HOME/.local/bin/tailscale --socket={sock}"; fi
if [ -z "$ts" ]; then echo '{{"installed":false}}'; exit 0; fi
st=$($ts status --json 2>/dev/null | tr -d '\n' | sed -n 's/.*"BackendState": *"\([A-Za-z]*\)".*/\1/p')
dns=$($ts status --json 2>/dev/null | tr -d '\n' | sed -n 's/.*"Self": *{{[^}}]*"DNSName": *"\([^"]*\)".*/\1/p')
root=no; if [ "$(id -u)" = 0 ] || sudo -n true 2>/dev/null; then root=yes; fi
sd=no; command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ] && sd=yes
printf '{{"installed":true,"mode":"%s","state":"%s","dns":"%s","root":"%s","systemd":"%s"}}\n' "$mode" "$st" "$dns" "$root" "$sd"
"#
    )
}

/// 机器为空表示本机。
pub fn status(fleet: &config::Fleet, machine: &str) -> Value {
    let (code, out) = roles::sh(fleet, machine, &format!("{}{}", roles::FIND, status_script()), 40);
    if code == 0 {
        if let Some(value) = roles::splitlines(&out).last().and_then(|l| serde_json::from_str::<Value>(l).ok()) {
            return value;
        }
    }
    json!({"error": out})
}

pub fn main(args: &[OsString], _all: &[OsString]) -> i32 {
    let parser = Parser {
        prog: "hb tailscale",
        description: "",
        args: vec![
            Arg::positional("action", "").choices(&["up", "status"]),
            Arg::positional("machine", "").optional(),
            Arg::option(&["--node"], "node", ""),
        ],
    };
    let m = match parser.parse(args) {
        Ok(m) => m,
        Err(Exit::Code(code)) => return code,
    };
    if m.value("action") == Some("up") {
        let machine = m.value("machine").unwrap_or("");
        let node = [m.value("node").unwrap_or(""), machine].into_iter().find(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| config::load_node().name);
        // 预检只读配置，不输出它的警告（之后正式读取时照常输出）；不满足时在任何操作之前报错。
        config::hold_warnings();
        let checked = up_check(&node);
        config::release_warnings(false);
        if let Err(e) = checked {
            eprintln!("hb: {e}");
            return 1;
        }
        return match install(machine, &node) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(e) => {
                eprintln!("hb: {e}");
                1
            }
        };
    }
    let machine = m.value("machine").unwrap_or("");
    // 本机不读舰队配置：只有远程机器要核对维护状态。
    let fleet = if machine.is_empty() { config::parse_fleet(Default::default(), false) } else { config::load_fleet() };
    let fleet = match fleet {
        Ok(f) => f,
        Err(e) => {
            eprintln!("hb: {e}");
            return 1;
        }
    };
    println!("{}", pyjson::dumps(&status(&fleet, machine)));
    0
}

const AUTHKEY_DAYS: i64 = 90;

fn log(line: &str) {
    provision::log(line);
}

/// 换算成整数：整数、浮点（截断）、布尔或整数字面的字符串。
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().replace('_', "").parse().ok(),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

fn tailscale_cfg(fleet: &config::Fleet) -> serde_json::Map<String, Value> {
    fleet.raw.get("tailscale").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// [tailscale] 中 up 用到的值都能换算。
fn settings_supported() -> bool {
    let Ok(fleet) = config::parse_fleet(config::parse_text(&config_cmd::read_fleet_text().unwrap_or_default()).unwrap_or_default(), false) else {
        return true;
    };
    let cfg = tailscale_cfg(&fleet);
    cfg.get("authkey_days").is_none_or(|v| py_int(v).is_some()) && cfg.get("login_server").is_none_or(Value::is_string)
}

/// 读机密中的 auth key，超过有效期时报错。
fn authkey(fleet: &config::Fleet) -> Result<String, String> {
    let secrets = secret::load_secrets()?;
    let key = secrets.get("tailscale-authkey").map(pyos::py_str).unwrap_or_default();
    if key.is_empty() {
        return Err("还没有 tailscale auth key：在 Tailscale 后台生成可重复使用的 key，然后执行 echo <key> | hb secret set tailscale-authkey".into());
    }
    let days = tailscale_cfg(fleet).get("authkey_days").and_then(py_int).unwrap_or(AUTHKEY_DAYS);
    let at = secrets.get("tailscale-authkey.set_at").filter(|v| config::truthy(v));
    if let Some(at) = at {
        let at = match at {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
        .ok_or_else(|| format!("could not convert string to float: {}", pyos::py_repr(at)))?;
        let used = ((pyos::now() - at) / 86400.0).floor() as i64;
        if used >= days {
            return Err(format!(
                "tailscale auth key 已设置 {used} 天，超过 {days} 天有效期：请在 Tailscale 后台重新生成，再执行 echo <key> | hb secret set tailscale-authkey"
            ));
        }
    }
    Ok(key)
}

/// 安装并登录 tailscale，成功后确保 fleet.toml 中有 tailscale 连接方式。
pub fn install(machine: &str, node: &str) -> Result<bool, String> {
    if ssh_access::runtime()?.is_some_and(|p| p.level(node) != 0) {
        log(&format!("{node} 已隔离，请从可信入口核对并恢复设备身份"));
        return Ok(false);
    }
    let fleet = config::load_fleet()?;
    let login = tailscale_cfg(&fleet).get("login_server").map(pyos::py_str).unwrap_or_default();
    let st = status(&fleet, machine);
    let field = |st: &Value, k: &str| st.get(k).map(pyos::py_str).unwrap_or_default();
    if field(&st, "state") == "Running" {
        log(&format!("tailscale 已登录（{}）", field(&st, "dns")));
        return ensure_route(node);
    }
    let key = authkey(&fleet)?;
    let q = crate::work::shell_quote;
    let mut up_args = format!("--authkey=\"$(cat \"$kf\")\" --hostname={} --accept-dns=false", q(node));
    if !login.is_empty() {
        up_args += &format!(" --login-server={}", q(&login));
    }
    let keyfile = "kf=$(mktemp); chmod 600 \"$kf\"; cat > \"$kf\"; trap 'rm -f \"$kf\"' EXIT; ";
    let system = field(&st, "root") == "yes" && field(&st, "systemd") == "yes" && field(&st, "mode") != "userspace";
    let ok = if system {
        let script = format!(
            "{keyfile}S=; [ \"$(id -u)\" = 0 ] || S=\"sudo -n\"; if ! hf_find tailscale >/dev/null; then \
             t=$(mktemp); curl -fsSL https://tailscale.com/install.sh -o \"$t\" && $S sh \"$t\" </dev/null; rm -f \"$t\"; fi; $S tailscale up {up_args}"
        );
        provision::step(&format!("安装并登录 tailscale（系统服务，主机名 {node}）"), machine, &script, 600, Some(&key))?
    } else {
        let sock = format!("{STATE}/tailscaled.sock");
        let cli = provision::CLI;
        let script = format!(
            "{keyfile}mkdir -p \"$HOME/.local/bin\" \"{STATE}\"; if [ ! -x \"$HOME/.local/bin/tailscaled\" ]; then \
             case $(uname -m) in x86_64) a=amd64;; aarch64|arm64) a=arm64;; *) echo \"不支持的架构 $(uname -m)\"; exit 1;; esac; \
             v=$(curl -fsSL \"https://pkgs.tailscale.com/stable/?mode=json\" | tr -d \"\\n\" | sed -n 's/.*\"TarballsVersion\": *\"\\([^\"]*\\)\".*/\\1/p'); \
             [ -n \"$v\" ] || {{ echo \"无法获取 tailscale 版本\"; exit 1; }}; \
             t=$(mktemp -d); curl -fsSL \"https://pkgs.tailscale.com/stable/tailscale_${{v}}_${{a}}.tgz\" | tar -xz -C \"$t\" && \
             cp \"$t\"/tailscale_*/tailscale \"$t\"/tailscale_*/tailscaled \"$HOME/.local/bin/\"; rm -rf \"$t\"; fi; \
             {cli} keep tailscaled -- \"$HOME/.local/bin/tailscaled\" --tun=userspace-networking \
             --statedir=\"{STATE}\" --socket=\"{sock}\"; \
             for i in 1 2 3 4 5 6 7 8 9 10; do [ -S \"{sock}\" ] && break; sleep 1; done; \
             \"$HOME/.local/bin/tailscale\" --socket=\"{sock}\" up {up_args}"
        );
        provision::step(&format!("安装并登录 tailscale（userspace 模式，主机名 {node}）"), machine, &script, 600, Some(&key))?
    };
    if !ok {
        return Ok(false);
    }
    let st = status(&fleet, machine);
    if field(&st, "state") != "Running" {
        let shown = st.get("state").filter(|v| config::truthy(v)).map(pyos::py_str).unwrap_or_else(|| pyos::py_repr(&st));
        log(&format!("✘ 登录后状态为 {shown}"));
        return Ok(false);
    }
    log(&format!("✔ 已加入 tailnet：{}", field(&st, "dns")));
    ensure_route(node)
}

/// up 能否执行（线路改写的写法与 [tailscale] 的取值都核对过）；预检不输出配置警告。
pub fn up_supported(node: &str) -> bool {
    config::quietly(|| up_check(node).is_ok())
}

/// up 的预检：[tailscale] 的取值能换算，fleet.toml 能经 tomlkit.rs 改写；否则返回报错。
fn up_check(node: &str) -> Result<(), String> {
    if !settings_supported() {
        return Err("[tailscale] 的 authkey_days 不是整数或 login_server 不是字符串".into());
    }
    let text = config_cmd::read_fleet_text().unwrap_or_default();
    plan_routes(&text, node).map(|_| ())
}

/// 换算成整数：整数、浮点（截断）、布尔与整数字面的字符串。
fn tk_int(item: &crate::tomlkit::Item) -> Option<i64> {
    use crate::tomlkit::Kind;
    match &item.kind {
        Kind::Int { value, .. } => i64::try_from(*value).ok(),
        Kind::Bool(b) => Some(*b as i64),
        Kind::Float { raw } => raw.replace('_', "").parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.trunc() as i64),
        Kind::Str { value, .. } => crate::args::py_int_value(value),
        _ => None,
    }
}

/// 在 tomlkit 文档上加入 tailscale 线路（crate::tomlkit）：
/// 节点不存在时 Ok(None)；已有 tailscale 线路时 Ok(Some(None))；否则返回改写后的全文。
/// 整体重建 routes 数组：首项是 tailscale，其后保留原有各项（内联表或数组表的项）的键值，写成多行的内联表数组。
fn plan_routes(text: &str, node: &str) -> Result<Option<Option<String>>, String> {
    use crate::tomlkit::{self as tk, Document, Kind, PyVal};
    let unsupported = |e: tk::Unsupported| config_cmd::toml_unsupported(&e.0);
    let mut doc = if text.is_empty() { Document::empty() } else { Document::parse(text).map_err(unsupported)? };
    let shape = |what: &str| format!("fleet.toml 中 nodes.{node} 的{what}写法无法识别，未做任何修改");
    let root = doc.root_view();
    let Some(nodes) = doc.get(&root, "nodes").map_err(unsupported)?.filter(|n| doc.is_dict(n)) else { return Ok(None) };
    let Some(mut table) = doc.get(&nodes, node).map_err(unsupported)? else { return Ok(None) };
    if !doc.is_dict(&table) {
        return Err(shape("节点表"));
    }
    let routes = doc.get(&table, "routes").map_err(unsupported)?;
    let mut entries: Vec<Vec<(String, PyVal)>> = Vec::new();
    // 空值（false、0、空串）当作没有线路。
    let falsy = |i: &tk::Item| match &i.kind {
        Kind::Bool(b) => !*b,
        Kind::Int { value, .. } => *value == 0,
        Kind::Str { value, .. } => value.is_empty(),
        Kind::Float { raw } => raw.replace('_', "").parse::<f64>().is_ok_and(|f| f == 0.0),
        _ => false,
    };
    if let Some(routes) = routes.as_ref().filter(|r| doc.item(r).is_none_or(|i| !falsy(i))) {
        if !doc.is_list(routes) {
            return Err(shape("线路（routes）"));
        }
        for element in doc.elements(routes) {
            let body = doc.item(&element).and_then(|i| if i.is_dict() { i.body() } else { None }).ok_or_else(|| shape("线路（routes）"))?;
            if body.get("type").map_err(unsupported)?.and_then(|t| t.py_str()).as_deref() == Some("tailscale") {
                return Ok(Some(None));
            }
            let mut kv = Vec::new();
            for key in body.keys() {
                if let Some(value) = tk::getitem(body, &key).map_err(unsupported)? {
                    kv.push((key, value));
                }
            }
            entries.push(kv);
        }
    }
    let port = match doc.get(&table, "ssh_port").map_err(unsupported)? {
        None => 22,
        Some(v) => doc.item(&v).and_then(tk_int).ok_or_else(|| shape("ssh_port "))?,
    };
    let edited = (|| -> tk::Res<()> {
        let mut first = vec![("name".to_string(), PyVal::Str("tailscale".into())), ("type".to_string(), PyVal::Str("tailscale".into()))];
        first.push(("port".to_string(), PyVal::Int(port)));
        let PyVal::Item(mut arr) = tk::new_array() else { unreachable!() };
        for kv in std::iter::once(first).chain(entries) {
            let PyVal::Item(mut it) = tk::new_inline_table() else { unreachable!() };
            for (k, v) in kv {
                tk::setitem(&mut it, &k, v)?;
            }
            tk::array_push(&mut arr, PyVal::Item(it))?;
        }
        if let Kind::Array(a) = &mut arr.kind {
            a.multiline = true;
        }
        doc.set(&mut table, "routes", PyVal::Item(arr))
    })();
    edited.map_err(unsupported)?;
    Ok(Some(Some(doc.dumps())))
}

/// 确保 fleet.toml 中该节点有一条 tailscale 连接方式，并发布。
fn ensure_route(node: &str) -> Result<bool, String> {
    {
        let _lock = fleetgit::config_lock()?;
        let text = config_cmd::read_fleet_text().unwrap_or_default();
        match plan_routes(&text, node)? {
            None => {
                log(&format!("⚠ {node} 不在舰队配置中，未添加连接方式"));
                return Ok(true);
            }
            Some(None) => return Ok(true),
            Some(Some(new_text)) => config_cmd::save_doc(&new_text)?,
        }
    }
    for note in config_cmd::publish(&format!("{node} 加入 tailnet，添加 tailscale 连接方式")) {
        log(&format!("  {note}"));
    }
    Ok(true)
}
