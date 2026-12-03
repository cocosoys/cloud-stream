//! Host identity helpers for the `stream_info` snapshot.
//!
//! `encode_node` surfaces the Windows computer name the panel shows beside the
//! encoder row; the capture backend short name is chosen together with the
//! capturer in `pipeline::capture`.

/// Computer name for `stream_info.encode_node`. Windows `COMPUTERNAME` first,
/// POSIX `HOSTNAME` second; falls back to an empty string rather than calling
/// the deprecated `whoami::hostname()` (it returns `String`, not `Option`).
pub fn node_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

/// Short backend label written into `stream_info.capture`. The GDI path is the
/// DXGI recovery fallback, not a separate capturer kind in stage1. Wired to the
/// real backend report in #37; kept available until then.
///
/// Linux 上这个字段是 `x11`：面板拿它区分「DXGI / GDI / X11」三种采集路径，
/// 双平台之后如果 Linux 仍报 `dxgi`，排障的人会去查一个这台机器上根本不
/// 存在的后端。
#[cfg(windows)]
pub fn capture_backend_name(is_gdi: bool) -> &'static str {
    if is_gdi {
        "gdi"
    } else {
        "dxgi"
    }
}

#[cfg(not(windows))]
pub fn capture_backend_name(_is_gdi: bool) -> &'static str {
    "x11"
}

/// `stream_info.backend` 的平台名。前端拿它决定「这台机器有没有 GDI / HDR /
/// hostui 这些 Windows 专有块」，硬编码 `windows` 会让 Linux 会话在面板里
/// 显示一排点了没反应的 Windows 开关。
#[cfg(windows)]
pub const HOST_BACKEND: &str = "windows";
#[cfg(not(windows))]
pub const HOST_BACKEND: &str = "linux";
