//! 约定：网络 › 线路页签（`hb board --tab latency`）在伪终端中的键盘流程、屏幕文字、执行的命令与拖选复制。
//!
//! 桩数据在 cases/board_b.json 的 latency.files：成功、精测轮次、各类失败、
//! 未授权与维护中的设备。ssh 换成记账的桩（立即失败），扫描与容器线路测量都只在沙盒里发生。
//! 矩阵、详情、容器表的行与状态文字（时间抹平）记在快照 golden/snapshots/board_b_latency_*.json。

use regex::Regex;
use serde_json::{Value, json};

use crate::board_bc_common::{Board, cases, poll, s, sleep, strs, table_rows, write_files};
use crate::harness::{Snapshots, squash};
use crate::ptyscreen::Pty;

fn data() -> &'static Value {
    &cases("board_b")["latency"]
}

fn keys() -> &'static str {
    s(&data()["keys"])
}

fn matrix() -> &'static str {
    s(&data()["matrix"])
}

fn expected_matrix() -> Vec<String> {
    strs(&data()["expected_matrix"])
}

fn boxes(text: &str) -> Vec<String> {
    table_rows(text, "到宿主机").into_iter().filter(|r| r.starts_with("box ")).collect()
}

/// 抹平随运行时刻变化的文字：快照时刻、结果的更新时间。
fn mask(text: &str) -> String {
    let t = Regex::new(r"快照 \d\d:\d\d").unwrap().replace_all(text, "快照 <t>").into_owned();
    Regex::new(r"\d\d-\d\d \d\d:\d\d").unwrap().replace_all(&t, "<stamp>").into_owned()
}

/// 详情表的行（不含底部的全局按键行），时间抹平。
fn detail_rows(text: &str) -> Vec<String> {
    table_rows(text, "稳定性").into_iter().filter(|r| !r.contains("切换页签")).map(|r| mask(&r)).collect()
}

/// 延迟矩阵桩数据、可选的舰队配置与记账的 ssh。
struct Latency {
    bd: Board,
}

impl Latency {
    fn new(fleet: Option<&str>) -> Self {
        let bd = Board::new();
        write_files(&bd.b, &data()["files"]);
        if let Some(f) = fleet {
            std::fs::write(bd.fleet_path(), f).unwrap();
        }
        bd.b.write("bin/ssh", s(&data()["recording_ssh"]));
        Self { bd }
    }

    fn board(&self, env: &[(&str, &str)]) -> Pty {
        let p = self.bd.open(&["board", "--tab", "latency"], env);
        p.wait_timeout("连接延迟 ·", 90.0);
        p.wait_timeout("ctl（本机）", 30.0);
        p
    }

    fn ssh_log(&self) -> String {
        self.bd.text("state/ssh.log")
    }

    /// 按 s 扫描并等扫描结束（全部失败时扫描可能在一次屏幕轮询之内结束：看到“正在扫描…”或 ssh 桩已被调用都算开始）。
    fn scan(&self, p: &mut Pty) {
        p.key("s");
        p.wait_for("开始扫描", |t| t.contains("正在扫描…") || !self.ssh_log().is_empty(), 30.0);
        poll(60.0, || !p.text().contains("正在扫描…"));
    }
}

#[test]
fn latency_matrix_detail_filter() {
    let c = Latency::new(None);
    let mut p = c.board(&[]);
    let text = p.settle();
    assert!(text.contains(keys()), "{text}");
    assert!(text.contains("3 台待授权（按 a/A 安装）"), "{text}");
    assert!(text.contains("失败类别：未授权 2 · 其他 1 · 超时 1"), "{text}");
    assert!(text.contains("2 台接收端授权是旧入口，冷启动含远端程序启动时间（按 A 重新准备全部）"), "{text}");
    assert_eq!(table_rows(&text, matrix()), expected_matrix());
    // 光标起始在第一列（发起设备）：Enter 提示选择单元格
    p.key("enter");
    p.wait("请选择一个非同一设备的单元格");
    // 右移到 mac 列，Enter 打开路径详情
    p.key("right");
    p.key("right");
    p.key("enter");
    let text = p.wait("Esc 返回矩阵");
    assert!(text.contains("方向键 选择  p 精测当前路径  P 精测全部路径  Esc 返回矩阵"), "{text}");
    let rows = table_rows(&text, "稳定性");
    assert!(rows[0].starts_with("直连 mac 未精测 812ms — — — — — — — 正常"), "{}", rows[0]);
    assert!(rows[2].starts_with("TS mac 2/3轮成功 · 丢失 36.1% · P95中位 40ms · 抖动 3ms 95ms"), "{}", rows[2]);
    // 不在详情里时 p 提示先进入详情；Esc 回到矩阵
    p.key("escape");
    p.wait(keys());
    p.key("p");
    p.wait("按 Enter 进入设备对详情后再精测当前路径");
    // 筛选：仅已有成功结果
    p.key("f");
    p.wait("方向键选择  Enter 确认  Esc 返回");
    p.key("down");
    p.key("down");
    p.key("enter");
    p.wait_for("筛选后", |t| !t.contains("lab · 离线") && !t.contains("方向键选择  Enter 确认"), 15.0);
    assert_eq!(table_rows(&p.settle(), matrix()), expected_matrix()[..2].to_vec());
    // Esc 回到上一个顶层页签
    p.key("escape");
    p.wait_for("离开线路页", |t| !t.contains(matrix()), 15.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn latency_scan_and_confirm() {
    let c = Latency::new(None);
    let mut p = c.board(&[]);
    // vps 尚未准备：s 先确认准备，Esc 取消，不连接任何设备
    for _ in 0..3 {
        p.key("down");
    }
    p.key("s");
    let text = p.wait("准备 vps 的延迟探测？");
    assert!(text.contains("vps：检查 uv/hb 与协议并生成或复用两把 Ed25519 专用密钥"), "{text}");
    assert!(text.contains("目标设备：更新独立 authorized_keys 区块，只允许延迟协议"), "{text}");
    p.key("escape");
    p.wait_for("取消准备", |t| !t.contains("准备 vps 的延迟探测？"), 15.0);
    // 本机已就绪：a 显示安装确认，Esc 取消
    for _ in 0..3 {
        p.key("up");
    }
    p.key("a");
    p.wait("ctl（本机）：已就绪，核对并补齐授权");
    p.key("escape");
    p.wait_for("取消安装", |t| !t.contains("已就绪，核对并补齐授权"), 15.0);
    assert_eq!(c.ssh_log(), "");
    // s 直接扫描本机发起的全部路径：ssh 桩全部失败，结果写回缓存
    c.scan(&mut p);
    assert!(!p.settle().contains("正在扫描…"));
    assert!(c.ssh_log().contains("-o"), "{}", c.ssh_log());
    let cache: Value = serde_json::from_str(&c.bd.text("state/latency.json")).unwrap();
    let refused = cache["results"]
        .as_object()
        .unwrap()
        .values()
        .filter(|r| r["source"] == "ctl-linux" && r["category"] == "refused")
        .count();
    assert!(refused > 0, "{}", cache["results"]);
}

#[test]
fn latency_prepare_maintenance() {
    let c = Latency::new(None);
    let mut p = c.board(&[]);
    p.key("down");
    p.key("down");
    p.key("a");
    let text = p.wait("安装 lab 的延迟探测授权？");
    assert!(text.contains("lab：维护中，本次跳过"), "{text}");
    p.key("enter");
    p.wait_timeout("源设备 0/", 60.0);
    assert_eq!(c.ssh_log(), "");
}

#[test]
fn latency_drag_copy() {
    let c = Latency::new(None);
    let mut p = c.board(&[("HERDR_ENV", "1")]);
    let before = p.settle();
    let row = p.find("mac  ");
    let k: String = keys().chars().take(12).collect();
    let at = p.find(&k).unwrap();
    p.drag(at, (at.0 + 20, at.1), true);
    poll(5.0, || !p.osc52().is_empty());
    let osc = p.osc52();
    assert!(osc.last().is_some_and(|x| x.starts_with("方向键 选择  Enter")), "{osc:?}");
    // 跨两行拖选矩阵：只复制，不打开详情
    let line = p.text().split('\n').position(|t| t.trim_start().starts_with("ctl（本机）")).unwrap();
    p.drag((2, line), (20, line + 1), true);
    sleep(0.8);
    let copied = p.osc52().last().cloned().unwrap();
    assert!(copied.contains("ctl（本机）"), "{copied}");
    assert!(copied.contains('\n'), "{copied}");
    assert!(!p.text().contains("Esc 返回矩阵"));
    assert_eq!(table_rows(&before, matrix()), table_rows(&p.settle(), matrix()));
    assert!(row.is_some());
}

/// 容器场景：容器 box 挂在 mac 下，本机 → mac 的详情列出容器线路。
fn box_fleet() -> &'static str {
    s(&data()["box_fleet"])
}

#[test]
fn latency_container_probe() {
    let c = Latency::new(Some(box_fleet()));
    let mut p = c.board(&[]);
    p.key("right");
    p.key("right");
    p.key("enter");
    let text = p.wait("容器 · 仅本机发起");
    assert!(text.contains("最后一行再按 ↓ 进入容器表"), "{text}");
    let listed = boxes(&text);
    assert!(!listed.is_empty() && listed.iter().all(|r| r.ends_with("未测")), "{listed:?}");
    // PgDn 到详情表最后一行，再按 ↓ 进入容器表第一行
    for _ in 0..6 {
        p.key_pause("pagedown", 0.3);
    }
    p.key_pause("down", 0.4);
    p.key("p");
    p.wait_for("容器线路测完", |t| boxes(t).iter().any(|r| !r.ends_with("未测")) && !t.contains("正在测量容器线路"), 60.0);
    let rows = boxes(&p.settle());
    let measured: Vec<usize> = rows.iter().enumerate().filter(|(_, r)| !r.ends_with("未测")).map(|(i, _)| i).collect();
    assert_eq!(measured, vec![0], "{rows:?}");
    assert!(c.bd.b.state.join("latency-containers.json").exists());
}

// ---- 快照 ----

/// 同样的桩数据下的矩阵、详情与状态文字：[状态行, 矩阵, 本机→mac 详情, 本机→vps 详情]。
fn screens(c: &Latency) -> Vec<Vec<String>> {
    let mut p = c.board(&[]);
    let text = p.settle();
    let status: Vec<String> =
        text.split('\n').filter(|l| l.contains("连接延迟 ·") || l.contains("失败类别")).map(|l| mask(&squash(l))).collect();
    let mut got = vec![status, table_rows(&text, matrix())];
    p.key("right");
    p.key("right");
    p.key("enter");
    got.push(detail_rows(&p.wait("Esc 返回矩阵")));
    p.key("escape");
    // 先回到第一列，再定位到 vps，光标位置才确定。
    p.wait(keys());
    for _ in 0..6 {
        p.key_pause("left", 0.1);
    }
    for _ in 0..4 {
        p.key_pause("right", 0.1);
    }
    p.key("enter");
    sleep(0.5);
    got.push(detail_rows(&p.wait("Esc 返回矩阵")));
    p.key("escape");
    got
}

#[test]
fn latency_rows() {
    let c = Latency::new(None);
    let got = screens(&c);
    let mut snap = Snapshots::open("board_b_latency_rows");
    snap.check_with("矩阵、详情与状态文字", json!(got), |e, a| {
        let (e, a) = (e.as_array().unwrap(), a.as_array().unwrap());
        if e.len() != 4 || a.len() != 4 || e[..3] != a[..3] {
            return false;
        }
        // 第二次打开详情时，较长的列可能被截得更早；
        // 要求行数相同，每行较短的一边是另一边的前缀。
        let (x, y) = (e[3].as_array().unwrap(), a[3].as_array().unwrap());
        x.len() == y.len()
            && x.iter().zip(y).all(|(x, y)| {
                let (x, y) = (x.as_str().unwrap(), y.as_str().unwrap());
                let (short, long) = if x.chars().count() <= y.chars().count() { (x, y) } else { (y, x) };
                long.starts_with(short.trim_end_matches('…').trim_end())
            })
    });
    snap.finish();
}

#[test]
fn latency_after_scan() {
    let c = Latency::new(None);
    let mut p = c.board(&[]);
    c.scan(&mut p);
    // 等下一次定时刷新按磁盘重读。
    sleep(4.0);
    let rows: Vec<String> = table_rows(&p.settle(), matrix()).iter().map(|r| mask(r)).collect();
    let mut snap = Snapshots::open("board_b_latency_after_scan");
    snap.check("扫描后的矩阵", json!(rows));
    snap.finish();
}

#[test]
fn latency_container_rows() {
    let c = Latency::new(Some(box_fleet()));
    let mut p = c.board(&[]);
    p.key("right");
    p.key("right");
    p.key("enter");
    let rows: Vec<String> = boxes(&p.wait("容器 · 仅本机发起")).iter().map(|r| mask(r)).collect();
    let mut snap = Snapshots::open("board_b_latency_container_rows");
    // 容器表可能只显示前几行；比较两边都有的行。
    snap.check_with("容器表", json!(rows), |e, a| {
        let (e, a) = (e.as_array().unwrap(), a.as_array().unwrap());
        let shown = e.len().min(a.len());
        shown > 0 && e[..shown] == a[..shown]
    });
    snap.finish();
}
