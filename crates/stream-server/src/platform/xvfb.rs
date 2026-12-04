//! Linux 显示服务器的能力检查与预备（`xvfb`）。
//!
//! Windows 分支在安装/启动时做的那套"先查环境、不合格就补"在这里有一个对应
//! 物：**Linux 要的"合格"不是"装没装"，而是"这个 X server 支不支持运行时改
//! 桌面尺寸、有没有共享帧缓冲扩展"**。库存 Xvfb 两条都不满足，而缺了它们
//! 就只能退回"固定分辨率 + 缩放"，也就是指针偏移与静止屏 0 fps 的来源。
//!
//! 所以这个模块回答四个问题，并给出第四条的可执行答案：
//!
//! 1. 现在这个 `DISPLAY` 是什么尺寸、最大能到多少？（[`probe`]）
//! 2. 它够不够用？（[`Capability::usable`]）
//! 3. 不够用的话，带补丁的 Xvfb 在哪、要不要现编？（[`ensure_binary`]）
//! 4. 由我们自己起一个（`DISPLAY` 没设的时候）还是交给外面那个？（[`ensure_session`]）
//!
//! # 为什么不"探测失败就重建 X server"
//!
//! 一个已经在跑桌面会话的 X server 下面挂着别人的窗口、别人的输入焦点。杀掉它
//! 等于把用户的工作一起杀掉。所以这里的口径是：**自己起的才自己换**；外面起的
//! 只报"不合格 + 二进制已备好 + 怎么切换"，把决定权留给启动脚本或人。
//!
//! # 为什么编译期不依赖 Xlib
//!
//! 判断全靠 `xrandr` / `xdpyinfo` 两条外部命令的输出（本 crate 在 Linux 上已经
//! 依赖 `xcb` 与 `X11`，但那两个只覆盖"抓屏与注入"）。用命令行不只是省 FFI：
//! 这四条判据在 CI 里能被单元测试直接喂字符串验证，而 FFI 版本只能在真 X 上
//! 才跑得起来。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 探测结果。
#[derive(Debug, Clone, Default)]
pub struct Capability {
    /// `DISPLAY` 的原值（`None` = 没设）。
    pub display: Option<String>,
    /// `xrandr --query` 报的 current 尺寸。
    pub current: Option<(u32, u32)>,
    /// `xrandr --query` 报的 maximum 尺寸。
    pub max: Option<(u32, u32)>,
    /// `SELKIES-FRAMEBUFFER` 是否在场。
    pub framebuffer: bool,
    /// 探测过程中遇到的第一个错误（没有输出、命令不存在等）。
    pub error: Option<String>,
}

impl Capability {
    /// 能不能运行时改尺寸。判据是"上限大于当前"，这正是补丁 1 与库存 Xvfb 的
    /// 差别：库存恒等，补丁报 32767。
    pub fn resizable(&self) -> bool {
        match (self.current, self.max) {
            (Some(cur), Some(max)) => max.0 > cur.0 || max.1 > cur.1,
            _ => false,
        }
    }

    /// 够不够跑"桌面 = 客户端尺寸"这条铁律。
    pub fn usable(&self) -> bool {
        self.resizable() && self.framebuffer
    }

    /// 一行给人看的结论。
    pub fn summary(&self) -> String {
        let cur = self
            .current
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "?".to_owned());
        let max = self
            .max
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "?".to_owned());
        format!(
            "display={} current={cur} max={max} 可改尺寸={} framebuffer扩展={}{}",
            self.display.as_deref().unwrap_or("<未设置>"),
            if self.resizable() { "是" } else { "否" },
            if self.framebuffer { "在" } else { "缺" },
            self.error
                .as_deref()
                .map(|e| format!(" 错误：{e}"))
                .unwrap_or_default()
        )
    }
}

/// 跑一条命令，返回 stdout（失败时 `Err(stderr)`）。
fn capture(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{cmd} 无法执行：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd} 退出码 {:?}：{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 取一个 token 的前导数字（`xrandr` 把 `1440,` 带着逗号写出来）。
fn leading_u32(tok: &str) -> Option<u32> {
    let digits: String = tok.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok()
}

/// 从 `xrandr --query` 的第一行解析 `current W x H` 与 `maximum W x H`。
pub fn parse_sizes(query: &str) -> (Option<(u32, u32)>, Option<(u32, u32)>) {
    let first = query.lines().next().unwrap_or("");
    let mut current = None;
    let mut max = None;
    for (key, slot) in [("current ", &mut current), ("maximum ", &mut max)] {
        if let Some(pos) = first.find(key) {
            let mut it = first[pos + key.len()..].split_whitespace();
            let w = it.next().and_then(leading_u32);
            let _x = it.next();
            let h = it.next().and_then(leading_u32);
            if let (Some(w), Some(h)) = (w, h) {
                *slot = Some((w, h));
            }
        }
    }
    (current, max)
}

/// 探测当前 `DISPLAY`。
pub fn probe() -> Capability {
    let mut cap = Capability {
        display: std::env::var("DISPLAY").ok().filter(|s| !s.trim().is_empty()),
        ..Capability::default()
    };
    if cap.display.is_none() {
        cap.error = Some("DISPLAY 未设置".to_owned());
        return cap;
    }
    match capture("xrandr", &["--query"]) {
        Ok(out) => {
            let (current, max) = parse_sizes(&out);
            cap.current = current;
            cap.max = max;
        }
        Err(e) => cap.error = Some(e),
    }
    if let Ok(out) = capture("xdpyinfo", &["-queryExtensions"]) {
        cap.framebuffer = out.contains("SELKIES-FRAMEBUFFER");
    }
    cap
}

// ---------------------------------------------------------------------------
// 二进制在哪
// ---------------------------------------------------------------------------

/// 资源目录：`<exe 目录>/res/xvfb`，开发布局下回落到 `<exe 目录>/../../res/xvfb`。
pub fn res_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var("CLOUD_STREAM_XVFB_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().ok()?;
    let base = exe.parent()?;
    for candidate in [
        base.join("res/xvfb"),
        base.join("../../res/xvfb"),
        base.join("../res/xvfb"),
    ] {
        if candidate.join("build.sh").is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 缓存里那份编好的二进制。
pub fn cached_binary() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let path = PathBuf::from(home).join(".cache/cloud-stream/xvfb/out/Xvfb");
    path.is_file().then_some(path)
}

/// 找可用的 Xvfb：`CLOUD_STREAM_XVFB` → 缓存 → 现编。
pub fn ensure_binary() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var("CLOUD_STREAM_XVFB")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
    {
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("CLOUD_STREAM_XVFB 指向的文件不存在：{}", p.display()));
    }
    if let Some(p) = cached_binary() {
        return Ok(p);
    }
    let res = res_dir().ok_or_else(|| {
        "找不到 res/xvfb（构建脚本与补丁），也无法定位缓存目录".to_owned()
    })?;
    let script = res.join("build.sh");
    log::info!(
        "带补丁的 Xvfb 不在缓存里，开始构建：{}（约 2–4 分钟，需要 root 装构建依赖）",
        script.display()
    );
    let status = Command::new("bash")
        .arg(&script)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("无法执行 {}：{e}", script.display()))?;
    if !status.success() {
        return Err(format!(
            "构建失败（退出码 {:?}），原始报错见 stderr；缺依赖时可先跑 `bash {}` 看缺哪个包",
            status.code(),
            script.display()
        ));
    }
    cached_binary().ok_or_else(|| "构建结束但缓存里没有 Xvfb".to_owned())
}

// ---------------------------------------------------------------------------
// 起一个自己管的 Xvfb
// ---------------------------------------------------------------------------

/// 自己起起来的那个会话。
///
/// `child` 是 `Option`，因为"这个显示号"可能在本次进程启动之前就由上一轮自己
/// 起好了。那种情况下我们只是**接上**它（[`reuse`]），不拥有它的生命周期 ——
/// 游戏还画在上面，杀它就是杀画面。
#[derive(Debug)]
pub struct Session {
    pub display: String,
    pub binary: PathBuf,
    pub size: (u32, u32),
    pub child: Option<Child>,
}

impl Session {
    /// 是复用上一轮的显示，还是这一轮新起的。
    pub fn reused(&self) -> bool {
        self.child.is_none()
    }

    pub fn describe(&self) -> String {
        format!(
            "{}x{} on {}（{}{}）",
            self.size.0,
            self.size.1,
            self.display,
            self.binary.display(),
            if self.reused() { "，复用上一轮" } else { "" }
        )
    }
}

/// root window 上打的标记：证明"这个 display 是我们起的"，不是别人的桌面。
///
/// 判据只认它，不认"这个号看着没人用" —— 后者在回滚 / 强杀之后完全不可信：
/// socket 文件被抹掉了、旧 server 还在跑，按文件选号会挑到同一个号再启一次，
/// 新 server 抢不到号退出，而我们却连到了一个不属于本进程的显示。
const MARK_PROP: &str = "CLOUD_STREAM_XVFB";

/// 上一轮用的显示号落在这里，下次启动先试它。
const STATE_NAME: &str = "display";

/// 这个 display 有 server 在应答吗。
fn live(display: &str) -> bool {
    capture("xdpyinfo", &["-display", display]).is_ok()
}

/// 这个 display 是我们自己起的吗（root 上有 [`MARK_PROP`]）。
///
/// 判据是 `xprop` 的**值**，不是"输出里出现过这个名字" —— 属性不存在时 xprop
/// 打印的是 `CLOUD_STREAM_XVFB:  not found.`，按包含关系判断会把全世界都当成
/// 自己的（这一版第一次跑就复用了别人的 :98）。
fn ours(display: &str) -> bool {
    capture("xprop", &["-display", display, "-root", MARK_PROP])
        .map(|out| marker_present(&out))
        .unwrap_or(false)
}

/// `xprop -root <name>` 的输出里到底有没有这条值。
///
/// 存在的形态是 `CLOUD_STREAM_XVFB(STRING) = "1234"`；不存在是
/// `CLOUD_STREAM_XVFB:  not found.`。判据必须是"有等号且没有 not found" ——
/// 只按"输出里出现了名字"判断，会把所有没有这条属性的 server 都认成自己的。
pub fn marker_present(out: &str) -> bool {
    out.contains('=') && !out.contains("not found")
}

/// 打标记。失败只影响"下次能不能复用"，不影响本轮。
fn mark(display: &str) {
    let pid = std::process::id().to_string();
    if let Err(err) = capture(
        "xprop",
        &[
            "-display",
            display,
            "-root",
            "-f",
            MARK_PROP,
            "8s",
            "-set",
            MARK_PROP,
            &pid,
        ],
    ) {
        log::warn!("display: 标记 {display} 失败（{err}）；下次启动不会复用这一轮");
    }
}

fn state_file(state: Option<&Path>) -> Option<PathBuf> {
    state.map(|dir| dir.join(STATE_NAME))
}

fn read_persisted(state: Option<&Path>) -> Option<u32> {
    let path = state_file(state)?;
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<u32>().ok().filter(|n| (90..120).contains(n))
}

fn persist(state: Option<&Path>, num: u32) {
    let Some(path) = state_file(state) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = std::fs::write(&path, format!("{num}\n")) {
        log::warn!("display: 记录显示号 {num} 失败（{err}）");
    }
}

/// 接上一轮自己起、现在还活着的那个显示，优先上一轮用过的号。
///
/// 这条路径存在的唯一理由：**采集点和被控程序必须在同一个 display 上**。进程
/// 重启时若另起一个号，游戏还在旧号上画，采集在新号上读 —— 每帧都是纯零，
/// 前端看到的就是"没有图像 + fps 0–1"。
fn reuse(binary: &Path, width: u32, height: u32, state: Option<&Path>) -> Option<Session> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(n) = read_persisted(state) {
        candidates.push(format!(":{n}"));
    }
    for n in 90..120u32 {
        if !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() {
            continue;
        }
        let display = format!(":{n}");
        if !candidates.iter().any(|c| c == &display) {
            candidates.push(display);
        }
    }
    for display in candidates {
        if !live(&display) || !ours(&display) {
            continue;
        }
        std::env::set_var("DISPLAY", &display);
        if let Ok(num) = display[1..].parse::<u32>() {
            persist(state, num);
        }
        return Some(Session {
            display,
            binary: binary.to_owned(),
            size: (width, height),
            child: None,
        });
    }
    None
}

/// 找一个真的没被占用的 display 号（`:90` 起）。
///
/// "没被占用"必须同时满足两件事：没有 lock/socket 文件，**而且没有 server 在
/// 应答**。只看文件会在"文件被回滚抹掉、进程还活着"的场景里选到一个活着的号。
fn free_display() -> Option<String> {
    for n in 90..120u32 {
        let lock = PathBuf::from(format!("/tmp/.X{n}-lock"));
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        let display = format!(":{n}");
        if !lock.exists() && !sock.exists() && !live(&display) {
            return Some(display);
        }
    }
    None
}

/// 起一个 Xvfb：`-screen 0 WxHx24 -nolisten tcp -fakescreenfps <fps>`；
/// 上一轮自己起的还活着就接上它（见 [`reuse`]）。
///
/// `-fakescreenfps` 是补丁 4 的入口：假 vblank 就以这个速率跑；pipeline 之后
/// 还会按真实出帧节奏写 `_FAKE_SCREEN_FPS`（那是 M8 的事），这里是地板。
pub fn start(
    binary: &Path,
    width: u32,
    height: u32,
    fps: u32,
    state: Option<&Path>,
) -> Result<Session, String> {
    if let Some(session) = reuse(binary, width, height, state) {
        // 显示号是**会话属性**：换了号，游戏就被落在旧号上，采集读到的每一帧都是零。
        log::info!(
            "display: 复用 {}（上一轮自己起的 Xvfb 仍在运行，不换号）",
            session.display
        );
        return Ok(session);
    }
    let display = free_display().ok_or_else(|| "没有空闲的 X display 号（:90–:119）".to_owned())?;
    let num: u32 = display[1..]
        .parse()
        .map_err(|e| format!("解析显示号失败（{display}）：{e}"))?;
    let child = Command::new(binary)
        .arg(&display)
        .args([
            "-screen",
            "0",
            &format!("{width}x{height}x24"),
            "-nolisten",
            "tcp",
            "-fakescreenfps",
            &fps.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("起 Xvfb 失败：{e}"))?;

    let sock = PathBuf::from(format!("/tmp/.X11-unix/X{num}"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if sock.exists() {
            std::env::set_var("DISPLAY", &display);
            mark(&display);
            persist(state, num);
            return Ok(Session {
                display,
                binary: binary.to_owned(),
                size: (width, height),
                child: Some(child),
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("Xvfb 在 5 秒内没有就绪（{display}）"))
}

/// 启动期的显示环境口径。
#[derive(Debug)]
pub enum StartupDisplay {
    /// 外面起的 X server，且合格。
    Existing(Capability),
    /// 我们自己起的（`DISPLAY` 原本没设）。
    Started(Session),
    /// 外面起的，但不合格 —— 二进制已备好，不替人做主。
    Unusable(Capability, PathBuf),
    /// 完全没有 X，也没有能用的 Xvfb。
    None(String),
}

/// 启动期检查：先探，必要时补。
///
/// `state` 是放"上一轮显示号"的目录（一般在 `<工作目录>/logs` 下）。传 `None`
/// 时只是不复用上一轮、也不能保证下次可复用，不影响本次可用性。
pub fn ensure_session(
    width: u32,
    height: u32,
    fps: u32,
    state: Option<&Path>,
) -> StartupDisplay {
    let cap = probe();
    if cap.display.is_some() {
        if cap.usable() {
            return StartupDisplay::Existing(cap);
        }
        // 外面起的：只备二进制 + 把话说清楚。
        return match ensure_binary() {
            Ok(bin) => StartupDisplay::Unusable(cap, bin),
            Err(e) => StartupDisplay::None(format!("{}；且 {}", cap.summary(), e)),
        };
    }
    // DISPLAY 没设：我们自己管 —— 先看上一轮那个还在不在，再决定起不起。
    let bin = match ensure_binary() {
        Ok(b) => b,
        Err(e) => return StartupDisplay::None(e),
    };
    match start(&bin, width, height, fps, state) {
        Ok(session) => StartupDisplay::Started(session),
        Err(e) => StartupDisplay::None(e),
    }
}

/// `--ops display`：打印能力结论；带 `build` 时把二进制备好（缺就编）。
pub fn run_op(json: bool, build: bool) -> i32 {
    let cap = probe();
    let binary = if build {
        match ensure_binary() {
            Ok(p) => Some(p),
            Err(e) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({ "ok": false, "capability": cap.summary(), "error": e })
                    );
                } else {
                    eprintln!("display: {}", cap.summary());
                    eprintln!("display: {e}");
                }
                return 1;
            }
        }
    } else {
        cached_binary()
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": cap.usable(),
                "display": cap.display,
                "current": cap.current,
                "max": cap.max,
                "resizable": cap.resizable(),
                "framebuffer": cap.framebuffer,
                "binary": binary.map(|p| p.display().to_string()),
                "summary": cap.summary(),
            })
        );
    } else {
        println!("{}", cap.summary());
        match &binary {
            Some(p) => println!("  带补丁的 Xvfb：{}", p.display()),
            None => println!("  带补丁的 Xvfb：未备好（`--ops display --ops-build` 可现编）"),
        }
        if cap.usable() {
            println!("  结论：合格，桌面可以按客户端尺寸真改");
        } else {
            println!("  结论：不合格。库存 Xvfb 改不了尺寸，指针偏移与静止屏 0 fps 都由此而来");
        }
    }
    if cap.usable() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_must_be_a_value_not_a_name() {
        // 没有这条属性时 xprop 打印的是 not found：不能当成"是我们的"。
        assert!(!marker_present(
            "CLOUD_STREAM_XVFB:  not found.\n"
        ));
        assert!(marker_present("CLOUD_STREAM_XVFB(STRING) = \"1234\"\n"));
    }

    #[test]
    fn parses_patched_query() {
        let q = "Screen 0: minimum 1 x 1, current 1710 x 794, maximum 32767 x 32767\n\
                 screen connected 1710x794+0+0 0mm x 0mm";
        assert_eq!(parse_sizes(q), (Some((1710, 794)), Some((32767, 32767))));
        let cap = Capability {
            display: Some(":99".into()),
            current: Some((1710, 794)),
            max: Some((32767, 32767)),
            framebuffer: true,
            error: None,
        };
        assert!(cap.resizable());
        assert!(cap.usable());
    }

    #[test]
    fn stock_xvfb_is_not_resizable() {
        let q = "Screen 0: minimum 1 x 1, current 1920 x 1080, maximum 1920 x 1080\n\
                 screen connected 1920x1080+0+0 0mm x 0mm";
        let (cur, max) = parse_sizes(q);
        let cap = Capability {
            display: Some(":99".into()),
            current: cur,
            max,
            framebuffer: false,
            error: None,
        };
        assert!(!cap.resizable());
        assert!(!cap.usable());
        assert!(cap.summary().contains("可改尺寸=否"));
    }
}
