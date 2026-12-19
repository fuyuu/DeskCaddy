//! Win32 接入层。
//!
//! 任务 02 启用窗口宿主，任务 04 加入桌面层级，任务 07 加入正式托盘，
//! 任务 08 加入屏幕识别与坐标换算；拖放、手势和图标模块随对应任务接入。

pub(crate) mod drop_source;
pub(crate) mod drop_target;
pub(crate) mod gesture;
pub mod host;
pub(crate) mod hotkey;
pub(crate) mod icons;
pub mod layer;
pub mod monitor;
pub(crate) mod shell;
pub(crate) mod startup;
pub mod tray;
