//! Linux 宿主 UI 旋钮（空实现）
//!
//! M1 阶段：Linux 侧的**空实现**。API 与 `hostui_win.rs` 逐项对齐，
//! 调用点零改动（用户拍板：保留 API、返回 Err/空）。M2–M5 逐块替换成真实实现。

//! DPI / 指针加速 / 指针 pin 都是 Windows 的宿主概念。Linux 上保留全部
//! API 以便调用点零改动，但查询一律返回 `None`、写入一律返回 `Err`。

/// 基准 DPI（Windows 速度步 10 的位置）。
pub const BASE_DPI: u32 = 400;
/// 1:1 指针映射对应的速度步。
pub const UNIT_SPEED: u8 = 10;
/// 指针加速的六档数值：`[0]` 慢档、`[1]` 快档、`[2]` 是否启用。
pub type Accel = [i32; 3];
pub const ACCEL_T1: usize = 0;
pub const ACCEL_T2: usize = 1;
pub const ACCEL_SWITCH: usize = 2;

/// Windows 的 20 个指针速度步，步 10 正好是 [`BASE_DPI`]。
const SPEED_DPI: [u32; 20] = [
    13, 25, 50, 100, 150, 200, 250, 300, 350, 400, 450, 500, 600, 700, 800, 900, 1000, 1100, 1200,
    1400,
];

/// 面板的缩放档位（DPI，按 96 基准换算百分比）。
pub const SCALE_DPI: [u32; 8] = [96, 120, 144, 168, 192, 216, 240, 288];

/// 一次指针 DPI 变更的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedMouse {
    pub requested: u32,
    pub applied: u32,
    pub speed: u8,
    pub exact: bool,
    pub strategy: &'static str,
}

/// 一次 UI 缩放变更的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedScale {
    pub requested: u32,
    pub applied: u32,
    pub strategy: &'static str,
    pub exact: bool,
}

/// 一次指针 pin 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedPin {
    pub speed: u8,
    pub accel: bool,
    pub strategy: &'static str,
}

/// 最接近 `dpi` 的速度步。
pub fn speed_for_dpi(dpi: u32) -> u8 {
    let mut best = 0usize;
    let mut best_gap = u32::MAX;
    for (index, candidate) in SPEED_DPI.iter().enumerate() {
        let gap = candidate.abs_diff(dpi);
        if gap < best_gap {
            best_gap = gap;
            best = index;
        }
    }
    (best + 1) as u8
}

/// 某个速度步对应的 DPI。
pub fn dpi_for_speed(speed: u32) -> u32 {
    let index = speed.clamp(1, SPEED_DPI.len() as u32) as usize - 1;
    SPEED_DPI[index]
}

/// 最接近 `dpi` 的缩放档位。
pub fn nearest_scale_dpi(dpi: u32) -> u32 {
    SCALE_DPI
        .iter()
        .copied()
        .min_by_key(|candidate| candidate.abs_diff(dpi))
        .unwrap_or(96)
}

/// 全部速度步，慢到快。
pub fn speed_steps_dpi() -> [u32; 20] {
    SPEED_DPI
}

pub fn current_speed() -> Option<u8> {
    None
}

pub fn current_mouse_dpi() -> Option<u32> {
    None
}

pub fn current_accel() -> Option<Accel> {
    None
}

pub fn accel_on() -> Option<bool> {
    None
}

pub fn apply_mouse_dpi(_dpi: u32) -> Result<AppliedMouse, String> {
    Err("Linux 上不支持设置宿主指针 DPI".to_owned())
}

pub fn pin_pointer() -> Result<AppliedPin, String> {
    Err("Linux 上不支持把宿主指针固定为 1:1".to_owned())
}

pub fn unpin_pointer() -> Result<(), String> {
    Err("Linux 上不支持把宿主指针固定为 1:1".to_owned())
}

pub fn pointer_pinned() -> bool {
    false
}

pub fn current_scale_dpi() -> Option<u32> {
    None
}

pub fn apply_scale(_dpi: u32) -> Result<AppliedScale, String> {
    Err("Linux 上不支持修改宿主 UI 缩放".to_owned())
}
