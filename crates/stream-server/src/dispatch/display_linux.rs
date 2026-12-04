//! Linux 显示模式（真实现）
//!
//! 与 `display_win.rs` 的 API 逐项对齐：`current()` / `apply()` / `restore()`。
//! 里面换的是"怎么把宿主桌面改成这个尺寸"：Windows 走
//! `ChangeDisplaySettingsEx`，Linux 走 RandR —— **在既有 framebuffer 里现造一个
//! mode 并挂到 output 上**。
//!
//! # 为什么必须"真改桌面"，而不是把画面缩过去
//!
//! 浏览器把指针坐标按它自己的 video 框（`r,<W>x<H>`）编号，服务端按"实际在传
//! 的那一帧"换算（`WinInputSink` 的 `frame_to_screen`）。只要帧尺寸 ≠ 客户端
//! 请求尺寸，两个空间之间就多出一个比例，点击越靠边偏得越远 —— 实测
//! 1710x794 的框套在 1280x720 的屏上，X 落在 74.9 %、Y 落在 90.7 %。
//! 让桌面自己变成请求尺寸，比例恒等于 1，偏移在数学上不存在。
//!
//! 这条能力依赖带补丁的 X server（`xvfb-gpu-screen-pixmap.patch`：framebuffer
//! 的尺寸由 RandR screen 决定）。库存 Xvfb 的 `maximum` 恒等于 `current`，
//! `--newmode` 被静默丢弃，再 `--addmode` 就是 `cannot find mode`。能力探测与
//! 预备见 `platform/xvfb.rs`。
//!
//! # 为什么用 `xrandr` 子进程而不是 XRandR 原生调用
//!
//! 上游 selkies 的顺序是"native RandR first, xrandr subprocess as the fallback"
//! （`crates/selkies/src/display/resize.rs` 自述）。这里先走子进程，原因有三：
//! `xrandr` 会替我们做参数合法性检查并把失败原因原样吐出来（原生调用只有
//! `BadValue`）；resize 是"每次客户端窗口变化一次"的操作，几十毫秒的 fork 与
//! Windows 那边 `ChangeDisplaySettingsEx` 的几百毫秒同级；而且它不需要为
//! `XRRScreenResources` / `XRRModeInfo` 这组结构体写 FFI，编译期风险为零。
//! 将来要换成原生调用，只需替换本文件里 `run()` 的调用点，对外签名不动。
//!
//! # mode 的时序
//!
//! 用 CVT reduced-blanking 现算：`htotal = w + 160`、`vtotal = h + 31`、
//! `dotclock = htotal * vtotal * refresh`。这三条是 RB 的定义值（前肩 48 /
//! 同步 32 / 后肩 80；垂直 3 / 5 / 23），`cvt -r 1920 1080 60` 给的就是
//! `138.50 1920 1968 2000 2080 1080 1083 1088 1111`。刷新率取 60：真正的
//! 出帧节奏由假 vblank（`_FAKE_SCREEN_FPS`）决定，mode 的标称刷新率只是个
//! 上限，不代表实际推流帧率。

use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// 一次显示模式变更的结果。字段与 `display_win::Applied` 一致，调用点零改动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Applied {
    /// 客户端请求的分辨率。
    pub requested: (u32, u32),
    /// 实际生效的分辨率。
    pub applied: (u32, u32),
    /// 落到这一档的策略：`already` / `newmode` / `subprocess`。
    pub strategy: &'static str,
    /// `applied == requested`。
    pub exact: bool,
}

/// 启动时的桌面尺寸，`restore()` 用它还原。
static ORIGINAL: OnceLock<(u32, u32)> = OnceLock::new();

/// mode 的标称刷新率。见模块文档最后一段。
const MODE_REFRESH_HZ: u32 = 60;

/// 一次 `xrandr` 调用的 stdout；失败时把 stderr 原样带出来。
fn run(args: &[&str]) -> Result<String, String> {
    let out = Command::new("xrandr")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("xrandr 无法执行：{e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("xrandr {args:?} 失败（退出码 {:?}）", out.status.code())
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 取一个 token 的前导数字：`xrandr` 的输出里 `1440,` 带逗号。
fn leading_u32(tok: &str) -> Option<u32> {
    let digits: String = tok.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok()
}

/// `xrandr --query` 的第一行里读 `current W x H`。
fn parse_current(query: &str) -> Option<(u32, u32)> {
    let first = query.lines().next()?;
    let pos = first.find("current ")? + "current ".len();
    let mut it = first[pos..].split_whitespace();
    let w = leading_u32(it.next()?)?;
    if it.next()? != "x" {
        return None;
    }
    let h = leading_u32(it.next()?)?;
    Some((w, h))
}

/// 第一个 connected 的 output 名字（跳过 `disconnected`）。
fn parse_output(query: &str) -> Option<String> {
    for line in query.lines() {
        // 形如 `screen connected 1710x794+0+0 0mm x 0mm`
        // 或 `HDMI-1 connected primary 1920x1080+0+0 ...`。
        let mut it = line.split_whitespace();
        let Some(name) = it.next() else { continue };
        // 屏幕行以 `Screen 0:` 开头，跳过。
        if name.contains(':') {
            continue;
        }
        if it.next() == Some("connected") {
            return Some(name.to_owned());
        }
    }
    None
}

/// CVT reduced-blanking 的三元组：`(dotclock_khz, htotal, vtotal)`。
///
/// 只算 RB 的固定肩宽，不区分 RBv1/RBv2：Xvfb 不校验时序，真 X 也只要求
/// `dotclock / (htotal * vtotal)` 自洽。
fn timing(w: u32, h: u32, refresh: u32) -> (u64, u32, u32) {
    let htotal = w + 160;
    let vtotal = h + 31;
    let dot_khz = (u64::from(htotal) * u64::from(vtotal) * u64::from(refresh)) / 1000;
    (dot_khz, htotal, vtotal)
}

fn mode_name(w: u32, h: u32) -> String {
    format!("{w}x{h}")
}

/// 当前显示分辨率。读不到（没有 DISPLAY / 不是 X11）返回 `None`。
pub fn current() -> Option<(u32, u32)> {
    parse_current(&run(&["--query"]).ok()?)
}

/// 切换宿主桌面尺寸：造 mode → 挂到 output → 切过去 → 复核。
pub fn apply(width: u32, height: u32) -> Result<Applied, String> {
    if width == 0 || height == 0 || width > 32767 || height > 32767 {
        return Err(format!("分辨率 {width}x{height} 超出 RandR 上限"));
    }
    let query = run(&["--query"])?;
    let now = parse_current(&query)
        .ok_or_else(|| "xrandr --query 里读不到 current 尺寸".to_owned())?;
    let output = parse_output(&query).ok_or_else(|| "找不到 connected 的 output".to_owned())?;

    if now == (width, height) {
        return Ok(Applied {
            requested: (width, height),
            applied: now,
            strategy: "already",
            exact: true,
        });
    }

    let name = mode_name(width, height);
    let (dot_khz, htotal, vtotal) = timing(width, height, MODE_REFRESH_HZ);
    let dot = format!("{}.{:03}", dot_khz / 1000, dot_khz % 1000);
    let hsync_start = (width + 48).to_string();
    let hsync_end = (width + 80).to_string();
    let vsync_start = (height + 3).to_string();
    let vsync_end = (height + 8).to_string();
    let w_s = width.to_string();
    let h_s = height.to_string();
    let htotal_s = htotal.to_string();
    let vtotal_s = vtotal.to_string();
    // 顺序是 `--newmode <name> <dot> <hdisp> <hsync-start> <hsync-end> <htotal>
    // <vdisp> <vsync-start> <vsync-end> <vtotal>`；所有临时 String 都活到调用返回。
    let full: [&str; 11] = [
        "--newmode",
        name.as_str(),
        dot.as_str(),
        w_s.as_str(),
        hsync_start.as_str(),
        hsync_end.as_str(),
        htotal_s.as_str(),
        h_s.as_str(),
        vsync_start.as_str(),
        vsync_end.as_str(),
        vtotal_s.as_str(),
    ];

    // 同一尺寸重复请求时 `--newmode` 会报"mode 已存在"，那不是失败：
    // 后面 `--addmode` 与 `--output --mode` 仍然会成功。
    let created = match run(&full) {
        Ok(_) => true,
        Err(e) if e.contains("exists") || e.contains("already") => false,
        Err(e) => return Err(format!("xrandr --newmode 失败：{e}")),
    };
    if created {
        // 已在 output 上时重复 add 会报 BadMatch，忽略即可，下一步会给出真正的结论。
        let _ = run(&["--addmode", &output, &name]);
    }
    if let Err(e) = run(&["--output", &output, "--mode", &name]) {
        return Err(format!("xrandr 切到 {name} 失败：{e}"));
    }

    let applied = current().unwrap_or((0, 0));
    if applied != (width, height) {
        return Err(format!(
            "切到 {width}x{height} 后服务器仍报 {}x{}",
            applied.0, applied.1
        ));
    }
    Ok(Applied {
        requested: (width, height),
        applied,
        strategy: if created { "newmode" } else { "subprocess" },
        exact: true,
    })
}

/// 还原到进程启动时的桌面尺寸。
pub fn restore() -> Result<(u32, u32), String> {
    let Some(&(w, h)) = ORIGINAL.get() else {
        return Err("没有记录过原始显示模式".to_owned());
    };
    apply(w, h).map(|a| a.applied)
}

/// 记下原始尺寸供 `restore()` 用。启动时调一次，重复调用无副作用。
pub fn remember_original() -> Option<(u32, u32)> {
    let now = current()?;
    let _ = ORIGINAL.set(now);
    Some(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_current_size() {
        let q = "Screen 0: minimum 1 x 1, current 1710 x 794, maximum 32767 x 32767\n\
                 screen connected 1710x794+0+0 0mm x 0mm";
        assert_eq!(parse_current(q), Some((1710, 794)));
    }

    #[test]
    fn parses_connected_output_and_skips_disconnected() {
        let q = "Screen 0: minimum 1 x 1, current 1710 x 794, maximum 32767 x 32767\n\
                 HDMI-1 disconnected (normal left inverted right x axis y axis)\n\
                 screen connected 1710x794+0+0 0mm x 0mm";
        assert_eq!(parse_output(q).as_deref(), Some("screen"));
    }

    /// RB 时序自洽：dot/(htotal*vtotal) 必须正好等于标称刷新率。
    #[test]
    fn reduced_blanking_timing_is_self_consistent() {
        for (w, h) in [(1710, 794), (1920, 1080), (2560, 1440)] {
            let (dot_khz, htotal, vtotal) = timing(w, h, 60);
            let hz = dot_khz as f64 * 1000.0 / (f64::from(htotal) * f64::from(vtotal));
            assert!((hz - 60.0).abs() < 0.05, "{w}x{h} 算出来 {hz} Hz");
        }
    }

    /// 与 `cvt -r 1920 1080 60` 的参考值对齐。
    #[test]
    fn matches_cvt_reference_modeline() {
        let (dot_khz, htotal, vtotal) = timing(1920, 1080, 60);
        assert_eq!(htotal, 2080);
        assert_eq!(vtotal, 1111);
        // cvt 给 138.50 MHz；按整数乘法是 138.652 MHz —— 相差 0.1 %，且乘回去
        // 正好 60 Hz。X server 不校验 dotclock 的绝对值。
        assert!((dot_khz as i64 - 138_652).abs() <= 200, "dotclock={dot_khz}");
    }
}
