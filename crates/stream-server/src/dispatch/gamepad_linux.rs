//! Linux 虚拟手柄（空实现）
//!
//! M1 阶段：Linux 侧的**空实现**。API 与 `gamepad_win.rs` 逐项对齐，
//! 调用点零改动（用户拍板：保留 API、返回 Err/空）。M2–M5 逐块替换成真实实现。

use std::sync::Arc;

use tokio::sync::mpsc::UnboundedReceiver;

/// 一次震动请求（客户端手柄 -> 宿主手柄）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Rumble {
    pub slot: u8,
    /// 强（左、低频）马达，0..1。
    pub large: f32,
    /// 弱（右、高频）马达，0..1。
    pub small: f32,
}

/// 虚拟手柄集线器。M1 空实现：不创建任何设备，收到的 `js,*` 直接丢弃。
#[derive(Default)]
pub struct GamepadHub;

impl GamepadHub {
    /// 每个会话一个。空实现返回一个没有设备的 hub。
    pub fn spawn() -> Arc<Self> {
        Arc::new(Self)
    }

    /// 会话结束：松开所有按下的键。
    pub fn release_all(&self) {}

    /// 进程退出：销毁虚拟设备。
    pub fn shutdown(&self) {}

    /// 取走震动请求的接收端。空实现没有任何设备，所以永远没有。
    pub fn take_rumble_rx(&self) -> Option<UnboundedReceiver<Rumble>> {
        None
    }
}

impl Drop for GamepadHub {
    fn drop(&mut self) {}
}
