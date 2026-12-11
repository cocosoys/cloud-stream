//! #7 (M8): 假 vblank 与真实出帧节奏同源。
//!
//! 补丁 4 之后，Xvfb 的假 vblank 速率有两个入口：
//!
//! * 启动参数 `-fakescreenfps <fps>` —— **地板**，进程起来就定死，改不了；
//! * root window 上的 `_FAKE_SCREEN_FPS`（CARDINAL，单位 Hz）—— 运行期可改、
//!   可 `xprop -remove` 摘掉（摘掉就退回地板）。
//!
//! 为什么必须做这件事：上游 `pace.rs` 的注释是 "A capture renders on its frame
//! timer" —— 采集这一侧是按假 vblank 走的。地板定 60 而 pipeline 实际只出 30，
//! 一半 vblank 纯空转（抓到的还是同一张图，`wb=` 上去、`new=` 不动）；地板定得
//! 比真实出帧低，画面一变就被 vblank 卡住，damage 再多也挤不进下一拍。
//!
//! 这里取的口径是**本窗口真正出帧的速率**（`new + repeat + 复用` 除以窗口秒数），
//! 不是"新帧数"。原因是反馈稳定：静止桌面靠 repeat 撑着（游戏模式
//! `repeat_every=1`），出帧仍是 60；若改用"新帧数"，静止时读 2 Hz，写回去就把
//! vblank 压到 2 Hz，下一窗口的新帧更少 —— 自己把自己饿死，正反馈锁死。
//!
//! 写属性用 `xprop` 子进程，和 `display_linux.rs` 用 `xrandr` 子进程是同一个
//! 理由：每次变化只发生在统计窗口（5 s）边界，fork 的代价在这个尺度上不可见，
//! 换来的是不需要为 XChangeProperty 写一套 FFI，编译期风险为零。

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// 补丁 4 读的那个属性名。
const PROP: &str = "_FAKE_SCREEN_FPS";
/// 假 vblank 的下限：再低就等于把桌面冻住，Xvfb 自己的地板也是这个量级。
const MIN_HZ: u32 = 1;
/// 上限：32767x32767 的假 vblank 也远用不到 240 Hz 以上，钳住避免把属性写成
/// 一个 Xvfb 侧算不出来的频率。
const MAX_HZ: u32 = 240;

/// 外部（`STOP_VIDEO` / 会话清理）摘过属性时置位，让 beat 侧的 `Writer` 知道
/// "我缓存的 60 Hz 已经不在 root window 上了"，下一个窗口必须重写。
/// 少了它就会出现：停流摘掉 → 恢复推流后 `last == Some(60)` 判定"没变化"
/// 而永远不写回（实测踩到过，属性一直是 not found）。
static EXTERNAL_CLEAR: AtomicBool = AtomicBool::new(false);

/// 把一个窗口的"出帧数 / 秒数"折算成要写的 Hz。纯函数，便于单测。
///
/// 返回 `None` 表示这个窗口没有可用读数（时长为 0 或一帧都没出），调用方应当
/// 保持上一次的值而不是写 0。
pub fn hz_from_window(frames: u64, secs: f64) -> Option<u32> {
    if frames == 0 || !(secs.is_finite()) || secs <= 0.0 {
        return None;
    }
    let hz = (frames as f64 / secs).round();
    if hz <= 0.0 {
        return None;
    }
    Some((hz as u32).clamp(MIN_HZ, MAX_HZ))
}

/// 带缓存的写入器：只在速率真的变化时才 fork 一次 `xprop`。
#[derive(Default)]
pub struct Writer {
    last: Option<u32>,
    /// 上一次写入失败时的值，避免每 5 s 重试同一条坏命令刷日志。
    failed: Option<u32>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按窗口读数更新属性。返回真正写下去的值（没变化或写失败时为 `None`）。
    pub fn apply(&mut self, frames: u64, secs: f64) -> Option<u32> {
        if EXTERNAL_CLEAR.swap(false, Ordering::SeqCst) {
            self.last = None;
            self.failed = None;
        }
        let hz = hz_from_window(frames, secs)?;
        if self.last == Some(hz) || self.failed == Some(hz) {
            return None;
        }
        if set_hz(hz) {
            self.last = Some(hz);
            self.failed = None;
            Some(hz)
        } else {
            self.failed = Some(hz);
            log::warn!("vblank: 写 {PROP}={hz} 失败（xprop 不可用？），保持上一次的值");
            None
        }
    }

    /// 摘掉属性，退回 `-fakescreenfps` 的地板。停流时调用。
    pub fn clear(&mut self) {
        if self.last.is_none() && self.failed.is_none() {
            return;
        }
        clear();
        self.last = None;
        self.failed = None;
    }
}

/// 写一次 `_FAKE_SCREEN_FPS`。成功返回 true。
#[cfg(not(windows))]
pub fn set_hz(hz: u32) -> bool {
    let ok = Command::new("xprop")
        .args([
            "-root",
            "-f",
            PROP,
            "32c",
            "-set",
            PROP,
            &hz.clamp(MIN_HZ, MAX_HZ).to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        log::info!("vblank: {PROP}={hz}（假 vblank 跟随真实出帧节奏）");
    }
    ok
}

/// 摘掉 `_FAKE_SCREEN_FPS`。成功返回 true。
#[cfg(not(windows))]
pub fn clear() -> bool {
    let ok = Command::new("xprop")
        .args(["-root", "-remove", PROP])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    EXTERNAL_CLEAR.store(true, Ordering::SeqCst);
    if ok {
        log::info!("vblank: {PROP} 已摘除（假 vblank 回到启动参数地板）");
    }
    ok
}

// Windows 分支没有假 vblank 这回事：DXGI 的节拍由 Present 自己决定。
#[cfg(windows)]
pub fn set_hz(_hz: u32) -> bool {
    false
}

#[cfg(windows)]
pub fn clear() -> bool {
    EXTERNAL_CLEAR.store(true, Ordering::SeqCst);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_rate_rounds_to_nearest_hz() {
        assert_eq!(hz_from_window(300, 5.0), Some(60));
        assert_eq!(hz_from_window(151, 5.0), Some(30));
        // 30.2 → 30
        assert_eq!(hz_from_window(302, 10.0), Some(30));
    }

    #[test]
    fn empty_window_keeps_previous_value() {
        assert_eq!(hz_from_window(0, 5.0), None);
        assert_eq!(hz_from_window(10, 0.0), None);
        assert_eq!(hz_from_window(10, f64::NAN), None);
    }

    #[test]
    fn rate_is_clamped() {
        // 下限那一条以前写的是 `hz_from_window(1, 5.0) == Some(MIN_HZ)`，但 1 帧 /
        // 5 秒 = 0.2 Hz，四舍五入是 0 —— 实现按"这个窗口没有可用读数"返回 `None`
        // （调用方保持上一次的值，而不是往 xprop 里写 0）。**实现是对的，断言是
        // 旧的**：`(hz as u32)` 恒 >= 1 之后 MIN 这个钳位本来就永远不会触发。
        // 顺手把它留下来当"回归基线里不该有红灯"的证明。
        assert_eq!(hz_from_window(1, 5.0), None);

        // 真正的钳位只有上限有作用。
        assert_eq!(hz_from_window(5000, 5.0), Some(MAX_HZ));

        // 边界：刚好 1 Hz 时不该被钳掉。
        assert_eq!(hz_from_window(1, 1.0), Some(MIN_HZ));
    }
}
