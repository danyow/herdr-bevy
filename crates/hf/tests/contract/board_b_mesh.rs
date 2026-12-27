//! 约定：网络 › 组网、组网密钥两个看板页签在伪终端中的键盘流程、屏幕文字、保存的机密与拖选复制。
//!
//! 桩：假的 tailscale（status --json 与 ping 读沙盒里的 JSON）、假的 age（加密时写一行头和原文）。
//! EasyTier 的 easytier-cli 是固定路径 /opt/hf-easytier/easytier-cli，沙盒无法替换：本机装有时读到本机状态（只读），
//! 没有时走“本机未部署”。表格行、树行与状态文字记在快照 golden/snapshots/board_b_mesh_*.json。

use regex::Regex;
use serde_json::{Value, json};

use crate::board_bc_common::{Board, cases, iso, now, poll, s, sleep, strs, table_rows, wait_osc};
use crate::harness::{Snapshots, squash};

const DAY: f64 = 86400.0;

fn data() -> &'static Value {
    &cases("board_b")["mesh"]
}

/// 假的 tailscale 状态、age 与机密；`container_status` 为假时容器没有设备密钥。
fn seed(bd: &Board, container_status: bool) {
    let now = now();
    let mut peers = json!({
        "a": {"DNSName": "mac-arm.tail.ts.net.", "Online": true, "TailscaleIPs": ["100.64.0.2"],
              "KeyExpiry": iso(now + 40.0 * DAY + 3600.0)},
        "b": {"DNSName": "vps-a.tail.ts.net.", "Online": true, "TailscaleIPs": ["100.64.0.3"]},
        "c": {"DNSName": "cmd-node.tail.ts.net.", "Online": false, "TailscaleIPs": ["100.64.0.4"],
              "KeyExpiry": iso(now - 3.0 * DAY - 3600.0)},
    });
    if container_status {
        peers["d"] = json!({"DNSName": "box-mnt.tail.ts.net.", "Online": true, "TailscaleIPs": ["100.64.0.9"],
                            "KeyExpiry": iso(now + 10.0 * DAY + 3600.0)});
    }
    let status = json!({
        "Self": {"DNSName": "ctl-linux.tail.ts.net.", "Addrs": ["192.168.1.5:41641", "203.0.113.5:41641"], "Relay": "tok",
                 "KeyExpiry": iso(now + 100.0 * DAY + 3600.0)},
        "Peer": peers,
    });
    bd.b.write("state/ts.json", &status.to_string());
    bd.b.write("bin/tailscale", s(&data()["fake_tailscale"]));
    bd.b.write("bin/age", s(&data()["fake_age"]));
    bd.b.write("bin/age-keygen", s(&data()["fake_keygen"]));
    bd.b.write("config/age.key", "AGE-SECRET-KEY-FAKE\n");
    let secrets = json!({
        "tailscale-authkey": "tskey-auth-abcdefghijklmnop1234", "tailscale-authkey.set_at": (now - 10.0 * DAY - 60.0) as i64,
        "easytier-secret": "abcdEFGHijklMNOP", "easytier-secret.set_at": (now - 3.0 * DAY - 60.0) as i64,
    });
    bd.b.write("config/fleet/secrets.age", &format!("FAKE-AGE\n{secrets}\n"));
    bd.append_fleet("\n[secrets]\nrecipients = [\"age1x\"]\n");
}

fn seeded(container_status: bool) -> Board {
    let bd = Board::new();
    seed(&bd, container_status);
    bd
}

/// 组网密钥树：从授权密钥行到第一个空行或分隔线，去掉引导线与折叠图标后折叠空白。
fn tree_lines(text: &str) -> Vec<String> {
    let lead = Regex::new(r"^[\s│├└─▼▶]+").unwrap();
    let mut out = vec![];
    let mut started = false;
    for line in text.split('\n') {
        if !started {
            if line.contains("Tailscale 授权密钥") && !line.contains("↑↓") {
                started = true;
            } else {
                continue;
            }
        }
        let t = line.trim();
        if t.is_empty() || t.starts_with(['─', '━', '▔']) || line.contains('█') || line.contains('┃') {
            break;
        }
        out.push(squash(&lead.replace(line, "")));
    }
    out
}

fn ts_log(bd: &Board) -> String {
    bd.text("state/tailscale.log")
}

/// 组网：测量本机视角的路径与延迟，详情跟随光标，y 复制行，拖选只复制。
#[test]
fn mesh_keyboard() {
    let bd = seeded(true);
    let mut p = bd.open(&["board", "--popup", "--tab", "mesh"], &[("HERDR_ENV", "1")]);
    p.wait_timeout("本机 Tailscale  监听 UDP 41641  就近 DERP tok", 30.0);
    let text = p.wait_for("mac 12ms", |t| t.contains("mac ") && t.contains("12ms"), 30.0);
    assert!(text.contains("↑↓ 选择  s 重新测量  y 复制行  Esc 返回"), "{text}");
    assert!(Regex::new(r"本机视角 · \d+ 秒前测量 · 页签可见时每 60 秒一次").unwrap().is_match(&text), "{text}");
    assert_eq!(table_rows(&text, "Tailscale 路径"), strs(&data()["mesh_rows"]));
    // 详情跟随光标：本机行列出两行本机信息，容器行指向 DERP 路径
    assert!(text.contains("ctl（本机）（ctl-linux）"), "{text}");
    p.key("down");
    p.wait("Tailscale  DERP(tok)  230ms  100.64.0.9");
    p.key("down");
    p.wait("Tailscale  离线");
    // y 复制当前行与详情
    p.key("y");
    let osc = wait_osc(&p, 1, 5.0);
    assert_eq!(osc.last().map(String::as_str), Some("cmd-node  Tailscale 离线 —  EasyTier — —\ncmd-node\nTailscale  离线"));
    // 拖选表格：只复制，不触发重新测量
    let log = ts_log(&bd);
    let row = p.find("mac ").unwrap();
    p.drag(row, (row.0 + 20, row.1), true);
    let osc = wait_osc(&p, 2, 5.0);
    assert!(osc.last().is_some_and(|x| x.starts_with("mac")), "{osc:?}");
    sleep(0.5);
    assert_eq!(log, ts_log(&bd));
    // s 重新测量：再次调用 tailscale status 与 ping
    p.key("s");
    let fresh = || ts_log(&bd).get(log.len()..).unwrap_or("").to_string();
    poll(15.0, || fresh().contains("ping -c 1 --timeout 3s 100.64.0.2"));
    assert!(fresh().contains("ping -c 1 --timeout 3s 100.64.0.2"), "{}", fresh());
    // Esc 返回上一个页签
    p.key("escape");
    p.wait_for("离开组网页", |t| !t.contains("s 重新测量"), 15.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn mesh_tailscale_not_running() {
    let bd = seeded(true);
    // 沙盒的 PATH 含 /usr/bin，“未安装”分支无法离线覆盖（会找到本机真实的 tailscale），只测未运行。
    bd.b.write("bin/tailscale", "#!/bin/sh\nexit 1\n");
    let p = bd.open(&["board", "--popup", "--tab", "mesh"], &[]);
    p.wait_timeout("本机 Tailscale  本机未运行", 30.0);
    let rows = table_rows(&p.wait_for("经宿主机", |t| t.contains("经宿主机"), 15.0), "Tailscale 路径");
    assert_eq!(rows, ["ctl（本机） 本机 — 本机 —", "└─ box-mnt（容器） 经宿主机 — 经宿主机 —"]);
}

/// 组网密钥：密钥状态、设备密钥树、授权密钥弹层（显示、复制、替换）与拖选复制。
#[test]
fn mesh_keys_tree_and_authkey() {
    let bd = seeded(true);
    let mut p = bd.open(&["board", "--popup", "--tab", "mesh-keys"], &[("HERDR_ENV", "1")]);
    let text = p.wait_timeout("设备密钥已过期", 30.0);
    assert!(text.contains("↑↓ 选择  Enter 查看或替换 Tailscale 授权密钥  y 复制行  Y 复制全部"), "{text}");
    assert_eq!(
        tree_lines(&text),
        [
            "Tailscale 授权密钥 tskey-auth-abc…1234 已设置 10 天，剩余约 80 天",
            "EasyTier 网络密钥 abcd…MNOP 已设置 3 天",
            "cmd-node 设备密钥已过期 4 天（需要重新登录）",
            "ctl（本机） 设备密钥 100 天后到期",
            "box-mnt（容器） 设备密钥 10 天后到期（即将到期）",
            "mac 设备密钥 40 天后到期",
            "vps 密钥不过期",
        ]
    );
    // 光标回到第一行（授权密钥），详情显示说明
    p.key("down");
    p.key("up");
    p.wait("回车管理授权密钥：显示、复制或替换。");
    // y 复制当前行
    p.key("y");
    let osc = wait_osc(&p, 1, 5.0);
    assert!(osc.last().is_some_and(|x| x.starts_with("Tailscale 授权密钥  tskey-auth-abc…1234")), "{osc:?}");
    // Enter 打开弹层：默认打码，v 显示完整 key，y 复制完整 key
    p.key("enter");
    p.wait("v 显示/隐藏完整 key  y 复制  s 粘贴新 key  Esc 返回");
    p.wait("tailscale auth key：tskey-auth-abc…1234");
    p.wait("已设置 10 天，有效期 90 天，剩余约 80 天");
    p.key("v");
    p.wait("tailscale auth key：tskey-auth-abcdefghijklmnop1234");
    let count = p.osc52().len();
    p.key("y");
    let osc = wait_osc(&p, count + 1, 5.0);
    assert_eq!(osc.last().map(String::as_str), Some("tskey-auth-abcdefghijklmnop1234"));
    // s 粘贴新 key：不是 tskey- 开头时提示，Esc 先取消输入
    p.key("s");
    p.wait("粘贴新的 auth key 后回车保存");
    p.send("bogus", 0.3);
    p.key("enter");
    p.wait("看起来不是 tailscale auth key（应以 tskey- 开头）");
    p.key("escape");
    p.wait_for("取消输入", |t| !t.contains("粘贴新的 auth key 后回车保存"), 15.0);
    assert!(p.text().contains("v 显示/隐藏完整 key"));
    p.key("s");
    p.wait("粘贴新的 auth key 后回车保存");
    p.send("tskey-auth-NEWKEY0000000000", 0.3);
    p.key("enter");
    p.wait_timeout("已保存新的 auth key（加密后同步到各节点）", 30.0);
    let saved = bd.text("config/fleet/secrets.age");
    assert!(saved.starts_with("FAKE-AGE age1x\n"), "{saved}");
    let data: Value = serde_json::from_str(saved.split_once('\n').unwrap().1).unwrap();
    assert_eq!(data["tailscale-authkey"], "tskey-auth-NEWKEY0000000000");
    assert_eq!(data["easytier-secret"], "abcdEFGHijklMNOP");
    let keys: Vec<&String> = data.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["tailscale-authkey", "tailscale-authkey.set_at", "easytier-secret", "easytier-secret.set_at"]);
    // 关闭弹层后重读：新 key 打码显示（假 age 把设置时间抹成 0，因此没有天数）
    p.key("escape");
    p.wait_for("关闭弹层", |t| !t.contains("v 显示/隐藏完整 key"), 15.0);
    p.wait_timeout("tskey-auth-NEW…0000", 30.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn mesh_keys_tree_fold_and_copy_all() {
    let bd = seeded(true);
    let mut p = bd.open(&["board", "--popup", "--tab", "mesh-keys"], &[("HERDR_ENV", "1")]);
    p.wait_timeout("设备密钥已过期", 30.0);
    // 移到本机行（第 4 行），空格折叠容器，再展开
    for key in ["down", "up", "down", "down", "down"] {
        p.key(key);
    }
    p.wait("ctl（本机）  Tailscale 设备密钥 100 天后到期");
    p.key("space");
    p.wait_for("折叠容器", |t| !t.contains("box-mnt（容器）"), 15.0);
    p.key("space");
    p.wait("box-mnt（容器）");
    // 下到容器行，← 回到宿主机
    p.key("down");
    p.wait("设备密钥到期后需要重新登录。");
    p.wait_for("容器行详情", |t| t.contains("box-mnt（容器）  Tailscale"), 15.0);
    p.key("left");
    p.wait("ctl（本机）  Tailscale 设备密钥 100 天后到期");
    // Enter 在非授权密钥行不打开弹层
    p.key("enter");
    sleep(0.5);
    assert!(!p.text().contains("v 显示/隐藏完整 key"));
    // Y 复制整棵树（按层缩进）
    p.key("Y");
    let osc = wait_osc(&p, 1, 5.0);
    let all = osc.last().unwrap().clone();
    let lines: Vec<String> = all.split('\n').map(squash).collect();
    assert_eq!(lines[3..5], ["ctl（本机） 设备密钥 100 天后到期", "box-mnt（容器） 设备密钥 10 天后到期（即将到期）"]);
    assert!(all.split('\n').nth(4).unwrap().starts_with("  box-mnt"), "{all}");
    // 拖选树行：只复制，不打开弹层
    let row = p.find("Tailscale 授权密钥  ").unwrap();
    p.drag(row, (row.0 + 30, row.1 + 1), true);
    let osc = wait_osc(&p, 2, 5.0);
    let last = osc.last().unwrap();
    assert!(last.contains('\n'), "{osc:?}");
    assert!(last.starts_with("Tailscale 授权密钥"), "{osc:?}");
    sleep(0.5);
    assert!(!p.text().contains("v 显示/隐藏完整 key"));
}

#[test]
fn mesh_keys_no_secrets() {
    let bd = seeded(true);
    std::fs::remove_file(bd.b.config.join("age.key")).unwrap();
    let p = bd.open(&["board", "--popup", "--tab", "mesh-keys"], &[]);
    let text = p.wait_timeout("无法读取：", 30.0);
    let lines = tree_lines(&text);
    assert!(lines[0].starts_with("Tailscale 授权密钥 无法读取：本机没有 age 私钥"), "{lines:?}");
    assert_eq!(lines[1].splitn(3, ' ').nth(2), lines[0].splitn(3, ' ').nth(2));
}

// ---- 快照 ----

fn keys_tree(bd: &Board) -> Vec<String> {
    let p = bd.open(&["board", "--popup", "--tab", "mesh-keys"], &[]);
    p.wait_timeout("设备密钥已过期", 30.0);
    tree_lines(&p.settle())
}

/// 同样的桩数据下的组网表格、组网密钥树与状态文字。
#[test]
fn mesh_rows() {
    let bd = seeded(true);
    let p = bd.open(&["board", "--popup", "--tab", "mesh"], &[]);
    p.wait_for("mac 12ms", |t| t.contains("mac ") && t.contains("12ms"), 30.0);
    let text = p.settle();
    let lines: Vec<&str> = text.split('\n').collect();
    // 本机两行可能折行，去掉空白后比较。
    let first = lines.iter().position(|l| l.trim().starts_with("本机 Tailscale")).unwrap();
    let last = lines.iter().position(|l| l.contains("本机视角")).unwrap();
    let local: String = lines[first..last].concat().chars().filter(|c| !c.is_whitespace()).collect();
    // EasyTier 读的是本机 /opt/hf-easytier 的真实状态（监听端口、虚拟地址、公网地址），随宿主变化，
    // 快照只留 Tailscale 部分，并确认 EasyTier 行存在。
    let (local, easytier) = local.split_once("本机EasyTier").unwrap_or_else(|| panic!("没有本机 EasyTier 行：{local}"));
    let local = format!("{local}本机EasyTier<本机状态>");
    assert!(!easytier.is_empty(), "{text}");
    let ago = Regex::new(r"\d+ 秒前").unwrap();
    let status: Vec<String> =
        lines.iter().filter(|l| l.contains("本机视角")).map(|l| ago.replace_all(&squash(l), "<n> 秒前").into_owned()).collect();
    let mesh = json!([local, status, table_rows(&text, "Tailscale 路径")]);
    drop(p);
    let keys = keys_tree(&bd);
    let mut snap = Snapshots::open("board_b_mesh_rows");
    snap.check("组网表格与组网密钥树", json!([mesh, keys]));
    snap.finish();
}

/// 容器没有设备密钥时，宿主机行不可展开、容器不出现在树里。
#[test]
fn mesh_no_container_status() {
    let bd = seeded(false);
    let keys = keys_tree(&bd);
    assert!(!keys.join(" ").contains("box-mnt"), "{keys:?}");
    let mut snap = Snapshots::open("board_b_mesh_no_container_status");
    snap.check("容器没有设备密钥", json!(keys));
    snap.finish();
}
