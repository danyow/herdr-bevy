//! 看板的两级页签：顶层用 Tab / Shift+Tab 切换，子页签用 [ ] 切换；更深一层用弹层。
//!
//! 子页签的 key 全局唯一（命令行 `--tab`、帮助和总览跳转都用它）。同一组件的多个视图用 mode 区分，
//! 例如工作台的工作树与代理会话共用一个组件。

use std::sync::OnceLock;

pub use hf_tui::tabs::{Group, SubTab, Table};
use hf_tui::tabs::sub;

pub const GROUPS: &[Group] = &[
    Group { key: "tab-overview", label: "总览", subs: &[sub("overview", "总览", "pane-overview", "")] },
    Group { key: "tab-work", label: "会话", subs: &[sub("sessions", "会话", "pane-sessions", ""), sub("desktops", "桌面", "pane-desktops", "")] },
    Group {
        key: "tab-workbench",
        label: "工作台",
        subs: &[sub("work-trees", "工作树", "pane-work", "trees"), sub("work-sessions", "代理会话", "pane-work", "sessions")],
    },
    Group {
        key: "tab-fleet",
        label: "机器",
        subs: &[
            sub("machines", "机器", "pane-machines", ""),
            sub("roles-matrix", "设备角色", "pane-roles", "matrix"),
            sub("roles-map", "功能对照", "pane-roles", "map"),
            sub("roles-residue", "残留盘点", "pane-roles", "residue"),
            sub("github", "GitHub", "pane-github", ""),
        ],
    },
    Group {
        key: "tab-usage",
        label: "用量",
        subs: &[
            sub("monitor", "资源", "pane-monitor", ""),
            sub("logins", "登录", "pane-logins", ""),
            sub("traffic", "流量", "pane-traffic", ""),
        ],
    },
    Group {
        key: "tab-network",
        label: "网络",
        subs: &[
            sub("latency", "线路", "pane-latency", ""),
            sub("mesh", "组网", "pane-mesh", ""),
            sub("mesh-keys", "组网密钥", "pane-mesh-keys", ""),
            sub("subscriptions", "订阅", "pane-subscriptions", ""),
        ],
    },
    Group {
        key: "tab-ssh",
        label: "SSH",
        subs: &[
            sub("ssh-roles", "角色矩阵", "pane-ssh", "roles"),
            sub("ssh-machines", "全部机器", "pane-ssh", "machines"),
            sub("ssh-operations", "管理操作", "pane-ssh", "operations"),
            sub("ssh-live", "实时会话", "pane-ssh", "live"),
        ],
    },
];

/// 旧的顶层页签名对应的子页签。
const ALIASES: &[(&str, &str)] = &[("roles", "roles-matrix"), ("ssh", "ssh-roles"), ("network", "subscriptions")];

/// 默认打开的顶层页签。
pub const INITIAL_GROUP: &str = "tab-work";

/// 内置的页签表。
pub const BUILTIN: Table = Table { groups: GROUPS, aliases: ALIASES, initial: INITIAL_GROUP };

static MERGED: OnceLock<&'static Table> = OnceLock::new();

/// 看板启动时登记合并了扩展页签的表，之后不再变化。
pub fn install(table: &'static Table) {
    let _ = MERGED.set(table);
}

/// 当前的页签表：没有扩展时就是内置的。
pub fn table() -> &'static Table {
    MERGED.get().copied().unwrap_or(&BUILTIN)
}

pub fn subs() -> impl Iterator<Item = &'static SubTab> {
    table().subs()
}

pub fn title(key: &str) -> String {
    table().title(key)
}

/// 组件自己切换视图后，找回对应的子页签。
pub fn sub_for(pane: &str, mode: &str) -> &'static str {
    table().sub_for(pane, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_and_title() {
        assert_eq!(BUILTIN.resolve("work-trees"), "work-trees");
        assert_eq!(BUILTIN.resolve("roles"), "roles-matrix");
        assert_eq!(BUILTIN.resolve("bogus"), "");
        assert_eq!(title("work-sessions"), "工作台 › 代理会话");
        assert_eq!(title("overview"), "总览");
        assert_eq!(sub_for("pane-work", "sessions"), "work-sessions");
        assert_eq!(title("ssh-live"), "SSH › 实时会话");
        assert_eq!(subs().count(), 21);
    }
}
