//! hb 的扩展协议，核心与扩展共用。面向扩展作者的说明见 docs/extensions.md。
//!
//! 扩展一侧常用：
//! - [`app::Extension`]：实现需要的方法后在 main 里调用 [`app::run`]，由它按命令行分派。
//! - [`env::Env`]：核心传入的环境（配置目录、状态目录、本机节点等）与回调核心的办法。
//! - [`manifest::Manifest`]：清单。
//! - [`bundle::Tar`]：生成部署包。
//! - [`service::Stop`]：常驻服务的退出监视；[`lock::FileLock`]：任务锁。
//!
//! 核心一侧常用：[`registry`]（登记）、[`verify`]（执行前的校验与缓存）、[`exec`]（按描述符执行、限时收集输出）。

pub mod app;
pub mod bundle;
pub mod env;
pub mod exec;
pub mod lock;
pub mod manifest;
pub mod registry;
pub mod service;
pub mod verify;

pub use serde_json;

/// 核心当前的接口版本。
pub const INTERFACE: u32 = 1;
/// 核心仍支持的最低接口版本。
pub const MIN_INTERFACE: u32 = 1;

/// 设备端命令因扩展不可用而被拒绝时的退出码与标准错误标记（标记后面跟扩展名）。
/// 与“设备上的 hb 太旧”（97）区分：装 hb 解决不了缺扩展。
pub const UNAVAILABLE_CODE: i32 = 96;
pub const UNAVAILABLE_MARK: &str = "hf-ext-unavailable";
/// `hb internal --has`：有扩展登记了这个命令，但本机不可用。
pub const HAS_UNAVAILABLE: i32 = 4;

/// 可执行文件名的前缀。
pub const PREFIX: &str = "hb-x-";

/// 核心每次启动扩展时设置的环境变量。
pub mod vars {
    pub const INTERFACE: &str = "HB_EXT_INTERFACE";
    pub const NAME: &str = "HB_EXT_NAME";
    pub const NODE: &str = "HB_EXT_NODE";
    pub const CONFIG_DIR: &str = "HB_CONFIG_DIR";
    pub const STATE_DIR: &str = "HB_STATE_DIR";
    pub const HF_BIN: &str = "HB_BIN";
    pub const CORE_VERSION: &str = "HB_CORE_VERSION";
    pub const VERBOSE: &str = "HB_VERBOSE";
    /// 哪些变量是核心加的（逗号分隔），`hb launch` 据此清理。
    pub const SET: &str = "HB_EXT_SET";
    pub const RESULT: &str = "HB_EXT_RESULT";
    /// 定时任务的标准错误会逐行写进守护进程日志时为 `1`。
    pub const TICK_LOG: &str = "HB_EXT_TICK_LOG";
}

/// 扩展名：`[a-z][a-z0-9-]{0,31}`。
pub fn valid_ext_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// 命令、处理器、页签等的名字：`[a-z0-9][a-z0-9_-]*`。
pub fn valid_item_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["hello", "a", "a-1", "relay2"] {
            assert!(valid_ext_name(ok), "{ok}");
        }
        for bad in ["", "Hello", "1a", "-a", "a_b", "../x", "a/b", "a.b", &"a".repeat(33)] {
            assert!(!valid_ext_name(bad), "{bad}");
        }
        assert!(valid_item_name("0-x_y") && !valid_item_name("_x") && !valid_item_name("a b") && !valid_item_name(""));
    }
}
