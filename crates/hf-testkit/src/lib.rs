//! 约定测试的公共设施，核心（crates/hf/tests/contract）与扩展的测试共用。
//!
//! 扩展的用法：把 hf-testkit 写进 dev-dependencies，在集成测试的根文件里写
//! `use hf_testkit::{ext, harness, ptyscreen};`，其余模块照核心的写法用 `crate::harness::…`。
//! 从核心搬过去的用例不用改引用。金样、快照和用例数据放在扩展自己的 `tests/contract/` 下，
//! 虚构的舰队配置（fixture）自己没有时用核心的那份。被测的核心见 [`harness::hf_bin`]。

pub mod attach;
#[cfg(target_os = "macos")]
mod confine;
pub mod ext;
pub mod harness;
pub mod plain;
pub mod ptyscreen;
