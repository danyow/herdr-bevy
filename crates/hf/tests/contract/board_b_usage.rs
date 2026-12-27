//! 约定：看板“用量”组（资源 monitor、模型 models、流量 traffic）在伪终端中的键盘流程、屏幕文字、执行的命令与拖选复制。
//!
//! 每页都在沙盒里准备好状态文件（monitor.json、traffic.json、上游订阅缓存），运行 `hb board --tab <页签>`：
//! - 键盘：操作键、列、状态行与图例、详情区跟随光标、Enter 执行当前行、y 复制行、Esc 返回上一页签；
//! - 执行：Enter 后经记账的 ssh 桩（POSIX sh，见 cases/board_b.json 的 usage.fake_ssh）采样或查询，结果写回状态文件；
//! - 拖选：Herdr 中松开即复制（OSC 52），不触发采样（ssh 桩没有新的调用）。
//! 状态行与表格行（相对时间抹平）记在快照 golden/snapshots/board_b_usage_*.json。

use regex::Regex;
use serde_json::{Value, json};

use crate::board_bc_common::{Board, cases, now, poll, s, sleep};
use crate::harness::{Snapshots, squash};
use crate::ptyscreen::Pty;

fn data() -> &'static Value {
    &cases("board_b")["usage"]
}

/// 表头之后到第一个空行或分隔线之间的行（空白折叠）；页面没有弹层边框，趋势列的 █ 不能当作边框。
fn table_rows(text: &str, header: &str) -> Vec<String> {
    let mut out = vec![];
    let mut started = false;
    for line in text.split('\n') {
        if !started {
            started = line.contains(header);
            continue;
        }
        let t = line.trim();
        if t.is_empty() || t.starts_with(['─', '━']) {
            break;
        }
        out.push(squash(line));
    }
    out
}

fn ago_neutral(text: &str) -> String {
    Regex::new(r"\d+ (秒|分钟|小时)前?").unwrap().replace_all(text, "<ago>").into_owned()
}

/// 等屏幕文字静止（按文字而不是输出字节判断：看板每帧都会重发隐藏光标的控制序列）。
fn quiet(p: &Pty) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let (mut last, mut since) = (String::new(), std::time::Instant::now());
    let mut first = true;
    while std::time::Instant::now() < deadline {
        let text = p.text();
        if first || text != last {
            (last, since, first) = (text, std::time::Instant::now(), false);
        } else if since.elapsed().as_secs_f64() >= 0.4 {
            break;
        }
        sleep(0.05);
    }
    p.text()
}

/// 等屏幕静止再按键：页面每 3 秒刷新，刷新中途的按键可能落空。
fn press(p: &mut Pty, key: &str) {
    quiet(p);
    p.key(key);
}

fn wait_osc(p: &Pty, prefix: &str) -> String {
    let mut got = None;
    poll(5.0, || {
        got = p.osc52().into_iter().rfind(|x| x.starts_with(prefix));
        got.is_some()
    });
    got.unwrap_or_else(|| panic!("没有以 {prefix:?} 开头的 OSC 52：{:?}", p.osc52()))
}

struct Usage {
    bd: Board,
}

impl Usage {
    fn new() -> Self {
        let bd = Board::new();
        bd.b.write("bin/ssh", s(&data()["fake_ssh"]));
        Self { bd }
    }

    fn ssh_log(&self) -> String {
        self.bd.text("state/ssh.log")
    }

    fn write_state(&self, name: &str, v: &Value) {
        self.bd.b.write(&format!("state/{name}"), &v.to_string());
    }

    fn state(&self, name: &str) -> Value {
        serde_json::from_str(&self.bd.text(&format!("state/{name}"))).unwrap()
    }

    fn open(&self, tab: &str, env: &[(&str, &str)]) -> Pty {
        self.bd.open(&["board", "--tab", tab], env)
    }
}

fn disk(mount: &str, used: i64, free: i64) -> Value {
    json!({"mount": mount, "total": used + free, "used": used, "free": free})
}

fn seed_monitor(c: &Usage) {
    c.bd.append_fleet(s(&data()["monitor_extra"]));
    let now = now();
    c.write_state(
        "monitor.json",
        &json!({"at": now - 30.0, "rows": [
            {"device": "ctl-linux", "at": now - 30.0, "checked": now - 30.0, "error": "", "cpu": 95.0, "cores": 8,
             "load": [1.5, 1.25, 1.0], "memory_total": 16000000000i64, "memory_used": 15000000000i64,
             "disks": [disk("/", 90000000000, 10000000000), disk("/data", 500000000000, 2000000000)],
             "top": ["python3  CPU 50.0%  内存 2.0%"],
             "history": [95.0, 96.0, 97.0, 98.0, 99.0, 20.0, 95.0, 96.0, 97.0, 98.0, 99.0],
             "container": false, "cpu_limit": 0, "memory_limited": false},
            {"device": "box-mnt", "at": now - 30.0, "checked": now - 20.0, "error": "超时", "cpu": 10.0, "cores": 8, "load": [],
             "memory_total": 2000000000i64, "memory_used": 500000000i64, "disks": [disk("/", 1000, 1000)], "top": [],
             "history": [10.0], "container": true, "cpu_limit": 1.5, "memory_limited": true},
            {"device": "cmd-node", "at": 0, "checked": now - 10.0, "error": "维护中"},
        ]}),
    );
}

fn seed_traffic(c: &Usage) {
    c.bd.append_fleet(s(&data()["traffic_extra"]));
    let now = now();
    c.write_state(
        "traffic.json",
        &json!({"at": now - 100.0, "rows": [
            {"device": "vps-a", "at": now - 100.0, "checked": now - 100.0, "error": "", "installed": true, "interface": "eth0",
             "period_start": "2026-11-01", "period_end": "2026-11-30", "rx": 20000000000i64, "tx": 60000000000i64,
             "quota": 100000000000i64, "mode": "sum", "reset_day": 1,
             "daily": [["2026-11-01", 1000000000, 4000000000i64], ["2026-11-02", 2000000000, 1000000000]],
             "updated": now - 200.0, "seed": 0, "seed_base": 0, "seed_period": ""},
        ]}),
    );
    let info = format!(
        "upload=1073741824; download=10737418240; total=107374182400; expire={}",
        (now + 3.0 * 86400.0) as i64
    );
    c.bd.b.write("state/clash/compose/upstream.json", &json!({"subscription-userinfo": info, "fetched_at": now - 50.0}).to_string());
}

#[test]
fn usage_monitor_flow() {
    let c = Usage::new();
    seed_monitor(&c);
    let mut p = c.open("monitor", &[]);
    let text = p.wait("百分比为已用量：正常 偏高 过高");
    assert!(text.contains("↑↓ 选择  Enter 重新采样当前设备  s 采样全部  y 复制行  Esc 返回"), "{text}");
    assert!(text.contains("每 120 秒一次"), "{text}");
    let rows = table_rows(&text, "CPU 已用");
    assert!(rows[0].starts_with("ctl 95% "), "{rows:?}");
    assert!(rows[0].contains("1.50 1.25 1.00 94% 16.0GB 100% /data 2.0GB"), "{rows:?}");
    assert!(rows[1].starts_with("└─ box-mnt（容器） 10% ▁ 同宿主机 25% 2.0GB"), "{rows:?}");
    assert!(rows[1].contains("失败"), "{rows:?}");
    assert!(rows[2].starts_with("mac 还没有采样"), "{rows:?}");
    assert!(rows.iter().any(|r| r.starts_with("cmd-node 维护中")), "{rows:?}");
    // 详情区跟随光标
    let text = p.wait("ctl（ctl-linux）  采样于");
    assert!(text.contains("[错误] 磁盘 /data 已用 100%，剩余 2.0GB"), "{text}");
    assert!(text.contains("[警告] CPU 连续 5 次采样不低于 90%（当前 99%）"), "{text}");
    press(&mut p, "down");
    let text = p.wait("容器：CPU 和内存取自容器 cgroup，CPU 限额 1.5 核");
    assert!(text.contains("最近一次采样失败"), "{text}");
    // Enter 采样当前设备（mac-arm 经 ssh 桩）
    press(&mut p, "down");
    p.wait("还没有采样");
    press(&mut p, "enter");
    p.wait_for("mac 采样完成", |t| squash(t).contains("mac 95% "), 30.0);
    assert!(c.ssh_log().contains("mac-arm"), "{}", c.ssh_log());
    let state = c.state("monitor.json");
    let rows = state["rows"].as_array().unwrap();
    let devices: Vec<&str> = rows.iter().map(|r| r["device"].as_str().unwrap()).collect();
    assert!(devices.contains(&"mac-arm"), "{devices:?}");
    let mac = rows.iter().find(|r| r["device"] == "mac-arm").unwrap();
    assert_eq!((&mac["memory_total"], &mac["cores"], &mac["error"]), (&json!(8000000000i64), &json!(4), &json!("")));
    // 其他设备的结果保留（不按 keep 丢弃）
    assert!(devices.contains(&"ctl-linux"), "{devices:?}");
    // Esc 回到上一个顶层页签
    press(&mut p, "escape");
    p.wait_for("离开资源页", |t| !t.contains("百分比为已用量"), 15.0);
    press(&mut p, "q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn usage_monitor_copy_and_drag() {
    let c = Usage::new();
    seed_monitor(&c);
    let mut p = c.open("monitor", &[("HERDR_ENV", "1")]);
    p.wait("百分比为已用量");
    press(&mut p, "down");
    p.wait("容器：CPU");
    press(&mut p, "y");
    let copied = wait_osc(&p, "box-mnt");
    assert!(copied.starts_with("box-mnt（容器）  10%  ▁  同宿主机  25% 2.0GB"), "{copied}");
    // 拖选表格两行：只复制，不采样
    let row = p.find("└─ box-mnt").unwrap();
    p.drag(row, (row.0 + 6, row.1 + 1), true);
    let copied = wait_osc(&p, "└─ box-mnt（容器）");
    assert!(copied.contains('\n'), "{copied}");
    sleep(0.8);
    assert_eq!(c.ssh_log(), "");
    assert!(!p.text().contains("采样中"));
}

#[test]
fn usage_traffic_flow() {
    let c = Usage::new();
    seed_traffic(&c);
    let mut p = c.open("traffic", &[]);
    let text = p.wait("已用比例：正常 ≥70.5% ≥95%");
    assert!(text.contains("↑↓ 选择  Enter 重新读取当前行  s 读取全部  y 复制行  Esc 返回"), "{text}");
    assert!(text.contains("每 600 秒一次"), "{text}");
    let rows = table_rows(&text, "本期出站");
    assert_eq!(ago_neutral(&rows[0]), "mac 还没有读取");
    assert_eq!(ago_neutral(&rows[1]), "vps 60.0GB 20.0GB 80.0GB 100.0GB 80% 2026-12-01 <ago>");
    assert!(rows[2].starts_with("skyfeed（上游） 1.0 GiB 10.0 GiB 11.0 GiB 100.0 GiB 11% "), "{rows:?}");
    press(&mut p, "down");
    let text = p.wait("vps（vps-a）  网卡 eth0  本期 2026-11-01 – 2026-11-30  每月 1 号重置  计费：出入站之和");
    assert!(text.contains("[警告] 本期已用 80.0GB / 额度 100.0GB（80%，出入站之和），2026-12-01 重置"), "{text}");
    assert!(text.contains("最近 2 天  出站 █▂  入站 ▄█"), "{text}");
    assert!(text.contains("  2026-11-02  出站    1.0GB  入站    2.0GB"), "{text}");
    press(&mut p, "down");
    let text = p.wait("skyfeed（上游订阅，控制端下载时读取响应头 subscription-userinfo，按 GiB 计）");
    assert!(text.contains("剩余 89.0 GiB"), "{text}");
    assert!(Regex::new(r"\[警告\] 订阅将于 \d{4}-\d\d-\d\d 到期（剩 3 天）").unwrap().is_match(&text), "{text}");
    // Enter 读取 vps-a：经 ssh 桩执行设备上的累计脚本，结果写回 traffic.json
    press(&mut p, "up");
    press(&mut p, "enter");
    p.wait_for("vps 读取完成", |t| squash(t).contains("vps 7.0GB 3.0GB"), 30.0);
    assert!(c.ssh_log().contains("internal traffic-agent run --json"), "{}", c.ssh_log());
    let state = c.state("traffic.json");
    let vps = state["rows"].as_array().unwrap().iter().find(|r| r["device"] == "vps-a").unwrap();
    assert_eq!(
        (&vps["tx"], &vps["rx"], &vps["quota"]),
        (&json!(7000000000i64), &json!(3000000000i64), &json!(100000000000i64))
    );
    press(&mut p, "escape");
    p.wait_for("离开流量页", |t| !t.contains("已用比例："), 15.0);
}

#[test]
fn usage_traffic_no_targets() {
    let c = Usage::new();
    let mut p = c.open("traffic", &[]);
    p.wait("没有设备登记 [role_params.<设备>.traffic]，登记后运行 hb traffic install <设备>");
    press(&mut p, "q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn usage_traffic_drag() {
    let c = Usage::new();
    seed_traffic(&c);
    let mut p = c.open("traffic", &[("HERDR_ENV", "1")]);
    p.wait("已用比例：");
    let at = p.find("↑↓ 选择  Enter 重新读取").unwrap();
    p.drag(at, (at.0 + 12, at.1), true);
    assert!(wait_osc(&p, "↑↓ 选择").starts_with("↑↓ 选择  En"));
    sleep(0.8);
    assert_eq!(c.ssh_log(), "");
}

// ---- 快照 ----

/// 状态行与表格行（相对时间抹平）。
fn screen(c: &Usage, tab: &str, ready: &str, header: &str, row: &str) -> Value {
    let p = c.open(tab, &[]);
    p.wait_timeout(ready, 30.0);
    p.wait_timeout(row, 30.0);
    let text = quiet(&p);
    let status = text.split('\n').find(|l| l.contains(ready)).unwrap();
    let mut out = vec![ago_neutral(&squash(status))];
    out.extend(table_rows(&text, header).iter().map(|r| {
        let line = ago_neutral(r);
        if tab == "traffic" && r.contains("skyfeed") { crate::harness::time_neutral(&line) } else { line }
    }));
    json!(out)
}

fn check(name: &str, got: Value) {
    let mut snap = Snapshots::open(name);
    snap.check("状态行与表格行", got);
    snap.finish();
}

#[test]
fn usage_monitor_rows() {
    let c = Usage::new();
    seed_monitor(&c);
    check("board_b_usage_monitor_rows", screen(&c, "monitor", "百分比为已用量", "CPU 已用", "cmd-node"));
}

#[test]
fn usage_traffic_rows() {
    let c = Usage::new();
    seed_traffic(&c);
    check("board_b_usage_traffic_rows", screen(&c, "traffic", "已用比例：", "本期出站", "skyfeed"));
}
