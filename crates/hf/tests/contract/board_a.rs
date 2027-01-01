//! 约定：看板的总览、会话、桌面、机器与设备角色页签在伪终端中的键盘流程、屏幕文字、执行的命令与拖选复制。
//!
//! 与 board.rs 相同的做法：只通过被测程序的可执行文件调用（`hb board --tab <子页签>`），在伪终端里发送按键与
//! SGR 鼠标序列，用 ptyscreen 还原屏幕文字。
//! 按 AGENTS.md 的要求，各页签的全键盘流程与拖选复制（OSC 52、wl-copy）断言都保留。
//!
//! 固定桩数据下的行、列与状态文字（空白折叠后）记在快照 golden/snapshots/board_a.json。
//! 桩脚本与长常量在 cases/board.json（与 board.rs 共用）。
//!
//! 会改动配置、设备或会话的操作只发生在沙盒里：配置仓库与状态目录是临时的，hc、herdr、ssh 等是记账的桩。

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Value, json};

use crate::board::{
    BoardCase, SnapshotServer, data, env_ref, files, git_env, inside, list, picker_case, s, shlex_join, skip_without_git, table_rows,
    wait_osc52,
};
use crate::harness::{Snapshots, SubTests, hf_bin, squash, testing_rust, update};
use crate::ptyscreen::Pty;

/// 传给看板的环境变量 HB_BOARD_RS=1。
const RS: (&str, &str) = ("HB_BOARD_RS", "1");

/// 打开网页的程序。
const OPENER: &str = if cfg!(target_os = "macos") { "bin/open" } else { "bin/xdg-open" };

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn sleep(secs: f64) {
    std::thread::sleep(Duration::from_secs_f64(secs));
}

/// 树形页的行：去掉引导线与折叠图标，空白折叠。
fn tree_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| {
            let line: String = line
                .chars()
                .map(|c| match c {
                    '┣' => '├',
                    '┗' => '└',
                    '┃' => '│',
                    '━' => '─',
                    c => c,
                })
                .collect();
            squash(&line)
        })
        .collect()
}

/// 从以 first 开头的行起取 count 行树形文字（已折叠空白、统一引导线）。
fn tree_part(text: &str, first: &str, count: usize) -> Vec<String> {
    let lines = tree_lines(text);
    let start = lines.iter().position(|l| l.starts_with(first)).unwrap_or_else(|| panic!("找不到 {first}：\n{text}"));
    lines[start..(start + count).min(lines.len())].to_vec()
}

fn lines_of(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_string).collect()
}

// ---- 挂载远程会话：线路菜单的逐段选路（e） ----

/// 线路菜单选中跳板后按 e：第一跳、第二跳、打开此路径，保存为 via:<跳板>/<首跳>/<出站>。
#[test]
fn picker_edit_jump_path() {
    let Some((t, env)) = picker_case() else { return };
    let mut p = t.open(&["session-picker"], &env_ref(&env));
    p.wait("运行中");
    p.key("down");
    p.key("r");
    let menu = p.wait("选中跳板后按 e 逐段选路");
    assert!(menu.contains("经跳板 vps"), "{menu}");
    // 不是跳板时 e 只提示
    p.key("e");
    p.wait("先选中一台跳板");
    for _ in 0..3 {
        p.key("down");
    }
    p.key("e");
    let text = p.wait("回车选择或打开 · p 测当前路径 · Esc 返回");
    let lines: Vec<String> = text.split('\n').map(|l| squash(&inside(l))).collect();
    for want in ["box-mnt · 经跳板 vps", "› ▶ 本机 → vps · 自动选路", "▶ vps → box-mnt · 系统路由", "▶ 打开此路径", "▶ 返回"]
    {
        assert!(lines.iter().any(|l| l == want), "缺少 {want}：\n{text}");
    }
    // 第一跳改为本机直连
    p.key("enter");
    let leg = p.wait("选择第一跳");
    assert!(leg.contains("本机直连"), "{leg}");
    p.key("down");
    p.key("enter");
    p.wait("本机 → vps · 本机直连");
    // 打开此路径：整个线路菜单关闭，挂载线路改为该跳板
    p.key("down");
    p.key("down");
    p.key("enter");
    p.wait("box-mnt/w2 线路改为 经跳板 vps，按 a 保存");
    assert!(!p.text().contains("回车选择或打开"));
    p.key("a");
    p.wait_timeout("已保存 ", 30.0);
    let fleet = t.fleet_toml();
    assert!(fleet.contains("routes = {\"box-mnt/w2\" = \"via:vps-a/direct/system\"}"), "{fleet}");
    // 重新打开线路菜单：当前保存的跳板标“（当前）”；逐段选路里 Esc 回到线路菜单，再 Esc 关闭
    p.key("r");
    p.wait("经跳板 vps（当前）");
    p.key("e");
    p.wait("回车选择或打开");
    p.key("escape");
    p.wait_for("回到线路菜单", |t| !t.contains("回车选择或打开") && t.contains("挂载线路"), 15.0);
    p.key("escape");
    p.wait_for("关闭线路菜单", |t| !t.contains("挂载线路"), 15.0);
    p.key("escape");
    assert_eq!(p.exited(10.0), Some(0));
}

// ---- 总览：待处理清单、健康栏、工作区入口同步、帮助与命令面板 ----

/// hc 桩：两台机器连接、一台不可达；events 的第一条是全部终端的快照；exec 失败。另有巡检、监控与残留扫描结果。
fn seed_overview(t: &BoardCase) {
    t.b.write("bin/hc", s("overview_hc"));
    let now = now();
    let patrol = json!({"at": now, "excess": [{"device": "mac-arm", "finding": "多出 docker 组", "action": "hb role check mac-arm"}]});
    t.b.write("state/patrol.json", &patrol.to_string());
    let disk = json!({"mount": "/", "total": 100_000_000_000u64, "used": 97_000_000_000u64, "free": 3_000_000_000u64});
    let monitor = json!({"at": now, "rows": [
        {"device": "mac-arm", "at": now, "checked": now, "memory_total": 100, "memory_used": 10, "disks": [disk]}]});
    t.b.write("state/monitor.json", &monitor.to_string());
    let residue = json!({"at": now, "rows": [
        {"device": "box-mnt", "alerts": ["磁盘已用 99%", "docker:volume:x 占用 2.0GB", "可回收或残留合计 2.0GB"]}]});
    t.b.write("state/residue.json", &residue.to_string());
}

fn overview_rows(text: &str) -> Vec<String> {
    table_rows(text, "事项")
}

fn overview_ready(t: &str) -> bool {
    ["还没有线路测量数据", "读取机器信息失败", "超出角色权限", "资源需要关注"].iter().all(|w| t.contains(w))
}

/// 总览页签：清单与健康栏、Enter 跳页签、y 复制行、w 检查、帮助、命令面板、拖选只复制。
#[test]
fn overview_rows_and_keys() {
    let t = BoardCase::new();
    seed_overview(&t);
    let mut p = t.open(&["board", "--tab", "overview"], &[RS, ("HERDR_ENV", "1")]);
    let text = p.wait_for("总览就绪", overview_ready, 60.0);
    assert!(text.contains("↑↓ 选择  Enter 去处理  w 检查并同步工作区入口  Esc 返回上一页"), "{text}");
    assert_eq!(overview_rows(&text), list("overview_rows"));
    let head = squash(text.split('\n').find(|l| l.contains("舰队在线")).unwrap());
    assert!(head.starts_with(s("overview_head")), "{head}");
    assert!(head.ends_with("按 g 查看总览"), "{head}");
    // y 复制当前行（Herdr 中经 OSC 52）
    p.key("y");
    p.wait("已复制当前行");
    let copied = wait_osc52(&p, 1, 5.0);
    assert_eq!(copied.last().map(String::as_str), Some("错误  mac 的 claude 在等你处理  mac-arm/t1 · /w  打开这个终端"));
    // 拖选操作提示：只复制，不跳页签
    let keys = p.find("↑↓ 选择  Enter 去处理").unwrap();
    p.drag(keys, (keys.0 + 12, keys.1), true);
    let copied = wait_osc52(&p, 2, 5.0);
    assert!(copied.last().unwrap().starts_with("↑↓ 选择  En"), "{copied:?}");
    assert!(p.text().contains("↑↓ 选择  Enter 去处理"));
    // w：本机没有 agent-rules 和 workspace-hc 角色
    p.key("w");
    p.wait("本机没有 agent-rules 和 workspace-hc 角色，不需要同步");
    // ? 帮助页
    p.key("?");
    let help = p.wait("舰队看板使用说明");
    assert!(help.contains("当前页：总览"), "{help}");
    assert!(help.contains("↑↓ 滚动  PgUp / PgDn 翻页  End 到末尾  Esc / ? 关闭"), "{help}");
    p.key("escape");
    p.wait_for("关闭帮助", |t| !t.contains("舰队看板使用说明"), 15.0);
    // 下移到“超出角色权限”，Enter 跳到机器页签
    p.key("down");
    p.key("enter");
    p.wait_for("离开总览", |t| !t.contains("↑↓ 选择  Enter 去处理"), 15.0);
    assert!(p.text().contains("设备角色"));
    // g 回到总览，Esc 返回上一个顶层页签
    p.key("g");
    p.wait("↑↓ 选择  Enter 去处理");
    p.key("escape");
    p.wait_for("返回上一页", |t| !t.contains("↑↓ 选择  Enter 去处理"), 15.0);
    p.key("g");
    p.wait("↑↓ 选择  Enter 去处理");
    // 命令面板：输入过滤后 Enter 执行 Quit
    p.send("\x10", 0.15); // Ctrl+P
    p.wait("Quit");
    p.send("quit", 0.5);
    p.key("enter");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn overview_health_bar_on_other_tabs() {
    let t = BoardCase::new();
    seed_overview(&t);
    let mut p = t.open(&["board", "--tab", "work-trees"], &[RS]);
    let head = s("overview_head");
    let text = p.wait_for(head, |t| squash(t).contains(head), 30.0);
    let lines = lines_of(&text);
    let bar = lines.iter().position(|l| l.contains("舰队在线")).unwrap();
    let tabs_row = lines.iter().position(|l| l.contains("总览") && l.contains("工作台")).unwrap();
    assert!(bar < tabs_row, "{text}");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

/// 工作区入口待同步：总览列出待同步项，w 检查后预览，Enter 确认执行同步（不删除残留）。
#[test]
fn overview_rules_sync() {
    let t = BoardCase::new();
    for (rel, content) in files("rules_files") {
        t.b.write(&rel, &content.replace("{root}", &t.b.root_str()));
    }
    let entries = t.b.home.join("entries");
    let mut p = t.open(&["board", "--tab", "overview"], &[RS]);
    let text = p.wait_timeout("工作区入口待同步：", 30.0);
    let rows = overview_rows(&text);
    let row = rows.iter().find(|r| r.contains("工作区入口待同步")).unwrap();
    assert_eq!(row, "警告 工作区入口待同步：创建 1，迁移 1 boxy/src/gamma、boxy/src/alpha Enter 预览并同步");
    // 列宽有限，说明与建议被截断。
    assert!(rows[0].starts_with("警告 待办：boxy 仍是临时控制端 能免密登录全舰队"), "{rows:?}");
    assert!(!entries.join("boxy/src/gamma/AGENTS.md").exists());
    // w：检查后直接打开预览
    p.key("w");
    let text = p.wait_timeout("同步工作区入口目录（不删除残留，不覆盖手写文件）", 30.0);
    assert!(text.contains("Enter 执行  Esc 取消"), "{text}");
    assert!(text.contains("执行步骤"), "{text}");
    let want = format!("创建 {}/boxy/src/gamma/AGENTS.md", entries.display());
    assert!(squash(&text.replace('┃', " ")).contains(&want), "{text}");
    // Esc 取消不执行
    p.key("escape");
    p.wait_for("关闭预览", |t| !t.contains("执行步骤"), 15.0);
    assert!(!entries.join("boxy/src/gamma/AGENTS.md").exists());
    // 光标移到待同步行，Enter 预览，再 Enter 执行
    let index = overview_rows(&p.text()).iter().position(|r| r.contains("工作区入口待同步")).unwrap();
    for _ in 0..index {
        p.key("down");
    }
    p.key("enter");
    p.wait("执行步骤");
    p.key("enter");
    p.wait_timeout("已同步 2 个工作区入口目录", 30.0);
    assert!(entries.join("boxy/src/gamma/AGENTS.md").exists());
    assert!(entries.join("boxy/src/alpha/AGENTS.md").exists());
    assert!(entries.join("boxy/src/kept/notes.txt").exists());
    // 同步后重新检查，待同步行消失
    p.wait_for("待同步行消失", |t| !t.contains("工作区入口待同步"), 30.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

// ---- 机器（machines） ----

fn machines_case() -> BoardCase {
    let t = BoardCase::new();
    t.b.write("bin/hc", s("machines_hc"));
    t.b.write("state/events.json", &(data()["machines_events"].to_string() + "\n"));
    t.b.write("state/inv-mac-arm.json", &(data()["machines_inv"].to_string() + "\n"));
    t
}

fn machines(t: &BoardCase, env: &[(&str, &str)]) -> Pty {
    let mut full = vec![RS];
    full.extend_from_slice(env);
    let p = t.open(&["board", "--tab", "machines"], &full);
    p.wait_timeout("vps  SSH  跳板", 30.0);
    p.wait_timeout("🟢 mac  跳板  1 个终端", 30.0);
    // 首次刷新后才把焦点交给树，稍等再发按键。
    p.settle();
    sleep(1.0);
    p
}

/// 第一次 ↓ 选中第一行（本机）。
fn first(p: &mut Pty) {
    p.key("down");
    p.wait("跳板：默认（首跳 自动选路 · 出站 系统路由）");
}

fn machines_tree(text: &str) -> Vec<String> {
    let keys = s("machines_keys");
    let lines = lines_of(text);
    let Some(start) = lines.iter().position(|l| l.contains(keys)) else { return vec![] };
    tree_lines(&lines[start + 1..].join("\n")).into_iter().take_while(|l| !l.is_empty() && !l.starts_with('─')).collect()
}

/// 机器页签：树、详情、后台终端、折叠。
#[test]
fn machines_tree_and_detail() {
    let t = machines_case();
    let mut p = machines(&t, &[]);
    let text = p.settle();
    assert!(text.contains(s("machines_keys")), "{text}");
    assert_eq!(machines_tree(&text), list("machines_tree"));
    p.key("down");
    let text = p.wait("跳板：默认（首跳 自动选路 · 出站 系统路由）");
    assert!(text.contains("herdr —  hc —  hb —"), "{text}");
    assert!(!text.contains("uv —"), "{text}");
    // 终端行：hc get 的详情
    p.key("down");
    p.key("down");
    let text = p.wait("前台：claude");
    assert!(text.contains("box-mnt/t-4  标题"), "{text}");
    assert!(text.contains("会话：claude -"), "{text}");
    // 维护中的 SSH 主机行
    for _ in 0..6 {
        p.key("down");
    }
    p.wait("ssh vps.hf");
    // . 显示后台终端
    p.key(".");
    p.wait("显示全部终端（含 hb 后台终端）");
    p.wait("待办 codex");
    // 空格折叠
    for _ in 0..12 {
        p.key_pause("up", 0.1);
    }
    p.wait("跳板：默认（首跳 自动选路 · 出站 系统路由）");
    p.key("space");
    p.wait_for("折叠本机", |t| !t.contains("└── bash"), 15.0);
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn machines_kill_and_new_agent() {
    let t = machines_case();
    let mut p = machines(&t, &[]);
    first(&mut p);
    p.key("down");
    p.key("down");
    p.wait("前台：claude");
    p.key("x");
    p.wait("已结束 box-mnt/t-4");
    assert!(t.hc_log().contains("kill box-mnt/t-4"));
    // n：在终端所在机器上新建 agent，退出看板后 attach
    p.key("n");
    p.wait("在 box-mnt 上启动：<agent> [目录]");
    p.send("codex /tmp", 0.5);
    p.key("enter");
    assert_eq!(p.exited(20.0), Some(0), "{}", p.text());
    let log = t.hc_log();
    assert!(log.contains("run --bg --json --no-parent --keep --cwd /tmp --on box-mnt"), "{log}");
    assert!(log.contains("send box-mnt/t-9 codex"), "{log}");
    assert!(log.contains("attach box-mnt/t-9"), "{log}");
}

#[test]
fn machines_confirms() {
    let t = machines_case();
    let mut p = machines(&t, &[]);
    first(&mut p);
    for _ in 0..4 {
        p.key("down");
    }
    p.wait("Darwin arm64  用户 alice");
    p.key("c");
    let text = p.wait("提权 mac-arm 为控制端");
    for step in ["1. 设置 Herdr default_shell（新窗格进入 hc）", "4. 把其他节点加入 hc machine"] {
        assert!(text.contains(step), "{text}");
    }
    p.key("escape");
    p.key("u");
    let text = p.wait("升级 mac-arm");
    assert!(text.contains("3. 重新安装 hb 并应用配置"), "{text}");
    p.key("escape");
    p.key("a");
    let text = p.wait("接入 / 更新 mac-arm");
    assert!(text.contains("[ ] 同时安装 Herdr TUI"), "{text}");
    // 看板让节点从发布仓库安装 hb，不在本机打包。
    if testing_rust() {
        assert!(text.contains("1. 安装或更新 hb（节点从发布仓库下载并校验 SHA256）"), "{text}");
    } else {
        assert!(text.contains("安装或更新 hb（本机打包 wheel 经 hc 传输）"), "{text}");
    }
    p.key("down");
    p.key("space");
    p.wait("提权为控制端：Herdr default_shell、守护进程、插件、hc 网格");
    p.key("escape");
    p.key("H");
    p.wait("已安装 herdr 0.9.5");
    // 不可用的机器只提示
    for _ in 0..3 {
        p.key("up");
    }
    p.wait("离线（hc 状态：offline）");
    p.key("a");
    p.wait("box-mnt 的信息还没取到或不可用（按 i 刷新）");
    assert!(!t.hc_log().contains("provision"));
}

/// 设置页：开关写入舰队配置并经 hc 应用。不显示 uv 版本。
#[test]
fn machines_settings_switch() {
    let t = machines_case();
    t.init_fleet_repo();
    let genv = git_env();
    let mut p = machines(&t, &env_ref(&genv));
    first(&mut p);
    for _ in 0..4 {
        p.key("down");
    }
    p.wait("Darwin arm64  用户 alice");
    p.key("enter");
    let text = p.wait("没有改动");
    assert!(text.contains("mac    Darwin arm64    用户 alice"), "{text}");
    assert!(text.contains("herdr 0.9.5  hc 1.2.0  hb 0.1.100"), "{text}");
    assert!(!text.contains("uv 0.5.0"), "{text}");
    assert!(text.contains("[-] 安装 Herdr TUI（已安装）"), "{text}");
    for _ in 0..4 {
        p.key("down");
    }
    p.key("space");
    let text = p.wait("应用后将依次执行：");
    assert!(text.contains("1. YOLO（自动免审批） → 关"), "{text}");
    p.key("a");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && !t.state_log("ops.log").contains("全部完成") {
        sleep(0.2);
    }
    assert!(t.state_log("ops.log").contains("[mac-arm] 全部完成，可以关闭"), "{}", t.state_log("ops.log"));
    // 应用后按新配置重建选项（YOLO 已关），树上也标出 YOLO 关
    p.wait("YOLO 关");
    let fleet = t.fleet_toml();
    let section = fleet.split("[nodes.mac-arm]\n").nth(1).unwrap().split("\n\n").next().unwrap();
    assert!(section.contains("yolo = false"), "{section}");
    p.key("escape");
    p.wait_for("关闭设置页", |t| !t.contains("开关（写入舰队配置"), 15.0);
}

#[test]
fn machines_drag_copy_in_herdr() {
    let t = machines_case();
    let mut p = machines(&t, &[("HERDR_ENV", "1")]);
    let before = machines_tree(&p.settle());
    let keys = p.find("↑↓ 选择  Enter 机器设置").unwrap();
    p.drag(keys, (keys.0 + 26, keys.1), true);
    let copied = wait_osc52(&p, 1, 5.0);
    assert!(copied.last().is_some_and(|c| c.starts_with("↑↓ 选择  Enter 机器设置")), "{copied:?}");
    // 跨两行拖选树：只复制，不打开设置页
    let row = p.find("🟢 mac").unwrap();
    p.drag(row, (row.0 + 8, row.1 + 1), true);
    sleep(0.8);
    assert!(p.osc52().last().unwrap().contains("mac"));
    assert!(!p.text().contains("没有改动"));
    assert_eq!(before, machines_tree(&p.settle()));
}

// ---- 机器 › 设备角色、功能对照、残留盘点 ----

fn roles_case() -> BoardCase {
    let t = BoardCase::new();
    // 最近一次残留扫描：vps-a 有一项残留、一项可回收（另有一项在用，不列出）；mac-arm 读取失败。
    let residue = json!({"at": now() - 300.0, "rows": data()["residue_rows"]});
    t.b.write("state/residue.json", &residue.to_string());
    t
}

fn roles_board(t: &BoardCase, tab: &str, env: &[(&str, &str)]) -> Pty {
    let mut full = vec![RS];
    full.extend_from_slice(env);
    let p = t.open(&["board", "--tab", tab], &full);
    p.wait_timeout(if tab == "roles-matrix" { "ctl（ctl-linux）" } else { "最近扫描：5 分钟前" }, 30.0);
    p
}

/// 表格行：去掉右侧通知与滚动条，空白折叠。
fn roles_rows(text: &str, header: &str) -> Vec<String> {
    let bars = Regex::new("[▁▂▃▄▅▆▇█▉▊▋▌▍▎▏]").unwrap();
    table_rows(text, header)
        .iter()
        .map(|row| squash(&bars.replace_all(row.split('▌').next().unwrap(), " ")))
        .filter(|row| !row.is_empty())
        .collect()
}

/// 逐格比较；列宽可能停在表头宽度、截掉超出的文字，这时期望值是前缀。
/// 屏幕右边界截断的最后一格宽度可能不同，只要求一边是另一边的前缀。
fn prefix_equal(ours: &[String], other: &[String]) -> bool {
    if ours.len() != other.len() {
        return false;
    }
    ours.iter().zip(other).all(|(a, b)| {
        let (wa, wb): (Vec<&str>, Vec<&str>) = (a.split(' ').collect(), b.split(' ').collect());
        let common = wa.len().min(wb.len()).saturating_sub(1);
        if !wa[..common].iter().zip(&wb[..common]).all(|(x, y)| x.starts_with(y) || y.starts_with(x)) {
            return false;
        }
        let (ta, tb) = (wa[common..].join(" "), wb[common..].join(" "));
        ta.starts_with(&tb) || tb.starts_with(&ta)
    })
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// 设备角色三个子页签：列、状态、详情、筛选、复制与子页签切换。
#[test]
fn roles_views() {
    let t = roles_case();
    let mut p = roles_board(&t, "roles-matrix", &[]);
    let text = p.settle();
    assert!(text.contains("↑↓ 选择  Enter 变更角色  s 只读扫描  y 复制行  Esc 返回"), "{text}");
    assert!(text.contains("设备角色  最近扫描：5 分钟前  未完成：mac"), "{text}");
    let rows = roles_rows(&text, "形态");
    let want = strs(&["ctl 电脑 主控 工作机 Docker 未扫描", "└─ box-mnt 容器 工作区 未扫描", "mac 电脑 工作机 未知", "vps VPS Docker 2"]);
    assert!(prefix_equal(&rows, &want), "{rows:?}");
    // 详情：设备信息、生效角色表与操作提示
    assert!(text.contains("ctl（ctl-linux）  电脑  接入 hb  hc ctl-linux  残留/可回收 未扫描"), "{text}");
    let lines: Vec<String> = text.split('\n').map(squash).collect();
    assert!(lines.iter().any(|l| l.starts_with("主控 声明 长期控制端 promote demote")), "{text}");
    assert!(lines.iter().any(|l| l.starts_with("密钥 随主控 持有 age 私钥")), "{text}");
    assert!(text.contains("操作：Enter 变更本设备角色"), "{text}");
    p.key("down");
    p.wait("box-mnt  容器  接入 hb");
    // 功能对照
    p.key("]");
    let text = p.wait("功能对照  最近扫描");
    assert!(text.contains("↑↓ 选择  s 只读扫描  y 复制行  Esc 返回"), "{text}");
    let rows = roles_rows(&text, "角色 ID");
    assert!(rows[0].starts_with("成员 member 有 缺 hb、hc 与节点配置"), "{}", rows[0]);
    assert!(text.contains("成员：HB 受管节点"), "{text}");
    assert!(text.contains("member  安装：有  卸载：缺"), "{text}");
    // 残留盘点：按占用排序、筛选
    p.key("]");
    let text = p.wait("残留盘点  最近扫描：5 分钟前  未完成：mac  筛选：全部");
    assert!(text.contains("Enter 展开/收起  f 分类  d 设备  t 类型  b 占用  v 风险  0 重置"), "{text}");
    assert_eq!(
        roles_rows(&text, "资源"),
        ["vps 可回收 3.9MB 1.0KB docker:image/x", "vps 残留 2.0MB exited docker:container/old 停止 30 天"]
    );
    assert!(text.contains("分类：可回收  来自角色：desktop"), "{text}");
    assert!(text.contains("这里只显示，不会删除。"), "{text}");
    p.key("f");
    let text = p.wait("筛选：残留");
    assert_eq!(roles_rows(&text, "资源"), ["vps 残留 2.0MB exited docker:container/old 停止 30 天"]);
    for _ in 0..4 {
        p.key("f");
    }
    p.wait("筛选：全部");
    // Esc 回到上一个顶层页签（工作台）
    p.key("escape");
    p.wait("代理会话");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn roles_inventory_groups_and_filters() {
    let t = BoardCase::new();
    let data = json!({"at": now() - 300.0, "rows": [
        {"device":"retired", "items":[{"device":"retired","resource":"volume:obsolete","category":"residue"}]},
        {"device":"vps-a", "items":[
            {"device":"vps-a", "category":"reclaimable","resource":"volume:db-copy","size":2097152},
            {"device":"vps-a", "category":"reclaimable","resource":"volume:db-test","size":1048576},
            {"device":"vps-a", "category":"unknown","resource":"unit:manual.service","state":"active"}
        ]}
    ]});
    t.b.write("state/residue.json", &data.to_string());
    let mut p = roles_board(&t, "roles-residue", &[("HERDR_ENV", "1")]);
    let text = p.wait("命名卷 · 2 项");
    assert!(text.contains("可回收 2 / 3.0MB") && !text.contains("obsolete") && !text.contains("db-copy"), "{text}");
    // 拖选分组只复制，不触发展开。
    let pos = p.find("命名卷").unwrap();
    p.drag(pos, (pos.0 + 7, pos.1), true);
    assert!(wait_osc52(&p, 1, 5.0).last().unwrap().contains("命名卷"));
    assert!(!p.text().contains("db-copy"));
    p.key("enter");
    p.wait("volume:db-test");
    p.key("down");
    p.wait("可能含数据");
    p.key("y");
    assert!(wait_osc52(&p, 2, 5.0).last().unwrap().contains("volume:db-copy"));
    p.key("up");
    p.key("enter");
    assert!(!p.wait("Enter 展开").contains("volume:db-copy"));
    for (key, expected) in [("d", "· vps"), ("t", "· 命名卷"), ("b", "· 报零或未知"), ("v", "· 可能含数据")] {
        p.key(key);
        p.wait(expected);
        p.key("0");
        p.wait("命名卷 · 2 项");
    }
    p.key("f");
    p.wait("无匹配项");
    p.key("0");
    p.wait("筛选：全部");
    p.key("escape");
    p.key("q");
}

#[test]
fn roles_copy_and_drag() {
    let t = roles_case();
    let mut p = roles_board(&t, "roles-residue", &[("HERDR_ENV", "1")]);
    p.wait("docker:image/x");
    p.key("y");
    let copied = wait_osc52(&p, 1, 5.0);
    assert_eq!(copied.last().map(String::as_str), Some("vps  可回收  3.9MB  1.0KB  docker:image/x"));
    // 拖选矩阵两行：只复制，不打开角色变更
    p.key("[");
    p.key("[");
    let text = p.wait("设备角色  最近扫描");
    let row = p.find("mac ").unwrap_or_else(|| panic!("{text}"));
    p.drag(row, (row.0 + 6, row.1 + 1), true);
    let copied = wait_osc52(&p, 2, 5.0);
    assert!(copied.last().unwrap().contains("mac"), "{copied:?}");
    assert!(copied.last().unwrap().contains('\n'), "{copied:?}");
    sleep(0.5);
    assert!(!p.text().contains("变更角色："));
}

#[test]
fn roles_scan() {
    // 本机是没有声明角色的 cmd-node：全部设备经 hc 读取，桩 hc 失败，扫描记为未完成。
    let t = roles_case();
    let mut p = t.open(&["board", "--tab", "roles-matrix"], &[RS, ("HB_NODE", "cmd-node")]);
    p.wait_timeout("ctl（ctl-linux）", 30.0);
    p.key("s");
    // 各设备并行扫描，“未完成”按完成先后排列。
    let text = p.wait_for("扫描完成", |t| t.contains("最近扫描：0 分钟前") && t.contains("未知"), 60.0);
    let status = text.split('\n').find(|l| l.contains("最近扫描：0 分钟前")).unwrap();
    let mut pending: Vec<&str> = status.split("未完成：").nth(1).unwrap().split_whitespace().next().unwrap().split('、').collect();
    pending.sort();
    assert_eq!(pending, ["box-mnt", "ctl", "mac", "vps"]);
    let rows = roles_rows(&text, "形态");
    assert!(prefix_equal(&rows[..1], &strs(&["ctl 电脑 主控 工作机 Docker 未知"])), "{text}");
    assert!(t.hc_log().contains("machine ls"));
}

/// 角色变更弹层：勾选、预览、两次 Enter 执行，写回 fleet.toml 并提交。
#[test]
fn roles_change() {
    if skip_without_git() {
        return;
    }
    let t = roles_case();
    t.init_fleet_repo();
    let genv = git_env();
    let mut p = roles_board(&t, "roles-matrix", &env_ref(&genv));
    p.key("down");
    p.wait("box-mnt  容器  接入 hb");
    p.key("enter");
    let text = p.wait("变更角色：box-mnt");
    assert!(text.contains("↑↓ 选择  空格 勾选  Enter 预览并确认  Esc 返回"), "{text}");
    assert!(text.contains("没有变更。空格勾选或取消角色，这里会显示预览。"), "{text}");
    let rows: Vec<String> = text.split('\n').map(|l| squash(&inside(l))).collect();
    assert!(rows.iter().any(|r| r == "[ ] 控制 主控 controller 长期控制端"), "{text}");
    assert!(rows.iter().any(|r| r == "[x] 工作 工作区 workspace 提供项目目录"), "{text}");
    // 勾选“密钥”：预览列出需要人工处理的组件
    p.key("down");
    p.key("down");
    p.key("space");
    let text = p.wait("按 Enter 准备执行，当前未修改设备");
    assert!(text.contains("box-mnt  workspace → workspace, secrets"), "{text}");
    assert!(text.contains("[需要人工处理] age 私钥"), "{text}");
    assert!(text.split('\n').any(|l| squash(&inside(l)).starts_with("[x] 控制 密钥 secrets") && l.contains("将添加")), "{text}");
    // 第一次 Enter 准备执行，移动光标取消
    p.key("enter");
    p.wait("再按一次 Enter 执行，移动光标或 Esc 取消");
    p.key("down");
    p.wait("按 Enter 准备执行，当前未修改设备");
    assert!(t.fleet_toml().contains("roles = [\"workspace\"]"));
    // 两次 Enter 执行
    p.key("enter");
    p.wait("再按一次 Enter 执行");
    p.key("enter");
    let text = p.wait_timeout("完成，声明已更新", 150.0);
    assert!(text.contains("[人工] 安装 age 私钥 需要人工处理"), "{text}");
    assert!(t.fleet_toml().contains("roles = [\"workspace\", \"secrets\"]"));
    assert_eq!(t.last_commit(), "设置 box-mnt 的角色：workspace, secrets");
    // 关闭后矩阵重读：box-mnt 的控制列出现“密钥”
    p.key("escape");
    p.wait_for("矩阵重读", |t| !t.contains("变更角色：") && t.split('\n').any(|l| squash(l).starts_with("└─ box-mnt 容器 密钥")), 15.0);
}

// ---- 会话与桌面 ----

/// 会话页的桩数据：一个虚构舰队与假 herdr（改名 herdr-fake），记账的 hc、herdr，配置仓库是 git 仓库。
fn seed_sessions(t: &BoardCase) {
    for (rel, content) in files("session_files") {
        match rel.as_str() {
            "bin/herdr" => t.b.write("bin/herdr-fake", &content),
            "bin/hc" => t.b.write("bin/hc", s("sessions_hc")),
            _ => t.b.write(&rel, &content),
        };
    }
    t.b.write("bin/herdr", s("sessions_herdr"));
    // 远端会话列表经 `hb internal herdr-sessions`：假 hc 在本机执行，hf_find 要能找到 hb 桩（放在 ~/.cargo/bin，不进 PATH）。
    crate::harness::write_exec(&t.b.root.join("home/.cargo/bin/hb"), &crate::harness::internal_hf_stub());
    t.init_fleet_repo();
}

fn seed_desktops(t: &BoardCase) {
    t.write_files(&files("svc"));
}

fn sessions_env() -> Vec<(String, String)> {
    let mut env = vec![(RS.0.to_string(), RS.1.to_string()), ("FAKE_SNAPSHOT".to_string(), s("snapshot").to_string())];
    env.extend(git_env());
    env
}

/// 会话页用例：沙盒、快照服务与环境。
fn sessions_case() -> Option<(BoardCase, SnapshotServer, Vec<(String, String)>)> {
    if skip_without_git() {
        return None;
    }
    let t = BoardCase::new();
    seed_sessions(&t);
    let server = SnapshotServer::start(&t.b);
    Some((t, server, sessions_env()))
}

fn sessions_board(t: &BoardCase, env: &[(String, String)], extra: &[(&str, &str)]) -> Pty {
    let mut full = env_ref(env);
    full.extend_from_slice(extra);
    let p = t.open(&["board", "--tab", "sessions"], &full);
    p.wait_timeout("构建", 30.0);
    p.wait_timeout("8 处失效", 30.0);
    p
}

/// 会话页：树、详情、展开、终端详情、返回上一级与显示默认会话。
#[test]
fn sessions_tree_and_detail() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[]);
    let text = p.settle();
    assert!(text.contains(s("session_keys")), "{text}");
    let want = list("session_tree");
    assert_eq!(tree_part(&text, "▼ ctl（本机）", want.len()), want);
    for _ in 0..3 {
        p.key("down");
    }
    let text = p.wait("主窗口 (main)  2 工作区  待办 1  工作 1  完成 1  空闲 1 · 原名 ctl-linux/main");
    assert!(squash(&text.replace('\n', " ")).contains("挂载：mac/开发 运行中，本机入口未同步"), "{text}");
    // 空格展开会话：工作区行
    p.key("space");
    p.wait_for("展开会话", |t| tree_lines(t).iter().any(|l| l.starts_with("│ ├── ⇢ mac/开发")), 15.0);
    let text = p.settle();
    assert!(tree_lines(&text).iter().any(|l| l == "│ ├── a 0 标签 待办 1 工作 1"), "{text}");
    // 终端行的详情经 hc get 读取
    for _ in 0..30 {
        p.key_pause("down", 0.05);
    }
    p.wait("前台：claude -c");
    assert!(p.text().contains("会话：claude -"));
    // ← 回到上一级
    p.key("left");
    p.wait_for("回到上一级", |t| !t.contains("前台：claude -c"), 15.0);
    // . 显示未运行的 default 会话
    p.key(".");
    p.wait("1/3 运行中");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn sessions_open_menu_copy() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[]);
    for _ in 0..3 {
        p.key("down");
    }
    p.key("enter");
    let text = p.wait("打开会话 main：");
    // 即使预览换行，命令尾部也仍须可见，剪贴板另外核对完整命令。
    // hb 的路径长短决定在哪里换行，可能断在词中间，所以去掉全部空白再比较。
    assert!(text.lines().map(inside).collect::<String>().split_whitespace().collect::<String>().contains("herdrmain"), "{text}");
    assert!(!text.contains("选择连接线路"), "{text}");
    assert!(text.contains("复制命令（在你想用的终端里粘贴执行）"), "{text}");
    p.key("enter");
    p.wait("（wl-copy）");
    assert_eq!(t.state_log("clipboard.txt"), shlex_join(&[&hf_bin(), "herdr", "main"]));
    // 远程会话：菜单里有选择线路，v 直接打开线路菜单
    for _ in 0..3 {
        p.key("down");
    }
    p.wait("开发 (dev)  2 工作区");
    p.key("v");
    let menu = p.wait("会话 mac-arm/dev · 本次连接线路");
    assert!(menu.contains("自动选路"), "{menu}");
    p.key("enter");
    let text = p.wait("打开会话 mac-arm/dev：");
    assert!(text.contains("--remote mac-arm.hf --session dev"), "{text}");
    assert!(text.contains("选择连接线路…"), "{text}");
    p.key("escape");
    p.wait_for("关闭菜单", |t| !t.contains("打开会话"), 15.0);
}

#[test]
fn sessions_stop_and_delete_confirm() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[]);
    for _ in 0..3 {
        p.key("down");
    }
    p.key("S");
    let text = p.wait("停止会话 main？");
    assert!(text.contains("Enter 执行  Esc 取消"), "{text}");
    assert!(text.contains("1. 停止 main 的 Herdr 服务（2 工作区  待办 1  工作 1  完成 1  空闲 1）"), "{text}");
    p.key("enter");
    p.wait_timeout("已停止 main", 20.0);
    assert!(t.state_log("herdr.log").contains("session stop main"));
    // 未运行的会话：S 只提示；d 删除带清理选项，空格取消勾选后步骤减少，Esc 取消不执行
    p.key("down");
    p.key("S");
    p.wait("work 当前未运行");
    p.key("d");
    let text = p.wait("删除会话 work？");
    assert!(text.contains("↑↓ 选择  空格 勾选  Enter 执行  Esc 取消"), "{text}");
    assert!(text.contains("[x] 同时清理 fleet.toml 中的挂载与别名引用"), "{text}");
    assert!(text.contains("2. 清理 fleet.toml 中该会话的挂载与显示别名引用"), "{text}");
    p.key("space");
    p.wait_for("取消清理", |t| !t.contains("2. 清理") && t.contains("[ ] 同时清理"), 15.0);
    p.key("escape");
    p.wait_for("关闭确认", |t| !t.contains("删除会话 work？"), 15.0);
    assert!(!t.state_log("herdr.log").contains("session delete"));
    // x：未运行的会话确认后删除存档（不清理配置引用）
    p.key("x");
    p.wait("删除会话 work？");
    assert!(p.text().contains("1. 删除已停止会话 work 的存档（工作区布局记录）"));
    p.key("enter");
    p.wait_timeout("已删除 work", 20.0);
    assert!(t.state_log("herdr.log").contains("session delete work"));
    assert!(t.fleet_toml().contains("[sessions.work]"));
}

#[test]
fn sessions_rename_and_mount() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[]);
    for _ in 0..3 {
        p.key("down");
    }
    p.key("e");
    p.wait("重命名会话（显示别名）：ctl-linux/main");
    p.wait("Enter 保存  留空恢复原名  Esc 取消（仅改 hb 显示名，不改远端原名）");
    p.send("\x7f".repeat(6), 0.3);
    p.send("甲", 0.3);
    p.key("enter");
    p.wait_timeout("已将 ctl-linux/main 的显示名设为 甲", 20.0);
    assert!(t.fleet_toml().contains("\"ctl-linux/main\" = \"甲\""));
    // 远程会话挂载到已有本机窗口 work，随后提供打开该窗口的菜单
    for _ in 0..3 {
        p.key("down");
    }
    p.wait("开发 (dev)  2 工作区");
    p.key("m");
    let text = p.wait("挂载远程会话 mac/开发 到本机窗口");
    assert!(text.contains("↑↓ 选择  Enter 确认  Esc 取消"), "{text}");
    assert!(text.contains("挂载到本机窗口：work"), "{text}");
    assert!(text.contains("+ 新建本机窗口并直接挂载…"), "{text}");
    let mut moves = 0;
    while !p.text().contains("› ▶ 挂载到本机窗口：work") {
        assert!(moves < 20, "光标到不了“挂载到本机窗口：work”：\n{}", p.text());
        p.key("down");
        moves += 1;
    }
    p.key("enter");
    p.wait_timeout("已挂载 mac-arm/dev 到本机窗口 work", 30.0);
    p.wait("留在看板");
    let fleet = t.fleet_toml();
    assert!(fleet.contains("machines = [\"mac-arm/w\", \"box-mnt/w2\", \"mac-arm/dev\"]"), "{fleet}");
    p.key("escape");
    p.wait_for("关闭菜单", |t| !t.contains("留在看板"), 15.0);
}

#[test]
fn sessions_new_agent_and_session_form() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[]);
    p.key("N");
    let text = p.wait("新建 Herdr 会话");
    assert!(text.contains("Tab 切换字段  Enter 下一步/提交  Esc 取消"), "{text}");
    assert!(text.contains("当前目标环境：ctl（本机）"), "{text}");
    p.send("a b", 0.3);
    p.key("enter");
    p.wait("会话名需为 1-64 位字母、数字或 . _ -，且不能为 default");
    p.key("escape");
    p.wait_for("关闭表单", |t| !t.contains("新建 Herdr 会话"), 15.0);
    // n：在本机新开 hc 终端敲入 agent，退出看板后 attach
    p.key("n");
    p.wait("在 本机 上启动：<agent> [目录]");
    p.send("codex", 0.3);
    p.key("enter");
    assert_eq!(p.exited(20.0), Some(0), "{}", p.text());
    let log = t.hc_log();
    assert!(Regex::new(r"run --bg --json --no-parent --keep --cwd \S+").unwrap().is_match(&log), "{log}");
    assert!(log.contains("send t-9 codex --json"), "{log}");
    assert!(log.contains("attach t-9"), "{log}");
}

#[test]
fn sessions_drag_copy() {
    let Some((t, _server, env)) = sessions_case() else { return };
    let mut p = sessions_board(&t, &env, &[("HERDR_ENV", "1")]);
    let keys = p.find("↑↓ 选择  Enter 打开").unwrap();
    p.drag(keys, (keys.0 + 20, keys.1), true);
    let copied = wait_osc52(&p, 1, 5.0);
    assert!(copied.last().is_some_and(|c| c.starts_with("↑↓ 选择  Enter 打开")), "{copied:?}");
    let row = p.find("主窗口 (main)").unwrap();
    p.drag(row, (row.0 + 6, row.1 + 1), true);
    sleep(0.8);
    assert!(p.osc52().last().unwrap().contains("主窗口"));
    assert!(!p.text().contains("打开会话"));
}

fn desktops_case() -> Option<BoardCase> {
    if skip_without_git() {
        return None;
    }
    let t = BoardCase::new();
    seed_desktops(&t);
    Some(t)
}

/// 桌面页：按位置分组的服务、生命周期状态、停止确认与执行的命令。
#[test]
fn desktops_tree_and_stop() {
    let Some(t) = desktops_case() else { return };
    let mut p = t.open(&["board", "--tab", "desktops"], &[RS]);
    p.wait_timeout("运行中 · 按需", 40.0);
    let text = p.settle();
    assert!(text.contains("↑↓ 选择  Enter 打开  v 选线路  s 启动  S 停止  R 重启"), "{text}");
    assert_eq!(tree_part(&text, "▼ ctl（本机）", 8), list("desktop_tree"));
    // 没有生命周期管理的服务：s 只提示
    for _ in 0..6 {
        p.key("down");
    }
    p.wait("普通  cmd/plain  端口 3012");
    p.key("s");
    p.wait("cmd/plain 未启用容器生命周期管理");
    // S 停止 cmd/desk：确认后经 docker stop
    p.key("up");
    p.key("up");
    p.wait("桌面  cmd/desk  端口 3010  运行中 · 按需");
    p.key("S");
    let text = p.wait("停止 cmd/desk？");
    assert!(text.contains("1. 停止对应本地转发，再停止远端 Docker 容器"), "{text}");
    p.key("enter");
    p.wait_timeout("cmd/desk：已停止", 40.0);
    assert!(t.b.read("home/docker.log").unwrap_or_default().contains("docker stop --time 20 chromium"));
    p.wait("已停止 · 按需");
    // R 重启：确认文字
    p.key("R");
    let text = p.wait("重启 cmd/desk？");
    assert!(text.contains("重启远端 Docker 容器，并等待桌面健康检查通过"), "{text}");
    p.key("escape");
    p.wait_for("关闭确认", |t| !t.contains("重启 cmd/desk？"), 15.0);
    // v 线路菜单
    p.key("v");
    let menu = p.wait("桌面 · 本次连接线路");
    assert!(menu.contains("自动选路"), "{menu}");
    p.key("escape");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

/// 在容器分组中选择桌面尺寸、修正输入，再用回车打开终端。
#[test]
fn desktops_tools_keyboard() {
    let Some(t) = desktops_case() else { return };
    let fleet = t.fleet_toml().replacen(
        "platform = \"linux\"\n\n[nodes.ctl-linux.services.chromium]",
        "platform = \"linux\"\nroles = [\"controller\"]\n\n[nodes.ctl-linux.services.chromium]",
        1,
    );
    let mut fleet = fleet.replacen("path = \"/vnc/\"", "path = \"/vnc/\"\ncontainer = \"chrome-box\"\nterminal_port = 3002", 1);
    fleet += "chrome-box = \"gate-win\"\n\n[nodes.chrome-box]\nuser = \"agent\"\nform = \"container\"\n\
              platform = \"linux\"\nparent = \"ctl-linux\"\ncontainer = \"chromium\"\nroles = [\"desktop\", \"desktop-tools\"]\n";
    t.b.write("config/fleet/fleet.toml", &fleet);
    t.b.write(OPENER, "#!/bin/sh\nprintf \"%s\\n\" \"$1\" >> \"$HOME/open.log\"\n");
    let mut p = t.open(&["board", "--tab", "desktops"], &[RS]);
    p.wait("gate-win");
    p.wait("ctl/chromium-terminal");
    for _ in 0..3 {
        p.key("down");
    }
    p.wait("f 选择分辨率后打开桌面");
    p.key("f");
    p.wait("桌面分辨率 · ctl/chromium");
    p.key("escape");
    p.wait_for("关闭菜单", |t| !t.contains("跟随窗口"), 15.0);
    p.key("f");
    p.wait("自定义");
    for _ in 0..9 {
        p.key("down");
    }
    p.key("enter");
    p.wait("Enter 打开  Esc 返回");
    p.send("1280x", 0.15);
    p.key("enter");
    p.wait("分辨率须为 auto 或宽x高");
    p.send("720", 0.15);
    p.key("enter");
    p.wait("http://127.0.0.1:3000/vnc/?hf_resolution=1280x720");
    p.key("down");
    p.wait("Enter 打开网页终端，需要此服务的终端授权");
    p.key("enter");
    p.wait("http://127.0.0.1:3002/vnc/terminal/");
    let opened = t.b.read("home/open.log").unwrap_or_default();
    assert_eq!(
        opened.lines().collect::<Vec<_>>(),
        ["http://127.0.0.1:3000/vnc/?hf_resolution=1280x720", "http://127.0.0.1:3002/vnc/terminal/"]
    );
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

/// 服务端固定尺寸的桌面：菜单不提供跟随窗口，选预设后改写尺寸文件并重启单元。
#[test]
fn desktops_server_resolution_keyboard() {
    let Some(t) = desktops_case() else { return };
    let size = t.b.write("home/size.conf", "1440 1000\n");
    let fleet = t.fleet_toml().replacen(
        "platform = \"linux\"\n\n[nodes.ctl-linux.services.chromium]",
        "platform = \"linux\"\nroles = [\"desktop-tools\"]\n\n[nodes.ctl-linux.services.chromium]",
        1,
    );
    let fleet = fleet.replacen(
        "path = \"/vnc/\"",
        &format!("path = \"/vnc/\"\nresolution_file = \"{}\"\nresolution_unit = \"screen.service\"", size.display()),
        1,
    );
    t.b.write("config/fleet/fleet.toml", &fleet);
    t.b.write(OPENER, "#!/bin/sh\nprintf \"%s\\n\" \"$1\" >> \"$HOME/open.log\"\n");
    let mut p = t.open(&["board", "--tab", "desktops"], &[RS]);
    p.wait("ctl/chromium");
    p.key("down");
    p.key("down");
    p.wait("f 选择分辨率后打开桌面");
    p.key("f");
    let menu = p.wait("自定义");
    assert!(!menu.contains("跟随窗口"), "{menu}");
    assert!(menu.contains("640 × 360"), "{menu}");
    p.key("down");
    p.key("down");
    p.key("enter");
    p.wait_timeout("远端画面已调为 960 × 540", 30.0);
    assert_eq!(std::fs::read_to_string(&size).unwrap(), "960 540\n");
    assert!(t.b.read("home/systemctl.log").unwrap_or_default().contains("systemctl --user restart screen.service"));
    assert_eq!(t.b.read("home/open.log").unwrap_or_default().lines().collect::<Vec<_>>(), ["http://127.0.0.1:3000/vnc/"]);
    // 自定义输入 auto 时在原表单提示。
    p.key("f");
    p.wait("自定义");
    for _ in 0..8 {
        p.key("down");
    }
    p.key("enter");
    p.wait("Enter 打开  Esc 返回");
    p.send("auto", 0.15);
    p.key("enter");
    p.wait("此桌面由服务端固定尺寸，请填写宽x高");
    p.key("escape");
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

// ---- 快照 ----

/// 六项共用一份快照，放在同一个测试里依次运行（并行写同一快照文件会互相覆盖）。
#[test]
fn parity() {
    let mut snap = Snapshots::open("board_a");
    let mut t = SubTests::default();
    t.run("总览", || parity_overview(&mut snap));
    t.run("机器", || parity_machines(&mut snap));
    t.run("设备角色", || parity_roles(&mut snap));
    t.run("设备角色全部行", || parity_roles_all(&mut snap));
    t.run("会话", || parity_sessions(&mut snap));
    t.run("桌面", || parity_desktops(&mut snap));
    t.finish();
    snap.finish();
}

/// 总览的行与健康栏。
fn parity_overview(snap: &mut Snapshots) {
    let t = BoardCase::new();
    seed_overview(&t);
    let p = t.open(&["board", "--tab", "overview"], &[RS]);
    p.wait_for("总览就绪", overview_ready, 60.0);
    let text = p.settle();
    let head = squash(text.split('\n').find(|l| l.contains("舰队在线")).unwrap());
    // 本机资源摘要随采样时刻变化（第一次采样完成前没有），版本号也不同，比较前抹去。
    let head = Regex::new(r"(本机 \S.*? )?hb \d+(\.\d+)+").unwrap().replace_all(&head, "hb <版本>").into_owned();
    let mut got = vec![head];
    got.extend(overview_rows(&text));
    snap.check("overview", json!(got));
}

/// 机器树与第一行（本机）的详情。
fn parity_machines(snap: &mut Snapshots) {
    let t = machines_case();
    let mut p = machines(&t, &[]);
    first(&mut p);
    let text = p.settle();
    let prefixes = ["🟢", " 🟢", "herdr", " herdr", "Linux", " Linux", "Darwin", " Darwin", "跳板：", " 跳板："];
    // 本机详情里的架构与用户名取自宿主，快照里换成占位符。
    let host = Regex::new(r"^(Linux|Darwin) \S+ 用户 \S+$").unwrap();
    let detail: Vec<String> = text
        .split('\n')
        .filter(|l| prefixes.iter().any(|x| l.starts_with(x)))
        .map(|l| host.replace(&squash(l), "$1 <架构> 用户 <用户>").into_owned())
        .collect();
    snap.check("machines", json!([machines_tree(&text), detail]));
}

/// 表格行近似相等（见 prefix_equal）时沿用快照里的行，其余逐值比较。
fn check_rows(snap: &mut Snapshots, title: &str, record: Vec<Value>, rows_at: usize, same: impl Fn(&[String], &[String]) -> bool) {
    let mut record = record;
    if !update()
        && let Some(expected) = snap.expected(title)
    {
        let to_vec = |v: &Value| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect::<Vec<_>>());
        if let (Some(ours), Some(theirs)) = (to_vec(&record[rows_at]), to_vec(&expected[rows_at]))
            && same(&ours, &theirs)
        {
            record[rows_at] = expected[rows_at].clone();
        }
    }
    snap.check(title, Value::Array(record));
}

/// 三个子页签的状态行、表格行与第一行详情。
fn parity_roles(snap: &mut Snapshots) {
    let t = roles_case();
    for (tab, header, mark) in
        [("roles-matrix", "形态", "ctl（ctl-linux）"), ("roles-map", "角色 ID", "member  安装"), ("roles-residue", "资源", "分类：可回收")]
    {
        let p = roles_board(&t, tab, &[]);
        p.wait_timeout(mark, 30.0);
        let text = p.settle();
        let status = squash(text.split('\n').find(|l| l.contains("最近扫描")).unwrap());
        let detail = squash(text.split('\n').find(|l| l.contains(mark)).unwrap().split('▌').next().unwrap());
        let record = vec![json!(status), json!(roles_rows(&text, header)), json!(detail)];
        check_rows(snap, &format!("roles {tab}"), record, 1, prefix_equal);
    }
}

/// 终端足够高时显示全部行：完整行集的行数与每行的前两格（名称与角色 ID）。
fn parity_roles_all(snap: &mut Snapshots) {
    let t = roles_case();
    for (tab, header, mark) in [("roles-map", "角色 ID", "member  安装"), ("roles-residue", "资源", "分类：可回收")] {
        let p = t.open_with(&["board", "--tab", tab], &[RS], None, false, 90);
        p.wait_timeout(mark, 30.0);
        let rows = roles_rows(&p.settle(), header);
        // 各列宽可能停在表头宽度（文字截短、可见列数也随之变化），
        // 只比较行数与每行的前两格；各格内容由 roles_views 在默认高度下比较。
        let two = |r: &String| r.split(' ').take(2).collect::<Vec<_>>().join(" ");
        let same = |a: &[String], b: &[String]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| prefix_equal(&[two(x)], &[two(y)]));
        check_rows(snap, &format!("roles all {tab}"), vec![json!(rows)], 0, same);
    }
}

/// 会话页与桌面页的树行与选中行详情。
fn screens(t: &BoardCase, tab: &str, ready: &str, first: &str, count: usize, downs: usize) -> Vec<String> {
    let env = sessions_env();
    let mut p = t.open(&["board", "--tab", tab], &env_ref(&env)[..2]);
    p.wait_timeout(ready, 40.0);
    p.settle();
    for _ in 0..downs {
        p.key("down");
    }
    let text = p.settle();
    let detail: Vec<String> = text.split('\n').filter(|l| l.contains("· 原名") || l.contains("端口 3000")).map(squash).collect();
    let mut got = tree_part(&text, first, count);
    got.extend(detail.last().cloned());
    got.iter().map(|l| t.b.normalize(l)).collect()
}

fn parity_sessions(snap: &mut Snapshots) {
    let Some((t, _server, _env)) = sessions_case() else { return };
    let got = screens(&t, "sessions", "8 处失效", "▼ ctl（本机）", list("session_tree").len(), 3);
    snap.check("sessions", json!(got));
}

fn parity_desktops(snap: &mut Snapshots) {
    let Some(t) = desktops_case() else { return };
    let got = screens(&t, "desktops", "运行中 · 按需", "▼ ctl（本机）", 8, 2);
    snap.check("desktops", json!(got));
}
