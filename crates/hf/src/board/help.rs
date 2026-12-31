//! 看板的帮助页与命令面板。
//!
//! - 帮助页（?）：当前页按键、通用按键、各页按键表（与各页顶部提示同源）、线路与跳板、
//!   Tailscale 授权密钥、机器状态、Agent 状态、界面符号、常用命令。↑↓/PgUp/PgDn/Home/End 滚动，Esc、q、? 关闭。
//! - 排版、滚动与命令面板在 hf-tui 的 help 里，这里只有 hb 自己的内容。

use std::sync::OnceLock;

use hf_ext_sdk::manifest::BoardHelp;
use hf_tui::help::{Block, Pages, common_keys, grid, symbols, text};
use hf_tui::tabs::Insert;

use super::tabs;

/// 各子页签的操作键。
pub const PAGE_KEYS: &[(&str, &str)] = &[
    ("overview", "↑↓ 选择  Enter 去处理（工作区入口待同步：预览后再按 Enter 执行）  w 检查并同步工作区入口  Esc 返回上一页"),
    ("sessions", "↑↓ 选择  Enter 打开  N 新建会话  m 挂载  e 重命名  s/S/R 启停重启  d 删除  v 选线路  n 新建 agent  . 默认会话  空格 折叠"),
    ("desktops", super::desktops::KEYS),
    ("work-trees", "↑↓ 选择  Enter 详情  / 搜索  c 预览清理  C 一键回收  o 批量询问  s 排序  r 采集  y 复制行  Y 复制全部  Esc 返回"),
    ("work-sessions", "↑↓ 选择  Enter 跳转或恢复  / 搜索  m 查询 MR 状态  o 批量询问  r 采集  y 复制行  Y 复制全部  Esc 返回"),
    ("machines", "↑↓ 选择  Enter 机器设置  v 选线路  a 接入/更新  c 控制端  t 临时控制端  u 升级  A 添加机器  n 新建 agent  x 结束终端"),
    ("roles-matrix", "↑↓ 选择  Enter 变更角色  s 只读扫描  y 复制行  Esc 返回"),
    ("roles-map", "↑↓ 选择  s 只读扫描  y 复制行  Esc 返回"),
    ("roles-residue", "↑↓ 选择  f 筛选  s 只读扫描  y 复制行  Esc 返回"),
    ("github", super::github::KEYS),
    ("monitor", "↑↓ 选择  Enter 重新采样当前设备  s 采样全部  y 复制行  Esc 返回"),
    ("logins", super::usage_ssh::KEYS),
    ("traffic", "↑↓ 选择  Enter 重新读取当前行  s 读取全部  y 复制行  Esc 返回"),
    ("latency", "方向键 选择  Enter 路径详情  f 筛选  a/A 准备  s/S 扫描  Esc 返回"),
    ("mesh", "↑↓ 选择  s 重新测量  y 复制行  Esc 返回"),
    ("mesh-keys", "↑↓ 选择  Enter 查看或替换 Tailscale 授权密钥  y 复制行  Y 复制全部"),
    ("subscriptions", "↑↓ 选择  a 合成发布  i 导入到设备  v 二维码  c 复制链接  t 验证  o 旧覆盖层  r 刷新  Esc 返回"),
    ("ssh-roles", "方向键 移动  Enter 查看这对角色涉及的机器  Esc 返回"),
    ("ssh-machines", "方向键 移动  Enter 机器详情  d 机器详情  Esc 返回角色矩阵或上一页"),
    ("ssh-operations", "↑↓ 选择  Enter 执行  Esc 返回"),
    ("ssh-live", "方向键 选择  Enter 查看并断开  r 刷新  Esc 返回"),
];

/// 扩展补充的内容：（子页签, 按键）与常用命令。
type Extra = (Vec<(String, String)>, Vec<BoardHelp>);
static EXTRA: OnceLock<Extra> = OnceLock::new();

/// 看板启动时登记扩展页签的按键说明与常用命令。
pub fn extend(tabs: &[Insert], commands: Vec<BoardHelp>) {
    let keys = tabs.iter().filter(|t| !t.keys.is_empty()).map(|t| (t.key.clone(), t.keys.clone())).collect();
    let _ = EXTRA.set((keys, commands));
}

fn page_keys(key: &str) -> Option<&'static str> {
    let extra = || EXTRA.get()?.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    PAGE_KEYS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).or_else(extra)
}

fn commands(extra: &[BoardHelp]) -> Block {
    let mut rows: Vec<(String, String)> = COMMANDS.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    for item in extra {
        let at = rows.iter().position(|(c, _)| *c == item.after).map_or(rows.len(), |i| i + 1);
        rows.insert(at, (item.command.clone(), item.text.clone()));
    }
    Block::Grid(rows)
}

const COMMANDS: &[(&str, &str)] = &[
    ("hb", "打开舰队看板（Herdr 中按 prefix+f）"),
    ("hb spawn [<agent>|-- 命令]", "开一个在 Herdr 和 herdr-app 中看得见的 agent 或 shell"),
    ("hb launch <agent> [参数]", "按舰队配置在当前目录启动 agent"),
    ("hb status", "列出舰队的 hc 终端"),
    ("hb status --stale", "列出可能没人用的终端，不自动清理"),
    ("hb fleet status", "查看节点和连接状态"),
    ("hb fleet inventory [机器]", "查看机器信息和工具版本"),
    ("hb role show <设备>", "查看设备的声明角色和带入的角色"),
    ("hb role check [设备]", "只读核对角色声明与实际状态"),
    ("hb role map", "查看角色、功能、组件和资源的对照"),
    ("hb role change <设备> --add|--remove 角色", "预览角色变更，加 --apply --confirm 才执行"),
    ("hb monitor", "查看各设备的 CPU、内存和磁盘占用"),
    ("hb ssh logins [设备]", "查看 SSH 登录次数与内存占用"),
    ("hb route ls [节点]", "查看连接方式和最近探测结果"),
    ("hb route probe [节点]", "测冷启动、稳定 RTT、抖动、重传和下行吞吐"),
    ("hb latency status", "查看设备连接延迟缓存与就绪状态"),
    ("hb latency best", "按稳定性和延迟列出每个目标该走的线路"),
    ("hb easytier status", "查看 EasyTier 备用组网的对端与连接方式"),
    ("hb derp status", "核对自建 DERP 服务、证书和 derpMap 登记"),
    ("hb ssh status", "查看 SSH 矩阵、密钥和隔离回执"),
    ("hb clash status", "查看各设备 Clash 与订阅状态"),
    ("hb session ls", "列出本机与远端 Herdr 会话"),
    ("hb herdr [会话]", "打开会话并载入已挂载的远程会话"),
    ("hb open [节点/服务] [--route direct|clash|tailscale 或 --via 跳板]", "按指定线路打开服务"),
    ("hb service status|start|stop|restart [节点/服务]", "查看或管理桌面容器"),
    ("hb tailscale status [机器]", "查看安装和登录状态"),
    ("hb tailscale up [机器]", "安装并登录 Tailscale"),
    ("hb skill status", "查看各 agent 的 hb、hc、herdr 手册是否齐全"),
    ("hb rules status", "查看工作区入口目录与 AGENTS.md 的差异"),
    ("hb doctor", "检查本机环境和配置"),
    ("hb --help", "列出全部命令；hb <命令> --help 查看参数"),
];

/// 帮助页的全部内容。
pub fn pages() -> Pages {
    let keys = tabs::subs().filter_map(|s| page_keys(s.key).map(|k| (s.key.to_string(), k.to_string()))).collect();
    Pages { keys, rest: rest() }
}

fn rest() -> Vec<Block> {
    let mut out = vec![common_keys()];
    out.push(Block::Text("各页按键（与各页顶部提示一致）".into(), vec![]));
    out.push(Block::Grid(tabs::subs().filter_map(|s| page_keys(s.key).map(|k| (tabs::title(s.key), k.to_string()))).collect()));
    let rdp_line = format!("RDP 桌面回车先解锁目标机物理桌面，再用 {} 连接本机转发端口。", crate::rdp::client_name());
    out.push(text(
        "线路与跳板",
        &[
            "会话、桌面和机器行按 v 打开线路菜单：Enter 确认线路，p 测选中线路，P 测全部；",
            "选中跳板后按 e 设置本次连接的两段线路。会话选好线路后可选复制命令、新终端或 herdr-app。",
            &rdp_line,
        ],
    ));
    out.push(text(
        "Tailscale 授权密钥",
        &[
            "在“网络 › 组网密钥”选中第一行按 Enter：v 显示或隐藏，y 复制，s 粘贴新密钥后回车保存。",
            "剩余天数按设置时间和配置的有效期估算。其余行是各设备的密钥状态，到期后需要重新登录。",
            "Tailscale 状态每 5 分钟更新一次。",
        ],
    ));
    out.push(Block::Text("机器状态".into(), vec![]));
    out.push(grid(&[("🟢", "绿色圆点，已连接"), ("🟡", "黄色圆点，正在连接"), ("🔴", "红色圆点，离线或需要登录"), ("🔧", "扳手，维护中"), ("⚪", "白色圆点，未加入 hc")]));
    out.push(Block::Text("Agent 状态（数字表示数量）".into(), vec![]));
    out.push(grid(&[("待办", "等待处理或确认"), ("工作", "正在执行任务"), ("完成", "任务已完成"), ("空闲", "当前空闲")]));
    out.extend(symbols());
    out.push(Block::Text("常用命令（在终端执行）".into(), vec![]));
    out.push(commands(EXTRA.get().map(|e| e.1.as_slice()).unwrap_or(&[])));
    out.push(Block::Plain(vec!["方括号里的参数可省略。用实际值替换参数名。".into(), "Tailscale 命令省略机器名时操作本机。".into()]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_content() {
        let blocks = pages().blocks("overview", &tabs::title("overview"), "");
        let text: Vec<String> = hf_tui::help::layout(&blocks, 100).into_iter().map(|(l, _)| l).collect();
        assert!(text.contains(&"当前页：总览".to_string()));
        assert!(text.iter().any(|l| l.starts_with("机器 › 设备角色") && l.contains("Enter 变更角色")));
        assert!(text.iter().any(|l| l.starts_with("hb doctor") && l.ends_with("检查本机环境和配置")));
        let extra = |command: &str, after: &str| BoardHelp { command: command.into(), text: "说明".into(), after: after.into() };
        let Block::Grid(rows) = commands(&[extra("hb 甲", "hb status"), extra("hb 乙", "没有的")]) else { panic!() };
        let at = |c: &str| rows.iter().position(|(a, _)| a == c).unwrap();
        assert_eq!((at("hb 甲"), at("hb 乙")), (at("hb status") + 1, rows.len() - 1));
        assert_eq!(PAGE_KEYS.len(), 21);
        assert!(text.iter().any(|l| l.starts_with("机器 › GitHub") && l.contains("Enter 重新检查当前设备")));
    }
}
