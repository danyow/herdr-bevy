//! 在节点上安装 hb 并完成接入。
//!
//! 节点自己从公开发布仓库下载本平台的静态二进制，对照发布的 SHA256SUMS 校验后由它执行 `hb upgrade`
//! （保存 hb.prev、重启守护进程）。已经装有 hb 的节点直接执行 `hb upgrade`。
//!
//! 用到这些脚本的路径：`hb fleet upgrade`、`hb fleet provision/reinstall/add/upgrade <机器>`、`hb latency prepare` 远端缺 hb 或协议不符时、
//! `hb role init/sync` 与 `role change` 的 provision、upgrade 步骤、看板机器页的接入、升级与重装。

use std::time::Duration;

use toml_edit::{Item, Table};

use crate::config::{self, Fleet};
use crate::provision::{self, log};
use crate::role_catalog::py_str;
use crate::work::shell_quote as q;
use crate::{config_cmd, fleet_ops, fleetgit, hc, paths, roles};

/// 按 uname 选发布平台，结果放在 $t（不支持的平台为空）。
const PLATFORM: &str = "case \"$(uname -s)-$(uname -m)\" in Linux-x86_64) t=x86_64-unknown-linux-musl;; \
Linux-aarch64|Linux-arm64) t=aarch64-unknown-linux-musl;; Darwin-arm64) t=aarch64-apple-darwin;; \
Darwin-x86_64) t=x86_64-apple-darwin;; *) t=;; esac";

/// 最新发布的下载地址（HB_RELEASE_BASE 可覆盖发布仓库）。
pub fn latest_base() -> String {
    format!("{}/latest/download", crate::upgrade::release_base())
}

/// 控制端设置了 HB_RELEASE_BASE、HB_RELEASE_KEY 时，节点上的 hb upgrade 也用同样的发布地址和公钥。
fn release_env() -> String {
    let one = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty()).map(|v| format!("{name}={} ", q(&v))).unwrap_or_default();
    one("HB_RELEASE_BASE") + &one("HB_RELEASE_KEY")
}

/// 下载 hf-$t、SHA256SUMS 与它的签名到 $d，验签并核对哈希；全部成功时执行 `then`，否则执行 `fail`（$why 为原因）。
///
/// 先读 latest/VERSION，再按 `download/v<版本>/` 下载：latest 的 CDN 缓存可能还指着上一版，
/// 混用两版的文件会校验不符。临时文件放在 `$HOME/.cache/hf-tmp`（/tmp 可能是很小的 tmpfs），
/// 并导出为 TMPDIR，后面的 hb upgrade 也用它。
fn fetch_verified(base: &str, then: &str, fail: &str) -> String {
    let latest = q(base);
    let root = q(base.trim_end_matches("/latest/download"));
    let signers = q(crate::upgrade::release_signers().trim_end());
    let (who, space) = (crate::upgrade::SIGNER, crate::upgrade::SIGN_NAMESPACE);
    format!(
        "mkdir -p \"$HOME/.cache/hf-tmp\"; export TMPDIR=\"$HOME/.cache/hf-tmp\"; d=$(mktemp -d); why=; \
         v=$(curl -fsSL --connect-timeout 15 --speed-limit 1024 --speed-time 60 {latest}/VERSION | tr -d ' \\r\\n'); b={root}/download/v$v; \
         case $v in *[!0-9.]*) v=;; esac; \
         if [ -z \"$v\" ]; then why=\"读取发布版本失败\"; \
         elif ! curl -fsSL --connect-timeout 15 --speed-limit 1024 --speed-time 60 -o \"$d/hf-$t\" \"$b/hf-$t\" || ! curl -fsSL --connect-timeout 15 --speed-limit 1024 --speed-time 60 -o \"$d/SHA256SUMS\" \"$b/SHA256SUMS\"; then why=\"下载 hf-$t 或 SHA256SUMS 失败\"; \
         elif ! curl -fsSL --connect-timeout 15 --speed-limit 1024 --speed-time 60 -o \"$d/SHA256SUMS.sig\" \"$b/SHA256SUMS.sig\"; then why=\"下载 SHA256SUMS.sig 失败\"; \
         elif ! {{ printf '%s\\n' {signers} > \"$d/signers\" && ssh-keygen -Y verify -f \"$d/signers\" -I {who} -n {space} -s \"$d/SHA256SUMS.sig\" < \"$d/SHA256SUMS\"; }} >/dev/null 2>&1; \
         then why=\"SHA256SUMS 的发布签名核对不通过（需要 OpenSSH 8.1 以上）\"; \
         elif ! (cd \"$d\" && grep -E \" [*]?hf-$t\\$\" SHA256SUMS > want && if command -v sha256sum >/dev/null 2>&1; then sha256sum -c want; else shasum -a 256 -c want; fi) >/dev/null 2>&1; \
         then why=\"hf-$t 与 SHA256SUMS 不符\"; fi; \
         if [ -z \"$why\" ]; then {then} else {fail} fi; "
    )
}

/// 在节点上安装或升级 hb：已装有支持 upgrade 的 hb 时由它升级；否则下载并校验后由下载的二进制执行
/// hb upgrade。最后确认版本、写入登录环境并确保守护进程在运行。任何一步失败都以非零退出。
pub fn install_script() -> String {
    let env = release_env();
    let base = latest_base();
    let bootstrap = fetch_verified(
        &base,
        &format!(
            "echo \"签名与 SHA256 校验通过，由下载的 hb 执行 hb upgrade\"; chmod +x \"$d/hf-$t\"; {env}\"$d/hf-$t\" upgrade \"$v\"; rc=$?; rm -rf \"$d\"; \
             [ \"$rc\" = 0 ] || exit 1;"
        ),
        "rm -rf \"$d\"; echo \"${why}，已放弃安装\"; exit 1;",
    );
    format!(
        "hf=\"$HOME/.local/bin/hb\"; \
         if \"$hf\" upgrade --probe >/dev/null 2>&1; then echo \"节点已有 hb，由它从发布仓库升级\"; {env}\"$hf\" upgrade || exit 1; \
         else {PLATFORM}; \
         if [ -z \"$t\" ]; then echo \"发布仓库没有 $(uname -s)-$(uname -m) 平台的 hb\"; exit 1; fi; \
         if ! command -v curl >/dev/null 2>&1; then echo \"节点没有 curl，无法下载 hb\"; exit 1; fi; \
         echo \"下载 hf-$t 与 SHA256SUMS（{base}）\"; {bootstrap}\
         fi; \
         \"$hf\" --version && \"$hf\" shell-path >/dev/null && \"$hf\" daemon ensure"
    )
}

/// 安装或更新节点上的 hb。本机跳过。
pub fn install_hf(machine: &str) -> Result<bool, String> {
    if machine.is_empty() {
        log("本机的 hb 由 hb upgrade 管理，跳过");
        return Ok(true);
    }
    provision::step(
        &format!("安装或更新 hb 到 {machine}（从发布仓库下载，验签并校验 SHA256 后执行 hb upgrade）"),
        machine,
        &install_script(),
        600,
        None,
    )
}

// ---- 登记节点 ----

/// 表头的第一段键名（`[nodes.a]`、`[[nodes.a.routes]]` → nodes）。
fn header_root(line: &str) -> Option<&str> {
    let t = line.trim();
    let inner = t.strip_prefix("[[").or_else(|| t.strip_prefix('['))?;
    let inner = inner.split(']').next()?;
    Some(inner.split('.').next()?.trim())
}

const PLACEHOLDER: &str = "__hf_new_node__ = 1\n";

/// 在 fleet.toml 中新建 `[nodes.<名>]`，位置与 tomlkit 一致：nodes 不存在或排在文件最后时追加到末尾
/// （前面补一个换行，已有空行时不补）；否则插在 nodes 的最后一张表之后。`body` 为表体各行（以换行结尾）。
/// 已有同名节点时返回 false。调用方持有配置锁。
pub fn insert_node_table(name: &str, body: &str) -> Result<bool, String> {
    let original = std::fs::read_to_string(paths::fleet_file()).unwrap_or_default();
    let mut doc = config_cmd::load_doc()?;
    if doc.get("nodes").and_then(Item::as_table_like).is_some_and(|t| t.contains_key(name)) {
        return Ok(false);
    }
    let last_root = original.lines().filter(|l| l.trim_start().starts_with('[')).filter_map(header_root).last();
    let text = if !doc.contains_key("nodes") || last_root == Some("nodes") {
        let gap = if original.is_empty() || original.ends_with("\n\n") { "" } else { "\n" };
        format!("{original}{gap}[nodes.{name}]\n{body}")
    } else {
        let nodes = doc["nodes"].as_table_mut().ok_or("nodes 不是配置表")?;
        let mut t = Table::new();
        t["__hf_new_node__"] = toml_edit::value(1);
        nodes.insert(name, Item::Table(t));
        config_cmd::place_new_table(&doc.to_string(), &format!("[nodes.{name}]")).replacen(PLACEHOLDER, body, 1)
    };
    config_cmd::save_doc(&text)?;
    Ok(true)
}

fn toml_str(text: &str) -> String {
    crate::pyjson::dumps(&serde_json::json!(text))
}

fn toml_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|t| toml_str(t)).collect::<Vec<_>>().join(", "))
}

/// 远程接入时登记的字段：user、platform、tags、can_control。
fn register_remote(name: &str, tags: &[String], user: &str, platform: &str) -> Result<bool, String> {
    let _lock = fleetgit::config_lock()?;
    let body = format!("user = {}\nplatform = {}\ntags = {}\n", toml_str(user), toml_str(platform), toml_list(tags));
    insert_node_table(name, &body)
}

fn inventory_platform(inv: &provision::Inventory) -> String {
    let os = inv.data.get("os").map(py_str).unwrap_or_default();
    match os.as_str() {
        "Darwin" => "darwin".into(),
        "Linux" => "linux".into(),
        other => other.to_lowercase(),
    }
}

/// 设置节点名、登记并分发配置；首次接入用一次 git bundle。
fn join(machine: &str, tags: &[String]) -> Result<bool, String> {
    if machine.is_empty() {
        log("本机已在舰队中");
        return Ok(true);
    }
    let inv = provision::inventory(machine)?;
    if !inv.has("git") {
        log("✘ 该机器没有可用的 git（macOS 需先安装命令行工具：xcode-select --install）");
        return Ok(false);
    }
    // hc 名可能和舰队登记名不同，已登记的机器必须沿用登记身份。
    let known = config::load_fleet()?.node_by_hc(machine).map(|n| n.name.clone());
    let name = known.clone().unwrap_or_else(|| machine.to_string());
    if !provision::step(&format!("设置节点名 {name}"), machine, &format!("\"$HOME/.local/bin/hb\" node --name {}", q(&name)), 300, None)? {
        return Ok(false);
    }
    log("▶ 登记节点并分发配置");
    if known.is_some() {
        log(&format!("  已在舰队中：{name}"));
    } else {
        // 用户名由对方机器给出，会写进所有节点的 ssh 配置，登记前先核对。
        let user = inv.data.get("user").map(py_str).unwrap_or_default();
        if !user.is_empty() && !config::ssh_user(&user) {
            log(&format!("✘ {machine} 给出的登录用户名无效，没有登记：{}", crate::out::clean_line(&user)));
            return Ok(false);
        }
        if register_remote(machine, tags, &user, &inventory_platform(&inv))? {
            log(&format!("  已登记 {machine}"));
        }
        for note in config_cmd::publish(&format!("接入节点 {machine}")) {
            log(&format!("  {note}"));
        }
    }
    let check = "test -d \"$HOME/.config/hb/fleet/.git\"";
    let mut installed = provision::sh(machine, check, 120)?.0;
    if installed != 0 {
        let sent = fleet_ops::make_bundle(&fleetgit::head(), &fleetgit::branch_ref())
            .and_then(|bundle| fleet_ops::send_version(machine, &bundle, &fleetgit::head()));
        match sent {
            Ok(note) => log(&format!("  首次接入：{note}")),
            Err(e) => {
                log(&format!("✘ 首次配置接入失败：{e}"));
                return Ok(false);
            }
        }
        installed = provision::sh(machine, check, 120)?.0;
    }
    log(if installed == 0 { "✔ 配置已到达" } else { "✘ 配置未到达该机器" });
    Ok(installed == 0)
}

/// 舰队已有 SSH 策略且本机是运维端时，自动接入；否则只提示。
fn adopt_step(machine: &str) -> Result<(), String> {
    if machine.is_empty() || !crate::ssh_access::policy_path().is_file() {
        return Ok(());
    }
    let name = config::load_fleet()?.node_by_hc(machine).map(|n| n.name.clone()).unwrap_or_else(|| machine.to_string());
    log("▶ 接入舰队 SSH 授权");
    let retry = format!("  处理后可在运维端重试：hb ssh adopt {name} --apply");
    match crate::ssh_ops::ensure_operator() {
        Ok(false) => {
            log(&format!("  本机不是 SSH 运维端，请在运维端运行 hb ssh adopt {name} --apply"));
            return Ok(());
        }
        Err(e) => {
            log(&format!("  ✘ {e}"));
            log(&retry);
            return Ok(());
        }
        Ok(true) => {}
    }
    match crate::ssh_ops::adopt(&name, true) {
        Ok(Some(result)) => {
            for line in &result.lines {
                log(&format!("  {line}"));
            }
            log(&format!("{} 接入舰队 SSH 授权", if result.ok { "✔" } else { "✘" }));
        }
        Ok(None) => {
            log(&format!("  ✘ {}", crate::ssh_ops::LEDGER_UNUSUAL));
            log(&retry);
        }
        Err(e) => {
            log(&format!("  ✘ {e}"));
            log(&retry);
        }
    }
    Ok(())
}

pub struct Provision<'a> {
    pub herdr: bool,
    pub promote: bool,
    pub tags: &'a [String],
}

/// 安装 hb、登记并分发配置，可选安装 Herdr、提权。
pub fn provision(machine: &str, opts: &Provision) -> Result<bool, String> {
    let inv = provision::inventory(machine)?;
    if !inv.ok {
        log(&format!("✘ 无法访问 {}：{}", if machine.is_empty() { "本机" } else { machine }, inv.error));
        return Ok(false);
    }
    if !machine.is_empty() && !inv.has("curl") {
        log("✘ 该机器没有 curl，无法从发布仓库下载 hb");
        return Ok(false);
    }
    let mut steps: Vec<Box<dyn Fn() -> Result<bool, String>>> = vec![Box::new(|| install_hf(machine)), Box::new(|| join(machine, opts.tags))];
    if opts.herdr && !inv.has("herdr") {
        steps.push(Box::new(|| provision::install_herdr(machine)));
    }
    if opts.promote {
        steps.push(Box::new(|| fleet_ops::promote_remote(machine, true, &log)));
    }
    for step in &steps {
        if !step()? {
            log("已停止：上一步失败");
            return Ok(false);
        }
    }
    if !opts.promote {
        // 提权步骤已经同步过
        fleet_ops::step_github_keys(machine, None, &log)?;
    }
    adopt_step(machine)?;
    log("全部完成");
    Ok(true)
}

/// 升级 hc、Herdr，再按发布仓库更新节点上的 hb 并应用配置。
pub fn upgrade(machine: &str) -> Result<bool, String> {
    let inv = provision::inventory(machine)?;
    if !inv.ok {
        log(&format!("✘ 无法访问 {}：{}", if machine.is_empty() { "本机" } else { machine }, inv.error));
        return Ok(false);
    }
    let mut ok = true;
    if inv.has("hc") {
        ok &= provision::step("升级 hc", machine, "\"$(hf_find hc)\" update </dev/null", 600, None)?;
    }
    if inv.has("herdr") {
        // Homebrew 安装的 herdr 禁止自升级，交给 brew。
        ok &= provision::step(
            "升级 Herdr",
            machine,
            "p=$(hf_find herdr); real=$(readlink \"$p\" 2>/dev/null || echo \"$p\"); \
             case \"$p$real\" in *Cellar*|*homebrew*|*linuxbrew*) \
             b=$(hf_find brew); if [ -z \"$b\" ]; then echo \"herdr 由 Homebrew 安装，但找不到 brew\"; exit 1; fi; \
             out=$(\"$b\" upgrade herdr </dev/null 2>&1); rc=$?; printf \"%s\\n\" \"$out\" | tail -5; exit $rc;; esac; \
             \"$p\" update </dev/null",
            600,
            None,
        )?;
    }
    if !machine.is_empty() && inv.has("hf") {
        ok &= install_hf(machine)?;
        ok &= provision::step("应用配置", machine, "\"$HOME/.local/bin/hb\" config apply", 300, None)?;
    }
    Ok(ok)
}

// ---- 重装后重新接入（reinstall.reconnect）与 fleet add ----

/// reinstall.controller_pubkeys
fn controller_pubkeys(fleet: &Fleet) -> Result<Vec<String>, String> {
    if crate::ssh_access::runtime()?.is_some() {
        let candidate = crate::ssh_access::management_key().with_extension("pub");
        return Ok(match std::fs::read_to_string(&candidate) {
            Ok(text) => vec![format!("独立运维连接：{}", text.trim())],
            Err(_) => vec![],
        });
    }
    Ok(fleet
        .nodes
        .iter()
        .filter_map(|n| n.raw.get("ssh_key").filter(|k| config::truthy(k)).map(|k| format!("{}: {}", n.name, py_str(k))))
        .collect())
}

/// 核对过新主机密钥之后执行：重新建立 hc 连接并重新接入舰队（reinstall.reconnect）。
pub fn reconnect(node_name: &str) -> Result<bool, String> {
    let fleet = config::load_fleet()?;
    let node = fleet.node(node_name).ok_or_else(|| format!("舰队中没有节点 {node_name}"))?;
    let machine = node.hc().to_string();
    // 维护中会让所有远程操作直接失败，这里先取消
    if node.raw.get("maintenance").is_some_and(config::truthy) {
        config_cmd::set_value(&format!("nodes.{node_name}.maintenance"), None)?;
        for note in config_cmd::publish(&format!("{node_name} 结束维护，重新接入")) {
            log(&format!("  {note}"));
        }
    }
    log(&format!("▶ 移除旧的 hc 连接 {machine}"));
    let hc_bin = hc::find_tool("hc").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "hc".into());
    let removed = hc::run(&[hc_bin, "machine".into(), "rm".into(), machine.clone()], Duration::from_secs(30), None);
    log(if removed.is_some_and(|r| r.status.success()) { "  已移除" } else { "  （原本没有）" });
    roles::clear_machine_states();
    log("▶ 测试控制端能否登录");
    let fleet = config::load_fleet()?;
    let policy = crate::ssh_access::runtime()?;
    let argv = crate::routes::remote_argv(
        &fleet,
        node_name,
        "echo ok",
        &crate::routes::State::load(),
        policy.as_ref(),
        &mut Default::default(),
        &Default::default(),
    )?;
    let probe = hc::run(&argv, Duration::from_secs(40), None);
    let reached = probe.as_ref().is_some_and(|p| p.status.success() && String::from_utf8_lossy(&p.stdout).contains("ok"));
    if !reached {
        log("✘ 无法登录。重装时请在服务商面板为 root 填入以下任一控制端公钥，再重试：");
        for line in controller_pubkeys(&fleet)? {
            log(&format!("  {line}"));
        }
        if let Some(p) = probe {
            let err = String::from_utf8_lossy(&p.stderr).trim().to_string();
            let text = if err.is_empty() { String::from_utf8_lossy(&p.stdout).trim().to_string() } else { err };
            let chars: Vec<char> = text.chars().collect();
            log(&format!("  ssh 输出：{}", chars[chars.len().saturating_sub(200)..].iter().collect::<String>()));
        }
        return Ok(false);
    }
    log("✔ 可以登录");
    for note in crate::fleet_sync::sync_machines(true)? {
        log(&format!("  {note}"));
    }
    // 刚加回 hc 时处于 connecting，等连上再继续
    let mut state = String::new();
    for i in 0..60 {
        roles::clear_machine_states();
        state = roles::machine_state(&machine);
        if state == "connected" {
            break;
        }
        if i < 59 {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    if state != "connected" {
        roles::clear_machine_states();
        log(&format!("✘ {machine} 加回 hc 后 60 秒内没有连上（状态：{}）", roles::machine_state(&machine)));
        return Ok(false);
    }
    if !provision(&machine, &Provision { herdr: false, promote: false, tags: &[] })? {
        return Ok(false);
    }
    if !crate::tailscale::up_supported(node_name) {
        log(&format!("⚠ 跳过 tailscale：[nodes.{node_name}] 的写法无法自动改写（例如写成了内联表），改成普通的配置表后执行 hb tailscale up {machine} --node {node_name}"));
    } else {
        match crate::tailscale::install(&machine, node_name) {
            Ok(true) => {}
            Ok(false) => log("⚠ tailscale 未能登录，可稍后在机器设置中重试；其他连接方式不受影响"),
            Err(e) => log(&format!("⚠ 跳过 tailscale：{e}")),
        }
    }
    fleet_ops::trust(None, &|line: &str| log(&format!("  {line}")))
}

/// reinstall.add_node：在 fleet.toml 中登记一台新机器（直连路由，可选经代理的第二条路由）。
pub fn add_node(name: &str, host: &str, user: &str, port: i64, proxy: &str, tags: &[String]) -> Result<(), String> {
    let valid = regex::Regex::new(r"^[a-z0-9][a-z0-9_-]{0,31}$").unwrap().is_match(name);
    if !valid {
        return Err("名字只能用小写字母、数字、- 和 _（最长 32 位）".into());
    }
    let route = |route: &str, extra: &str| format!("    {{name = {}, type = \"ssh\", host = {}, port = {port}{extra}}},\n", toml_str(route), toml_str(host));
    let mut routes = route("direct", "");
    if !proxy.is_empty() {
        routes += &route("proxy", &format!(", proxy = {}", toml_str(proxy)));
    }
    let body = format!("user = {}\ntags = {}\nroutes = [\n{routes}]\n", toml_str(user), toml_list(tags));
    let _lock = fleetgit::config_lock()?;
    if !insert_node_table(name, &body)? {
        return Err(format!("舰队中已有节点 {name}；重装后请用“重装后重新接入”"));
    }
    Ok(())
}

/// `hb fleet reinstall <节点>`、`hb fleet add`：核对新主机指纹（用户输入 yes）、登记主机密钥，再重新接入。
pub fn reinstall(node: &str) -> Result<i32, String> {
    let code = fleet_ops::hostkey(node, &log)?;
    if code != 0 {
        return Ok(code);
    }
    Ok(if reconnect(node)? { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syntax_ok(script: &str) -> bool {
        std::process::Command::new("sh").args(["-n", "-c", script]).status().is_ok_and(|s| s.success())
    }

    #[test]
    fn scripts_parse() {
        let script = install_script();
        assert!(syntax_ok(&script), "{script}");
        assert!(!script.contains("uv"));
        assert!(!script.contains("--python-source"));
    }
}
