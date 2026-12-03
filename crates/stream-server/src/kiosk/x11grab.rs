//! Linux 的 kiosk 落地：`XGrabKeyboard` + `XGrabPointer` + 事件过滤
//!
//! ## 为什么必须是"抓整块键盘 + 回放"
//!
//! 第一版试过 `XGrabKey(键位, AnyModifier)` 这种被动抓取，两个问题：
//!
//! 1. **误伤**：`Esc`、`Tab`、`F4` 也被一并吞掉 —— 玩家按 `Esc` 出不来暂停菜单、
//!    按 `Tab` 看不到玩家列表，云游戏里等于废了；
//! 2. **漏网**：只能枚举已知组合，`Super+<任意键>`、`Ctrl+Alt+<F1..F12>` 抓不全。
//!
//! 正确做法是 kiosk 的标准姿势：**主动抓整块键盘**（`XGrabKeyboard`），进入自己的
//! 事件泵逐条判定：
//!
//! * 命中危险组合（[`judge`]）→ **吞掉**（不回放，事件就此消失）；
//! * 其余按键 → `XAllowEvents(ReplayKeyboard)`：X 服务器把这条事件**当作没被
//!   抓过**，重新投递给本来该收到它的客户（游戏窗口）。
//!
//! 也就是说"抓"在这里是筛子，不是截流。不回放的话，服务端自己 XTest 注入的按键
//! 也会停在抓取者手里，游戏一个字都收不到（2026-12-03 沙箱实测过这个坑）。
//!
//! ## 指针：抓 + 回放按键，移动交给游戏自己轮询
//!
//! `XGrabPointer` 同样会截流，指针事件分两类处理：
//!
//! * `ButtonPress` / `ButtonRelease` → `XAllowEvents(ReplayPointer)`，点击照常到游戏
//!   （`ReplayPointer` 只在按键事件上合法）；
//! * `MotionNotify` → **丢弃**。MC（LWJGL2）算转角靠每帧 `XQueryPointer` 的差值 ——
//!   那是查询，不受抓取影响；指针位置照样被 XTest 改，游戏照样读得到。
//!
//! `confine_to` 设成游戏窗口：指针被关在窗口内，这就是 kiosk 要的"锁指针"；
//! 找不到窗口时退回 root（抓取仍生效，只是没有边界约束）。
//!
//! ## 连接必须活到解锁
//!
//! 抓取属于客户端连接，连接一断就没了。所以这里起专用线程持有自己的 `Display*`；
//! [`release`] 只置停止位，线程退出时撤抓、关连接。

#![cfg(not(windows))]

use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use super::guard::{chord_of_keysym, judge, Mods};

#[allow(non_camel_case_types)]
type Display = c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;
#[allow(non_camel_case_types)]
type c_long = std::os::raw::c_long;

// GRAB_MODE_SYNC 保留给 `XGrabKeyboard` 的其他模式说明（当前不用）
#[allow(dead_code)]
const GRAB_MODE_SYNC: c_int = 0;
const GRAB_MODE_ASYNC: c_int = 1;
const CURRENT_TIME: c_ulong = 0;
const REVERT_TO_POINTER_ROOT: c_int = 1;
const IS_VIEWABLE: c_int = 2;
/** `XAllowEvents` 的 event_mode。**数值必须对得上 X11 的 `X.h`**：
 * `AsyncKeyboard=3`、`SyncKeyboard=4`、`ReplayKeyboard=5`；指针侧
 * `AsyncPointer=0`、`SyncPointer=1`、`ReplayPointer=2`。
 * 早前把 ReplayKeyboard 写成 2（那是 ReplayPointer），键盘回放静默失效、
 * 游戏收不到任何按键 —— 这一条踩过。 */
const SYNC_KEYBOARD: c_int = 4;
const REPLAY_KEYBOARD: c_int = 5;
const REPLAY_POINTER: c_int = 2;

/// X 事件类型号（`X.h` 的常量值，跨版本稳定）。
const KEY_PRESS: c_int = 2;
const KEY_RELEASE: c_int = 3;
const BUTTON_PRESS: c_int = 4;
const BUTTON_RELEASE: c_int = 5;
const MOTION_NOTIFY: c_int = 6;

/// 修饰键位（`X.h` 的 mask 值）。
const SHIFT_MASK: c_uint = 1 << 0;
const LOCK_MASK: c_uint = 1 << 1;
const CONTROL_MASK: c_uint = 1 << 2;
const MOD1_MASK: c_uint = 1 << 3;
const MOD4_MASK: c_uint = 1 << 6;

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultRootWindow(dpy: *mut Display) -> Window;
    fn XGrabKeyboard(
        dpy: *mut Display,
        grab_window: Window,
        owner_events: c_int,
        pointer_mode: c_int,
        keyboard_mode: c_int,
        time: c_ulong,
    ) -> c_int;
    fn XUngrabKeyboard(dpy: *mut Display, time: c_ulong) -> c_int;
    fn XGrabPointer(
        dpy: *mut Display,
        grab_window: Window,
        owner_events: c_int,
        event_mask: c_uint,
        pointer_mode: c_int,
        keyboard_mode: c_int,
        confine_to: Window,
        cursor: Window,
        time: c_ulong,
    ) -> c_int;
    fn XUngrabPointer(dpy: *mut Display, time: c_ulong) -> c_int;
    fn XAllowEvents(dpy: *mut Display, event_mode: c_int, time: c_ulong) -> c_int;
    fn XTestFakeKeyEvent(dpy: *mut Display, keycode: c_uint, is_press: c_int, delay: c_ulong) -> c_int;
    fn XSendEvent(
        dpy: *mut Display,
        window: Window,
        propagate: c_int,
        event_mask: c_long,
        event: *mut XEvent,
    ) -> c_int;
    fn XPending(dpy: *mut Display) -> c_int;
    fn XNextEvent(dpy: *mut Display, event: *mut XEvent) -> c_int;
    fn XSync(dpy: *mut Display, discard: c_int) -> c_int;
    fn XQueryTree(
        dpy: *mut Display,
        w: Window,
        root: *mut Window,
        parent: *mut Window,
        children: *mut *mut Window,
        nchildren: *mut u32,
    ) -> c_int;
    fn XFetchName(dpy: *mut Display, w: Window, name: *mut *mut c_char) -> c_int;
    fn XGetWindowAttributes(dpy: *mut Display, w: Window, attrs: *mut XWindowAttributes) -> c_int;
    fn XSetInputFocus(dpy: *mut Display, w: Window, revert_to: c_int, time: c_ulong) -> c_int;
    fn XRaiseWindow(dpy: *mut Display, w: Window) -> c_int;
    fn XFree(data: *mut c_void) -> c_int;
    fn XLookupKeysym(event: *mut XKeyEvent, index: c_int) -> c_ulong;
    fn XSetErrorHandler(
        handler: Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>,
    ) -> Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>;
}

/// `XEvent` 在 Xlib 里是 24 个 long 的联合体。
#[repr(C)]
struct XEvent {
    pad: [c_long; 24],
}

#[repr(C)]
struct XKeyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: c_ulong,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    keycode: c_uint,
    same_screen: c_int,
}

#[repr(C)]
struct XErrorEvent {
    type_: c_int,
    display: *mut Display,
    resourceid: c_ulong,
    serial: c_ulong,
    error_code: u8,
    request_code: u8,
    minor_code: u8,
}

/// `XWindowAttributes` 的前 9 个字段够用（只看 `map_state`）。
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
    all_event_masks: c_long,
    your_event_mask: c_long,
    do_not_propagate_mask: c_long,
    override_redirect: c_int,
    screen: *mut c_void,
}

/// 一次抓取会话。
struct Grabber {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

static ACTIVE: OnceLock<Mutex<Option<Grabber>>> = OnceLock::new();

/// 指针是否要"锁"（页面发了 `p,1`）。
///
/// **只在锁定态抓指针。** 指针抓取会截流 `ButtonPress`，而 MC 的界面（标题屏、
/// 世界选择）靠事件拿点击，回放（`ReplayPointer`）在沙箱里实测不生效 —— 于是
/// 菜单点不动。锁定态不用事件：LWJGL2 每帧 `XQueryPointer` 轮询按键掩码，
/// 查询不受抓取影响，所以抓指针只在锁定态做，既满足"锁指针"又不伤菜单点击。
static POINTER_LOCK: AtomicBool = AtomicBool::new(false);

/// 页面进/出指针锁定。由输入路径调用。
pub fn set_pointer_lock(on: bool) {
    POINTER_LOCK.store(on, Ordering::Relaxed);
}

fn active() -> &'static Mutex<Option<Grabber>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

unsafe extern "C" fn quiet_errors(_dpy: *mut Display, ev: *mut XErrorEvent) -> c_int {
    if !ev.is_null() {
        log::debug!("kiosk: X 抓取报错 code={}（忽略）", (*ev).error_code);
    }
    0
}

unsafe fn find_game_window(dpy: *mut Display, parent: Window, pat: &str) -> Option<Window> {
    let mut root: Window = 0;
    let mut par: Window = 0;
    let mut kids: *mut Window = std::ptr::null_mut();
    let mut n: u32 = 0;
    if XQueryTree(dpy, parent, &mut root, &mut par, &mut kids, &mut n) == 0 {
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
        if found.is_none() {
            found = find_game_window(dpy, w, pat);
        }
    }
    if !kids.is_null() {
        XFree(kids as *mut c_void);
    }
    found
}

fn mods_of(state: c_uint) -> Mods {
    Mods {
        alt: state & MOD1_MASK != 0,
        ctrl: state & CONTROL_MASK != 0,
        shift: state & (SHIFT_MASK | LOCK_MASK) != 0,
        win: state & MOD4_MASK != 0,
    }
}

/// 上锁：抓键盘 + 指针，进入过滤泵。已经抓着就什么都不做。
pub fn engage() -> Result<(), String> {
    let mut slot = active().lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();

    let handle = thread::spawn(move || unsafe {
        let dpy = XOpenDisplay(std::ptr::null());
        if dpy.is_null() {
            let _ = tx.send(Err("X11 连不上（DISPLAY 未设置？）".to_owned()));
            return;
        }
        let prev = XSetErrorHandler(Some(quiet_errors));
        let root = XDefaultRootWindow(dpy);

        let win = find_game_window(dpy, root, "Minecraft");
        if let Some(w) = win {
            let mut attrs: XWindowAttributes = std::mem::zeroed();
            if XGetWindowAttributes(dpy, w, &mut attrs) != 0 && attrs.map_state == IS_VIEWABLE {
                XRaiseWindow(dpy, w);
                XSetInputFocus(dpy, w, REVERT_TO_POINTER_ROOT, CURRENT_TIME);
            }
        }

        // 键盘用 **Sync** 抓取：事件先冻在我们这里，逐条判完再 `XAllowEvents`
        // 决定吞掉还是回放。Async 抓取时 `ReplayKeyboard` 会被服务器忽略
        // （只有冻结态才谈得上"重新投递"），游戏就一个键也收不到。
        // 键盘抓取用 **Async**。
        //
        // Sync 抓取（事件冻结、逐条 `XAllowEvents` 决定吞/放）在纸面上最正确，
        // 但沙箱里实测：只要有人握着 sync 键盘抓取，MC 的**鼠标点击**就全丢
        // （hover 还在、按下无效）—— 菜单都点不动。Async 抓取不影响点击，
        // 代价是没法用 `ReplayKeyboard` 放行（非冻结态服务器忽略回放），
        // 所以放行改成：临时撤抓 → 自己 `XTestFakeKeyEvent` 重投 → 再抓回来。
        let kg = XGrabKeyboard(dpy, root, 0, GRAB_MODE_ASYNC, GRAB_MODE_ASYNC, CURRENT_TIME);
        XSync(dpy, 0);

        if kg != 0 {
            let _ = tx.send(Err(format!("XGrabKeyboard 失败（{kg}）")));
            XCloseDisplay(dpy);
            XSetErrorHandler(prev);
            return;
        }
        let _ = tx.send(Ok("键盘=ok（指针按 p,1 按需抓取）".to_owned()));

        let mut swallowed: u64 = 0;
        let mut replayed: u64 = 0;
        let mut pointer_grabbed = false;
        let mut fwd_target: Option<Window> = None;
        while !flag.load(Ordering::Relaxed) {
            // 指针抓取跟随 `p,1` / `p,0` 切换。
            let want = POINTER_LOCK.load(Ordering::Relaxed);
            if want && !pointer_grabbed {
                let target = find_game_window(dpy, root, "Minecraft").unwrap_or(root);
                let r = XGrabPointer(
                    dpy,
                    root,
                    0,
                    (1 << BUTTON_PRESS) | (1 << BUTTON_RELEASE),
                    GRAB_MODE_ASYNC,
                    GRAB_MODE_ASYNC,
                    target,
                    0,
                    CURRENT_TIME,
                );
                XSync(dpy, 0);
                pointer_grabbed = r == 0;
                log::info!(
                    "kiosk: 指针已锁定 confine=0x{target:x}（{}）",
                    if pointer_grabbed { "ok" } else { "失败" }
                );
            } else if !want && pointer_grabbed {
                XUngrabPointer(dpy, CURRENT_TIME);
                XSync(dpy, 0);
                pointer_grabbed = false;
                log::info!("kiosk: 指针锁定已解除");
            }
            if XPending(dpy) <= 0 {
                thread::sleep(Duration::from_millis(4));
                continue;
            }
            let mut ev = XEvent { pad: [0; 24] };
            XNextEvent(dpy, &mut ev);
            // `XEvent` 的 type 只占第一个字节；`pad[0] as c_int` 会把紧随其后的
            // （KeyPress 里是 keycode）一起读进来，类型比较永远不成立。
            let type_ = *(ev.pad.as_ptr() as *const u8) as c_int;
            match type_ {
                KEY_PRESS | KEY_RELEASE => {
                    let ke = &mut *(&mut ev as *mut XEvent as *mut XKeyEvent);
                    let keysym = XLookupKeysym(ke, 0) as u32;
                    if replayed + swallowed < 8 {
                        log::debug!(
                            "kiosk: 键事件 type={type_} keycode={} state=0x{:x} keysym=0x{keysym:x}",
                            ke.keycode,
                            ke.state
                        );
                    }
                    if judge(mods_of(ke.state), chord_of_keysym(keysym)) {
                        // 吞掉：不重投，事件就到此为止。
                        swallowed += 1;
                        if swallowed == 1 || swallowed % 20 == 0 {
                            log::debug!("kiosk: 吞掉 keysym 0x{keysym:x}（累计 {swallowed}）");
                        }
                    } else {
                        // 回放：X 服务器当作"没被抓过"，重新投给游戏窗口。
                        // 放行：直接把这条键事件 **合成一份** 送进游戏窗口。
                        //
                        // 试过两条路都不行：`ReplayKeyboard`（异步抓取下服务器不理）、
                        // 撤抓→`XTestFakeKeyEvent` 重投→再抓（沙箱里重投的键不落地）。
                        // `XSendEvent` 合成事件绕过抓取直达目标窗口，MC 的 LWJGL
                        // 不看 `send_event` 位，照收 —— 沙箱实测 Esc 能回标题屏。
                        // 目标窗口每次现找：engage 时窗口常常还没 map，缓存的 `win`
                        // 会是 None —— 那就把键投给 root，等于扔进空气（踩过）。
                        if fwd_target.is_none() {
                            fwd_target = find_game_window(dpy, root, "Minecraft");
                        }
                        let target = fwd_target.or(win).unwrap_or(root);
                        // 用**对齐的** XEvent 装事件再投：早前拿 `[u8;192]` 当 XEvent
                        // 传给 Xlib，字段读取跨对齐边界，MC 的 LWJGL 收到后直接
                        // 让 JVM 无声退出（`last_exit.reason=exited, code=None`）。
                        let mut out: XEvent = std::mem::zeroed();
                        {
                            let raw = &mut out as *mut XEvent as *mut u8;
                            let src = &ev as *const XEvent as *const u8;
                            std::ptr::copy_nonoverlapping(src, raw, 192);
                        }
                        {
                            let ke2 = &mut *(&mut out as *mut XEvent as *mut XKeyEvent);
                            ke2.window = target;
                            ke2.root = root;
                            ke2.same_screen = 1;
                        }
                        let mask: c_long = if type_ == KEY_PRESS { 1 << 0 } else { 1 << 1 };
                        XSendEvent(dpy, target, 1, mask, &mut out);
                        XSync(dpy, 0);
                        replayed += 1;
                    }
                }
                BUTTON_PRESS | BUTTON_RELEASE => {
                    XAllowEvents(dpy, REPLAY_POINTER, CURRENT_TIME);
                }
                MOTION_NOTIFY => { /* 丢弃：位置查询不受抓取影响 */ }
                _ => {}
            }
        }

        XUngrabKeyboard(dpy, CURRENT_TIME);
        XUngrabPointer(dpy, CURRENT_TIME);
        XSync(dpy, 0);
        XCloseDisplay(dpy);
        XSetErrorHandler(prev);
        log::info!("kiosk: 抓取已撤（吞 {swallowed} 条 / 回放 {replayed} 条）");
    });

    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(info)) => {
            log::info!("kiosk: X11 已抓键盘与指针（{info}）");
            *slot = Some(Grabber {
                stop,
                handle: Some(handle),
            });
            Ok(())
        }
        Ok(Err(err)) => {
            stop.store(true, Ordering::Relaxed);
            Err(err)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err("X11 抓取超时".to_owned())
        }
    }
}

/// 解锁：撤抓取、关连接。幂等。
pub fn release() {
    let mut slot = active().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(g) = slot.take() {
        g.stop.store(true, Ordering::Relaxed);
        if let Some(h) = g.handle {
            let _ = h.join();
        }
        log::info!("kiosk: X11 抓取已释放");
    }
}

/// 当前是否抓着。
pub fn engaged() -> bool {
    active()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some()
}
