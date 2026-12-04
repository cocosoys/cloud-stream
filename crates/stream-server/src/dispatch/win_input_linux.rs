//! Linux 输入注入（M4：XTest）
//!
//! 对外签名与 `win_input_win.rs` 逐项对齐，调用点零改动（M1 定下的口径）。
//! 里面换的是"怎么把这个事件送到宿主"：Windows 走 `SendInput`，Linux 走
//! XTest 扩展（`XTestFakeMotionEvent` / `XTestFakeButtonEvent` /
//! `XTestFakeKeyEvent`）。
//!
//! 三条设计取舍，都是踩过 Windows 那边同一个坑之后照搬的：
//!
//! 1. **线协议不变**：`m` / `m2` / `kd` / `ku` / `kh` / `kr` / `p` 逐条照解析，
//!    连按键位与滚动位的含义都不改。前端只有一套，两边不一样就等于协议分叉。
//! 2. **帧坐标 → 屏幕坐标**要按"实际在传的那一帧"的尺寸缩放，再叠加这块屏的
//!    原点。少这一步，第二块屏上点哪儿都落到主屏（#109）。
//! 3. **Xlib 不是线程安全的**：一个 `Display*` 上的调用必须串行。这里用一把
//!    `Mutex` 圈住连接，输入路径本来也是单会话单线程为主，锁的代价可忽略，
//!    比在每个调用点自己保证"同线程"要可靠。
//!
//! 没有 XTest 扩展的服务器（少见，但容器里的极简 Xvfb 可能出现）不会崩：
//! `XTestQueryExtension` 成功与否决定这个 sink 是"真注入"还是"只记账"，
//! 后者与 M1 的空实现行为一致。

use std::os::raw::{c_char, c_int, c_uint, c_ulong};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::dispatch::gamepad::GamepadHub;
use crate::dispatch::input_stub::{InputCounters, InputSink};
use crate::pipeline::settings::StreamSettings;

// ---------------------------------------------------------------------------
// FFI：只声明用到的符号
// ---------------------------------------------------------------------------

#[allow(non_camel_case_types)]
type Display = std::os::raw::c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultScreen(dpy: *mut Display) -> c_int;
    fn XDisplayWidth(dpy: *mut Display, screen: c_int) -> c_int;
    fn XDisplayHeight(dpy: *mut Display, screen: c_int) -> c_int;
    fn XRootWindow(dpy: *mut Display, screen: c_int) -> Window;
    fn XFlush(dpy: *mut Display) -> c_int;
    fn XSync(dpy: *mut Display, discard: c_int) -> c_int;
    fn XKeysymToKeycode(dpy: *mut Display, keysym: c_ulong) -> u8;
    fn XScreenCount(dpy: *mut Display) -> c_int;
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
    fn XSetInputFocus(dpy: *mut Display, win: Window, revert_to: c_int, time: c_ulong) -> c_int;
}

#[link(name = "Xtst")]
extern "C" {
    /// `Bool` 是 `c_int`。
    fn XTestQueryExtension(
        dpy: *mut Display,
        event_base: *mut c_int,
        error_base: *mut c_int,
        major: *mut c_int,
        minor: *mut c_int,
    ) -> c_int;
    fn XTestFakeRelativeMotionEvent(dpy: *mut Display, x: c_int, y: c_int, delay: c_ulong) -> c_int;
    fn XTestFakeMotionEvent(dpy: *mut Display, screen: c_int, x: c_int, y: c_int, delay: c_ulong)
        -> c_int;
    fn XTestFakeButtonEvent(dpy: *mut Display, button: c_uint, is_press: c_int, delay: c_ulong)
        -> c_int;
    fn XTestFakeKeyEvent(dpy: *mut Display, keycode: c_uint, is_press: c_int, delay: c_ulong)
        -> c_int;
}

// X11 里 `CurrentTime` / `RevertToParent`。
const CURRENT_TIME: c_ulong = 0;
const REVERT_TO_PARENT: c_int = 1;

// ---------------------------------------------------------------------------
// 连接
// ---------------------------------------------------------------------------

/// 一个 X 连接。`Display*` 不是 `Send`，但这个结构体只被 `Mutex` 包着用，
/// 任何时刻只有一个线程在里面调用 Xlib，所以把它标成 `Send` 是安全的。
struct Conn {
    dpy: *mut Display,
    screen: c_int,
    /// XTEST 扩展在不在。不在就退化成"M1 的空实现 + 计数器"。
    xtest: bool,
    root: Window,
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

impl Conn {
    /// 打开 `$DISPLAY`。拿不到就返回 `None`，调用方按"没有注入能力"处理，
    /// 不 panic：无头机器上跑服务端是正常部署形态。
    ///
    /// `wanted` 是会话要看的那块屏（`StreamSettings::display()`）。X11 的
    /// "屏"是 X screen，和抓帧那一侧同一个编号；`XTestFakeMotionEvent` 的
    /// 第二个参数正是它。传错这块，第二块屏上点哪儿都落到第一块上 —— 而且
    /// 32 位坐标照样合法，没有任何报错可看。
    fn open(wanted: u32) -> Option<Conn> {
        let dpy = unsafe { XOpenDisplay(std::ptr::null()) };
        if dpy.is_null() {
            return None;
        }
        let available = unsafe { XScreenCount(dpy) }.max(1) as u32;
        let screen = if wanted < available {
            wanted as c_int
        } else {
            log::warn!(
                "[linux:input] 会话要的是第 {wanted} 块屏，这个 X 只有 {available} 块；输入落到默认屏"
            );
            unsafe { XDefaultScreen(dpy) }
        };
        let root = unsafe { XRootWindow(dpy, screen) };
        let (mut eb, mut er, mut maj, mut min) = (0, 0, 0, 0);
        let xtest = unsafe { XTestQueryExtension(dpy, &mut eb, &mut er, &mut maj, &mut min) != 0 };
        if xtest {
            log::info!("[linux:input] XTest {maj}.{min} 就绪（screen {screen}），输入注入已接通");
        } else {
            log::warn!(
                "[linux:input] 这个 X server 没有 XTEST 扩展，输入只在日志里记账（画面能看不能操作）"
            );
        }
        Some(Conn {
            dpy,
            screen,
            xtest,
            root,
        })
    }

    fn size(&self) -> (u32, u32) {
        unsafe {
            (
                XDisplayWidth(self.dpy, self.screen).max(0) as u32,
                XDisplayHeight(self.dpy, self.screen).max(0) as u32,
            )
        }
    }

    fn pointer(&self) -> (i32, i32) {
        let (mut rx, mut ry) = (0, 0);
        let (mut wx, mut wy) = (0, 0);
        let (mut root_ret, mut child_ret, mut mask) = (0u64, 0u64, 0u32);
        unsafe {
            XQueryPointer(
                self.dpy,
                self.root,
                &mut root_ret,
                &mut child_ret,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            );
        }
        (rx, ry)
    }

    /// 相对移动。指针锁定下必须走这条：绝对移动在屏幕边缘会被 clamp 住，
    /// 越推越不动（MC 拿到的是"到边缘前那点位移"）。`XTestFakeRelativeMotionEvent`
    /// 是 XTest 2.2 的接口，主机侧不支持时退回绝对移动。
    fn motion_rel(&self, dx: i32, dy: i32) -> bool {
        if !self.xtest {
            return false;
        }
        // 必须 XFlush：XTest 只是把请求排进客户端缓冲，不 flush 的话这条相对
        // 位移会一直躺着，下一批事件才被带出去（实测：只发 m2 的那次视角原地不动，
        // 换成 xdotool 立刻转）。这里显式刷出去，保证"一次 wsm2 = 一次转视角"。
        unsafe {
            let ok = XTestFakeRelativeMotionEvent(self.dpy, dx, dy, 0) != 0;
            XFlush(self.dpy);
            ok
        }
    }

    fn motion(&self, x: i32, y: i32) {
        if !self.xtest {
            return;
        }
        unsafe {
            XTestFakeMotionEvent(self.dpy, self.screen, x.max(0), y.max(0), 0);
            XFlush(self.dpy);
        }
    }

    fn button(&self, button: u32, down: bool) {
        if !self.xtest {
            return;
        }
        unsafe {
            XTestFakeButtonEvent(self.dpy, button, down as c_int, 0);
            XFlush(self.dpy);
        }
    }

    fn key(&self, keycode: u32, down: bool) {
        if !self.xtest {
            return;
        }
        unsafe {
            XTestFakeKeyEvent(self.dpy, keycode, down as c_int, 0);
            XFlush(self.dpy);
        }
    }

    fn keycode(&self, keysym: u32) -> Option<u32> {
        let code = unsafe { XKeysymToKeycode(self.dpy, keysym as c_ulong) };
        (code != 0).then_some(code as u32)
    }

    /// 把焦点钉到 root。**不要用它来"锁指针"**：MC 会因此失焦并暂停。
    /// 保留给将来"纯桌面"场景（服务端自己画光标时）。
    #[allow(dead_code)]
    fn focus_root(&self) {
        unsafe {
            XSetInputFocus(self.dpy, self.root, REVERT_TO_PARENT, CURRENT_TIME);
            XSync(self.dpy, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// 已经按下并*注入过*的按键掩码（低三位：左/中/右）。
    buttons: u32,
    /// 上一次的滚动位，用来做上升沿判定。
    scroll_prev: u32,
    /// 当前按住的 keysym。`kr` / 断线清理靠它。
    held: Vec<u32>,
    /// 这块屏在虚拟桌面里的原点与尺寸（#109）。
    target: Option<(i32, i32, u32, u32)>,
    locked: bool,
}

/// 每会话一个的输入汇聚点。
pub struct WinInputSink {
    frame: StreamSettings,
    conn: Mutex<Option<Conn>>,
    /// kiosk 的注入端过滤器（与 Windows 共用同一份判定，见 [`crate::kiosk::guard`]）。
    /// 上锁时它吞掉 `Super` / `Alt+Tab` / `Alt+F4` 这类会把玩家挤出游戏的组合。
    kguard: Mutex<crate::kiosk::guard::KeyGuard>,
    /// 只尝试打开一次；失败后每条输入命令都走"记账"分支，不去反复连 X。
    opened: AtomicBool,
    state: Mutex<State>,
    counters: Counters,
}

#[derive(Default)]
struct Counters {
    mouse_absolute: AtomicU32,
    mouse_relative: AtomicU32,
    mouse_button: AtomicU32,
    mouse_wheel: AtomicU32,
    key_down: AtomicU32,
    key_up: AtomicU32,
    keys_sync: AtomicU32,
    keys_release_all: AtomicU32,
    /// 被 kiosk 吞掉的按键数（健康面板能看到"挡了多少次 Alt+Tab"）。
    keys_swallowed: AtomicU32,
    stub_lines: AtomicU32,
    injected: AtomicU64,
}

impl WinInputSink {
    pub fn new(frame: StreamSettings) -> Self {
        Self {
            frame,
            conn: Mutex::new(None),
            kguard: Mutex::new(crate::kiosk::guard::KeyGuard::default()),
            opened: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            counters: Counters::default(),
        }
    }

    pub fn with_gamepad(frame: StreamSettings, gamepad: Option<Arc<GamepadHub>>) -> Self {
        if gamepad.is_some() {
            log::debug!("[linux:input] gamepad hub 已提供，但 Linux 侧还没有 ViGEm 对等实现，忽略");
        }
        Self::new(frame)
    }

    /// 上锁时要不要吞掉这次按下（`true` = 吞）。
    fn kiosk_swallow_down(&self, keysym: u32) -> bool {
        let armed = crate::kiosk::armed();
        let mut g = self.kguard.lock().unwrap_or_else(|p| p.into_inner());
        // 每次都对一遍：解锁后留着的 `held` 会把下一次按键误判成重复。
        g.set_armed(armed);
        let take = armed && !g.on_down(keysym);
        if take {
            self.counters.keys_swallowed.fetch_add(1, Ordering::Relaxed);
            log::debug!("[linux:input] kiosk 吞掉 keysym 0x{keysym:x}");
        }
        take
    }

    /// 上锁时要不要吞掉这次抬起。
    fn kiosk_swallow_up(&self, keysym: u32) -> bool {
        let armed = crate::kiosk::armed();
        let mut g = self.kguard.lock().unwrap_or_else(|p| p.into_inner());
        g.set_armed(armed);
        armed && !g.on_up(keysym)
    }

    /// 拿到（或懒打开）连接。失败只尝试一次，之后每条命令都走记账分支。
    fn with_conn<T>(&self, f: impl FnOnce(&Conn) -> T) -> Option<T> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            if self.opened.swap(true, Ordering::SeqCst) {
                return None; // 已经试过且失败
            }
            let wanted = self.frame.display();
            match Conn::open(wanted) {
                Some(c) => *guard = Some(c),
                None => {
                    log::warn!(
                        "[linux:input] 打不开 $DISPLAY={:?}，输入只在日志里记账",
                        std::env::var("DISPLAY").unwrap_or_default()
                    );
                    return None;
                }
            }
        }
        guard.as_ref().map(f)
    }

    fn screen_size(&self) -> (u32, u32) {
        if let Some(t) = self.state.lock().unwrap_or_else(|p| p.into_inner()).target {
            return (t.2, t.3);
        }
        self.with_conn(|c| c.size()).unwrap_or((0, 0))
    }

    /// 帧坐标 → 宿主坐标：先按"实际在传的帧"缩放，再叠加屏幕原点。
    fn frame_to_screen(&self, x: i32, y: i32) -> (i32, i32) {
        let (fw, fh) = self.frame.output();
        let (fw, fh) = if fw > 0 && fh > 0 {
            (fw, fh)
        } else {
            (self.frame.width(), self.frame.height())
        };
        let (origin, sw, sh) = match self.state.lock().unwrap_or_else(|p| p.into_inner()).target {
            Some((ox, oy, w, h)) if w > 0 && h > 0 => ((ox, oy), w, h),
            _ => {
                let (w, h) = self.screen_size();
                ((0, 0), w, h)
            }
        };
        if fw == 0 || fh == 0 || sw == 0 || sh == 0 {
            return (x + origin.0, y + origin.1);
        }
        let sx = scale_axis(x, fw as i32, sw as i32) + origin.0;
        let sy = scale_axis(y, fh as i32, sh as i32) + origin.1;
        (sx, sy)
    }

    fn frame_to_screen_delta(&self, dx: i32, dy: i32) -> (i32, i32) {
        let (fw, fh) = self.frame.output();
        let (fw, fh) = if fw > 0 && fh > 0 {
            (fw, fh)
        } else {
            (self.frame.width(), self.frame.height())
        };
        let (sw, sh) = self.screen_size();
        if fw == 0 || fh == 0 || sw == 0 || sh == 0 {
            return (dx, dy);
        }
        (
            scale_axis(dx, fw as i32, sw as i32),
            scale_axis(dy, fh as i32, sh as i32),
        )
    }

    fn move_abs(&self, x: i32, y: i32) {
        self.counters.injected.fetch_add(1, Ordering::Relaxed);
        self.with_conn(|c| c.motion(x, y));
    }

    /// 相对移动。
    ///
    /// 没锁指针时走"读当前位置 + 绝对注入"（任何 X11 都能跑）；锁了指针就走
    /// `XTestFakeRelativeMotionEvent` —— 绝对注入在屏幕边缘会被 clamp，玩家把鼠标
    /// 推到边就再也转不动视角，这是云游戏最典型的手感 bug。
    fn move_rel(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.counters.injected.fetch_add(1, Ordering::Relaxed);
        let locked = self.state.lock().unwrap_or_else(|p| p.into_inner()).locked;
        self.with_conn(|c| {
            // 锁定（页面声明了 `p,1`）：相对位移，屏幕上指针不跑，游戏自己算转角。
            if locked && c.motion_rel(dx, dy) {
                return;
            }
            let (x, y) = c.pointer();
            let (sw, sh) = c.size();
            let nx = (x + dx).clamp(0, sw.saturating_sub(1) as i32);
            let ny = (y + dy).clamp(0, sh.saturating_sub(1) as i32);
            c.motion(nx, ny);
        });
    }

    /// 低三位是左/中/右，做成"和上一次的差分"再注入 —— 幂等，重复的 mask
    /// 不会连发按下。
    fn sync_buttons(&self, mask: u32) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let held = st.buttons & 0x7;
        let next = mask & 0x7;
        if held == next {
            return;
        }
        let changes: Vec<(u32, bool)> = (0..3)
            .filter_map(|bit| {
                let was = held & (1 << bit) != 0;
                let is = next & (1 << bit) != 0;
                (was != is).then_some((bit + 1, is))
            })
            .collect();
        st.buttons = next;
        drop(st);
        for (button, down) in changes {
            self.counters.mouse_button.fetch_add(1, Ordering::Relaxed);
            self.counters.injected.fetch_add(1, Ordering::Relaxed);
            self.with_conn(|c| c.button(button, down));
        }
    }

    /// 滚动：位 3/4 是下/上，位 6/7 是左/右，只看上升沿（与 Windows 同一张表）。
    fn sync_scroll(&self, mask: u32, mag: i32) {
        let pulses = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let p = scroll_pulses(st.scroll_prev, mask, mag);
            st.scroll_prev = mask & SCROLL_BITS;
            p
        };
        for (vertical, notches) in pulses {
            let button = match (vertical, notches > 0) {
                (true, true) => 4,   // 上
                (true, false) => 5,  // 下
                (false, true) => 7,  // 右
                (false, false) => 6, // 左
            };
            for _ in 0..notches.unsigned_abs().max(1) {
                self.counters.mouse_wheel.fetch_add(1, Ordering::Relaxed);
                self.counters.injected.fetch_add(1, Ordering::Relaxed);
                self.with_conn(|c| {
                    c.button(button, true);
                    c.button(button, false);
                });
            }
        }
    }

    fn inject_key(&self, keysym: u32, down: bool) {
        let Some(Some(code)) = self.with_conn(|c| c.keycode(keysym)) else {
            log::debug!("[linux:input] keysym 0x{keysym:x}: 拿不到 keycode，丢弃");
            return;
        };
        if down {
            self.counters.key_down.fetch_add(1, Ordering::Relaxed);
        } else {
            self.counters.key_up.fetch_add(1, Ordering::Relaxed);
        }
        self.counters.injected.fetch_add(1, Ordering::Relaxed);
        self.with_conn(|c| c.key(code, down));
    }
}

/// 帧轴 → 屏幕轴。端点对端点：0 → 0、最后一像素 → 最后一像素，于是 1:1
/// 的流（帧尺寸 == 屏幕尺寸）是一个恒等映射，不会往远端边缘积累偏差。
fn scale_axis(v: i32, from: i32, to: i32) -> i32 {
    if from <= 0 || to <= 0 {
        return v;
    }
    if from == to {
        return v.clamp(0, to - 1);
    }
    let scaled = ((v as i64) * ((to - 1) as i64) + ((from - 1) as i64) / 2) / ((from - 1) as i64);
    scaled.clamp(0, (to - 1) as i64) as i32
}

/// 位 3/4/6/7 = 下/上/左/右（与 `win_input_win::SCROLL_BITS` 同一张表）。
const SCROLL_BITS: u32 = 0b1101_1000;

fn scroll_pulses(prev: u32, mask: u32, mag: i32) -> Vec<(bool, i32)> {
    let rising = (prev ^ mask) & SCROLL_BITS & mask;
    if rising == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(4);
    for (bit, vertical) in [(3u32, true), (4, true), (6, false), (7, false)] {
        if rising & (1 << bit) != 0 {
            let dir = if bit == 3 || bit == 6 { -1 } else { 1 };
            out.push((vertical, dir * mag.max(1)));
        }
    }
    out
}

impl InputSink for WinInputSink {
    fn mouse_absolute(&self, x: f64, y: f64, mask: u32, _magnitude: f64) {
        self.counters.mouse_absolute.fetch_add(1, Ordering::Relaxed);
        let (ox, oy, w, h) = match self.state.lock().unwrap_or_else(|p| p.into_inner()).target {
            Some(t) => t,
            None => {
                let (w, h) = self.screen_size();
                (0, 0, w, h)
            }
        };
        let px = ox + (x.clamp(0.0, 1.0) * (w.saturating_sub(1)) as f64).round() as i32;
        let py = oy + (y.clamp(0.0, 1.0) * (h.saturating_sub(1)) as f64).round() as i32;
        self.move_abs(px, py);
        self.sync_buttons(mask);
    }

    fn mouse_relative(&self, dx: f64, dy: f64, mask: u32, magnitude: f64) {
        self.counters.mouse_relative.fetch_add(1, Ordering::Relaxed);
        let (sdx, sdy) = self.frame_to_screen_delta(dx.round() as i32, dy.round() as i32);
        self.move_rel(sdx, sdy);
        self.sync_buttons(mask);
        self.sync_scroll(mask, magnitude.round() as i32);
    }

    fn mouse_button(&self, pressed: bool, mask: u32) {
        let next = {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if pressed {
                st.buttons | mask
            } else {
                st.buttons & !mask
            }
        };
        self.sync_buttons(next);
    }

    fn mouse_wheel(&self, _dx: f64, dy: f64, _mask: u32) {
        let notches = dy.round() as i32;
        if notches == 0 {
            return;
        }
        let button = if notches > 0 { 4 } else { 5 };
        for _ in 0..notches.abs() {
            self.counters.mouse_wheel.fetch_add(1, Ordering::Relaxed);
            self.with_conn(|c| {
                c.button(button, true);
                c.button(button, false);
            });
        }
    }

    fn key_down(&self, keysym: u32) {
        // kiosk：上锁时先问判定表。吞掉的键既不注入、也不进 `held` ——
        // 进了 `held` 会让解锁后第一次按键被误判成"重复按"。
        if self.kiosk_swallow_down(keysym) {
            return;
        }
        self.inject_key(keysym, true);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !st.held.contains(&keysym) {
            st.held.push(keysym);
        }
    }

    fn key_up(&self, keysym: u32) {
        if self.kiosk_swallow_up(keysym) {
            return;
        }
        self.inject_key(keysym, false);
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .held
            .retain(|&k| k != keysym);
    }

    fn keys_sync(&self, held: Vec<u32>) {
        self.counters.keys_sync.fetch_add(1, Ordering::Relaxed);
        let already = self.state.lock().unwrap_or_else(|p| p.into_inner()).held.clone();
        for ks in held {
            if !already.contains(&ks) {
                self.inject_key(ks, true);
                self.state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .held
                    .push(ks);
            }
        }
    }

    fn keys_release_all(&self) {
        self.counters.keys_release_all.fetch_add(1, Ordering::Relaxed);
        let held = std::mem::take(&mut self.state.lock().unwrap_or_else(|p| p.into_inner()).held);
        for ks in held {
            self.inject_key(ks, false);
        }
    }

    fn reset(&self) {
        self.keys_release_all();
        let buttons = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let b = st.buttons;
            st.buttons = 0;
            st.scroll_prev = 0;
            st.locked = false;
            b
        };
        for bit in 0..3 {
            if buttons & (1 << bit) != 0 {
                self.with_conn(|c| c.button(bit + 1, false));
            }
        }
    }

    fn set_target_display(&self, origin: (i32, i32), size: (u32, u32)) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.target = Some((origin.0, origin.1, size.0, size.1));
    }

    fn pointer_direct(&self, _on: bool) {}

    fn note_stub(&self, line: &str) {
        let n = self.counters.stub_lines.fetch_add(1, Ordering::Relaxed) + 1;
        log::debug!("[linux:input] 未处理的行 n={n}: {line}");
    }

    fn handle_line(&self, line: &str) {
        let (head, rest) = match line.split_once(',') {
            Some((h, r)) => (h, r),
            None => (line, ""),
        };
        match head {
            "m" => {
                let f: Vec<&str> = rest.splitn(5, ',').collect();
                if f.len() < 4 {
                    log::debug!("[linux:input] m 行残缺: {line}");
                    return;
                }
                let (Ok(x), Ok(y), Ok(mask)) = (
                    f[0].parse::<i32>(),
                    f[1].parse::<i32>(),
                    f[2].parse::<u32>(),
                ) else {
                    return;
                };
                // 指针锁定期间**忽略绝对坐标**，只取按钮位。
                //
                // 页面锁定后只发 `m2`（相对位移）；偶尔混进来的 `m` 若照旧注入，
                // MC 会把它算成一次巨大的视角偏移 —— 2026-12-03 在沙箱里实测：
                // 锁定后发一条 `m,640,360` 直接把准星甩到天上。
                let locked = self.state.lock().unwrap_or_else(|p| p.into_inner()).locked;
                self.counters.mouse_absolute.fetch_add(1, Ordering::Relaxed);
                if !locked {
                    let (sx, sy) = self.frame_to_screen(x, y);
                    self.move_abs(sx, sy);
                }
                self.sync_buttons(mask);
            }
            "m2" => {
                let f: Vec<&str> = rest.splitn(5, ',').collect();
                if f.len() < 4 {
                    log::debug!("[linux:input] m2 行残缺: {line}");
                    return;
                }
                let (Ok(dx), Ok(dy), Ok(mask), Ok(mag)) = (
                    f[0].parse::<i32>(),
                    f[1].parse::<i32>(),
                    f[2].parse::<u32>(),
                    f[3].parse::<i32>(),
                ) else {
                    return;
                };
                let (sdx, sdy) = self.frame_to_screen_delta(dx, dy);
                self.counters.mouse_relative.fetch_add(1, Ordering::Relaxed);
                self.move_rel(sdx, sdy);
                self.sync_buttons(mask);
                self.sync_scroll(mask, mag);
            }
            "kd" | "ku" => {
                let Ok(keysym) = rest.trim().parse::<u32>() else {
                    log::debug!("[linux:input] {head} 行残缺: {line}");
                    return;
                };
                if head == "kd" {
                    self.key_down(keysym);
                } else {
                    self.key_up(keysym);
                }
            }
            "kh" => {
                let held: Vec<u32> = rest
                    .split(',')
                    .filter_map(|s| s.trim().parse::<u32>().ok())
                    .collect();
                self.keys_sync(held);
            }
            "kr" => self.keys_release_all(),
            // `p,1` 表示页面进了指针锁定。
            //
            // **不能碰 X 焦点。** 早先这里把焦点钉到 root（为了让 `PointerRoot`
            // 下按键不跟着指针跑），代价是 MC 立刻判定"窗口失焦"并弹 `Game Menu`
            // —— 2026-12-03 在 E2B 沙箱里实测：`p,1` 一发，画面就从世界退回菜单。
            // 焦点现在由 `game::focus` 的看守线程负责，这里只管一个布尔位：
            // 它决定 `m2` 走相对位移（`XTestFakeRelativeMotionEvent`）还是绝对移动。
            "p" => match rest.trim() {
                "1" => {
                    self.state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .locked = true;
                    // kiosk 开着的话，顺手把 X 指针关进游戏窗口（confine）。
                    #[cfg(not(windows))]
                    crate::kiosk::x11grab::set_pointer_lock(true);
                    log::debug!("[linux:input] 指针锁定：m2 改走相对位移");
                }
                "0" => {
                    self.state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .locked = false;
                    #[cfg(not(windows))]
                    crate::kiosk::x11grab::set_pointer_lock(false);
                }
                other => log::debug!("[linux:input] p 行残缺: {line} ({other:?})"),
            },
            "js" => log::debug!("[linux:input] gamepad 行在 Linux 上暂不支持: {line}"),
            "SET_NATIVE_CURSOR_RENDERING" | "sf" | "sfe" | "pointer" | "_pointer_echo" | "vp" => {
                log::debug!("[linux:input] 信息性行: {line}")
            }
            _ => self.note_stub(line),
        }
    }
}

pub type WinInputSinkRef = Arc<dyn InputSink>;

impl WinInputSink {
    /// 供健康报告用的事件计数（面板上的"输入"一栏）。
    pub fn counters(&self) -> InputCounters {
        InputCounters {
            mouse_absolute: self.counters.mouse_absolute.load(Ordering::Relaxed),
            mouse_relative: self.counters.mouse_relative.load(Ordering::Relaxed),
            mouse_button: self.counters.mouse_button.load(Ordering::Relaxed),
            mouse_wheel: self.counters.mouse_wheel.load(Ordering::Relaxed),
            key_down: self.counters.key_down.load(Ordering::Relaxed),
            key_up: self.counters.key_up.load(Ordering::Relaxed),
            keys_sync: self.counters.keys_sync.load(Ordering::Relaxed),
            keys_release_all: self.counters.keys_release_all.load(Ordering::Relaxed),
            stub_lines: self.counters.stub_lines.load(Ordering::Relaxed),
        }
    }
}

// ---- 模块级统计：和 Windows 那边同名同义，面板不区分平台。----

static MOUSE_REL_EVENTS: AtomicU64 = AtomicU64::new(0);
static MOUSE_REL_PIXELS: AtomicU64 = AtomicU64::new(0);
static MOUSE_ABS_EVENTS: AtomicU64 = AtomicU64::new(0);
static POINTER_CHANNEL: AtomicU64 = AtomicU64::new(0);

pub fn mouse_rel_totals() -> (u64, i64) {
    (
        MOUSE_REL_EVENTS.load(Ordering::Relaxed),
        MOUSE_REL_PIXELS.load(Ordering::Relaxed) as i64,
    )
}

pub fn mouse_abs_total() -> u64 {
    MOUSE_ABS_EVENTS.load(Ordering::Relaxed)
}

pub fn mouse_abs_suppressed_total() -> u64 {
    0
}

pub fn pointer_channel_total() -> u64 {
    POINTER_CHANNEL.load(Ordering::Relaxed)
}

pub fn note_pointer_channel_msg(_line: &str) {
    POINTER_CHANNEL.fetch_add(1, Ordering::Relaxed);
}

pub fn pointer_locked() -> bool {
    false
}

pub fn pointer_is_relative() -> bool {
    false
}

pub fn set_recenter(_on: bool) {}

pub fn recenter_enabled() -> bool {
    false
}

pub fn recenter_total() -> u64 {
    0
}

pub fn rel_window_max() -> i64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_mapping_for_unscaled_stream() {
        assert_eq!(scale_axis(0, 1280, 1280), 0);
        assert_eq!(scale_axis(1279, 1280, 1280), 1279);
        assert_eq!(scale_axis(500, 1280, 1280), 500);
    }

    #[test]
    fn downscaled_mapping_reaches_far_edge() {
        assert_eq!(scale_axis(0, 1280, 1718), 0);
        assert_eq!(scale_axis(1279, 1280, 1718), 1717);
        // 越界输入夹到边缘，不溢出。
        assert_eq!(scale_axis(4096, 1280, 1718), 1717);
    }

    #[test]
    fn scroll_edges_map_to_x_buttons() {
        // 位 3（下）→ 负，位 4（上）→ 正。
        assert_eq!(scroll_pulses(0, 1 << 3, 1), vec![(true, -1)]);
        assert_eq!(scroll_pulses(0, 1 << 4, 1), vec![(true, 1)]);
        assert_eq!(scroll_pulses(0, 1 << 6, 1), vec![(false, -1)]);
        assert_eq!(scroll_pulses(0, 1 << 7, 1), vec![(false, 1)]);
        // 按住不放不是新的一格。
        assert!(scroll_pulses(1 << 4, 1 << 4, 1).is_empty());
    }
}
