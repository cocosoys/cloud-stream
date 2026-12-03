//! Linux 的 kiosk 落地：X11 被动抓键（`XGrabKey`）
//!
//! ## 为什么是 `XGrabKey`，不是 `XGrabKeyboard`
//!
//! Windows 那套是"钩子吞键"。X11 上最像钩子的是抓键，但两种抓法区别很大：
//!
//! | 抓法 | 作用域 | 后果 |
//! |---|---|---|
//! | `XGrabKeyboard` | **全部**键盘事件重定向给抓取者 | 我们自己用 XTest 注入的按键也会被拦下，游戏一个字都收不到 |
//! | `XGrabKey` | 只有**指定的键 + 修饰键组合**被吞 | 其余按键照常进游戏 |
//!
//! 云机里所有输入都是服务端用 XTest 注入的，抓整块键盘等于把自己锁死（2026-12-03
//! 在 E2B 沙箱里验证过：抓全键盘后 MC 完全收不到按键）。所以这里只抓**危险组合**，
//! 且只在装甲状态下抓：
//!
//! * `Alt+Tab`、`Alt+F4`、`Alt+Esc`、`Ctrl+Esc`、`Alt+Space`、`Alt+Enter`；
//! * `Super`（Win/Meta）本身 —— 它一被按下，系统的下一次按键就被解释成 Win 组合，
//!   吞掉源头比逐个枚举 `Win+X` 干净。
//!
//! 每个组合要抓 `AnyModifier` 之外的若干变体？不 —— `AnyModifier` 一个调用覆盖
//! 全部修饰键状态（含 NumLock/CapsLock 这些"污染位"），这正是我们要的语义：
//! **不管此刻 NumLock 开没开，Alt+Tab 都得吞掉**。
//!
//! ## 连接必须活到解锁
//!
//! 被动抓取属于**客户端连接**，连接一断抓取就没了。所以这里起一个专用线程持有
//! 自己的 `Display*`，`release()` 只是把 `stop` 置位，线程退出时 `XUngrabKey` +
//! `XCloseDisplay`。
//!
//! ## 拦不住的部分，说清楚
//!
//! `Ctrl+Alt+Del` 之类由内核/登录管理器处理，用户态拦不住（Windows 那侧同理）。
//! 这台机器上没有别的客户端、也没有窗管，所以"抓键 + 注入端过滤"已经覆盖实际
//! 会发生的全部路径。

#![cfg(not(windows))]

use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

#[allow(non_camel_case_types)]
type Display = c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;

const GRAB_MODE_ASYNC: c_int = 1;
const ANY_MODIFIER: c_uint = 1 << 15;
const CURRENT_TIME: c_ulong = 0;
const BAD_ACCESS: c_int = 10;
const BAD_WINDOW: c_int = 3;
const BAD_VALUE: c_int = 2;
const BAD_MATCH: c_int = 8;

const XK_TAB: c_ulong = 0xff09;
const XK_ESCAPE: c_ulong = 0xff1b;
const XK_F4: c_ulong = 0xffc1;
const XK_SPACE: c_ulong = 0x0020;
const XK_RETURN: c_ulong = 0xff0d;
const XK_SUPER_L: c_ulong = 0xffeb;
const XK_SUPER_R: c_ulong = 0xffec;
const XK_META_L: c_ulong = 0xffe7;
const XK_META_R: c_ulong = 0xffe8;
const XK_HYPER_L: c_ulong = 0xffed;
const XK_HYPER_R: c_ulong = 0xffee;

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultRootWindow(dpy: *mut Display) -> Window;
    fn XKeysymToKeycode(dpy: *mut Display, keysym: c_ulong) -> c_uint;
    fn XGrabKey(
        dpy: *mut Display,
        keycode: c_int,
        modifiers: c_uint,
        grab_window: Window,
        owner_events: c_int,
        pointer_mode: c_int,
        keyboard_mode: c_int,
    ) -> c_int;
    fn XUngrabKey(dpy: *mut Display, keycode: c_int, modifiers: c_uint, grab_window: Window)
        -> c_int;
    fn XSync(dpy: *mut Display, discard: c_int) -> c_int;
    fn XSetErrorHandler(
        handler: Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>,
    ) -> Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>;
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

/// 要为 `Alt+<key>` 吞掉，就得把 Alt 与"污染位"的全部组合都抓一遍：
/// `NumLock`（Mod2）与 `CapsLock`（Lock）会让 `Alt+Tab` 变成 `Mod1+Mod2+Tab`，
/// 只抓 `Mod1` 的话，玩家一开小键盘切换就能从 kiosk 里出去。
const MOD_ALT: u32 = 1 << 3; // Mod1Mask
const MOD_LOCK: u32 = 1 << 1; // LockMask
const MOD_NUM: u32 = 1 << 4; // Mod2Mask
const MOD_CTRL: u32 = 1 << 2; // ControlMask

/// 危险组合的键位 + 它们的修饰键。**只抓带修饰键的组合**：
/// 早先按"键位 + AnyModifier"抓，结果连**单独的 Esc / Tab / F4** 一起吞了 ——
/// 玩家按 Esc 出不来暂停菜单，按 Tab 看不到玩家列表。云游戏里这是致命的，
/// 所以改成逐组合精确抓。
const GRABBED: [(c_ulong, u32, &str); 6] = [
    (XK_TAB, MOD_ALT, "Alt+Tab"),
    (XK_F4, MOD_ALT, "Alt+F4"),
    (XK_ESCAPE, MOD_ALT, "Alt+Esc"),
    (XK_ESCAPE, MOD_CTRL, "Ctrl+Esc"),
    (XK_SPACE, MOD_ALT, "Alt+Space"),
    (XK_RETURN, MOD_ALT, "Alt+Enter"),
];

/// `Super` 单独处理：它自己按下就是"Win 组合的开头"，用 `AnyModifier` 抓它本身
/// 不会误伤普通键（普通键不以 Super 为修饰键时两条抓取互不相交）。
const SUPER_KEYS: [(c_ulong, &str); 4] = [
    (XK_SUPER_L, "Super_L"),
    (XK_SUPER_R, "Super_R"),
    (XK_META_L, "Meta_L"),
    (XK_META_R, "Meta_R"),
];

/// 一个修饰键基底的四个变体（原样 / +CapsLock / +NumLock / 两者都有）。
fn variants(base: u32) -> [u32; 4] {
    [base, base | MOD_LOCK, base | MOD_NUM, base | MOD_LOCK | MOD_NUM]
}

/// 一次抓取会话。
struct Grabber {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    dpy: usize,
}

static ACTIVE: OnceLock<Mutex<Option<Grabber>>> = OnceLock::new();

fn active() -> &'static Mutex<Option<Grabber>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// Xlib 默认的错误处理器会 `exit()`：`XGrabKey` 抢一个已经被别人抓走的键就会
/// 触发 `BadAccess`。这里把它降级成"记一笔、继续" —— 抓不到只是少一层防护，
/// 不该让服务死掉。
unsafe extern "C" fn quiet_errors(_dpy: *mut Display, ev: *mut XErrorEvent) -> c_int {
    if ev.is_null() {
        return 0;
    }
    let code = (*ev).error_code as c_int;
    if matches!(code, BAD_ACCESS | BAD_WINDOW | BAD_VALUE | BAD_MATCH) {
        log::debug!("kiosk: X 抓键遇到可忽略错误 code={code}");
    }
    0
}

/// 上锁：抓危险组合。已经抓着就什么都不做。
pub fn engage() -> Result<(), String> {
    let mut slot = active().lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();

    let handle = thread::spawn(move || unsafe {
        let dpy = XOpenDisplay(std::ptr::null());
        if dpy.is_null() {
            let _ = tx.send(Err("X11 连不上（DISPLAY 未设置？）".to_owned()));
            return;
        }
        let prev = XSetErrorHandler(Some(quiet_errors));
        let root = XDefaultRootWindow(dpy);
        let mut n = 0usize;
        for (keysym, base, name) in GRABBED {
            let code = XKeysymToKeycode(dpy, keysym);
            if code == 0 {
                log::debug!("kiosk: keysym 0x{keysym:x}（{name}）在这块键盘上没有键码，跳过");
                continue;
            }
            for mods in variants(base) {
                XGrabKey(
                    dpy,
                    code as c_int,
                    mods,
                    root,
                    0,
                    GRAB_MODE_ASYNC,
                    GRAB_MODE_ASYNC,
                );
            }
            n += 1;
            log::debug!("kiosk: 抓 {name}（{n}）");
        }
        for (keysym, name) in SUPER_KEYS {
            let code = XKeysymToKeycode(dpy, keysym);
            if code == 0 {
                continue;
            }
            XGrabKey(
                dpy,
                code as c_int,
                ANY_MODIFIER,
                root,
                0,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
            );
            n += 1;
            log::debug!("kiosk: 抓 {name}");
        }
        XSync(dpy, 0);
        let _ = tx.send(Ok(n));
        while !flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }
        for (keysym, base, _) in GRABBED {
            let code = XKeysymToKeycode(dpy, keysym);
            if code != 0 {
                for mods in variants(base) {
                    XUngrabKey(dpy, code as c_int, mods, root);
                }
            }
        }
        for (keysym, _) in SUPER_KEYS {
            let code = XKeysymToKeycode(dpy, keysym);
            if code != 0 {
                XUngrabKey(dpy, code as c_int, ANY_MODIFIER, root);
            }
        }
        XSync(dpy, 0);
        XCloseDisplay(dpy);
        XSetErrorHandler(prev);
    });

    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(n)) => {
            log::info!("kiosk: X11 已抓 {n} 个危险键（Alt+Tab / Alt+F4 / Alt+Esc / Ctrl+Esc / Alt+Space / Alt+Enter / Super）");
            *slot = Some(Grabber {
                stop,
                handle: Some(handle),
                dpy: 0,
            });
            Ok(())
        }
        Ok(Err(err)) => {
            stop.store(true, Ordering::Relaxed);
            Err(err)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err("X11 抓键超时".to_owned())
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
        log::info!("kiosk: X11 抓键已撤");
    }
}

/// 当前是否抓着。
pub fn engaged() -> bool {
    active()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some()
}
