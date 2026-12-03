//! Linux 任务栏隐藏（空实现）
//!
//! M1 阶段：Linux 侧的**空实现**。API 与 `taskbar_win.rs` 逐项对齐，
//! 调用点零改动（用户拍板：保留 API、返回 Err/空）。M2–M5 逐块替换成真实实现。

//! 任务是 Windows Explorer 的任务栏。Linux 上没有对应物，全部 no-op。

/// 会话期间保持任务栏隐藏的守卫。
pub struct TaskbarHide;

impl TaskbarHide {
    pub fn acquire() -> Self {
        Self
    }
}

impl Drop for TaskbarHide {
    fn drop(&mut self) {}
}

pub fn restore() {}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Snapshot {
    pub mode: &'static str,
    pub enabled: bool,
    pub active: bool,
    pub targets: usize,
    pub secondary: usize,
    pub hidden: usize,
    pub rehidings: u64,
    pub auto_hide: bool,
    pub since_unix: u64,
    pub error: Option<String>,
}

pub fn snapshot(mode: &'static str, enabled: bool) -> Snapshot {
    Snapshot {
        mode,
        enabled,
        active: false,
        targets: 0,
        secondary: 0,
        hidden: 0,
        rehidings: 0,
        auto_hide: false,
        since_unix: 0,
        error: None,
    }
}
