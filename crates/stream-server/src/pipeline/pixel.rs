//! `scrap::PixelBuffer` 的构造垫片。
//!
//! Windows 上 scrap 只提供 `PixelBuffer::with_BGRA`（定义在 `common/dxgi.rs`），
//! Linux 上只提供 `PixelBuffer::new(data, Pixfmt, w, h)`（定义在 `common/x11.rs`）。
//! 两边的结构体是同一个名字、同一套 `TraitPixelBuffer`，只是构造器不同，
//! 所以调用点统一走这里。

/// 用一段 BGRA 原始像素构造一帧。
#[cfg(windows)]
pub fn bgra<'a>(data: &'a [u8], width: usize, height: usize) -> scrap::PixelBuffer<'a> {
    scrap::PixelBuffer::with_BGRA(data, width, height)
}

/// 用一段 BGRA 原始像素构造一帧。
#[cfg(not(windows))]
pub fn bgra<'a>(data: &'a [u8], width: usize, height: usize) -> scrap::PixelBuffer<'a> {
    scrap::PixelBuffer::new(data, scrap::Pixfmt::BGRA, width, height)
}
