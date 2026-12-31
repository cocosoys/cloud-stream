//! 串流期间把被控端任务栏藏起来。
//!
//! # 为什么需要
//!
//! 被控端的游戏窗口（MC 的 `fullscreen:true`，实测是 `WS_POPUP` 的
//! 0,0,屏宽×屏高）铺满整屏，但 Windows 的任务栏带 `WS_EX_TOPMOST`，仍然压在
//! 游戏上面 —— 采到的是桌面合成结果，于是画面底部永远有一条开始菜单/时钟。
//! 这不是游戏没全屏，是任务栏比它更"顶层"。
//!
//! # 边界
//!
//! * 由 [`crate::config::TaskbarMode`] 决定藏不藏（`auto` = 跟着 `kiosk`）。
//!   纯桌面串流的部署不该被悄悄拿走任务栏。
//! * **不读、不写任何分辨率**。这里只切窗口可见性：桌面是 1920×1080 还是
//!   2560×1440 与它无关，用户中途改分辨率也不会让它失效（改分辨率会重建
//!   `Shell_TrayWnd`，下一次巡查按类名重新枚举就接上了）。
//! * **多屏**：主屏是 `Shell_TrayWnd`，勾了「在所有显示器上显示任务栏」时每块
//!   副屏还有一个 `Shell_SecondaryTrayWnd`。两个类名都收，因为游戏落在哪块屏
//!   取决于 `display` 配置，不是这台机器出生时就定的。
//! * **只还原自己藏过的**。`ShowWindow(SW_HIDE)` 是唯一动作，但恢复不能是
//!   "统统显示"：一台把任务栏设成自动隐藏的机器，退出串流时被强制弹出来，
//!   就是我们在改别人的设置。所以藏之前先记下句柄，恢复只针对那张表；表还
//!   落盘到 `logs/taskbar-hidden.json`，因为进程被强杀时 `Drop` 跑不到。
//! * 用 `ShowWindow` 而不是改注册表：不改用户设置，进程退出/下次启动就恢复；
//!   也不需要重启 explorer。代价是 Explorer 在焦点变化时会把它重新显示出来
//!   （实测 40 秒内出现过 1 秒），所以放下后台线程每 500ms 复核一次。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, IsWindow, IsWindowVisible, ShowWindow, SW_HIDE, SW_SHOW,
};

/// 主屏任务栏。
const PRIMARY: &str = "Shell_TrayWnd";
/// 副屏任务栏：只在「在所有显示器上显示任务栏」时出现，一块副屏一个。
const SECONDARY: &str = "Shell_SecondaryTrayWnd";

/// 复核间隔。Explorer 重新显示任务栏是秒级的，500ms 能把它压到一帧以内。
const WATCH_INTERVAL: Duration = Duration::from_millis(500);

/// 强杀兜底用的账本，与 `logs/mic-default.json` 同一个位置。
const STATE_FILE: &str = "taskbar-hidden.json";

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// 管理员/会话下发要求"无论如何都藏"（`taskbar/always`）。与 `ACTIVE` 是两套来源：
/// 观看者守卫按 kiosk 决定，这个开关不管 kiosk 怎么写都必须生效。
static FORCE_HIDE: AtomicBool = AtomicBool::new(false);
static WATCHDOG: AtomicBool = AtomicBool::new(false);
static SINCE_UNIX: AtomicU64 = AtomicU64::new(0);
static TARGETS: AtomicUsize = AtomicUsize::new(0);
static SECONDARIES: AtomicUsize = AtomicUsize::new(0);
static REHIDES: AtomicU64 = AtomicU64::new(0);
static AUTO_HIDE: AtomicBool = AtomicBool::new(false);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// 我们亲手藏起来的窗口。恢复只看这张表 —— 见模块文档"只还原自己藏过的"。
static HIDDEN: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// 管理员要求强制藏/放开，语义与 `--taskbar-hide` 独立：
///
/// * `always`：不管 kiosk 写的是什么，串流期间一定藏（会话启动前由 agent 调一次）；
/// * `never`：放开（没有观看者时立刻还原）；
/// * `auto`：把决定权交回 kiosk，即等价于 `never` + 若有观看者则继续藏。
///
/// 返回实际动作说明，供 HTTP 响应回显。
pub fn force(mode: &str) -> Result<String, String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "always" => {
            let was = FORCE_HIDE.swap(true, Ordering::SeqCst);
            if !was {
                SINCE_UNIX.store(now_unix(), Ordering::SeqCst);
                let out = sweep();
                log::info!("taskbar: forced hide {}", out.summary());
                start_watchdog();
            }
            Ok(format!("forced=always active={}", ACTIVE.load(Ordering::SeqCst) > 0))
        }
        "never" | "auto" => {
            let was = FORCE_HIDE.swap(false, Ordering::SeqCst);
            let mut restored = 0;
            if was && ACTIVE.load(Ordering::SeqCst) == 0 {
                // 没有观看者守卫在，强制隐藏是我们唯一来源 —— 该把窗口还回去
                restored = restore_hidden();
                log::info!("taskbar: forced hide released, restored {restored} window(s)");
            }
            Ok(format!("forced=off restored={restored}"))
        }
        other => Err(format!("不支持的 taskbar 模式: {other}（可选 auto/always/never）")),
    }
}

pub fn forced() -> bool {
    FORCE_HIDE.load(Ordering::SeqCst)
}

/// 串流期间的守卫：构造时藏任务栏，最后一个守卫析构时还原。
pub struct TaskbarHide;

impl TaskbarHide {
    pub fn acquire() -> Self {
        if ACTIVE.fetch_add(1, Ordering::SeqCst) == 0 {
            SINCE_UNIX.store(now_unix(), Ordering::SeqCst);
            let out = sweep();
            log::info!("taskbar: hide requested {}", out.summary());
            start_watchdog();
        }
        TaskbarHide
    }
}

impl Drop for TaskbarHide {
    fn drop(&mut self) {
        if ACTIVE.fetch_sub(1, Ordering::SeqCst) == 1 {
            // 管理员还要求强制藏（taskbar/always）时不能还原：那是另一套来源，
            // 否则最后一个观看者退出会把任务栏放回来，接着下一次会话又闪一下。
            if FORCE_HIDE.load(Ordering::SeqCst) {
                log::info!("taskbar: last viewer left but forced hide is on, keep hidden");
                return;
            }
            let restored = restore_hidden();
            log::info!("taskbar: restored {restored} window(s) after the last viewer left");
        }
    }
}

/// 启动时兜底：上一次进程如果被强杀，任务栏可能还藏着。
///
/// 这里**不**做"把所有任务栏显示出来"的傻事：账本里没有的窗口一律不碰，
/// 否则一台设了自动隐藏的机器会在每次服务启动时闪一下任务栏。
pub fn restore() {
    let Some(path) = state_path() else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let win: Vec<isize> = serde_json::from_str::<Vec<isize>>(&text).unwrap_or_default();
    let mut shown = 0;
    for hwnd in win {
        if unsafe { IsWindow(hwnd) } != 0 && unsafe { IsWindowVisible(hwnd) } == 0 {
            unsafe { ShowWindow(hwnd, SW_SHOW) };
            shown += 1;
        }
    }
    let _ = std::fs::remove_file(&path);
    if shown > 0 {
        log::info!(
            "taskbar: 上一次进程没来得及还原，启动时补显示了 {shown} 个任务栏（账本 {}）",
            path.display()
        );
    }
}

/// 现在是什么状态，给 `/api/v1/health` 用。
///
/// 为什么要把这些拆出来报：跨设备排查时"这台机器藏了没有、藏了几个、有没有
/// 副屏"是唯一能区分"代码没生效"和"代码生效了但画面还有别的条"的信息。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Snapshot {
    /// `auto` / `always` / `never`，来自配置。
    pub mode: &'static str,
    /// 这台机器当前配置下**会不会**藏（`auto` 时为 `kiosk` 的值）。
    pub enabled: bool,
    /// 此刻有没有守卫活着。
    pub active: bool,
    /// 最近一次枚举到的任务栏窗口总数（含不可见的）。
    pub targets: usize,
    /// 其中副屏任务栏的数量。
    pub secondary: usize,
    /// 我们正藏着的数量。
    pub hidden: usize,
    /// 巡查补藏过多少次。数字很大说明 Explorer 一直在抢。
    pub rehidings: u64,
    /// 枚举时发现"存在但本来就不可见" —— 用户开了自动隐藏，我们没动它。
    pub auto_hide: bool,
    /// 本次开始藏的 unix 时间；0 = 没藏过。
    pub since_unix: u64,
    /// 最近一次失败的原因（找不到任务栏 / 句柄拒绝隐藏）。
    pub error: Option<String>,
    /// 是否处于"管理员强制藏"（`taskbar/always` 下发过且没被放开）。
    pub forced: bool,
}

pub fn snapshot(mode: &'static str, enabled: bool) -> Snapshot {
    let hidden = HIDDEN.lock().map(|v| v.len()).unwrap_or(0);
    Snapshot {
        mode,
        enabled,
        active: ACTIVE.load(Ordering::SeqCst) > 0,
        targets: TARGETS.load(Ordering::SeqCst),
        secondary: SECONDARIES.load(Ordering::SeqCst),
        hidden,
        rehidings: REHIDES.load(Ordering::SeqCst),
        auto_hide: AUTO_HIDE.load(Ordering::SeqCst),
        since_unix: SINCE_UNIX.load(Ordering::SeqCst),
        error: LAST_ERROR.lock().ok().and_then(|e| e.clone()),
        forced: FORCE_HIDE.load(Ordering::SeqCst),
    }
}

// ---------------------------------------------------------------- 枚举与开关

/// 一个任务栏窗口：句柄、是否副屏、当前是否可见。
type TrayWindow = (isize, bool, bool);

/// 按类名收集任务栏。**每次调用都重新枚举**：Explorer 重启、显示器热插拔、
/// 改分辨率都会换掉句柄，缓存句柄只会藏到一个已经不存在的窗口上。
fn tray_windows() -> Result<Vec<TrayWindow>, String> {
    struct Ctx {
        found: Vec<TrayWindow>,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> i32 {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return 1;
        }
        let class = String::from_utf16_lossy(&buf[..n as usize]);
        let secondary = if class == PRIMARY {
            false
        } else if class == SECONDARY {
            true
        } else {
            return 1;
        };
        ctx.found.push((hwnd, secondary, IsWindowVisible(hwnd) != 0));
        1
    }

    let mut ctx = Ctx { found: Vec::new() };
    let ok = unsafe { EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM) };
    if ok == 0 && ctx.found.is_empty() {
        return Err("EnumWindows 失败".to_owned());
    }
    Ok(ctx.found)
}

#[derive(Default)]
struct Sweep {
    targets: usize,
    secondary: usize,
    hidden: usize,
    auto_hide: bool,
    error: Option<String>,
}

impl Sweep {
    fn summary(&self) -> String {
        format!(
            "(targets={} secondary={} hidden={} auto_hide={}{})",
            self.targets,
            self.secondary,
            self.hidden,
            self.auto_hide,
            match &self.error {
                Some(err) => format!(" error={err}"),
                None => String::new(),
            }
        )
    }
}

/// 把当前所有**可见的**任务栏藏起来，并把句柄记进账本。
fn sweep() -> Sweep {
    let mut out = Sweep::default();
    let windows = match tray_windows() {
        Ok(w) => w,
        Err(err) => {
            out.error = Some(err.clone());
            set_error(Some(err));
            return out;
        }
    };
    out.targets = windows.len();

    let mut ours = HIDDEN.lock().unwrap_or_else(|e| e.into_inner());
    // 句柄失效的先从账本里清掉，否则健康检查会一直报着几个不存在的窗口。
    ours.retain(|hwnd| unsafe { IsWindow(*hwnd) } != 0);

    for (hwnd, secondary, visible) in windows {
        if secondary {
            out.secondary += 1;
        }
        if !visible {
            // 存在但不可见：要么是用户自己开了自动隐藏，要么是上一轮藏了还没
            // 恢复。后者在账本里，前者不在 —— 这个区分就是恢复时不乱动别人的
            // 全部依据。
            if !ours.contains(&hwnd) {
                out.auto_hide = true;
            } else {
                out.hidden += 1;
            }
            continue;
        }
        unsafe { ShowWindow(hwnd, SW_HIDE) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            if !ours.contains(&hwnd) {
                ours.push(hwnd);
            }
            out.hidden += 1;
        } else {
            out.error = Some(format!("hwnd 0x{hwnd:x} 拒绝隐藏"));
        }
    }
    let ours_count = ours.len();
    drop(ours);

    TARGETS.store(out.targets, Ordering::SeqCst);
    SECONDARIES.store(out.secondary, Ordering::SeqCst);
    AUTO_HIDE.store(out.auto_hide, Ordering::SeqCst);
    set_error(out.error.clone());
    // 账本里有东西就该落盘：哪怕这一轮一个新窗口都没藏成（例如全都在自动隐藏
    // 状态），下次启动也还有账可查。
    if ours_count > 0 {
        persist();
    }
    out
}

fn start_watchdog() {
    if WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(|| {
        // 两个来源任一还在，巡查就得继续：只有守卫没有强制时，最后一个人退出就停。
        while ACTIVE.load(Ordering::SeqCst) > 0 || FORCE_HIDE.load(Ordering::SeqCst) {
            thread::sleep(WATCH_INTERVAL);
            if ACTIVE.load(Ordering::SeqCst) == 0 && !FORCE_HIDE.load(Ordering::SeqCst) {
                break;
            }
            let out = sweep();
            if out.hidden > 0 {
                REHIDES.fetch_add(1, Ordering::SeqCst);
            }
        }
        WATCHDOG.store(false, Ordering::SeqCst);
    });
}

/// 只把我们藏过的显示回来。返回真正恢复的数量。
fn restore_hidden() -> usize {
    let mut shown = 0;
    if let Ok(mut ours) = HIDDEN.lock() {
        for hwnd in ours.drain(..) {
            if unsafe { IsWindow(hwnd) } != 0 && unsafe { IsWindowVisible(hwnd) } == 0 {
                unsafe { ShowWindow(hwnd, SW_SHOW) };
                shown += 1;
            }
        }
    }
    if let Some(path) = state_path() {
        let _ = std::fs::remove_file(path);
    }
    shown
}

// ---------------------------------------------------------------- 账本

fn state_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(crate::layout::at(exe.parent()?, crate::layout::LOGS_DIR).join(STATE_FILE))
}

/// 落盘。写不成只影响"强杀后能不能自愈"，不该拦住串流 —— 与录音设备账本
/// 同一个取舍。
fn persist() {
    let Some(path) = state_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let list = HIDDEN.lock().map(|v| v.clone()).unwrap_or_default();
    match serde_json::to_string(&list) {
        Ok(body) => {
            if let Err(err) = std::fs::write(&path, body) {
                log::warn!("taskbar: 写不了 {}：{err}（强杀后不会自动还原）", path.display());
            }
        }
        Err(err) => log::warn!("taskbar: 账本序列化失败：{err}"),
    }
}

fn set_error(err: Option<String>) {
    if let Ok(mut slot) = LAST_ERROR.lock() {
        *slot = err;
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
