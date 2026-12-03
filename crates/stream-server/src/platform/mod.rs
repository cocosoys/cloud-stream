//! Platform identity and host metrics for the stage1 stream server.

pub mod default_mic;
// 运行时动态库自检（`--ops deps`）。Linux 上是 ELF 的 DT_NEEDED + loader 搜索
// 路径；Windows 上这段逻辑不参与（依赖随包内 DLL 分发），但模块本身是纯 std，
// 不需要按平台切开。
pub mod deps;
pub mod host;
// 双平台切开（M1）：Windows 实现原样保留在 hwenc_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "hwenc_win.rs"]
pub mod hwenc;
#[cfg(not(windows))]
#[path = "hwenc_linux.rs"]
pub mod hwenc;
pub mod sysinfo;
// 双平台切开（M1）：Windows 实现原样保留在 taskbar_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "taskbar_win.rs"]
pub mod taskbar;
#[cfg(not(windows))]
#[path = "taskbar_linux.rs"]
pub mod taskbar;
pub mod virtual_mic;

pub use host::node_name;
pub use sysinfo::{HostSample, Sampler};
