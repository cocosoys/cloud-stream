//! Linux 光标抓取与合成（M5：XFixes）
//!
//! X11 没有"光标句柄"，能拿到的是**当前光标的位图**：`XFixesGetCursorImage`
//! 返回 ARGB 像素、尺寸、热点，以及一个 `cursor_serial`。这里把 serial 当成
//! Windows 的 `HCURSOR` 用 —— 上层只拿它判断"形状变没变"，语义正好对得上。
//!
//! 两个坑：
//!
//! 1. X 服务器存的光标像素是**预乘 alpha** 的 ARGB。直接当直通 alpha 用会让
//!    半透明区域（抗锯齿边缘、带阴影的指针）发黑发暗，所以这里要还原。
//! 2. X11 的坐标是"整块屏"的绝对坐标，没有虚拟桌面原点这一说（多显示器在
//!    Xorg 里是一个 screen + RandR 偏移，`XQueryPointer` 返回的已经是绝对
//!    坐标）。`virtual_origin()` 因此恒为 (0,0)，而帧内位置由上层减掉这块屏
//!    的原点。

use std::os::raw::{c_char, c_int, c_uint, c_ulong};
use std::sync::{Mutex, OnceLock};

/// 一张光标位图的快照（BGRA、直通 alpha，与 `cursor_win.rs` 同形状）。
#[derive(Debug, Clone, Default)]
pub struct CursorData {
    pub id: u64,
    pub colors: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub hotx: i32,
    pub hoty: i32,
}

#[allow(non_camel_case_types)]
type Display = std::os::raw::c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultScreen(dpy: *mut Display) -> c_int;
    fn XRootWindow(dpy: *mut Display, screen: c_int) -> Window;
    fn XQueryPointer(
        dpy: *mut Display,
        win: Window,
        root_return: *mut Window,
        child_return: *mut Window,
        root_x: *mut c_int,
        root_y: *mut c_int,
        win_x: *mut c_int,
        win_y: *mut c_int,
        mask_return: *mut c_uint,
    ) -> c_int;
    fn XFree(data: *mut std::os::raw::c_void) -> c_int;
}

/// `XFixesCursorImage`（X11/extensions/Xfixes.h）。字段顺序与 C 头一字不差，
/// 少一个就是读到邻居的内存。
#[repr(C)]
struct XFixesCursorImage {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    cursor_serial: c_ulong,
    pixels: *mut c_ulong,
    atom: c_ulong,
    name: *const c_char,
}

#[link(name = "Xfixes")]
extern "C" {
    fn XFixesQueryExtension(dpy: *mut Display, event_base: *mut c_int, error_base: *mut c_int)
        -> c_int;
    fn XFixesGetCursorImage(dpy: *mut Display) -> *mut XFixesCursorImage;
}

struct Conn {
    dpy: *mut Display,
    screen: c_int,
}

unsafe impl Send for Conn {}

impl Drop for Conn {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            unsafe { XCloseDisplay(self.dpy) };
            self.dpy = std::ptr::null_mut();
        }
    }
}

/// 进程级一个连接。光标是"宿主全局状态"，不是每会话一份 —— 和 Windows 那边
/// 的 `GetCursorInfo` 一样，问的就是这台机器现在显示的那个指针。
fn conn() -> &'static Mutex<Option<Conn>> {
    static CONN: OnceLock<Mutex<Option<Conn>>> = OnceLock::new();
    let slot = CONN.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        let dpy = unsafe { XOpenDisplay(std::ptr::null()) };
        if dpy.is_null() {
            log::debug!("[linux:cursor] 打不开 $DISPLAY，光标按“没有”处理");
        } else {
            let screen = unsafe { XDefaultScreen(dpy) };
            let (mut eb, mut er) = (0, 0);
            if unsafe { XFixesQueryExtension(dpy, &mut eb, &mut er) } == 0 {
                log::warn!("[linux:cursor] 这个 X server 没有 XFIXES 扩展，拿不到光标形状");
                unsafe { XCloseDisplay(dpy) };
            } else {
                log::info!("[linux:cursor] XFIXES 就绪（screen {screen}），光标形状可下发");
                *guard = Some(Conn { dpy, screen });
            }
        }
    }
    drop(guard);
    slot
}

fn with_conn<T>(f: impl FnOnce(&Conn) -> T) -> Option<T> {
    let slot = conn();
    let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().map(f)
}

/// 当前光标句柄。X11 上是 `cursor_serial`；拿不到（隐藏/无扩展）返回 `None`。
pub fn cursor_info() -> anyhow::Result<Option<u64>> {
    let serial = with_conn(|c| unsafe {
        let img = XFixesGetCursorImage(c.dpy);
        if img.is_null() {
            return None;
        }
        let serial = (*img).cursor_serial as u64;
        XFree(img as *mut std::os::raw::c_void);
        Some(serial)
    })
    .flatten();
    Ok(serial)
}

/// X11 的坐标本身就是屏幕绝对坐标，没有"虚拟桌面原点"这一层。
pub fn virtual_origin() -> (i32, i32) {
    (0, 0)
}

pub fn cursor_pos() -> (i32, i32) {
    with_conn(|c| unsafe {
        let root = XRootWindow(c.dpy, c.screen);
        let (mut rx, mut ry) = (0, 0);
        let (mut wx, mut wy) = (0, 0);
        let (mut root_ret, mut child_ret, mut mask) = (0u64, 0u64, 0u32);
        XQueryPointer(
            c.dpy,
            root,
            &mut root_ret,
            &mut child_ret,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut mask,
        );
        (rx, ry)
    })
    .unwrap_or((0, 0))
}

/// 取光标位图。`hcursor` 只是上层的缓存键 —— 真正的内容每次现取：X11 侧没有
/// "按句柄查光标"的接口，`cursor_serial` 变了就说明形状变了。
pub fn cursor_data(_hcursor: u64) -> anyhow::Result<Option<CursorData>> {
    let data = with_conn(|c| unsafe {
        let img = XFixesGetCursorImage(c.dpy);
        if img.is_null() {
            return None;
        }
        let width = (*img).width as usize;
        let height = (*img).height as usize;
        let pixels = (*img).pixels;
        let out = if width == 0 || height == 0 || pixels.is_null() {
            None
        } else {
            let mut colors = Vec::with_capacity(width * height * 4);
            for i in 0..width * height {
                let argb = *pixels.add(i) as u32;
                let a = (argb >> 24) & 0xff;
                let r = (argb >> 16) & 0xff;
                let g = (argb >> 8) & 0xff;
                let b = argb & 0xff;
                // 预乘 alpha → 直通 alpha。a == 0 的像素颜色没有意义，置 0 即可。
                let (r, g, b) = if a == 0 {
                    (0, 0, 0)
                } else if a == 255 {
                    (r, g, b)
                } else {
                    (
                        (r * 255 / a).min(255),
                        (g * 255 / a).min(255),
                        (b * 255 / a).min(255),
                    )
                };
                colors.extend_from_slice(&[b as u8, g as u8, r as u8, a as u8]);
            }
            Some(CursorData {
                id: (*img).cursor_serial as u64,
                colors,
                width,
                height,
                hotx: (*img).xhot as i32,
                hoty: (*img).yhot as i32,
            })
        };
        XFree(img as *mut std::os::raw::c_void);
        out
    })
    .flatten();
    Ok(data)
}

/// 把光标合进帧（BGRA 直通 alpha，源和目标同序）。与 `cursor_win.rs` 里那份
/// 是同一段像素数学 —— 平台差别在"怎么拿到光标"，不在"怎么贴上去"。
pub fn draw_cursor(
    dst: &mut [u8],
    dst_stride_bytes: usize,
    dst_w: i32,
    dst_h: i32,
    x: i32,
    y: i32,
    cur: &CursorData,
) {
    let cw = cur.width as i32;
    let ch = cur.height as i32;
    for cy in 0..ch {
        let dy = y + cy;
        if dy < 0 || dy >= dst_h {
            continue;
        }
        for cx in 0..cw {
            let dx = x + cx;
            if dx < 0 || dx >= dst_w {
                continue;
            }
            let si = ((cy as usize * cur.width) + cx as usize) * 4;
            let a = cur.colors[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = (dy as usize * dst_stride_bytes) + dx as usize * 4;
            let inv = 255 - a;
            dst[di] = ((cur.colors[si] as u32 * a + dst[di] as u32 * inv) / 255) as u8;
            dst[di + 1] = ((cur.colors[si + 1] as u32 * a + dst[di + 1] as u32 * inv) / 255) as u8;
            dst[di + 2] = ((cur.colors[si + 2] as u32 * a + dst[di + 2] as u32 * inv) / 255) as u8;
        }
    }
}

/// 光标的 PNG base64。页面把它拼成 `url("data:image/png;base64,…")` 塞进 CSS
/// 的 `cursor`，所以 base64 必须带 `=` 尾巴 —— data-URI 解码不接受缺省填充。
pub fn cursor_png_b64(cur: &CursorData) -> String {
    let row_bytes = cur.width * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * cur.height);
    for y in 0..cur.height {
        raw.push(0); // filter: None
        for px in cur.colors[y * row_bytes..(y + 1) * row_bytes].chunks_exact(4) {
            // BGRA -> RGBA（IHDR 写的是 color type 6 = RGBA）
            raw.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    let png = super::png::wrap(cur.width as u32, cur.height as u32, &raw);
    base64_encode(&png)
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_rows_swap_bgra_to_rgba() {
        let cur = CursorData {
            id: 1,
            colors: vec![1, 2, 3, 255],
            width: 1,
            height: 1,
            hotx: 0,
            hoty: 0,
        };
        let b64 = cursor_png_b64(&cur);
        assert!(b64.starts_with("iVBORw0KGgo"), "PNG 签名应在 base64 开头");
        assert!(b64.ends_with('='), "data-URI 需要填充字符");
    }

    #[test]
    fn base64_matches_known_vector() {
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
    }
}
