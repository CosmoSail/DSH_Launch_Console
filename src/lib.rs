//! DSH Launch Console 共享库：控制核心与运行时模块。
//!
//! 同一 Cargo 包的 library target（`dsh_launch_console`），供 GUI 二进制
//! （`src/main.rs`）与后续协议适配共用。只放与界面无关的逻辑：
//! 命令模型、参数解析、执行后端、在线/离线路由、状态等待、配置与控制通道。
//!
//! 约束：
//! - 不操作终端、不退出进程（渲染、终端输出与 `process::exit` 留在二进制侧）；
//! - 不依赖 GUI（egui/eframe）；GUI 唤醒通过 [`control::Notify`] 回调注入；
//! - 只在本包内使用，不另发 crate、不新增依赖。

pub mod config;
pub mod control;
pub mod dsh;
pub mod i18n;
pub mod instances;
pub mod integration;
pub mod procs;
pub mod settings;
pub mod versions;
pub mod webui;
#[cfg(windows)]
pub mod winproc;
