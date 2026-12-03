//! Linux 显示模式（空实现）
//!
//! M1 阶段：Linux 侧的**空实现**。API 与 `display_win.rs` 逐项对齐，
//! 调用点零改动（用户拍板：保留 API、返回 Err/空）。M2–M5 逐块替换成真实实现。

/// 一次显示模式变更的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Applied {
    /// 客户端请求的分辨率。
    pub requested: (u32, u32),
    /// 实际生效的分辨率。
    pub applied: (u32, u32),
    /// 落到这一档的策略（Windows 上会是 absolute/relative/already 之类）。
    pub strategy: &'static str,
    /// `applied == requested`。
    pub exact: bool,
}

/// 当前显示分辨率。X11 下这里最终应该读 `XRRGetScreenResources`，
/// M1 先返回 `None`，调用点各自会走「拿不到就用会话尺寸」的分支。
pub fn current() -> Option<(u32, u32)> {
    None
}

/// 切换宿主显示模式。Linux 上不支持，明确报错而不是假装成功。
pub fn apply(_width: u32, _height: u32) -> Result<Applied, String> {
    Err("Linux 上不支持切换宿主显示模式".to_owned())
}

/// 还原显示模式。没有改过，所以没有可还原的。
pub fn restore() -> Result<(u32, u32), String> {
    Err("Linux 上不支持切换宿主显示模式".to_owned())
}
