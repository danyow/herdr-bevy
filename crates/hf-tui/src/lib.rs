//! hb 看板的界面库，核心与扩展共用。
//!
//! - `app`：图层栈与事件循环（Host）、两级页签的看板外框（Board）、通用弹层（文字、菜单）与后台任务。
//! - `ui`：可选中的表格、文字框、菜单、输入框与按显示宽度截断补齐。
//! - `forms`：确认、短表单与勾选列表弹层。
//! - `tree`：可选中的树。
//! - `select`：拖选复制，复用 Herdr 的剪贴板逻辑（OSC 52 与 `[ui].copy_on_select`）。
//! - `tabs`：运行时合并的页签表。
//! - `help`：帮助页与命令面板的外壳，内容由调用方提供。
//! - `control`：核心与扩展之间的看板控制通道（消息格式与收发）。
//! - `ext`：扩展一侧的页签程序，常驻、按控制通道接管和交还终端。
//!
//! 界面规则：不提供按钮，全部操作由写明的按键触发；屏幕上的文字都能拖选复制。

pub mod app;
pub mod control;
pub mod ext;
pub mod forms;
mod hangup;
pub mod help;
pub mod select;
pub mod tabs;
pub mod tree;
pub mod ui;

/// ratatui 由本库重导出，扩展不必自己对齐版本。
pub use ratatui;
