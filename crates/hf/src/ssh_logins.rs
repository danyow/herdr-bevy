//! `hb ssh logins [设备]`：各设备的 SSH 登录次数与内存占用。
//!
//! 只读取、统计和提醒，不限制登录。设备上的累计由 `hb internal ssh-logins-agent`（internal_ssh_logins.rs）完成，
//! 控制端守护进程经已有的 hc 连接定时读取；不走 hc 的设备（如 VPS）由流量读取顺带带回，不另开 SSH 登录。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
use serde_json::Map;
use serde_json::{Value, json};

use crate::config::{self, Fleet, Node, truthy};
use crate::internal_ssh_logins::NAME;
use crate::monitor::{ago, human};
use crate::{devcall, internal, paths, pyjson, ssh_access, ssh_live, ssh_manage, util};

/// 设备端读日志与内存的时限（秒）。
const TIMEOUT: u64 = 90;
pub const TREND_DAYS: usize = 14;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub interval: f64,
    /// 同一密钥 1 小时内的登录次数提醒阈值。
    pub per_hour: i64,
    /// 内核 Percpu 占总内存的百分比提醒阈值。
    pub percpu: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { enabled: true, interval: 600.0, per_hour: 120, percpu: 10.0 }
    }
}

/// [ssh_logins]：非法值回退默认。
pub fn settings(fleet: &Fleet) -> Settings {
    parse_settings(fleet.raw.get("ssh_logins").unwrap_or(&Value::Null))
}

fn parse_settings(raw: &Value) -> Settings {
    let base = Settings::default();
    let positive = |key: &str| raw[key].as_f64().filter(|v| *v > 0.0);
    Settings {
        enabled: raw["enabled"].as_bool().unwrap_or(base.enabled),
        interval: positive("interval").map_or(base.interval, |v| v.max(300.0)),
        per_hour: raw["per_hour"].as_i64().filter(|v| *v > 0).unwrap_or(base.per_hour),
        percpu: positive("percpu").unwrap_or(base.percpu),
    }
}

/// 一台设备的读取结果：at 为上次成功的时间，checked 为上次尝试的时间，usage 为设备端回执。
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub device: String,
    pub at: f64,
    pub checked: f64,
    pub error: String,
    pub usage: Value,
}

impl Row {
    fn failed(device: &str, error: impl Into<String>) -> Row {
        Row { device: device.into(), checked: util::now(), error: error.into(), ..Row::default() }
    }

    fn to_json(&self) -> Value {
        json!({"device": self.device, "at": self.at, "checked": self.checked, "error": self.error, "usage": self.usage})
    }

    fn from_json(v: &Value) -> Option<Row> {
        Some(Row {
            device: v["device"].as_str()?.into(),
            at: v["at"].as_f64().unwrap_or(0.0),
            checked: v["checked"].as_f64().unwrap_or(0.0),
            error: v["error"].as_str().unwrap_or("").into(),
            usage: v["usage"].clone(),
        })
    }

    pub fn memory(&self, key: &str) -> Option<f64> {
        self.usage["memory"][key].as_f64()
    }

    /// 读不到登录日志的原因；为空时登录次数可信。
    pub fn log_error(&self) -> &str {
        self.usage["log_error"].as_str().unwrap_or("")
    }
}

// ---- 状态文件 ----

fn state_path() -> std::path::PathBuf {
    paths::state_dir().join("ssh-logins.json")
}

/// （上次全量读取的时间, 各设备）；读不出时为空。
pub fn load_state() -> (f64, Vec<Row>) {
    let data: Value = std::fs::read(state_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    (data["at"].as_f64().unwrap_or(0.0), data["rows"].as_array().into_iter().flatten().filter_map(Row::from_json).collect())
}

/// 失败时保留上次成功的数字并标注错误。
fn merge(mut old: Vec<Row>, new: Vec<Row>) -> Vec<Row> {
    for row in new {
        match old.iter_mut().find(|r| r.device == row.device) {
            Some(slot) if !row.error.is_empty() && slot.at != 0.0 => {
                slot.checked = row.checked;
                slot.error = row.error;
            }
            Some(slot) => *slot = row,
            None => old.push(row),
        }
    }
    old
}

/// 合并保存；full 表示这是一轮全量读取，keep 之外的设备不再保留。
fn save(new: Vec<Row>, full: Option<&[String]>) -> Result<Vec<Row>, String> {
    let path = state_path();
    let _lock = util::lock_exclusive(&path.with_extension("lock"), false).map_err(|e| util::os_error(&e, Some(&path)))?;
    let (at, old) = load_state();
    let mut rows = merge(old, new);
    if let Some(keep) = full {
        rows.retain(|r| keep.contains(&r.device));
    }
    let at = if full.is_some() { util::now() } else { at };
    let data = json!({"at": at, "rows": rows.iter().map(Row::to_json).collect::<Vec<_>>()});
    util::atomic_write(&path, pyjson::dumps(&data).as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
    Ok(rows)
}

/// 流量读取带回的统计：直接并入状态，不另开连接；失败不影响流量读取。
pub fn absorb(device: &str, usage: &Value) {
    if usage.is_object() {
        let now = util::now();
        let _ = save(vec![Row { device: device.into(), at: now, checked: now, error: String::new(), usage: usage.clone() }], None);
    }
}

// ---- 读取 ----

fn reply(text: &str) -> Result<Value, String> {
    let value: Value = text.lines().rev().find_map(|l| serde_json::from_str(l).ok()).ok_or("设备没有返回结果")?;
    if value["ok"] == true { Ok(value["result"].clone()) } else { Err(value["message"].as_str().unwrap_or("执行失败").into()) }
}

fn row_of(device: &str, result: Result<Value, String>) -> Row {
    match result {
        Ok(v) if v["installed"] == true => {
            let now = util::now();
            Row { device: device.into(), at: now, checked: now, error: String::new(), usage: v["usage"].clone() }
        }
        Ok(_) => Row::failed(device, NOT_INSTALLED),
        Err(e) => Row::failed(device, e),
    }
}

const NOT_INSTALLED: &str = "未安装";

/// 经已有的 hc 连接读取；设备上的 hb 太旧时只说明，不自动安装。
fn read_hc(bin: &std::path::Path, node: &Node) -> Result<Value, String> {
    let script = internal::script(NAME, &["run".into(), "--json".into()], true);
    // 任务从标准输入读取；这里没有任务，给空对象。
    let out = ssh_live::hc_exec(bin, node.hc(), TIMEOUT, &format!("echo '{{}}' | {{ {script} }}")).ok_or("读取超时")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if internal::missing(out.status.code().unwrap_or(-1), &stderr) {
        return Err(devcall::OUTDATED.into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    reply(&stdout).map_err(|e| {
        let detail = devcall::tail(stderr.trim(), 200);
        if stdout.trim().is_empty() && !detail.is_empty() { detail } else { e }
    })
}

/// 读取这些设备。`direct` 为真（用户明确要求）时，不走 hc 的设备也直接连接一次；
/// 定时读取时跳过它们，由流量读取带回，不新增 SSH 登录。
pub fn sample(fleet: &Fleet, names: &[String], direct: bool) -> Vec<Row> {
    let me = config::load_node().name;
    let machines = ssh_manage::hc_machines().unwrap_or_default();
    let bin = crate::hc::find_tool("hc");
    let one = |name: &String| -> Option<Row> {
        let node = fleet.host(name)?;
        if node.raw.get("maintenance").is_some_and(truthy) {
            return Some(Row::failed(name, "维护中"));
        }
        let online = machines.iter().any(|m| m["name"] == node.hc() && m["state"] == "connected");
        let result = match &bin {
            Some(bin) if node.name != me && online => read_hc(bin, node),
            // 读取不改动设备：hb 过旧时只提示，不像安装那样自动升级。
            _ if node.name == me || direct => devcall::call_installed(fleet, name, NAME, "run", &json!({}), TIMEOUT).map_err(|e| e.text().to_string()),
            _ => return None,
        };
        Some(row_of(name, result))
    };
    let mut out = Vec::new();
    for chunk in names.chunks(8) {
        std::thread::scope(|scope| {
            let jobs: Vec<_> = chunk.iter().map(|name| scope.spawn(|| one(name))).collect();
            out.extend(jobs.into_iter().zip(chunk).filter_map(|(j, name)| j.join().unwrap_or_else(|_| Some(Row::failed(name, "读取线程异常退出")))));
        });
    }
    out
}

fn call(fleet: &Fleet, name: &str, action: &str) -> Result<Value, String> {
    devcall::call(fleet, name, NAME, action, &json!({}), TIMEOUT).map_err(|e| e.text().to_string())
}

/// 看板与命令行的立即读取。
pub fn refresh(fleet: &Fleet, names: &[String]) -> Result<Vec<Row>, String> {
    save(sample(fleet, names, true), None)
}

pub fn targets(fleet: &Fleet) -> Vec<String> {
    fleet.hosts().map(|n| n.name.clone()).collect()
}

static BUSY: AtomicBool = AtomicBool::new(false);

/// 由控制端守护进程调用；上一轮未结束或未到间隔时直接返回。
pub fn tick() {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let result = (|| -> Result<(), String> {
        let fleet = config::load_fleet()?;
        let config = settings(&fleet);
        if !config.enabled || !config::load_node().controller || util::now() - load_state().0 < config.interval - 1.0 {
            return Ok(());
        }
        let names = targets(&fleet);
        save(sample(&fleet, &names, false), Some(&names)).map(|_| ())
    })();
    BUSY.store(false, Ordering::SeqCst);
    if let Err(e) = result {
        util::log("WARNING", &format!("SSH 登录统计读取失败：{e}"));
    }
}

// ---- 判断与显示 ----

/// 公钥指纹对应的名称：先查签名策略里的设备，再用设备上 authorized_keys 的备注，最后显示指纹开头。
pub struct Names(BTreeMap<String, String>);

impl Names {
    pub fn load(fleet: &Fleet) -> Names {
        let mut out = BTreeMap::new();
        if let Ok(Some(policy)) = ssh_access::runtime() {
            for (name, device) in policy.devices() {
                let title = fleet.host_by_name(name).map(|n| n.display_name().to_string())
                    .or_else(|| device["alias"].as_str().filter(|a| !a.is_empty()).map(str::to_string)).unwrap_or_else(|| name.clone());
                out.extend(ssh_access::login_keys(device).map(|key| (ssh_access::fingerprint(key), title.clone())));
            }
        }
        Names(out)
    }

    pub fn of(&self, row: &Row, key: &str) -> String {
        if !key.starts_with("SHA256:") {
            return if key.is_empty() { "未知".into() } else { key.into() };
        }
        self.0.get(key).cloned().or_else(|| row.usage["names"][key].as_str().map(str::to_string)).unwrap_or_else(|| key.chars().take(19).collect())
    }
}

/// 同一密钥不论来源合计次数，从多到少。
fn by_key(rows: &Value) -> Vec<(String, i64)> {
    let mut sums: BTreeMap<String, i64> = BTreeMap::new();
    for r in rows.as_array().into_iter().flatten() {
        *sums.entry(r["key"].as_str().unwrap_or("").into()).or_default() += r["count"].as_i64().unwrap_or(0);
    }
    let mut out: Vec<_> = sums.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// 超过阈值的事项（级别, 说明）；只提醒，不拦截。
pub fn findings(row: &Row, config: &Settings, names: &Names) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (key, n) in by_key(&row.usage["hour"]["by"]).into_iter().filter(|(k, n)| *n > config.per_hour && k != "其他") {
        out.push(("warn", format!("{} 近 1 小时登录 {n} 次（阈值 {}）", names.of(row, &key), config.per_hour)));
    }
    if let (Some(percpu), Some(total)) = (row.memory("percpu"), row.memory("total").filter(|t| *t > 0.0)) {
        let share = percpu * 100.0 / total;
        if share > config.percpu {
            out.push(("warn", format!("内核 Percpu 占内存 {share:.0}%（{}），可能有大量登录残留", human(percpu))));
        }
    }
    out
}

pub fn count(value: &Value) -> String {
    value.as_i64().map_or_else(|| "—".into(), |n| n.to_string())
}

pub fn bytes(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), human)
}

/// 命令行与看板共用的详情。
pub fn detail(title: &str, row: &Row, config: &Settings, names: &Names, days: usize) -> Vec<String> {
    let now = util::now();
    if row.at == 0.0 {
        return vec![format!("{title}  {}", if row.error.is_empty() { "还没有读取" } else { &row.error })];
    }
    let mut out = vec![format!("{title}  读取于 {}", ago(now - row.at))];
    if !row.error.is_empty() {
        out.push(format!("最近一次读取失败（{}）：{}，以下是上次成功的数据", ago(now - row.checked), row.error));
    }
    out.extend(findings(row, config, names).into_iter().map(|(_, text)| format!("[提醒] {text}")));
    let u = &row.usage;
    if row.log_error().is_empty() {
        out.push(format!("登录  今日 {}  近 1 小时 {}  今日失败 {}", count(&u["today"]["ok"]), count(&u["hour"]["ok"]), count(&u["today"]["failed"])));
    } else {
        out.push(format!("登录  无数据：{}", row.log_error()));
    }
    let peak = |key: &str| bytes(u["today"]["peak"][key].as_f64());
    let kind = if u["memory"]["rss"] == true { "RSS" } else { "PSS" };
    out.push(format!("sshd 进程  {}（今日峰值 {}，{kind}）", bytes(row.memory("sshd")), peak("sshd")));
    out.push(format!("会话内程序  {}（今日峰值 {}）  当前会话 {}", bytes(row.memory("programs")), peak("programs"), count(&u["memory"]["sessions"])));
    out.push(format!("登录残留  未释放 cgroup {}（登录会话下 {}）  内核 Percpu {}（参考值，不全来自 SSH）",
        count(&u["memory"]["dying"]), count(&u["memory"]["dying_login"]), bytes(row.memory("percpu"))));
    let sources = |head: &str, rows: &Value, out: &mut Vec<String>| {
        let rows: Vec<&Value> = rows.as_array().into_iter().flatten().take(8).collect();
        if !rows.is_empty() {
            out.push(head.into());
        }
        for r in rows {
            out.push(format!("  {:>6}  {}  {}", count(&r["count"]), names.of(row, r["key"].as_str().unwrap_or("")), r["source"].as_str().unwrap_or("")));
        }
    };
    sources("近 1 小时来源", &u["hour"]["by"], &mut out);
    sources(&format!("近 {} 天来源", count(&u["recent"]["days"])), &u["recent"]["by"], &mut out);
    let sessions: Vec<&Value> = u["memory"]["rows"].as_array().into_iter().flatten().collect();
    if !sessions.is_empty() {
        out.push("当前会话（按内存）".into());
    }
    for s in sessions {
        let since = s["since"].as_f64().map(|t| ago(now - t)).unwrap_or_default();
        out.push(format!("  #{}  {}  {}  sshd {}  程序 {}（{} 个进程）  {since}", s["id"].as_str().unwrap_or(""),
            names.of(row, s["key"].as_str().unwrap_or("")), s["source"].as_str().unwrap_or(""),
            bytes(s["sshd"].as_f64()), bytes(s["programs"].as_f64()), count(&s["processes"])));
    }
    let daily: Vec<&Value> = u["daily"].as_array().into_iter().flatten().collect();
    if !daily.is_empty() {
        out.push(format!("近 {days} 天（内存为当日采样峰值）"));
    }
    for d in daily.iter().rev().take(days) {
        let peak = |key: &str| bytes(d["peak"][key].as_f64());
        let (ok, failed) = if row.log_error().is_empty() { (count(&d["ok"]), count(&d["failed"])) } else { ("—".into(), "—".into()) };
        out.push(format!("  {}  登录 {ok}  失败 {failed}  sshd {}  程序 {}  Percpu {}  残留 {}", d["day"].as_str().unwrap_or(""),
            peak("sshd"), peak("programs"), peak("percpu"), count(&d["peak"]["dying"])));
    }
    out
}

pub struct Options {
    pub node: String,
    pub days: usize,
    pub json: bool,
    pub refresh: bool,
    pub install: bool,
    pub uninstall: bool,
}

pub fn main(o: &Options) -> Result<String, String> {
    let fleet = config::load_fleet()?;
    let wanted = match o.node.as_str() {
        "" => None,
        name => Some(fleet.host_by_name(name).ok_or_else(|| format!("未知设备 {name}"))?),
    };
    if o.install || o.uninstall {
        if o.install && o.uninstall {
            return Err("--install 与 --uninstall 不能同时使用".into());
        }
        let node = wanted.ok_or("请写明设备")?;
        let result = call(&fleet, &node.name, if o.install { "install" } else { "uninstall" })?;
        let title = node.display_name();
        if o.uninstall {
            return Ok(format!("{title}：已停止统计，累计数据保留在 {}", result["kept"].as_str().unwrap_or("设备上")));
        }
        save(vec![row_of(&node.name, Ok(result.clone()))], None)?;
        let how = if result["timer"] == true { "设备每 5 分钟统计一次" } else { "没有 systemd，由控制端每次读取时统计" };
        return Ok(format!("{title}：已安装，{how}"));
    }
    let names = wanted.map_or_else(|| targets(&fleet), |n| vec![n.name.clone()]);
    let rows = if o.refresh { refresh(&fleet, &names)? } else { load_state().1 };
    let rows: Vec<&Row> = names.iter().filter_map(|n| rows.iter().find(|r| r.device == *n)).collect();
    if o.json {
        return Ok(json!({"rows": rows.iter().map(|r| r.to_json()).collect::<Vec<_>>()}).to_string());
    }
    if rows.is_empty() {
        return Ok("还没有读取结果；控制端守护进程会定时读取，或加 --refresh 立即读取".into());
    }
    let (config, keys) = (settings(&fleet), Names::load(&fleet));
    let title = |r: &Row| fleet.host(&r.device).map_or_else(|| r.device.clone(), |n| n.display_name().to_string());
    if wanted.is_some() {
        return Ok(detail(&title(rows[0]), rows[0], &config, &keys, o.days).join("\n"));
    }
    Ok(rows.iter().map(|r| summary_line(&title(r), r, &config, &keys)).collect::<Vec<_>>().join("\n"))
}

fn summary_line(title: &str, row: &Row, config: &Settings, names: &Names) -> String {
    if row.at == 0.0 {
        return format!("{title}  {}", row.error);
    }
    let u = &row.usage;
    let logins = if row.log_error().is_empty() {
        format!("今日登录 {}  近 1 小时 {}  失败 {}", count(&u["today"]["ok"]), count(&u["hour"]["ok"]), count(&u["today"]["failed"]))
    } else {
        "登录无数据".into()
    };
    let mut out = format!("{title}  {logins}  sshd {}  会话程序 {}  Percpu {}  残留 {}  {}", bytes(row.memory("sshd")),
        bytes(row.memory("programs")), bytes(row.memory("percpu")), count(&u["memory"]["dying"]), ago(util::now() - row.at));
    if !row.error.is_empty() {
        out += &format!("  读取失败：{}", row.error);
    }
    for (_, text) in findings(row, config, names) {
        out += &format!("\n  [提醒] {text}");
    }
    out
}

/// 供测试与看板构造：设备端回执的最小形状。
#[cfg(test)]
pub fn sample_row(device: &str, usage: Map<String, Value>) -> Row {
    Row { device: device.into(), at: util::now(), checked: util::now(), error: String::new(), usage: Value::Object(usage) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(usage: Value) -> Row {
        sample_row("vc", usage.as_object().unwrap().clone())
    }

    #[test]
    fn settings_fall_back() {
        assert_eq!(parse_settings(&Value::Null), Settings::default());
        assert_eq!(parse_settings(&json!({"per_hour": -1, "percpu": "x", "interval": 0, "enabled": 1})), Settings::default());
        assert_eq!(parse_settings(&json!({"per_hour": 50, "percpu": 25, "interval": 60, "enabled": false})),
            Settings { enabled: false, interval: 300.0, per_hour: 50, percpu: 25.0 });
    }

    /// 同一密钥的多个来源合计；恰好等于阈值不提醒。
    #[test]
    fn thresholds() {
        let names = Names(BTreeMap::from([("SHA256:a".to_string(), "office".to_string())]));
        let usage = |n: i64, percpu: i64| row(json!({
            "hour": {"by": [{"key": "SHA256:a", "source": "x", "count": 60}, {"key": "SHA256:a", "source": "y", "count": n}, {"key": "其他", "source": "其他", "count": 999}]},
            "memory": {"percpu": percpu, "total": 1000},
        }));
        assert!(findings(&usage(60, 100), &Settings::default(), &names).is_empty());
        let found = findings(&usage(61, 101), &Settings::default(), &names);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, "office 近 1 小时登录 121 次（阈值 120）");
        assert!(found[1].1.starts_with("内核 Percpu 占内存 10%"));
        // 容器与 macOS 没有 Percpu。
        assert!(findings(&row(json!({"memory": {"percpu": null, "total": null}})), &Settings::default(), &names).is_empty());
    }

    #[test]
    fn failure_keeps_last_success() {
        let good = row(json!({"today": {"ok": 3}}));
        let rows = merge(vec![good.clone()], vec![Row::failed("vc", "读取超时"), Row::failed("vb", "未安装")]);
        assert_eq!((rows[0].usage["today"]["ok"].clone(), rows[0].error.as_str(), rows[0].at), (json!(3), "读取超时", good.at));
        assert_eq!((rows[1].device.as_str(), rows[1].at), ("vb", 0.0));
        let rows = merge(rows, vec![row(json!({"today": {"ok": 4}}))]);
        assert_eq!((rows[0].usage["today"]["ok"].clone(), rows[0].error.as_str()), (json!(4), ""));
        assert_eq!(Row::from_json(&rows[0].to_json()).unwrap().usage, rows[0].usage);
    }

    #[test]
    fn missing_log_is_not_zero() {
        let names = Names(BTreeMap::new());
        let r = row(json!({"log_error": "没有可读的 sshd 日志", "today": {"ok": 0, "failed": 0}, "memory": {"sshd": 1000}, "daily": [{"day": "2026-01-02", "ok": 0, "failed": 0}]}));
        let text = detail("vb", &r, &Settings::default(), &names, 14).join("\n");
        assert!(text.contains("登录  无数据：没有可读的 sshd 日志"), "{text}");
        assert!(text.contains("2026-01-02  登录 —  失败 —"), "{text}");
        assert!(summary_line("vb", &r, &Settings::default(), &names).contains("登录无数据"));
    }

    #[test]
    fn key_names_and_reply() {
        let r = row(json!({"names": {"SHA256:b": "备注"}}));
        let names = Names(BTreeMap::from([("SHA256:a".to_string(), "office".to_string())]));
        assert_eq!(names.of(&r, "SHA256:a"), "office");
        assert_eq!(names.of(&r, "SHA256:b"), "备注");
        assert_eq!(names.of(&r, "SHA256:0123456789abcdef"), "SHA256:0123456789ab");
        assert_eq!(names.of(&r, "password"), "password");
        assert_eq!(reply("警告\n{\"ok\": true, \"result\": {\"installed\": false}}\n"), Ok(json!({"installed": false})));
        assert_eq!(reply("{\"ok\": false, \"message\": \"坏\"}"), Err("坏".into()));
        assert!(reply("").is_err());
        assert_eq!(row_of("vc", Ok(json!({"installed": false}))).error, NOT_INSTALLED);
    }
}
