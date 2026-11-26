//! 串流期间把被控端任务栏藏起来。
//!
//! # 为什么需要
//!
//! 被控端是一块 1920×1080 的桌面，游戏窗口（MC 的 `fullscreen:true`，实测是
//! `WS_POPUP` 的 0,0,1920,1080）铺满整屏，但 Windows 的任务栏带
//! `WS_EX_TOPMOST`，仍然压在游戏上面 —— 采到的是桌面合成结果，于是画面底部
//! 永远有一条开始菜单/时钟。这不是游戏没全屏，是任务栏比它更"顶层"。
//!
//! # 边界
//!
//! * 只在 `kiosk = true`（游戏托管）的部署里启用；纯桌面串流的部署不该被悄悄
//!   拿走任务栏。
//! * 引用计数：一个页面断开时还有别的观众，任务栏不能提前回来。
//! * 进程被杀时 `Drop` 跑不到，任务栏会留在隐藏状态；所以启动时先
//!   [`restore`] 一次，代价是每次启动闪一下任务栏，换来的是崩溃后能自愈。
//! * 用 `ShowWindow(SW_HIDE)` 而不是改注册表：不改用户设置，进程退出/下次启动
//!   就恢复；也不需要重启 explorer。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsWindowVisible, ShowWindow, SW_HIDE, SW_SHOW,
};

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static WATCHDOG: AtomicBool = AtomicBool::new(false);

/// 串流期间的守卫：构造时隐藏任务栏，最后一个守卫析构时恢复。
pub struct TaskbarHide;

impl TaskbarHide {
    pub fn acquire() -> Self {
        let prev = ACTIVE.fetch_add(1, Ordering::SeqCst);
        if prev == 0 {
            set_visible(false);
            start_watchdog();
        }
        TaskbarHide
    }
}

impl Drop for TaskbarHide {
    fn drop(&mut self) {
        if ACTIVE.fetch_sub(1, Ordering::SeqCst) == 1 {
            set_visible(true);
        }
    }
}

/// 启动时兜底：上一次进程如果被强杀，任务栏可能还藏着。
pub fn restore() {
    if ACTIVE.load(Ordering::SeqCst) == 0 {
        set_visible(true);
    }
}

/// 光藏一次不够：Explorer 在焦点变化/自己重绘时会把它重新显示出来（实测
/// 40 秒内出现了 1 秒的可见），所以放下后台线程盯着，看到又被显示就再藏。
fn start_watchdog() {
    if WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(|| {
        while ACTIVE.load(Ordering::SeqCst) > 0 {
            if is_visible() {
                set_visible(false);
            }
            thread::sleep(Duration::from_millis(500));
        }
        // 最后一个守卫已经走了，Drop 负责恢复；这里只负责收工。
        WATCHDOG.store(false, Ordering::SeqCst);
    });
}

fn is_visible() -> bool {
    let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
        hwnd != 0 && IsWindowVisible(hwnd) != 0
    }
}

fn set_visible(visible: bool) {
    let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
        // windows-sys 里 HWND 就是 isize，0 表示没找到。
        if hwnd != 0 {
            ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }
    log::info!(
        "taskbar {} for streaming{}",
        if visible { "restored" } else { "hidden" },
        if visible { "" } else { " (kiosk)" }
    );
}
