//! Display enumeration and frame acquisition (design 8.1 row 1; stage 4.3).
//!
//! Stage1 boundary: fix on `is_primary()` for the only screen, no multi-monitor
//! polling. #42-1 adds the RustDesk-aligned backend switch (`set_gdi`) used by
//! the DXGI finite-recovery chain; a fatal open failure still aborts after the
//! outer recovery backoff budget is exhausted (design stage1-capture-recovery.md
//! section 4.3).
//!
//! Assembly mirrors the 0e bench chain (`crates/bench-capture/src/main.rs:55-74`):
//! `Display::all()` -> prefer `is_primary()` -> `Capturer::new(display)`.
//!
//! #65: the capturer now runs on its own thread (`CaptureWorker`) and publishes
//! the newest frame into a one-slot mailbox; the encode beat takes it with a
//! mutex + swap (microseconds) instead of calling `frame()` itself. Measured
//! reason: a single `frame()` call cost 8.5-11 ms on this VM (mapped-surface
//! compare inside scrap) which alone ate more than half of a 60 fps beat, so the
//! beat could never reach 16.7 ms. The 6.4 MB copy that used to sit on the beat
//! now also happens here, on the capture thread's own budget.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scrap::{Capturer, Display, Frame, TraitCapturer, TraitPixelBuffer};

#[cfg(not(windows))]
use crate::pipeline::selkies_fb;

/// How long the worker blocks inside `frame()`. Long enough to stay off the CPU
/// when the desktop is static, short enough that new content is picked up well
/// inside one beat.
///
/// #7 (M7): 20 ms was quantised to *more* than a 60 fps beat (16.7 ms), so the
/// capture side could hand over a frame one full interval late — the beat then
/// had nothing new to send and repeated, and the page showed 60 Hz of stale
/// pictures. 4 ms keeps the damage poll well inside a 120 fps budget while a
/// static desktop still costs only ~250 cheap `XDamage` wakeups/s (each one
/// returns without reading the screen when nothing was damaged).
pub const CAPTURE_POLL: Duration = Duration::from_millis(4);

/// Holds the primary-display capturer for the loop's lifetime.
pub struct CaptureSource {
    capturer: Capturer,
    width: u32,
    height: u32,
    /// Recorded for the `stream_info` node line; not read by the loop.
    #[allow(dead_code)]
    name: String,
}

/// Where a display sits in the virtual desktop, plus its native size.
///
/// Input injection needs the origin: the frontend's `m,x,y` is relative to the
/// frame it is looking at, and a frame from a secondary monitor starts at that
/// monitor's corner, not at (0, 0).
#[derive(Clone, Copy, Debug)]
pub struct DisplayGeometry {
    pub origin: (i32, i32),
    pub width: u32,
    pub height: u32,
}

/// Displays in the order the protocol numbers them: primary first, then the
/// rest as enumerated.
///
/// Index 0 must keep meaning "the primary display" — every existing client asks
/// for 0, and resolving it through the raw enumeration order would silently
/// move those sessions to whichever output DXGI happened to list first on a
/// multi-monitor host.
fn ordered_displays() -> anyhow::Result<Vec<Display>> {
    let mut displays = Display::all()?;
    if displays.is_empty() {
        anyhow::bail!("no display found on this session");
    }
    if let Some(pos) = displays.iter().position(|d| d.is_primary()) {
        let primary = displays.remove(pos);
        displays.insert(0, primary);
    }
    Ok(displays)
}

/// Display name as it should be shown to a human and to the page.
///
/// Linux 上 `Display::name()` 取的是 RandR monitor 的 name atom，Xvfb / Xorg
/// dummy 这类虚拟显示给的是同一个固定串（实测两块 `-screen` 都叫 `screen`），
/// 于是 `stream_info` 里"我在看哪块屏"就说不清了。重名时给后来者补 `#<索引>`
/// 后缀：`screen`、`screen#1`。真机上 `eDP-1` / `HDMI-1` 本来就唯一，不改。
///
/// Windows 分支保持原样返回 —— 显示名在那边来自 DXGI，不存在这个问题，也就
/// 不该让 `stream_info` 的文案跟着变。
#[cfg(not(windows))]
fn display_label(displays: &[Display], index: usize) -> String {
    let name = displays[index].name();
    // 只给"后来的重名者"加后缀：primary 保持 `screen` 原样，第二块才是
    // `screen#1`。给 0 号也加 `#0` 会让原来认 `screen` 的调用点多一个分支，
    // 而 primary 的名字本来就是大家默认的那个。
    let duplicated = displays
        .iter()
        .take(index)
        .any(|d| d.name() == name);
    if duplicated {
        format!("{name}#{index}")
    } else {
        name
    }
}

#[cfg(windows)]
fn display_label(displays: &[Display], index: usize) -> String {
    displays[index].name()
}

/// One-line description of the display topology, for the startup log.
///
/// Index 0 is the primary by construction (see `ordered_displays`), so the line
/// doubles as the answer to "which screen does `display2` mean on this host".
fn topology(displays: &[Display]) -> String {
    displays
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let (x, y) = d.origin();
            format!(
                "{i}:{}x{}@{},{} {}",
                d.width(),
                d.height(),
                x,
                y,
                display_label(displays, i)
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Geometry of display `index` without opening a capturer.
pub fn geometry_at(index: u32) -> Option<DisplayGeometry> {
    let displays = ordered_displays().ok()?;
    let d = displays.get(index as usize)?;
    Some(DisplayGeometry {
        origin: d.origin(),
        width: d.width() as u32,
        height: d.height() as u32,
    })
}

impl CaptureSource {
    /// Enumerate displays, select the primary and build the capturer.
    pub fn open_primary() -> anyhow::Result<Self> {
        Self::open_at(0)
    }

    /// Open display `index` (0 = primary). Records native pixels, the origin,
    /// backend kind and the display name once at open time.
    ///
    /// An index that does not exist is an error, not a fallback: a session that
    /// asked for the second monitor and silently got the first is worse than
    /// one that gets a clear failure.
    pub fn open_at(index: u32) -> anyhow::Result<Self> {
        let displays = ordered_displays()?;
        let available = displays.len();
        // #109: log the whole topology once per open. On a multi-monitor host
        // "the picture is of the wrong screen" is otherwise indistinguishable
        // from "the picture is broken", and the numbering (`display2` = index 1
        // = the second output here) is the thing every other layer assumes.
        log::info!("displays: {}", topology(&displays));
        // 和 topology 行同一套标签，避免日志里写 `screen`、面板里写 `screen#1`。
        // 必须在 `into_iter()` 之前算好：那一步会把 `displays` 移走。
        let name = display_label(&displays, index as usize);
        let display = displays.into_iter().nth(index as usize).ok_or_else(|| {
            anyhow::anyhow!("display {index} does not exist ({available} present)")
        })?;

        let width = display.width() as u32;
        let height = display.height() as u32;

        let origin = display.origin();
        let capturer = Capturer::new(display)?;
        // GDI 兜底采集是 DXGI 专有概念，Linux 上没有；Linux 走 X11 后端。
        #[cfg(windows)]
        let gdi = capturer.is_gdi();
        #[cfg(not(windows))]
        let gdi = false;
        log::info!(
            "capture source opened: display {index} {width}x{height} at ({}, {}) gdi={gdi} name={name}",
            origin.0,
            origin.1
        );
        Ok(Self {
            capturer,
            width,
            height,
            name,
        })
    }

    /// Acquire one frame within `timeout`; `WouldBlock` maps straight to the
    /// repeat-encode path upstream (video_service.rs:818-955 pattern).
    pub fn frame(&mut self, timeout: Duration) -> io::Result<Frame<'_>> {
        self.capturer.frame(timeout)
    }

    /// True when the active backend is the GDI fallback; reads the live capturer
    /// so a `set_gdi` switch is reflected immediately in `stream_info`.
    #[cfg(windows)]
    pub fn is_gdi(&self) -> bool {
        self.capturer.is_gdi()
    }

    /// Linux：没有 GDI 兜底路径。
    #[cfg(not(windows))]
    pub fn is_gdi(&self) -> bool {
        false
    }

    /// Mount the bundled GDI capturer over the DXGI duplication path
    /// (video_service.rs `set_gdi`). Returns the backend flag reported by scrap.
    /// The DXGI object is kept alive; later frames route through GDI first
    /// (`scrap/src/dxgi/mod.rs:527-545`).
    #[cfg(windows)]
    pub fn set_gdi(&mut self) -> bool {
        self.capturer.set_gdi()
    }

    /// Linux：切换 GDI 无意义，如实返回 false。
    #[cfg(not(windows))]
    pub fn set_gdi(&mut self) -> bool {
        false
    }

    /// Native pixels of the selected display, read once at open time.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Display name captured at open time for the log line and stream_info reason.
    #[allow(dead_code)]
    pub fn display_name(&self) -> &str {
        &self.name
    }
}

/// One frame handed from the capture thread to the encode beat. Owned BGRA
/// bytes, tightly packed (`width * height * 4`).
pub struct CapturedFrame {
    /// Monotonic publish counter; the beat uses it for its own accounting.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// The mailbox between the two threads. `frame` holds at most one unconsumed
/// frame (newest wins), `spare` is the buffer the beat hands back so the worker
/// reuses it instead of allocating 6.4 MB per frame.
struct Mailbox {
    frame: Option<CapturedFrame>,
    spare: Option<Vec<u8>>,
    /// First unconsumed capture error; the beat loop owns the recovery chain and
    /// clears it, which also releases the worker to poll again.
    error: Option<(io::ErrorKind, String)>,
    seq: u64,
    /// Set once the capture thread has an open capturer (and `width`/`height`).
    ready: bool,
    /// Set when `open_primary()` failed inside the thread; the outer scheduler
    /// owns the retry/backoff policy.
    open_error: Option<String>,
}

struct Shared {
    mailbox: Mutex<Mailbox>,
    /// Signalled when the beat consumes (or discards) the published frame, so
    /// the worker fetches at most one frame per beat instead of spinning.
    consumed: Condvar,
    stop: AtomicBool,
    gdi_request: AtomicBool,
    is_gdi: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Mailbox> {
        self.mailbox.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Publish one frame, newest wins; the previous unconsumed buffer is kept as
    /// the next spare.
    fn publish(&self, width: u32, height: u32, data: Vec<u8>) {
        let mut mb = self.lock();
        if let Some(old) = mb.frame.take() {
            mb.spare = Some(old.data);
        }
        mb.seq += 1;
        let seq = mb.seq;
        mb.frame = Some(CapturedFrame {
            seq,
            width,
            height,
            data,
        });
        drop(mb);
        self.consumed.notify_all();
    }

    fn has_pending_error(&self) -> bool {
        self.lock().error.is_some()
    }

    /// Publish the opened dimensions; wakes `wait_ready`.
    fn mark_ready(&self, width: u32, height: u32, gdi: bool) {
        self.width.store(width, Ordering::Relaxed);
        self.height.store(height, Ordering::Relaxed);
        self.is_gdi.store(gdi, Ordering::Relaxed);
        let mut mb = self.lock();
        mb.ready = true;
        drop(mb);
        self.consumed.notify_all();
    }

    /// Capture-thread open failure; wakes `wait_ready` with an error.
    fn fail_open(&self, reason: String) {
        let mut mb = self.lock();
        mb.open_error = Some(reason);
        drop(mb);
        self.consumed.notify_all();
    }
}

/// Handle to the capture thread.
///
/// #65: `CaptureSource` owns raw COM pointers (not `Send`), so the capturer is
/// **opened inside the thread** and never crosses a thread boundary. The outer
/// scheduler spawns a worker, waits for `ready`, opens the encoder for the
/// published dimensions, and drops the worker to rebuild.
pub struct CaptureWorker {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    /// Spawn the capture thread; it opens display `index` itself (0 = primary).
    pub fn spawn(display: u32) -> Self {
        let shared = Arc::new(Shared {
            mailbox: Mutex::new(Mailbox {
                frame: None,
                spare: None,
                error: None,
                seq: 0,
                ready: false,
                open_error: None,
            }),
            consumed: Condvar::new(),
            stop: AtomicBool::new(false),
            gdi_request: AtomicBool::new(false),
            is_gdi: AtomicBool::new(false),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
        });
        let worker_shared = shared.clone();
        let join = std::thread::Builder::new()
            .name("capture".to_owned())
            .spawn(move || run(worker_shared, display))
            .ok();
        if join.is_none() {
            log::error!("failed to spawn the capture thread");
        }
        Self { shared, join }
    }

    /// Block until the capturer is open (or the open failed). The outer
    /// scheduler needs the dimensions before it can open the encoder.
    pub fn wait_ready(&self, timeout: Duration) -> Result<(u32, u32), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut mb = self.shared.lock();
        loop {
            if let Some(err) = mb.open_error.take() {
                return Err(err);
            }
            if mb.ready {
                return Ok((
                    self.shared.width.load(Ordering::Relaxed),
                    self.shared.height.load(Ordering::Relaxed),
                ));
            }
            if self.shared.stop.load(Ordering::Relaxed) {
                return Err("capture worker stopped before open".to_owned());
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err("capture open timed out".to_owned());
            }
            let (guard, _) = self
                .shared
                .consumed
                .wait_timeout(mb, deadline - now)
                .unwrap_or_else(|p| p.into_inner());
            mb = guard;
        }
    }

    /// Is a published frame waiting for the beat? Never consumes it.
    pub fn has_frame(&self) -> bool {
        self.shared.lock().frame.is_some()
    }

    /// Block until a frame is published, a capture error is pending, the worker
    /// stops, or `timeout` passes; true when one of the first three happened.
    ///
    /// Only the uncapped beat uses this (`spf == 0`, so it has no deadline of
    /// its own): the capture thread's cadence — one frame per refresh of the
    /// screen being shared — becomes the beat's, so a still desktop costs no
    /// CPU and a moving one is never throttled by a timer. `publish`,
    /// `take_error` and `stop` all notify this condvar, so a wakeup is the
    /// publish itself; the timeout only bounds how long a stop or a gate
    /// change can go unnoticed.
    pub fn wait_frame(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut mb = self.shared.lock();
        loop {
            if mb.frame.is_some() || mb.error.is_some() || self.shared.stop.load(Ordering::Relaxed) {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .shared
                .consumed
                .wait_timeout(mb, deadline - now)
                .unwrap_or_else(|p| p.into_inner());
            mb = guard;
        }
    }

    /// Take the newest frame, or `None` when the desktop produced nothing since
    /// the last beat. Never blocks on the capturer.
    pub fn take(&self) -> Option<CapturedFrame> {
        let mut mb = self.shared.lock();
        let frame = mb.frame.take();
        if frame.is_some() {
            drop(mb);
            self.shared.consumed.notify_all();
        }
        frame
    }

    /// Hand the consumed buffer back so the worker refills it in place.
    pub fn give_back(&self, data: Vec<u8>) {
        let mut mb = self.shared.lock();
        if mb.spare.is_none() {
            mb.spare = Some(data);
        }
    }

    /// First unconsumed capture error (the beat loop runs the recovery chain).
    pub fn take_error(&self) -> Option<(io::ErrorKind, String)> {
        let mut mb = self.shared.lock();
        let err = mb.error.take();
        if err.is_some() {
            drop(mb);
            self.shared.consumed.notify_all();
        }
        err
    }

    /// Ask the worker to mount the bundled GDI capturer (recovery chain).
    pub fn request_gdi(&self) {
        self.shared.gdi_request.store(true, Ordering::Relaxed);
    }

    pub fn is_gdi(&self) -> bool {
        self.shared.is_gdi.load(Ordering::Relaxed)
    }

    /// Native pixels of the opened display (set by the capture thread).
    pub fn dimensions(&self) -> (u32, u32) {
        (
            self.shared.width.load(Ordering::Relaxed),
            self.shared.height.load(Ordering::Relaxed),
        )
    }

    /// Signal and join the capture thread.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.consumed.notify_all();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 采集后端选择：`CLOUD_STREAM_CAPTURE_BACKEND=framebuffer|scrap` 可以强制，
/// 不设就按"能做零拷贝就做"（Linux 上先试 SELKIES-FRAMEBUFFER）。
#[cfg(not(windows))]
fn backend_preference() -> Option<String> {
    std::env::var("CLOUD_STREAM_CAPTURE_BACKEND")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
}

/// Capture thread body: open the display, then block in `frame()`, publish the
/// newest pixels, wait for the beat to consume, repeat.
///
/// Windows 专属分支。这一段是 12/2 (`ef096a3`) 的跨平台实现原样搬回：
/// 12/7 合入 Linux 线时，`5d1076d` 把它换成了 framebuffer/scrap 两条腿，
/// 而 `run_scrap` 只定义在 `#[cfg(not(windows))]` 下，于是 Windows 目标
/// 在 `E0425` 上编不过。按 cfg 拆成两份，Windows 行为与 12/2 的 exe 一致。
#[cfg(windows)]
fn run(shared: Arc<Shared>, display: u32) {
    let mut source = match CaptureSource::open_at(display) {
        Ok(source) => source,
        Err(err) => {
            log::warn!("capture thread: open failed: {err:#}");
            shared.fail_open(format!("{err:#}"));
            return;
        }
    };
    shared.mark_ready(source.width, source.height, source.is_gdi());
    log::info!("capture worker started (poll {CAPTURE_POLL:?})");

    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        if shared.gdi_request.swap(false, Ordering::Relaxed) {
            let gdi = source.set_gdi();
            shared.is_gdi.store(gdi, Ordering::Relaxed);
            log::info!("capture worker switched backend: gdi={gdi}");
        }
        // Hold off while the beat loop still owes us a recovery decision; polling
        // a broken duplication object would only queue more errors.
        if shared.has_pending_error() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }

        match source.frame(CAPTURE_POLL) {
            Ok(frame) => {
                let (w, h, data) = match &frame {
                    Frame::PixelBuffer(pb) => (pb.width() as u32, pb.height() as u32, pb.data()),
                    _ => continue,
                };
                let need = w as usize * h as usize * 4;
                if need == 0 || data.len() < need {
                    continue;
                }
                let mut buf = shared.lock().spare.take().unwrap_or_default();
                if buf.len() != need {
                    // #7：不要用 resize(need, 0) —— 刚回收的 spare 经常比 need 小，
                    // resize 会先把整块扩出来的内存清零，紧接着 copy_from_slice 又全部覆盖。
                    // 这里只保留容量并设置长度，随后的 copy_from_slice 会写满每一个字节。
                    buf.clear();
                    buf.reserve(need);
                    debug_assert!(buf.capacity() >= need);
                    // SAFETY: 下一行 copy_from_slice 会完整初始化前 need 个字节（u8 无 drop）。
                    unsafe {
                        buf.set_len(need);
                    }
                }
                buf.copy_from_slice(&data[..need]);
                // End the capturer borrow before touching the mailbox again.
                drop(frame);
                shared.publish(w, h, buf);
                // One outstanding frame at a time: wait for the beat to consume.
                let mut mb = shared.lock();
                while mb.frame.is_some()
                    && !shared.stop.load(Ordering::Relaxed)
                    && mb.error.is_none()
                {
                    let (guard, _) = shared
                        .consumed
                        .wait_timeout(mb, CAPTURE_POLL)
                        .unwrap_or_else(|p| p.into_inner());
                    mb = guard;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => {
                // Publish once; the beat loop decides rebuild vs GDI fallback.
                let mut mb = shared.lock();
                if mb.error.is_none() {
                    mb.error = Some((e.kind(), format!("{e}")));
                }
            }
        }
    }
    log::info!("capture worker stopped");
}

/// Linux：先试 SELKIES-FRAMEBUFFER（零拷贝 tile），不行退回 scrap。
#[cfg(not(windows))]
fn run(shared: Arc<Shared>, display: u32) {
    let pref = backend_preference();
    if pref.as_deref() != Some("scrap") && run_framebuffer(shared.clone(), display) {
        return;
    }
    run_scrap(shared, display);
}

/// SELKIES-FRAMEBUFFER 采集循环：等 eventfd、按 tile 拷变化、发布。
///
/// 返回 `true` 表示这条路用上了（函数自己跑到底才返回）；`false` 表示没谈成，
/// 调用方退回 scrap。**没有变化时不发布**：位图为空就是"这一帧和上一帧一样"，
/// 与 scrap 的 `WouldBlock` 同义。
#[cfg(not(windows))]
fn run_framebuffer(shared: Arc<Shared>, display: u32) -> bool {
    let display_name = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_owned());
    let mut fb = match selkies_fb::Framebuffer::open(&display_name, display) {
        Ok(fb) => fb,
        Err(err @ selkies_fb::OpenError::Unsupported(_)) => {
            log::info!("capture backend: {err}; using scrap (XShmGetImage + XDamage)");
            return false;
        }
        Err(err) => {
            log::warn!("capture backend: SELKIES-FRAMEBUFFER failed ({err}); using scrap");
            return false;
        }
    };
    let (mut width, mut height) = fb.dimensions();
    shared.mark_ready(width, height, false);
    log::info!("capture backend: SELKIES-FRAMEBUFFER {width}x{height} (memfd + tile bitmap + eventfd)");

    // 与 scrap 路径同一条约定：缓冲区来自 `spare`，消费端用 `give_back` 还回来。
    // 拿不回旧的（首帧、刚重建）就先空着，`read()` 会把位图整体置 1 做一次整屏拷贝。
    let mut buf: Vec<u8> = shared.lock().spare.take().unwrap_or_default();
    let mut stats = WindowStats::default();
    let mut published_dims = (width, height);

    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        if shared.has_pending_error() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        stats.iters += 1;
        let start = std::time::Instant::now();
        match fb.read(CAPTURE_POLL, &mut buf) {
            Ok(true) => {
                stats.frames += 1;
                stats.tiles += fb.last_tiles() as u64;
                stats.us += start.elapsed().as_micros() as u64;
                if stats.should_report() {
                    stats.report();
                }
                let (w, h) = fb.dimensions();
                if (w, h) != published_dims {
                    log::warn!(
                        "capture backend: screen resized {width}x{height} -> {w}x{h}; rebuilding the pipeline"
                    );
                    shared.mark_ready(w, h, false);
                    let mut mb = shared.lock();
                    if mb.error.is_none() {
                        mb.error = Some((io::ErrorKind::Other, "framebuffer resized".to_owned()));
                    }
                    break;
                }
                shared.publish(w, h, std::mem::take(&mut buf));
                let wait_start = std::time::Instant::now();
                let mut mb = shared.lock();
                while mb.frame.is_some()
                    && !shared.stop.load(Ordering::Relaxed)
                    && mb.error.is_none()
                {
                    let (guard, _) = shared
                        .consumed
                        .wait_timeout(mb, CAPTURE_POLL)
                        .unwrap_or_else(|p| p.into_inner());
                    mb = guard;
                }
                buf = mb.spare.take().unwrap_or_default();
                stats.pub_us += wait_start.elapsed().as_micros() as u64;
                stats.pub_n += 1;
            }
            Ok(false) => {
                // #130: 空转取证。`read()` 返回"没有变化"时可能有两种完全不同的
                // 情形：真的在 eventfd 上睡满了 timeout（期望），或者被一次假
                // 信号��醒、几乎立刻返回（会把这个线程烧成一个满核）。两者在
                // 旧日志里都只表现为 `sfr` 之外的空白，所以分开计数。
                let us = start.elapsed().as_micros() as u64;
                stats.empty += 1;
                stats.empty_us += us;
                if us < 200 {
                    stats.spin += 1;
                }
            }
            Err(err) => {
                let mut mb = shared.lock();
                if mb.error.is_none() {
                    mb.error = Some((err.kind(), format!("{err}")));
                }
            }
        }
        let _ = (&mut width, &mut height);
    }
    log::info!("capture worker stopped");
    true
}

/// 每 5 秒一行：读了多少帧、平均多少 tile、读一次花多长时间。
#[cfg(not(windows))]
#[derive(Default)]
struct WindowStats {
    frames: u64,
    tiles: u64,
    us: u64,
    /// #130: 循环总拍数（成功帧 + 空转 + 出错）。空转占比是"这个线程为什么占
    /// 了一个核"的唯一直接证据。
    iters: u64,
    /// #130: `read()` 返回"没有变化"的次数与它们花掉的时间。
    empty: u64,
    empty_us: u64,
    /// #130: 其中"几乎立刻返回"（<200 µs）的次数 —— 假信号唤醒。
    spin: u64,
    /// #130: 发布之后等消费端把帧取走的阻塞时间（这一段是等待，不是计算，
    /// 但如果它接近整窗，说明采集被编码拖住，fps 是被编码压下来的）。
    pub_us: u64,
    pub_n: u64,
    since: Option<std::time::Instant>,
}

#[cfg(not(windows))]
impl WindowStats {
    fn should_report(&mut self) -> bool {
        match self.since {
            None => {
                self.since = Some(std::time::Instant::now());
                false
            }
            Some(t) => t.elapsed() >= Duration::from_secs(5),
        }
    }

    fn report(&mut self) {
        let secs = self.since.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0).max(0.001);
        log::info!(
            "selkies-fb 5.0s: frames={} sfr={:.1} tiles_avg={:.0} read={:.3}ms \
             iters={} it_s={:.0}/s empty={} empty_us={:.2} spin={} pwait={:.2}ms/n{}",
            self.frames,
            self.frames as f64 / secs,
            if self.frames == 0 { 0.0 } else { self.tiles as f64 / self.frames as f64 },
            self.us as f64 / self.frames.max(1) as f64 / 1000.0,
            self.iters,
            self.iters as f64 / secs,
            self.empty,
            self.empty_us as f64 / self.empty.max(1) as f64,
            self.spin,
            self.pub_us as f64 / self.pub_n.max(1) as f64 / 1000.0,
            self.pub_n,
        );
        *self = WindowStats {
            since: Some(std::time::Instant::now()),
            ..Default::default()
        };
    }
}

#[cfg(not(windows))]
fn run_scrap(shared: Arc<Shared>, display: u32) {
    let mut source = match CaptureSource::open_at(display) {
        Ok(source) => source,
        Err(err) => {
            log::warn!("capture thread: open failed: {err:#}");
            shared.fail_open(format!("{err:#}"));
            return;
        }
    };
    shared.mark_ready(source.width, source.height, source.is_gdi());
    log::info!("capture worker started (poll {CAPTURE_POLL:?})");
    // 外部改桌面分辨率（玩家 F11 全屏、xrandr、热插拔）会让 X 重建 root，
    // 挂在旧 root 上的 damage 订阅从此不再报事件：画面永久静止、每轮只有
    // repeat，日志里一个错都没有。按几何变化重开采集器兜底，500ms 探一次。
    let mut last_geom = Instant::now();

    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        if shared.gdi_request.swap(false, Ordering::Relaxed) {
            let gdi = source.set_gdi();
            shared.is_gdi.store(gdi, Ordering::Relaxed);
            log::info!("capture worker switched backend: gdi={gdi}");
        }
        // Hold off while the beat loop still owes us a recovery decision; polling
        // a broken duplication object would only queue more errors.
        if shared.has_pending_error() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }

        match source.frame(CAPTURE_POLL) {
            Ok(frame) => {
                let (w, h, data) = match &frame {
                    Frame::PixelBuffer(pb) => (pb.width() as u32, pb.height() as u32, pb.data()),
                    _ => continue,
                };
                let need = w as usize * h as usize * 4;
                if need == 0 || data.len() < need {
                    continue;
                }
                let mut buf = shared.lock().spare.take().unwrap_or_default();
                if buf.len() != need {
                    // #7：不要用 resize(need, 0) —— 刚回收的 spare 经常比 need 小，
                    // resize 会先把整块扩出来的内存清零，紧接着 copy_from_slice 又全部覆盖。
                    // 这里只保留容量并设置长度，随后的 copy_from_slice 会写满每一个字节。
                    buf.clear();
                    buf.reserve(need);
                    debug_assert!(buf.capacity() >= need);
                    // SAFETY: 下一行 copy_from_slice 会完整初始化前 need 个字节（u8 无 drop）。
                    unsafe {
                        buf.set_len(need);
                    }
                }
                buf.copy_from_slice(&data[..need]);
                // End the capturer borrow before touching the mailbox again.
                drop(frame);
                shared.publish(w, h, buf);
                // One outstanding frame at a time: wait for the beat to consume.
                let mut mb = shared.lock();
                while mb.frame.is_some()
                    && !shared.stop.load(Ordering::Relaxed)
                    && mb.error.is_none()
                {
                    let (guard, _) = shared
                        .consumed
                        .wait_timeout(mb, CAPTURE_POLL)
                        .unwrap_or_else(|p| p.into_inner());
                    mb = guard;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if last_geom.elapsed() >= Duration::from_millis(500) {
                    last_geom = Instant::now();
                    if let Some(g) = geometry_at(display) {
                        if g.width != source.width || g.height != source.height {
                            log::warn!(
                                "capture: desktop {}x{} -> {}x{}，重开采集器（damage 订阅已随 root 失效）",
                                source.width,
                                source.height,
                                g.width,
                                g.height
                            );
                            match CaptureSource::open_at(display) {
                                Ok(next) => {
                                    source = next;
                                    shared.mark_ready(source.width, source.height, source.is_gdi());
                                }
                                Err(err) => log::warn!("capture: reopen failed: {err:#}"),
                            }
                        }
                    }
                }
            }
            Err(e) => {
                // Publish once; the beat loop decides rebuild vs GDI fallback.
                let mut mb = shared.lock();
                if mb.error.is_none() {
                    mb.error = Some((e.kind(), format!("{e}")));
                }
            }
        }
    }
    log::info!("capture worker stopped");
}

