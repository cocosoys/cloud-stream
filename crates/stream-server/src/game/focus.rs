//! Linux 侧的游戏窗口管理（补"没有窗口管理器"的窟窿）
//!
//! Windows 上这件事由系统兜：`SetForegroundWindow` + `FindWindow`，谁先起来谁拿焦点。
//! Linux 的云机镜像里**没有窗口管理器**（Xvfb 就是个裸 X server），于是：
//!
//! 1. 新映射的顶层窗口不会自动拿到输入焦点，焦点停在 `PointerRoot`；
//! 2. MC 1.12.2 丢焦点会立刻自己暂停并弹出 `Game Menu`，而键盘事件按
//!    `PointerRoot` 的规则跟着指针走 —— 表现就是"点得动菜单、进了世界什么都不动"。
//!
//! 所以这里起一个**看守线程**：每秒看一眼"现在焦点在谁身上"，只要不是游戏窗口，
//! 就 `XSetInputFocus` 过去。为什么是轮询而不是事件驱动：`FocusIn` 事件要先
//! `XSelectInput` 订阅到具体窗口上，而这个窗口是 JVM 建的、随时可能换 id；
//! 1 Hz 的 `XGetInputFocus` 开销可以忽略，换来的是"任何时刻焦点都在游戏上"。
//!
//! 只做两件事，都不改窗口属性：`XRaiseWindow`（压住别的窗口）+ `XSetInputFocus`。
//! 不动 `WM_STATE`、不发 `ClientMessage` —— 没有窗管，发了也没人收。

#![cfg(not(windows))]

use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[allow(non_camel_case_types)]
type Display = c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;

const REVERT_TO_POINTER_ROOT: c_int = 1;
const CURRENT_TIME: c_ulong = 0;
const IS_VIEWABLE: c_int = 2;

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultRootWindow(dpy: *mut Display) -> Window;
    fn XQueryTree(
        dpy: *mut Display,
        w: Window,
        root: *mut Window,
        parent: *mut Window,
        children: *mut *mut Window,
        nchildren: *mut u32,
    ) -> c_int;
    fn XFetchName(dpy: *mut Display, w: Window, name: *mut *mut c_char) -> c_int;
    fn XFree(data: *mut c_void) -> c_int;
    fn XSetInputFocus(dpy: *mut Display, w: Window, revert_to: c_int, time: c_ulong) -> c_int;
    fn XRaiseWindow(dpy: *mut Display, w: Window) -> c_int;
    fn XGetInputFocus(dpy: *mut Display, focus: *mut Window, revert_to: *mut c_int) -> c_int;
    fn XGetWindowAttributes(dpy: *mut Display, w: Window, attrs: *mut XWindowAttributes) -> c_int;
    fn XFlush(dpy: *mut Display) -> c_int;
}

/// `XWindowAttributes` 的**前 9 个字段**（`x, y, width, height, border_width,
/// depth, visual, root, class`）在 Xlib 各版本里布局稳定，后面的字段对本模块
/// 没用；只声明到 `map_state` 之后不再读，避免为一个字段复制整份结构体。
#[repr(C)]
struct XWindowAttributes {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border_width: c_int,
    depth: c_int,
    visual: *mut c_void,
    root: Window,
    class: c_int,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    backing_planes: c_ulong,
    backing_pixel: c_ulong,
    save_under: c_int,
    colormap: c_ulong,
    map_installed: c_int,
    map_state: c_int,
    all_event_masks: c_long_mask,
    your_event_mask: c_long_mask,
    do_not_propagate_mask: c_long_mask,
    override_redirect: c_int,
    screen: *mut c_void,
}
#[allow(non_camel_case_types)]
type c_long_mask = std::os::raw::c_long;

/// 一个正在跑的看守。
pub struct Keeper {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Keeper {
    /// 停掉看守（不 join 很久：线程最多睡 1 s）。
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 按窗口名找顶层窗口（子串匹配，忽略大小写差异：这里只比前缀 `Minecraft`）。
fn find_toplevel(dpy: *mut Display, parent: Window, pat: &str) -> Option<Window> {
    unsafe {
        let mut root: Window = 0;
        let mut parent_out: Window = 0;
        let mut kids: *mut Window = std::ptr::null_mut();
        let mut n: u32 = 0;
        if XQueryTree(dpy, parent, &mut root, &mut parent_out, &mut kids, &mut n) == 0 {
            return None;
        }
        let mut found = None;
        for i in 0..n as usize {
            let w = *kids.add(i);
            let mut name: *mut c_char = std::ptr::null_mut();
            if XFetchName(dpy, w, &mut name) != 0 && !name.is_null() {
                let s = std::ffi::CStr::from_ptr(name).to_string_lossy().into_owned();
                XFree(name as *mut c_void);
                if s.contains(pat) {
                    found = Some(w);
                    break;
                }
            }
            // 一层就够：JVM 的顶层窗口直接挂在 root 下（没有窗管的 reparent）。
            if found.is_none() {
                if let Some(inner) = find_toplevel(dpy, w, pat) {
                    found = Some(inner);
                }
            }
        }
        if !kids.is_null() {
            XFree(kids as *mut c_void);
        }
        found
    }
}

/// 起一个看守：只认名字里带 `name_hint` 的窗口，把焦点钉在它身上。
pub fn watch(name_hint: &'static str) -> Keeper {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = thread::spawn(move || unsafe {
        let dpy = XOpenDisplay(std::ptr::null());
        if dpy.is_null() {
            log::warn!("game: X11 连不上，窗口焦点看守没起来（DISPLAY 未设置？）");
            return;
        }
        let root = XDefaultRootWindow(dpy);
        let mut focused_once = false;
        while !flag.load(Ordering::Relaxed) {
            if let Some(win) = find_toplevel(dpy, root, name_hint) {
                let mut attrs: XWindowAttributes = std::mem::zeroed();
                let viewable =
                    XGetWindowAttributes(dpy, win, &mut attrs) != 0 && attrs.map_state == IS_VIEWABLE;
                if viewable {
                    let mut cur: Window = 0;
                    let mut rev: c_int = 0;
                    XGetInputFocus(dpy, &mut cur, &mut rev);
                    if cur != win {
                        XRaiseWindow(dpy, win);
                        XSetInputFocus(dpy, win, REVERT_TO_POINTER_ROOT, CURRENT_TIME);
                        XFlush(dpy);
                        if !focused_once {
                            log::info!("game: 焦点已钉到游戏窗口 0x{win:x}");
                            focused_once = true;
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(1000));
        }
        XCloseDisplay(dpy);
        log::info!("game: 窗口焦点看守已停");
    });
    Keeper {
        stop,
        handle: Some(handle),
    }
}
