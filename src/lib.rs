//! DeskCaddy 库入口。
//! 按任务逐步接入：隔离路径、状态模型、窗口宿主与 UI 合成层。

pub mod backup;
mod db;
pub mod links;
pub mod model;
pub mod restore;
mod restore_target;
pub mod session;
pub mod store;
pub mod transfer;
pub mod ui;
mod vault;
pub mod win;
mod witchdrawer;
