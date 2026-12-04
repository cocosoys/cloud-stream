//! Capture / encode main loop (#36 design 4.3; #42-1 recovery chain).
//!
//! Beat = `Config::spf()`; duration of every emitted Sample is exactly spf
//! (design 9.2 #4). R1 (#49): the beat uses a deadline accumulator instead of
//! per-iteration `Instant::now()` so a capture/encode overrun never drifts the
//! next beat; an overrun snaps the baseline to completion time + spf.
//! #65: the capture call no longer runs on the beat at all — a dedicated thread
//! (`capture::CaptureWorker`) blocks in `frame()` and publishes the newest frame;
//! the beat takes it with a mutex swap, so the 8-11 ms DXGI wait cannot consume
//! the 16.7 ms a 60 fps beat has.
//! R2 revision (#62, correctness over cost): a WouldBlock now **re-encodes the
//! last YUV buffer** instead of re-sending the cached encoded payload. A VP8
//! P-frame is a residual against the previous *reconstructed* frame; replaying
//! the same payload under a new RTP timestamp makes the decoder apply that
//! residual twice, so the reference chain drifts frame by frame — visible as
//! colour smear / ghosting on any moving content at a WouldBlock beat. The
//! re-encode produces a genuine repeat frame (residual ~0 against an identical
//! reference) and keeps running while the gate is open (#7/M7 removed the old
//! 600-frame ceiling: a still game menu went silent and the page read 0 fps on
//! a picture that simply was not changing). A wedged capturer is reported by
//! the `still=` watchdog instead of being traded for a dead stream.
//!
//! #70 pointer lock (server-composited cursor): in gaming mode the frontend
//! hides its own pointer and asks the server to draw the OS one
//! (`SET_NATIVE_CURSOR_RENDERING,1` -> `cursor_inject`). Desktop Duplication
//! only reports a frame when the *desktop* changes and its pixels never contain
//! the cursor, so a locked pointer on a still screen is a `WouldBlock` beat —
//! which used to re-encode the previous YUV and leave the composited pointer
//! frozen where it was last painted. The repeat path therefore repaints from a
//! cursor-free copy of the last frame (`pristine_bgra`) whenever the OS pointer
//! moved, changed shape, or vanished. That copy is kept on every new frame,
//! even while the frontend is still drawing its own pointer, because gaming
//! mode is entered on an idle screen as often as not and an idle screen never
//! produces the frame a lazy snapshot would wait for. The repaint also ignores
//! the `--repeat-every` throttle: a pointer moving on a still picture is new
//! information, and its residual against an almost identical reference is the
//! cheapest frame the encoder ever produces.
//!
//! #42-1 recovery chain (aligned with RustDesk `video_service.rs`):
//! * DXGI errors (`ConnectionReset` / `InvalidData` / other while on DXGI) get
//!   a finite rebuild budget: `DXGI_RECOVERY_LIMIT = 3` attempts inside
//!   `DXGI_RECOVERY_WINDOW = 10s`; when the budget is exhausted the capturer
//!   switches permanently to the bundled GDI backend.
//! * WouldBlock outside the `DXGI_RECOVERY_FRAME_GRACE` window counts toward
//!   `TRY_GDI_LIMIT = 3`; above that the capturer switches to GDI as well.
//! * Only consecutive errors while already on GDI are fatal (`GDI_FATAL_LIMIT`).
//! * Every recovery / fallback / lost / restored state is handed to the async
//!   session through `PipelineEvent` so the session can mirror it on the data
//!   channel; the blocking worker never touches an await.
//!
//! Threading boundary (RustDesk video_service.rs pattern): the scrap capturer,
//! frame and `EncoderApi` hold non-`Send` Win32 / DXGI raw pointers, so they
//! must never live across an `await`. The synchronous capture/encode body runs
//! on a `spawn_blocking` worker; encoded `Bytes` move to a small async forwarder
//! task through an unbounded channel, which owns `video.write_sample().await`.
//! The shared statistics behind the gate use a `std::sync::Mutex` so the blocking
//! worker can update counters without crossing an await.

/// #7 (M7): `CLIENT_FRAME_ACK` backpressure state.
pub mod ack;

// 双平台切开（M1）：Windows 实现原样保留在 audio_win.rs，Linux 走同签名空实现。
#[cfg(windows)]
#[path = "audio_win.rs"]
pub mod audio;
#[cfg(not(windows))]
#[path = "audio_linux.rs"]
pub mod audio;
pub mod avsync;
pub mod capture;
pub mod codec;
// 双平台切开（M1）：Windows 实现原样保留在 cursor_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "cursor_win.rs"]
pub mod cursor;
#[cfg(not(windows))]
#[path = "cursor_linux.rs"]
pub mod cursor;
pub mod encoder;
pub mod fanout;
pub mod png;
pub mod pixel;
pub mod qos;
pub mod raw;
pub mod sample_map;
#[cfg(not(windows))]
pub mod selkies_fb;
pub mod screenshot;
pub mod settings;
pub mod shared;
pub mod stats;
pub mod vblank;

pub use stats::{FrameCounters, PipelineSnapshot, PipelineStats};
pub use capture::CaptureWorker;
pub use cursor::{cursor_data, cursor_info, cursor_png_b64, cursor_pos, draw_cursor, virtual_origin, CursorData};
pub use encoder::VideoEncoder;
pub use fanout::{SinkCounters, SinkHandle, VideoFanout};
pub use sample_map::video_frame_to_chunks;
pub use settings::{StreamPrefs, StreamSettings};
pub use shared::{DisplayKey, PipelineRegistry, SharedPipeline, LEASE_ADOPT_IDLE};
use settings::RateControl;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use log;
use scrap::{convert_to_yuv, EncodeInput};
use tokio::sync::mpsc;

use crate::config::Config;
use capture::CAPTURE_POLL;

/// #65: how long the outer scheduler waits for the capture thread to open the
/// display before it treats the open as failed (recovery backoff handles it).
const CAPTURE_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// DXGI rebuild attempts allowed inside one recovery window (video_service.rs).
const DXGI_RECOVERY_LIMIT: u32 = 3;
/// Sliding window for the DXGI rebuild counter.
const DXGI_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
/// #7 (M7): how long a completely still desktop may ride the repeat path
/// before the loop says so in the log. Replaces the old `REPEAT_ENCODE_MAX`
/// frame *ceiling*: stopping repeats after 600 frames (10 s at 60 fps) meant a
/// game menu left alone went silent — the page's fps meter read 0 on a picture
/// that was simply not changing, and every reconnect/resize had to wait for
/// the desktop to move. Upstream keeps coding still frames for as long as the
/// session is open; a genuinely wedged capturer is a different fault and is
/// reported (`still=` in the stats line, one warning line per period) instead
/// of being silently traded for a dead stream.
const STILL_WARN_PERIOD: Duration = Duration::from_secs(30);
// #7 (M7): the backpressure window and the "does this viewer still speak"
// horizon live in `pipeline::ack`, next to the per-downlink table they apply
// to (`ack::ACK_WINDOW`, `ack::ACK_STALE_MS`).
/// #62: minimum spacing between forced keyframes. The browser sends a PLI for
/// every lost frame, and a keyframe is much larger than a P-frame, so an
/// unthrottled response re-creates the loss that triggered it (PLI storm ->
/// "clear / blurry" oscillation). One keyframe per 500 ms is the RustDesk /
/// Chromium order of magnitude.
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(500);
/// #63: how often the worker prints its own throughput counters. The 1 s
/// `stream_stats` message only exists while the browser has subscribed, and it
/// is invisible in the server log — without this line a low fps report has no
/// server-side evidence at all (is the loop starving, is the capture dry, or is
/// the encoder slow?).
const STATS_LOG_INTERVAL: Duration = Duration::from_secs(5);
/// #64: static-desktop repeat throttling. A WouldBlock beat re-encodes the
/// cached YUV and sends it, which on an idle desktop produced ~54 repeat
/// frames/s into the RTP stream; the browser's libvpx software decoder on this
/// VMware host then dropped ~3.6% of frames (702 in 115 s) and the P-frame
/// reference chain broke -> mosaic. Sending a repeat frame every N-th WouldBlock
/// beat keeps the chain alive at ~28 fps static (frame cadence) while roughly
/// halving the decoder load; real (new) frames always reset the counter.
/// #66: this is now `Config::repeat_every` (`--repeat-every N`, default 2).
/// #62: encode -> `write_sample` hand-off depth, in encoded frames (the sample
/// map yields exactly one chunk per VP8 frame). Bounded on purpose: the
/// forwarder stalls when the transport stalls, and an unbounded queue turns a
/// network hiccup into unbounded latency + memory growth instead of dropped
/// frames. 8 frames is ~0.27 s at 30 fps.
const SAMPLE_QUEUE: usize = 8;

/// #78: one encoded sample on its way to the track, stamped with the capture
/// beat it came from. `pipeline_ms` stops at the encoder, so without this stamp
/// the hand-off queue — the part that actually absorbs congestion — is absent
/// from every figure the panel shows. The forwarder times the rest.
struct Sample {
    data: Bytes,
    /// Start of the beat that produced this frame.
    beat: Instant,
}
/// #59: while on the GDI backend, periodically retry the DXGI path. An idle
/// desktop (MC main menu, static docs) legitimately yields no new DXGI frame
/// for many seconds; #57's stall-window fallback misclassified that as a
/// broken capturer and permanently parked the session on the slow, low-rate
/// GDI path — which then showed color-smear artifacts. WouldBlock is now
/// never a fault (only a real GetFrame error is), and a GDI session re-opens
/// the capturer every this often to get back onto DXGI when it can.
const GDI_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// #62: how many times a session parked on GDI may try to climb back to DXGI.
/// Without a ceiling a machine where DXGI is permanently unavailable (VMware /
/// RDP / some virtual display drivers) rebuilds the capturer + encoder forever
/// on a 30 s cycle, and every rebuild drops the cached reference state.
const GDI_RETRY_MAX: u32 = 3;
/// Consecutive capturer errors while already on GDI that end the loop.
const GDI_FATAL_LIMIT: u64 = 3;
/// Outer open/rebuild backoff, doubled and capped.
const OPEN_BACKOFF_INITIAL: Duration = Duration::from_millis(250);
const OPEN_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// #60: diagnostic frame dump cadence (every Nth valid frame).
const DUMP_EVERY: u64 = 150;
/// #60: encoded VP8 IVF window length (frames); at 60 fps this is ~5 s of
/// contiguous encoder output, enough for ffmpeg to re-establish reference
/// frames and reproduce a transport-independent artifact.
const IVF_WINDOW: usize = 300;

/// #52: session bitrate target = configured `--bitrate` scaled by fps/30
/// (the configured value is defined at 30 fps). A 60 fps / 1080p session gets
/// ~2x the budget so VP8 keeps a sane per-frame quality instead of block
/// artifacts; clamped to a sane floor.
///
/// An uncapped session (`fps == 0`) has no rate to scale by and must not be
/// budgeted as if it had stopped: `settings::FPS_BUDGET` stands in.
fn bitrate_for(base_kbps: u32, fps: u32) -> u32 {
    let fps = if fps == settings::FPS_UNCAPPED { settings::FPS_BUDGET } else { fps };
    ((base_kbps as u64 * fps as u64 / 30).clamp(200, 40_000)) as u32
}

/// Events the blocking worker hands to the async session sink (#42-1). The
/// session maps each one to a whitelisted outbound data-channel message; the
/// worker itself never sends on the channel (thread boundary).
#[derive(Debug, Clone)]
pub enum PipelineEvent {
    /// DXGI rebuild attempt `n` (1..=`DXGI_RECOVERY_LIMIT`).
    RecoveryStart(u32),
    /// Switched permanently to GDI; short English reason whitelist tag.
    FallbackGdi(String),
    /// Unrecoverable; the loop terminates right after this event.
    Lost(String),
    /// A valid frame arrived after an abnormal state; clear the frontend notice.
    Restored,
    /// Refresh the panel capture row with the live backend / reason.
    StreamInfo { is_gdi: bool, reason: String },
    /// C2 (#51): the OS cursor identity changed; the session serializes this
    /// into the selkies `cursor` message (base64 PNG). Emitted only on identity
    /// change / hide, never per-frame.
    Cursor(CursorData),
}

/// Shared mutable state between the signaling gate, the stats timer and the
/// capture loop. `video_on` / `stopped` live behind `Arc<AtomicBool>` because
/// the signaling task and the loop task observe them on different handlers;
/// `stats` is a shared `std::sync::Mutex` so both the blocking worker and the
/// async 1 s stats tick can touch the counters without an await inside the lock;
/// `events` and `exit_sinks` are sink **lists**, not single slots: one capture
/// loop now feeds several sessions (#101), so installing a sink adds a
/// subscriber instead of replacing the previous one. With a single slot the last
/// session to arm silenced every other session's recovery notices — and its
/// worker-death report, so a second tab could leave the first one frozen with
/// nothing in the log.
#[derive(Clone)]
pub struct PipelineHandle {
    video_on: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    stats: Arc<Mutex<PipelineStats>>,
    events: Arc<Mutex<Vec<(u64, mpsc::UnboundedSender<PipelineEvent>)>>>,
    /// Next sink id for `events` / `exit_sinks`; ids are never reused, so a
    /// session that already left cannot remove a live subscriber's entry.
    next_sink: Arc<std::sync::atomic::AtomicU64>,
    /// #53: set by the session's RTCP PLI/FIR listener; the capture loop
    /// consumes it on the next beat and forces a keyframe.
    keyframe_requested: Arc<AtomicBool>,
    /// #56: `vb,<N>` from the client settings panel; 0 = automatic (the
    /// fps-scaled `--bitrate` budget). The capture loop consumes it on the
    /// next beat and re-targets the VP8 encoder.
    bitrate_override: Arc<AtomicU32>,
    /// #57: `SET_NATIVE_CURSOR_RENDERING,0|1`. The frontend renders the
    /// pointer itself (browser-native cursor, no pointer lock) at 0; at 1
    /// (pointer lock) it hides its own cursor and expects the server to
    /// composite the OS cursor into the video frames (C1). Default 0 so the
    /// unfocused browser never shows a duplicated composited cursor.
    cursor_inject: Arc<AtomicBool>,
    /// #84: whether the QoS controller has the encoder below its base rate.
    /// Published as `stream_stats.throttled`, which used to be hard-coded
    /// false because there was no controller to ask.
    throttled: Arc<AtomicBool>,
    /// #93: `POST /api/v1/control/capture/restart` — a rebuild request with no
    /// other state (the resolution path only rebuilds when the size changes).
    /// The capture loop consumes it on the next beat and takes the same
    /// `InnerOutcome::Rebuild` exit, which is the only way to reopen a capture
    /// worker that has wedged without killing the process.
    rebuild: Arc<AtomicBool>,
    /// #62: the session installs a sink here; the blocking worker reports its
    /// own termination (error or panic) through it. Without this a dead worker
    /// left the PC / data channels alive, so the browser showed a frozen picture
    /// with live stats and no error.
    exit_sink: Arc<Mutex<Vec<(u64, mpsc::UnboundedSender<String>)>>>,
    /// #106: the capture path as last reported — `(is_gdi, reason)`.
    ///
    /// `StreamInfo` events only reach sessions that were already subscribed
    /// when they fired, so a viewer joining after a GDI fallback was told the
    /// stream was DXGI (`StreamInfo::default()`), and a WebSocket session has
    /// no event sink at all. Keeping the last one here turns "what the
    /// capturer is doing" into a value anybody can read at any time.
    stream_info: Arc<Mutex<(bool, String)>>,
    /// #111: 最后一次 `Cursor` 事件的形状，供**后来才连上**的会话补发一次。
    ///
    /// `Cursor` 只在光标**形状变化**时 emit（同一形状的位置变化不走事件），
    /// 所以订阅得晚的连接永远等不到第一次形状 —— 页面上就只剩浏览器默认箭头，
    /// 而用户看到的是"画面里的指针不对/没有"。和上面 `stream_info` 同一条理由：
    /// 事件只能通知"当时在场的人"，后来者需要一个可以随时读的值。
    last_cursor: Arc<Mutex<Option<CursorData>>>,
}

impl Default for PipelineHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineHandle {
    pub fn new() -> Self {
        // Default ON, aligned with RustDesk video_service: a connected session
        // captures/encodes immediately. START_VIDEO / STOP_VIDEO are only the
        // later pause / resume commands; the frontend resume watchdog omits its
        // first START_VIDEO while the play button waits for a user gesture, so an
        // off initial gate would leave the feed idle until that path fires.
        Self {
            video_on: Arc::new(AtomicBool::new(true)),
            stopped: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(Mutex::new(PipelineStats::default())),
            events: Arc::new(Mutex::new(Vec::new())),
            next_sink: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            bitrate_override: Arc::new(AtomicU32::new(0)),
            cursor_inject: Arc::new(AtomicBool::new(false)),
            throttled: Arc::new(AtomicBool::new(false)),
            rebuild: Arc::new(AtomicBool::new(false)),
            exit_sink: Arc::new(Mutex::new(Vec::new())),
            stream_info: Arc::new(Mutex::new((false, String::new()))),
            last_cursor: Arc::new(Mutex::new(None)),
        }
    }

    /// `START_VIDEO`: idempotent; repeated watchdog sends only set the flag again.
    pub fn start(&self) {
        self.video_on.store(true, Ordering::SeqCst);
    }

    /// `STOP_VIDEO`: stop writing samples; resources stay alive.
    ///
    /// #7 (M8): 同时摘掉 `_FAKE_SCREEN_FPS` —— 停流之后假 vblank 不该再按
    /// 上一秒的出帧节奏空转，`-fakescreenfps` 的地板才是空闲桌面的口径。
    pub fn stop(&self) {
        self.video_on.store(false, Ordering::SeqCst);
        crate::pipeline::vblank::clear();
    }

    pub fn is_on(&self) -> bool {
        self.video_on.load(Ordering::SeqCst)
    }

    /// #106: `(is_gdi, reason)` as last reported by the capture loop.
    ///
    /// A late joiner (or a socket session, which has no event sink) gets the
    /// live answer instead of assuming the good path.
    pub fn stream_info(&self) -> (bool, String) {
        self.stream_info
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Session cleanup: stop the loop task and close the write gate together.
    pub fn stop_loop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.video_on.store(false, Ordering::SeqCst);
        // #7 (M8): 会话结束同样把假 vblank 退回地板。
        crate::pipeline::vblank::clear();
    }

    /// #53: RTCP PLI/FIR listener entry point. The capture loop consumes the
    /// flag on its next beat (see `run_inner_beat`) and forces a keyframe.
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::SeqCst);
    }

    /// #78: count one PLI/FIR from the browser. The panel shows the session
    /// total as "Keyframe requests": every one of them means the decoder lost
    /// its reference chain, so a number that climbs while fps holds steady
    /// points at loss on the way down, not at a slow encoder.
    pub fn note_keyframe_request(&self) {
        if let Ok(mut guard) = self.stats.lock() {
            guard.pli_requests += 1;
        }
    }

    /// #56: `vb,<N>` client bitrate request. Stored for the capture loop,
    /// which consumes it on the next beat and re-targets the VP8 encoder.
    /// `0` restores the automatic fps-scaled budget.
    pub fn set_bitrate_override(&self, kbps: u32) {
        self.bitrate_override.store(kbps, Ordering::SeqCst);
    }

    /// #57: frontend pointer-rendering handover. `true` (pointer lock,
    /// `SET_NATIVE_CURSOR_RENDERING,1`): the frontend hides its own pointer
    /// and the pipeline composites the OS cursor into frames (C1). `false`
    /// (default): the frontend shows its browser-native cursor and the
    /// pipeline must not composite, or the user sees a duplicated pointer.
    pub fn set_cursor_inject(&self, on: bool) {
        self.cursor_inject.store(on, Ordering::SeqCst);
        log::info!("cursor injection -> {}", if on { "on (server composite)" } else { "off (frontend native)" });
    }

    /// Whether the pipeline should composite the OS cursor this beat.
    ///
    /// #124/D: a pointer-locked page that drives by relative motion draws its
    /// own crosshair, and its ghost pointer lives in the browser — a composited
    /// OS cursor is then a *second* pointer, parked at whatever `m` position it
    /// had last, i.e. visibly not where the player is aiming. It also costs
    /// 3–4 ms per frame (BGRA→I420 plus encode, ~20 % of a 60 fps budget, see
    /// `docs/ghost-cursor.md`), which is the last thing a locked session wants.
    ///
    /// The client's own `SET_NATIVE_CURSOR_RENDERING` still decides for every
    /// other case — including drag mode, where the pointer-lock request failed
    /// and the page has no cursor of its own to draw.
    pub fn cursor_inject_on(&self) -> bool {
        self.cursor_inject.load(Ordering::SeqCst)
            && !crate::dispatch::win_input::pointer_is_relative()
    }

    /// #111: 被控机当前的指针形状，给刚连上的会话补发一次。
    ///
    /// `None` 表示采集循环还没读到过光标（刚启动、或一直读取失败），
    /// `Some(id == 0)` 表示"光标现在是隐藏的" —— 两者对页面意味着不同的事：
    /// 前者不该动页面手上的形状，后者要让它把自己的指针藏起来。
    pub fn last_cursor(&self) -> Option<CursorData> {
        self.last_cursor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// #84: published as `stream_stats.throttled` and set by the QoS
    /// controller when it backs the encoder off its base rate.
    pub fn set_throttled(&self, on: bool) {
        self.throttled.store(on, Ordering::SeqCst);
    }

    pub fn is_throttled(&self) -> bool {
        self.throttled.load(Ordering::SeqCst)
    }

    /// #93: ask the capture loop to reopen the capture worker and encoder.
    pub fn request_rebuild(&self) {
        self.rebuild.store(true, Ordering::SeqCst);
    }

    /// #93: read-and-clear, so one request is one rebuild.
    pub fn take_rebuild_request(&self) -> bool {
        self.rebuild.swap(false, Ordering::SeqCst)
    }

    /// Shared aggregator for the stats timer's snapshot / reset window.
    pub fn stats(&self) -> Arc<Mutex<PipelineStats>> {
        self.stats.clone()
    }

    /// Install a session-side event sink and return the id that removes it.
    /// Every attached session gets its own; the capture worker fans each event
    /// out to all of them (#101).
    pub fn add_event_sink(&self, tx: mpsc::UnboundedSender<PipelineEvent>) -> u64 {
        self.add_sink(&self.events, tx)
    }

    /// Remove one session's event sink (session teardown).
    ///
    /// Not called today: `emit_event` prunes senders whose receiver is gone, so
    /// a session that leaves without detaching is dropped on the next event
    /// rather than kept forever. Exposed because "remove without waiting for an
    /// event" is the honest operation, and the health/teardown paths that want it
    /// should not have to re-plumb the handle.
    #[allow(dead_code)]
    pub fn remove_event_sink(&self, id: u64) {
        Self::remove_sink(&self.events, id);
    }

    /// Emit one recovery event to every attached session sink; a dead receiver
    /// (the session left without detaching) is pruned here rather than left to
    /// absorb sends forever.
    pub fn emit_event(&self, ev: PipelineEvent) {
        // #106: remember the capture path before fanning it out. Every
        // `StreamInfo` event means "the path just changed", so the last one is
        // the current truth for anyone who asks later.
        if let PipelineEvent::StreamInfo { is_gdi, ref reason } = ev {
            *self.stream_info.lock().unwrap_or_else(|p| p.into_inner()) =
                (is_gdi, reason.clone());
        }
        // #111: 同理留一份光标形状。`Cursor` 每次变化只 emit 一次，晚到的会话
        // 否则就永远不知道被控机的指针长什么样。
        if let PipelineEvent::Cursor(ref cd) = ev {
            *self.last_cursor.lock().unwrap_or_else(|p| p.into_inner()) = Some(cd.clone());
        }
        let mut dead: Vec<u64> = Vec::new();
        {
            let guard = self.events.lock().unwrap_or_else(|p| p.into_inner());
            for (id, tx) in guard.iter() {
                if tx.send(ev.clone()).is_err() {
                    dead.push(*id);
                }
            }
        }
        for id in dead {
            Self::remove_sink(&self.events, id);
        }
    }

    /// Install a worker-termination sink and return the id that removes it.
    pub fn add_exit_sink(&self, tx: mpsc::UnboundedSender<String>) -> u64 {
        self.add_sink(&self.exit_sink, tx)
    }

    /// Remove one session's worker-termination sink. Same note as
    /// [`Self::remove_event_sink`]: `signal_exit` prunes on failure.
    #[allow(dead_code)]
    pub fn remove_exit_sink(&self, id: u64) {
        Self::remove_sink(&self.exit_sink, id);
    }

    fn add_sink<T>(&self, list: &Mutex<Vec<(u64, mpsc::UnboundedSender<T>)>>, tx: mpsc::UnboundedSender<T>) -> u64 {
        let id = self.next_sink.fetch_add(1, Ordering::SeqCst) + 1;
        let mut guard = list.lock().unwrap_or_else(|p| p.into_inner());
        guard.push((id, tx));
        id
    }

    fn remove_sink<T>(list: &Mutex<Vec<(u64, mpsc::UnboundedSender<T>)>>, id: u64) {
        let mut guard = list.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|(sink, _)| *sink != id);
    }

    /// #62: report an unexpected worker exit to every attached session. A
    /// session-driven stop (`stop_loop`) is not an exit worth reporting, so it is
    /// filtered here.
    ///
    /// #101: with a shared pipeline this is the *only* thing that tells the
    /// viewers apart from a healthy frozen picture, so it must reach all of them.
    fn signal_exit(&self, reason: String) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let mut dead: Vec<u64> = Vec::new();
        {
            let guard = self.exit_sink.lock().unwrap_or_else(|p| p.into_inner());
            for (id, tx) in guard.iter() {
                if tx.send(reason.clone()).is_err() {
                    dead.push(*id);
                }
            }
        }
        for id in dead {
            Self::remove_sink(&self.exit_sink, id);
        }
    }
}

/// DXGI finite-recovery counter, mirroring `DxgiRecoveryState` in
/// `video_service.rs:77-120`. The window slides: once expired the attempt count
/// restarts from zero on the next recoverable error.
struct DxgiRecoveryState {
    attempts: u32,
    window_started: Option<Instant>,
}

impl DxgiRecoveryState {
    fn new() -> Self {
        Self {
            attempts: 0,
            window_started: None,
        }
    }

    /// Register one recoverable DXGI error and return the attempt number
    /// (`Some(1..=LIMIT)`), or `None` when the budget is exhausted and the
    /// caller must switch permanently to GDI.
    fn next_attempt(&mut self, now: Instant) -> Option<u32> {
        let expired = match self.window_started {
            None => true,
            Some(t) => now.duration_since(t) >= DXGI_RECOVERY_WINDOW,
        };
        if expired {
            self.attempts = 0;
            self.window_started = Some(now);
        }
        if self.attempts >= DXGI_RECOVERY_LIMIT {
            return None;
        }
        self.attempts += 1;
        Some(self.attempts)
    }
}

/// Outcome handed back from the inner beat loop to the outer recovery scheduler.
enum InnerOutcome {
    /// Session cleanup stopped the loop; the outer scheduler exits too.
    NormalStop,
    /// A recoverable capture error: drop capturer + encoder and open a fresh
    /// pair. `from_gdi` reports whether the abandoned pair was on the GDI
    /// backend, which is what the DXGI-restore retry budget counts.
    Rebuild { from_gdi: bool },
    /// Unrecoverable failure; message already emitted, return `Err` to end worker.
    Fatal(String),
}

/// Spawn the blocking capture/encode worker plus the async sample forwarder once
/// the PC reaches Connected. The gate inside still waits for `START_VIDEO`
/// before grabbing frames; the track is accepted by the packetizer only after
/// binding, which happens on offer/answer.
///
/// #101: the encoded frames go through a [`VideoFanout`], not one track, so the
/// session that arrives second reuses this encoder instead of opening a second
/// DXGI duplication on the same output (which the platform refuses).
pub fn spawn_loop(
    cfg: Arc<Config>,
    video: Arc<VideoFanout>,
    handle: PipelineHandle,
    settings: StreamSettings,
) {
    // #62: bounded hand-off (see `SAMPLE_QUEUE`); the producer uses `try_send`
    // so a stalled transport can never grow the queue without bound.
    let (tx, mut rx) = mpsc::channel::<Sample>(SAMPLE_QUEUE);
    let forward_handle = handle.clone();
    let forward_settings = settings.clone();

    // Async forwarder: only this task may touch `video.write_sample().await`.
    tokio::spawn(async move {
        let send_stats = forward_handle.stats();
        // Last beat instant handed to the track, for an uncapped session's
        // sample duration (see below).
        let mut last_beat: Option<Instant> = None;
        while let Some(sample) = rx.recv().await {
            if forward_handle.stopped.load(Ordering::SeqCst) {
                break;
            }
            // #50: the sample duration follows the *live* fps so a client
            // frame-rate change re-paces the RTP timestamps without a restart.
            //
            // An uncapped session has no nominal rate to stamp: a fixed 1 ms
            // would run the media clock at a thousandth of real time and a zero
            // one would give every frame the same RTP timestamp, which the
            // browser reads as duplicates of one frame. The interval the beat
            // actually ran at is both honest and wall-clock accurate, which is
            // all the decoder delta needs to be here (see `pipeline::avsync`:
            // video plays by arrival, this timestamp is a delta).
            let spf = if forward_settings.uncapped() {
                let gap = last_beat.map_or(Duration::from_millis(1), |prev| {
                    sample.beat.saturating_duration_since(prev)
                });
                gap.clamp(Duration::from_micros(500), Duration::from_millis(200))
            } else {
                forward_settings.spf()
            };
            last_beat = Some(sample.beat);
            // #101: one encode, N downlinks. `accepted` is how many tracks took
            // the frame: zero means nobody is watching (the gate is START_VIDEO,
            // not the sink count), and counting that as a send would report
            // traffic that never left.
            let accepted = video.write(sample.data, spf).await;
            if accepted > 0 {
                // #78: capture -> on the wire. The queue wait is included
                // on purpose; it is the only visible cost of a link that is
                // falling behind.
                let ms = sample.beat.elapsed().as_secs_f64() * 1000.0;
                bump(&send_stats, |s| s.send_timing.add(ms));
            }
        }
        log::debug!("sample forwarder exited");
    });

    let worker_handle = handle.clone();
    let exit_handle = handle.clone();
    tokio::task::spawn_blocking(move || {
        // #62: `spawn_blocking` swallows a panic into a `JoinError` nobody
        // awaits, which used to leave the PC + data channels alive with a
        // frozen picture. Catch it here and report on the exit sink instead.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_blocking_loop(cfg, tx, worker_handle, settings)
        }));
        match outcome {
            Ok(Ok(())) => log::info!("pipeline worker exited"),
            Ok(Err(err)) => {
                log::error!("pipeline loop ended: {err:#}");
                exit_handle.emit_event(PipelineEvent::Lost(format!(
                    "pipeline_exit: {}",
                    short_reason(&*err)
                )));
                exit_handle.signal_exit(format!("{err:#}"));
            }
            Err(_) => {
                log::error!("pipeline worker panicked; reporting to the session");
                exit_handle.emit_event(PipelineEvent::Lost("pipeline_panic".to_string()));
                exit_handle.signal_exit("pipeline worker panicked".to_string());
            }
        }
    });
}

/// #106: 把一帧 BGRA 交给 JPEG 旁路。
///
/// 没有订阅者时只花一次原子读：这条路径在采集线程上，每一拍都会走到，不能因为
/// "可能有人要 JPEG"就让所有人付一次拷贝。
fn publish_raw(display: u32, pixels: &[u8], w: u32, h: u32) {
    if crate::pipeline::raw::subscribers() == 0 {
        return;
    }
    crate::pipeline::raw::publish(display, pixels, w, h);
}

/// Outer recovery scheduler: open capturer + encoder, hand the pair to the inner
/// beat loop, rebuild the pair on a recoverable DXGI error *or* a client
/// resolution change (#50), and only exit on session cleanup or a fatal failure.
fn run_blocking_loop(
    cfg: Arc<Config>,
    tx: mpsc::Sender<Sample>,
    handle: PipelineHandle,
    settings: StreamSettings,
) -> Result<()> {
    let mut backoff = OPEN_BACKOFF_INITIAL;
    let mut open_fails: u32 = 0;
    // #62: how many DXGI-restore rebuilds a GDI-parked session has already
    // spent; at `GDI_RETRY_MAX` the 30 s retry stops so a machine without a
    // working duplication path stops thrashing the capturer.
    let mut gdi_retries: u32 = 0;
    // Outlasts a Rebuild: a recovery attempt leaves the inner beat in an abnormal
    // state, so the next inner beat's first valid frame reports `Restored` to the
    // frontend notice that the recovery hint can be cleared.
    let mut abnormal = false;

    loop {
        if handle.stopped.load(Ordering::SeqCst) {
            log::info!("pipeline loop stopped by session cleanup");
            break;
        }

        // #65: the capturer is opened *inside* the capture thread (it owns raw
        // COM pointers and is not `Send`); wait for its dimensions before the
        // encoder can be sized.
        let worker = CaptureWorker::spawn(settings.display());
        let (src_w, src_h) = match worker.wait_ready(CAPTURE_OPEN_TIMEOUT) {
            Ok(dims) => dims,
            Err(reason) => {
                open_fails += 1;
                log::warn!("capture source open retry #{open_fails}: {reason}");
                handle.emit_event(PipelineEvent::RecoveryStart(open_fails.min(DXGI_RECOVERY_LIMIT)));
                if open_fails > DXGI_RECOVERY_LIMIT {
                    handle.emit_event(PipelineEvent::Lost(format!("open_failed: {reason}")));
                    anyhow::bail!("capture source open failed after recovery budget: {reason}");
                }
                sleep_with_stop(backoff, &handle);
                backoff = backoff.checked_mul(2).unwrap_or(OPEN_BACKOFF_MAX).min(OPEN_BACKOFF_MAX);
                continue;
            }
        };
        open_fails = 0;
        backoff = OPEN_BACKOFF_INITIAL;
        // #50: a client that never asked for an explicit resolution captures the
        // native display 1:1 (no scaling); an explicit request turns the native
        // frame into a scaler target below.
        settings.seed_native(src_w, src_h);
        // 铁律：桌面尺寸 = 客户端请求尺寸。这里不再把请求钳到原生屏
        // （那是"缩减画面塞进小屏"的老路线，缩放的代价与指针偏移都由它来）。
        // 桌面已经由 `dispatch::display::apply` 改好，采集重开后两者自然相等；
        // 若此刻还不等，交给 beat 里的重建判定去等，而不是先拿旧尺寸编一轮。
        let (req_w, req_h) = (settings.width(), settings.height());
        let (enc_w, enc_h) = (req_w.max(1), req_h.max(1));
        if (src_w, src_h) != (req_w, req_h) {
            log::info!(
                "capture is still {src_w}x{src_h} while the desktop should be {req_w}x{req_h}: \
                 opening at the requested size and rebuilding if the capture lags"
            );
        }
        settings.set_output(enc_w, enc_h);
        let mut encoder = match VideoEncoder::new(
            enc_w,
            enc_h,
            cfg.bitrate_kbps,
            cfg.keyframe_secs,
            settings.fps(),
            // #92: read before open — libvpx fixes `rc_end_usage` at init, and a
            // later change comes back through `InnerOutcome::Rebuild`.
            settings.rate_control(),
            settings.crf(),
            // #94/#110: likewise fixed at open (it selects the libvpx encoder),
            // and the same rebuild path covers a pick made while the stream is
            // live. Read from this program's settings, not a process-wide value.
            settings.codec(),
        ) {
            Ok(encoder) => encoder,
            Err(err) => {
                let reason = short_reason(&*err);
                handle.emit_event(PipelineEvent::Lost(format!("encoder_open_failed: {reason}")));
                anyhow::bail!(
                    "{} encoder open failed: {err:#}",
                    settings.codec().label()
                );
            }
        };
        // #52: re-target the libvpx bitrate right after open so the configured
        // `--bitrate` (not the internal per-resolution curve) governs the stream
        // from the first frame; the target scales with the session fps so a
        // 60 fps / 1080p session gets ~2x the 30 fps budget (VP8 block artifacts
        // under 1 Mbps are exactly the corruption seen in the field).
        encoder.set_bitrate_kbps(bitrate_for(cfg.bitrate_kbps, settings.fps()));

        // #7 (M7): a still-screen still emits **one frame per cadence** while
        // a game session is open. Upstream words it as "streaming mode sends
        // on every cadence; a still picture is coded as an almost-empty frame"
        // — the page's decoder is already running against the stream's fps and
        // `fps / repeat_every` halves the only rate a static menu ever shows.
        // Desktop (non-game) sessions keep the throttle: there the point of a
        // repeat is telemetry and a pointer repaint, not fluidity.
        let repeat_every = if cfg.game_enabled {
            1
        } else {
            cfg.repeat_every.max(1)
        };
        let outcome = run_inner_beat(
            tx.clone(),
            handle.clone(),
            &worker,
            encoder,
            settings.clone(),
            cfg.bitrate_kbps,
            repeat_every,
            cfg.keyframe_period(),
            cfg.dump_frame.clone(),
            &mut abnormal,
            gdi_retries < GDI_RETRY_MAX,
        );
        // Every exit path drops `worker` here, which stops and joins the capture
        // thread before the outer loop reopens the capturer.
        match outcome {
            InnerOutcome::NormalStop => break,
            InnerOutcome::Rebuild { from_gdi } => {
                if from_gdi {
                    gdi_retries += 1;
                    if gdi_retries >= GDI_RETRY_MAX {
                        log::warn!(
                            "DXGI restore abandoned after {gdi_retries} attempts; \
                             session stays on the GDI backend"
                        );
                        handle.emit_event(PipelineEvent::StreamInfo {
                            is_gdi: true,
                            reason: "dxgi_unavailable".to_string(),
                        });
                    }
                } else {
                    gdi_retries = 0;
                }
                log::warn!("outer: rebuilding capturer/encoder after recoverable capture error");
                sleep_with_stop(OPEN_BACKOFF_INITIAL, &handle);
                continue;
            }
            InnerOutcome::Fatal(msg) => {
                return Err(anyhow::anyhow!(msg));
            }
        }
    }

    Ok(())
}

/// Synchronous capture / encode body on the blocking worker. No `await` may
/// appear here: the scrap capturer, frame and encoder are non-`Send` inside this
/// thread boundary.
///
/// #50 dynamic cadence / resolution: every beat re-reads the live
/// `StreamSettings`. A fps change re-bases the deadline accumulator and swaps
/// the capture timeout and the sample duration; a resolution change returns
/// `Rebuild` so the outer scheduler reopens the capturer and recreates the
/// encoder at the new target size (the native frame is scaled by
/// `bgra_scale` when the target differs).
#[allow(clippy::too_many_arguments)]
fn run_inner_beat(
    tx: mpsc::Sender<Sample>,
    handle: PipelineHandle,
    // #65: the capturer lives on its own thread; the beat only takes the newest
    // published frame, so no capture wait can eat the beat budget.
    worker: &CaptureWorker,
    mut encoder: VideoEncoder,
    settings: StreamSettings,
    base_bitrate_kbps: u32,
    // #64/#66: one static-screen repeat per N WouldBlock beats (`--repeat-every`).
    repeat_every: u32,
    // #86: wall-clock spacing between periodic keyframes (`--keyframe-secs`).
    // The encoder's own `kf_max_dist` cannot express this — it counts encoded
    // frames, so the same value is seconds on a moving picture and minutes on a
    // static one.
    keyframe_period: Duration,
    dump_frame: Option<PathBuf>,
    abnormal: &mut bool,
    // #62: false once the GDI -> DXGI restore budget is spent, which disables
    // the periodic rebuild below (no more 30 s thrash on a machine where DXGI
    // is genuinely unavailable).
    allow_gdi_retry: bool,
) -> InnerOutcome {
    let mut yuv: Vec<u8> = Vec::new();
    let mut mid_data: Vec<u8> = Vec::new();
    // #50 scaling scratch: scaled BGRA, reused across beats (#65 dropped the
    // native copy — the captured buffer is already owned and mutable).
    // #51 cursor state: identity cache (bitmap re-captured only on handle
    // change) + the last emitted id so hide transitions fire once.
    let mut cursor_cache: Option<CursorData> = None;
    let mut last_cursor_id: Option<u64> = None;
    // #111: "页面上为什么没有指针" 只有一次机会能分开三种原因 —— 隐藏、单色光标
    // （`hbmColor == 0`，`cursor_data` 会跳过）、读失败。它们往下游看全是 `None`，
    // 而下游只在**变化**时才发事件，于是新程序的首帧如果读到其中任一，事件通道
    // 永远安静。第一次 beat 打一行，之后不再重复。
    let mut cursor_read_logged = false;
    // #70 pointer-lock cursor sync. `pristine_bgra` is the last frame *without*
    // the cursor painted on it, in target geometry, refreshed on **every** new
    // frame whatever `cursor_inject` currently says (see the snapshot note in
    // the new-frame branch). `cursor_buf` is the scratch a WouldBlock beat
    // repaints into; `last_paint` is what the last sent frame drew (top-left +
    // cursor handle), so a repaint happens only when the OS pointer really
    // moved, changed shape, or vanished. Without the pristine copy a repaint
    // would composite the pointer over the previous pointer and leave a trail.
    //
    // #28 reads the same buffer for screenshots — a screenshot is "the last
    // frame", so it must not wait for the desktop to change (an idle desktop
    // yields only 2–5 new frames/s). `pristine_w/h` travel with it because
    // `Vec::len()` cannot be factored back into a width.
    let mut pristine_bgra: Vec<u8> = Vec::new();
    let mut pristine_w: u32 = 0;
    let mut pristine_h: u32 = 0;
    let mut cursor_buf: Vec<u8> = Vec::new();
    let mut last_paint: Option<(i32, i32, u64)> = None;
    // #70: last handover state, for a once-per-transition log line, and the
    // number of pointer-driven repaints in the current stats window (the
    // acceptance signal that the locked pointer is actually being redrawn).
    let mut cursor_was_on = false;
    let mut cursor_repaints: u64 = 0;
    // R2 (#62): the YUV of the last *encoded* frame. A WouldBlock re-encodes it
    // (a real repeat frame) so the VP8 reference chain stays valid; the two
    // buffers are swapped instead of copied, so this costs nothing per frame.
    let mut last_yuv: Vec<u8> = Vec::new();
    // #7 (M7): consecutive WouldBlock beats — the still-desktop watchdog.
    let mut still_beats: u64 = 0;
    let mut still_mark = Instant::now();
    // #7 (M7): `CLIENT_FRAME_ACK` backpressure bookkeeping — the newest acks
    // epoch seen, and how many still frames went out since the last one.
    // #7 (M7): the still payload from the last block-skip encode. Re-sending it
    // is idempotent (no residual is carried), so the second and later still
    // beats cost a clone instead of an encode. Cleared by anything that
    // changes the picture: a new frame, a forced keyframe, a cursor repaint.
    let mut still_reuse: Option<base::message_proto::VideoFrame> = None;
    // #64: WouldBlock-beat counter for repeat throttling (one repeat per
    // `repeat_every` WouldBlock beats).
    let mut repeat_beat_skip: u32 = 0;
    // #62: last forced keyframe, for the PLI debounce below.
    // #86: seeded with "now" rather than left empty: the first frame libvpx
    // encodes is always an IDR, so the periodic timer starts counting from the
    // encoder open, and a PLI arriving in the first half second is coalesced
    // with that IDR instead of buying a second one.
    let mut last_keyframe: Option<Instant> = Some(Instant::now());
    // #84: adaptive bitrate. `base` is the configured budget (fps-scaled
    // `--bitrate`); the controller only ever moves the target *below* it.
    let mut qos = qos::QosController::new(bitrate_for(base_bitrate_kbps, settings.fps()));
    let mut last_qos = Instant::now();
    let mut qos_state = qos::QosState::Normal;
    let mut prev_pli_total = 0u64;
    let mut gdi_err: u64 = 0;
    // #63: loop-rate / frame-count probe (see `STATS_LOG_INTERVAL`).
    let mut beats: u64 = 0;
    let mut prev_counters = FrameCounters::default();
    // #7 (M7): baselines for the window-averaged encode costs in the log line.
    let mut prev_encode_ms: f64 = 0.0;
    let mut prev_encode_n: u64 = 0;
    let mut prev_repeat_ms: f64 = 0.0;
    let mut prev_repeat_n: u64 = 0;
    // #70: baseline for the `m2` traffic diffed into each stats line.
    let mut prev_rel_events: u64 = 0;
    let mut prev_rel_pixels: i64 = 0;
    // #72: baseline for the absolute `m` traffic (`m=`), the counter that proves
    // the unordered `pointer` channel is actually being read.
    let mut prev_abs_events: u64 = 0;
    // #73: baseline for payloads handed to the `pointer` channel hook. `pm=`
    // rising while `m=`/`m2=` stay flat means the channel is wired but the
    // injector is not being reached; `pm=` flat means the channel delivers
    // nothing and motion is still riding (or falling back to) `control`.
    let mut prev_pointer_msgs: u64 = 0;
    // #124: baselines for the three pointer-health numbers (`ms=`, `clip=`).
    // `dmax` needs none — the reader swaps the window to zero.
    let mut prev_abs_suppressed: u64 = 0;
    let mut prev_clip: u64 = 0;
    let mut last_stats_log = Instant::now();
    // #118: baseline for the audio summary line below. `audio::totals()` was
    // written for #77/#80 and then never called by anything, so "how many audio
    // frames per second does this loopback actually produce" had no answer —
    // and that is the number that decides whether a stalled A/V clock means an
    // idle desktop or a dead device. Same 5 s window as the video line.
    let mut prev_audio = crate::pipeline::audio::totals();
    // #63: per-window cost split — capture block vs. BGRA->YUV+scale.
    let mut cap_wait_sum: f64 = 0.0;
    let mut cap_wait_n: u64 = 0;
    let mut conv_sum: f64 = 0.0;
    let mut conv_n: u64 = 0;
    // Last beat's conversion path, reported by the next stats line.
    let mut last_scale = false;
    let mut last_copy = false;
    let mut recovery = DxgiRecoveryState::new();
    // #59: last beat a DXGI restore was attempted while parked on GDI.
    let mut last_gdi_retry: Option<Instant> = None;
    let mut reason = String::new();
    // #60: frame dump counter (valid frames only).
    let mut dump_idx: u64 = 0;
    // #7 (M8): 假 vblank 跟随真实出帧节奏 —— 只在统计窗口边界写
    // `_FAKE_SCREEN_FPS`，值不变时不 fork `xprop`。
    let mut vblank = vblank::Writer::new();
    // #60: encoded-VP8 IVF window buffer + sequence.
    let mut ivf_frames: Vec<(Vec<u8>, i64)> = Vec::new();
    let mut ivf_seq: u64 = 0;

    let start = Instant::now();
    let stats = handle.stats.clone();
    // #120: seed both rate fields before the first frame, so a panel opened in
    // the first second reads the configured budget instead of 0. They start
    // equal — nothing has had a chance to disagree yet — and diverge only when
    // a re-target is refused or quantised. `qos.base_kbps()` is the fps-scaled
    // `--bitrate`, the same number the encoder was opened with.
    bump(&stats, |s| {
        s.target_kbps = qos.base_kbps();
        s.encoder_kbps = encoder.bitrate();
    });
    let yuvfmt = encoder.yuvfmt();
    // #65: native display size, published by the capture thread at open.
    let (src_w, src_h) = worker.dimensions();
    // #50/#66: encoder target resolution — the same "never upscale" clamp the
    // open path used, so `(tw, th) != (enc_w, enc_h)` can never rebuild forever
    // when the client asks for more than the native display.
    let (enc_w, enc_h) = (
        settings.width().min(src_w.max(1)).max(1),
        settings.height().min(src_h.max(1)).max(1),
    );
    // #68: republish on every (re)entry of the beat loop. The outer scheduler
    // already does it, but a rebuild after a desktop resize changes `src_w/h`
    // and therefore the clamp; keeping it here means the pointer mapping and the
    // encoder can never disagree (see the long note in `run_blocking_loop`).
    settings.set_output(enc_w, enc_h);
    // #131: the session's first `r,WxH` can land *between* the encoder open in
    // the caller and this line — attach and the first resolution message are two
    // frames on the same socket. The caller then builds a 1920x1080 encoder and
    // this loop immediately feeds it 1710x794, so **every** encode fails with
    // libvpx's `len not enough`: 30 errors/s, 0 fps, and no other symptom (the
    // captured picture, the scaler cost and the loop rate all look healthy).
    // Rebuild once now that the target has settled; the caller reopens at it.
    {
        let fmt = encoder.yuvfmt();
        if (fmt.w as u32, fmt.h as u32) != (enc_w, enc_h) {
            log::warn!(
                "encoder is {}x{} but the loop targets {enc_w}x{enc_h} (resolution changed during open): rebuilding once",
                fmt.w,
                fmt.h
            );
            return InnerOutcome::Rebuild {
                from_gdi: worker.is_gdi(),
            };
        }
    }
    // The fps the cadence was last aligned to; a change re-bases the deadline.
    let mut last_fps = settings.fps();
    let mut spf = settings.spf();
    // R1: the first beat starts immediately, every following beat settles on a
    // sliding deadline; an overrun snaps the baseline so drift never accumulates.
    let mut next_deadline = Instant::now() + spf;

    log::info!(
        "pipeline loop started: target {}x{}@{} spf={:?} bitrate={}kbps hw={}",
        enc_w,
        enc_h,
        fps_label(last_fps),
        spf,
        encoder.bitrate(),
        encoder.is_hardware()
    );

    loop {
        if handle.stopped.load(Ordering::SeqCst) {
            log::info!("pipeline loop stopped by session cleanup");
            return InnerOutcome::NormalStop;
        }
        // #28: on-demand screenshot, answered from the frame this beat already
        // has. Checked at the top of the beat rather than in the new-frame
        // branch: on an idle desktop a new frame only arrives 2–5 times a second,
        // and waiting for one added up to half a second to a request that is
        // supposed to feel immediate. Handing over the previous beat's snapshot
        // costs one memcpy (target-size BGRA, ~8 MB at 1080p) and the frame is
        // at most 16 ms old.
        //
        // `pristine_bgra` is the cursor-free copy (#70), which is what a
        // screenshot should show: the desktop, not the synthetic pointer drawn
        // for pointer lock. The flag stays raised until a beat has a buffer, so
        // the very first request after a program starts is not lost.
        if !pristine_bgra.is_empty() && pristine_w > 0 && screenshot::wanted() {
            screenshot::submit(pristine_w, pristine_h, pristine_bgra.clone());
        }
        // #63: periodic self-report so a "fps is low" report has server-side
        // evidence (loop rate vs. capture rate vs. encode cost). Counters are
        // differenced against the previous window; the session's 1 s stats tick
        // keeps owning `reset_window`, so nothing is cleared here.
        beats += 1;
        let since_log = last_stats_log.elapsed();
        if since_log >= STATS_LOG_INTERVAL {
            let (c, pipe_ms, enc_ms_tot, enc_n_tot, rep_ms_tot, rep_n_tot) = {
                let guard = stats.lock().unwrap_or_else(|p| p.into_inner());
                (
                    guard.counters,
                    guard.pipeline_timing.avg_ms(),
                    guard.encode_ms_total,
                    guard.encode_n_total,
                    guard.repeat_ms_total,
                    guard.repeat_n_total,
                )
            };
            let d = |now: u64, before: u64| now.saturating_sub(before);
            // #7 (M7): window averages, not lifetime averages. `enc_avg` used to
            // be pinned by the one 600 ms startup keyframe (a static desktop
            // then reported 37.6 ms forever); `enc_rep` likewise kept 6.1 ms
            // after the last real encode. Both now come from Δtotal/Δcount and
            // read 0.0 when nothing was encoded in the window.
            let enc_n_win = d(enc_n_tot, prev_encode_n);
            let enc_ms_win = if enc_n_win > 0 && enc_ms_tot >= prev_encode_ms {
                (enc_ms_tot - prev_encode_ms) / enc_n_win as f64
            } else {
                0.0
            };
            let rep_n_win = d(rep_n_tot, prev_repeat_n);
            let rep_ms_win = if rep_n_win > 0 && rep_ms_tot >= prev_repeat_ms {
                (rep_ms_tot - prev_repeat_ms) / rep_n_win as f64
            } else {
                0.0
            };
            let cap_avg = if cap_wait_n > 0 {
                cap_wait_sum / cap_wait_n as f64
            } else {
                0.0
            };
            let conv_avg = if conv_n > 0 {
                conv_sum / conv_n as f64
            } else {
                0.0
            };
            // #70 diagnostics: `m2` traffic as it reached the injector. The
            // `paint=` counter can only climb when the OS pointer actually
            // moved, so a "the pointer will not move" report splits cleanly
            // here: `m2` flat => the frontend never sent a delta (client
            // problem); `m2` climbing with `dm` non-zero but `paint` flat =>
            // the deltas arrive but the pointer does not move (injection).
            // `on=` is the video gate below: every beat that returns there
            // repaints nothing, which is why a mostly-idle `wb=` can coexist
            // with a 60 Hz loop.
            let (rel_events, rel_pixels) = crate::dispatch::win_input::mouse_rel_totals();
            let abs_events = crate::dispatch::win_input::mouse_abs_total();
            let pointer_msgs = crate::dispatch::win_input::pointer_channel_total();
            // #124 diagnostics. Three numbers that were previously unknowable:
            //   `pin=1`   the host pointer is on the 1:1 pin (acceleration off).
            //             `m2` climbing while `pin=0` means the client never sent
            //             `m2` *or* the pin was refused — the log says which.
            //   `ms=`     absolute moves held back because the page is locked and
            //             driving by deltas (`m= + ms=` is what arrived).
            //   `clip=`   pointer warps off a screen edge. Without it,
            //             `--pointer-recenter` is unverifiable: "it feels better"
            //             and "it never fired" look the same.
            //   `dmax=`   the worst single delta of the window. The reference
            //             client drops any component over 400 px, so a legit fast
            //             flick can vanish client-side; `dmax` approaching 400 is
            //             the only server-side evidence of that.
            let abs_suppressed = crate::dispatch::win_input::mouse_abs_suppressed_total();
            let clipped = crate::dispatch::win_input::recenter_total();
            let dmax = crate::dispatch::win_input::rel_window_max();
            let pinned = crate::dispatch::hostui::pointer_pinned();
            // #83: A/V offset as `signal`, the way the panel shows it. `-` means
            // audio has not started (no baseline yet). #118: `idle=` says the
            // audio track has gone silent — without it a frozen clock reads as
            // a healthy one, which is exactly how a 39-hour skew hid for days.
            let av = avsync::report()
                .map(|r| match r.idle_ms {
                    Some(idle) => {
                        format!("{:+.0}ms/{}fix idle={}ms", r.skew_ms, r.fixes, idle)
                    }
                    None => format!("{:+.0}ms/{}fix", r.skew_ms, r.fixes),
                })
                .unwrap_or_else(|| "-".to_owned());
            let ack_now = ack::snapshot();
            // #7 (M8): 假 vblank 与真实出帧节奏同源。口径是"本窗口真正出帧的
            // 速率"（new + repeat + 复用），不是"新帧数" —— 后者在静止桌面上
            // 会把自己压到几 Hz，形成自锁。停流（`on=0`）时把属性摘掉，回到
            // `-fakescreenfps` 的地板。
            let out_frames = d(c.new_frames, prev_counters.new_frames)
                + d(c.repeat_ok, prev_counters.repeat_ok)
                + d(c.repeat_reused, prev_counters.repeat_reused);
            // 静止桌面上的"真实出帧"靠 repeat 撑着，但刚起流/还没人看时这一窗口
            // 可能只有个位数帧；把 vblank 照这个数写下去，下一窗口能采到的帧更少
            // —— 自己把自己饿死。所以下限取本次运行的**标称帧率**（`--fps`），
            // 只有 uncapped 会话才允许完全交给实测值。写下去的是"这条流真正在跑
            // 的那个 fps"，两侧从此同一根时钟。
            let vb_frames = if !settings.uncapped() && settings.fps() > 0 {
                out_frames.max((settings.fps() as f64 * since_log.as_secs_f64()) as u64)
            } else {
                out_frames
            };
            let vb_now = if handle.is_on() {
                vblank.apply(vb_frames, since_log.as_secs_f64())
            } else {
                vblank.clear();
                None
            };
            log::info!(
                "pipeline {:.1}s: loop={:.1}Hz new={} repeat={} skip={} wb={} inv={} cap_err={} \
                 enc_ok={} enc_no_out={} enc_err={} ws_err={} cap_wait={:.2}ms poll={:.2}ms conv={:.2}ms \
                 enc_avg={:.1}ms enc_rep={:.1}ms pipe_avg={:.1}ms scale={} carry={} paint={} on={} m={} m2={} dm={} pm={} \
                 ms={} pin={} clip={} dmax={} av={} kf={} gate={} still={} ackheld={} ackgap={} ackdn={} ackskip={} \
                 rep_reuse={} vb={}",
                since_log.as_secs_f64(),
                beats as f64 / since_log.as_secs_f64(),
                d(c.new_frames, prev_counters.new_frames),
                d(c.repeat_ok, prev_counters.repeat_ok),
                d(c.repeat_skipped, prev_counters.repeat_skipped),
                d(c.would_block, prev_counters.would_block),
                d(c.invalid, prev_counters.invalid),
                d(c.capture_err, prev_counters.capture_err),
                d(c.encoded_ok, prev_counters.encoded_ok),
                d(c.encode_no_output, prev_counters.encode_no_output),
                d(c.encode_err, prev_counters.encode_err),
                d(c.write_sample_err, prev_counters.write_sample_err),
                cap_avg,
                CAPTURE_POLL.as_secs_f64() * 1000.0,
                conv_avg,
                enc_ms_win,
                rep_ms_win,
                pipe_ms,
                last_scale,
                last_copy,
                cursor_repaints,
                handle.is_on(),
                abs_events.saturating_sub(prev_abs_events),
                rel_events.saturating_sub(prev_rel_events),
                rel_pixels.saturating_sub(prev_rel_pixels),
                pointer_msgs.saturating_sub(prev_pointer_msgs),
                abs_suppressed.saturating_sub(prev_abs_suppressed),
                pinned as u8,
                clipped.saturating_sub(prev_clip),
                dmax,
                av,
                d(c.key_frames, prev_counters.key_frames),
                d(c.gate_closed, prev_counters.gate_closed),
                still_beats,
                ack_now.held_ms,
                ack_now.since_ack,
                ack_now.slots,
                d(c.ack_skipped, prev_counters.ack_skipped),
                d(c.repeat_reused, prev_counters.repeat_reused),
                vb_now.unwrap_or(0)
            );
            prev_encode_ms = enc_ms_tot;
            prev_encode_n = enc_n_tot;
            prev_repeat_ms = rep_ms_tot;
            prev_repeat_n = rep_n_tot;
            prev_counters = c;
            prev_abs_events = abs_events;
            prev_rel_events = rel_events;
            prev_rel_pixels = rel_pixels;
            prev_pointer_msgs = pointer_msgs;
            prev_abs_suppressed = abs_suppressed;
            prev_clip = clipped;
            // #118: the audio twin of the line above. `cap=` is the only number
            // that answers "is the loopback producing frames at all"; on an idle
            // desktop (nothing playing) WASAPI delivers nothing, `cap` stays 0
            // and the A/V clock is frozen rather than drifting. `sil=` counts
            // packets the device flagged SILENT, which is *not* the same thing:
            // a muted mix still delivers packets, an idle endpoint delivers none.
            {
                let now_audio = crate::pipeline::audio::totals();
                let secs = since_log.as_secs_f64().max(0.001);
                let cap = d(now_audio.0, prev_audio.0);
                let enc = d(now_audio.1, prev_audio.1);
                let bytes = d(now_audio.2, prev_audio.2);
                let sil = d(now_audio.3, prev_audio.3);
                let note = if cap == 0 {
                    " (no frames: endpoint idle or device gone)"
                } else {
                    ""
                };
                log::info!(
                    "audio {:.1}s: cap={} enc={} bytes={} sil={} => {:.1} fps, {:.1} kbps{}",
                    since_log.as_secs_f64(),
                    cap,
                    enc,
                    bytes,
                    sil,
                    cap as f64 / secs,
                    bytes as f64 * 8.0 / secs / 1000.0,
                    note
                );
                prev_audio = now_audio;
            }
            beats = 0;
            cap_wait_sum = 0.0;
            cap_wait_n = 0;
            conv_sum = 0.0;
            conv_n = 0;
            // #70: per-window, like the counters above; `paint` must climb while
            // a locked pointer moves and stay at 0 otherwise.
            cursor_repaints = 0;
            last_stats_log = Instant::now();
        }
        // #84: adaptive bitrate. Before this the rate had exactly one source —
        // the client's `vb,N` or the configured budget — so a congested link
        // changed nothing and the picture stayed mosaic until a human dragged
        // the slider. The primary input is `send_ms - pipeline_ms`: the hand-off
        // queue, the part `pipeline_ms` does not cover.
        //
        // #119: `pli_requests` is *not* a second opinion of that. It is
        // pipeline-wide and only WebRTC's RTCP adds to it, so one session's
        // decoder problems were dragging a healthy session down (measured:
        // 6 PLI/2s at backlog 0 ms, encoder taken to 1581 kbps with no effect
        // on the PLI). It now counts as evidence only beside a queue that is
        // also filling — see `qos::PLI_BACKLOG_FLOOR_MS`.
        //
        // The window is read from the shared stats rather than kept locally:
        // the session's 1 s tick resets the timing groups, so the averages here
        // cover at most the last second — a *mean queue wait*, which is what the
        // decision needs.
        if last_qos.elapsed() >= qos::QOS_INTERVAL {
            let window = last_qos.elapsed();
            let (backlog_ms, pli_total) = {
                let guard = stats.lock().unwrap_or_else(|p| p.into_inner());
                (
                    (guard.send_timing.avg_ms() - guard.pipeline_timing.avg_ms()).max(0.0),
                    guard.pli_requests,
                )
            };
            let step = qos.evaluate(qos::QosSample {
                backlog_ms,
                pli_total,
                window,
            });
            handle.set_throttled(step.state.throttled());
            if step.changed {
                encoder.set_bitrate_kbps(step.target_kbps);
                // #120: read the encoder back immediately instead of waiting
                // for the next frame — a static desktop can go seconds without
                // one, and catching "the re-target did not take" is the only
                // reason the pair exists. Two different numbers here (rather
                // than one) is what tells a refused `set_quality` apart from a
                // step that simply has not happened yet.
                let applied_kbps = encoder.bitrate();
                bump(&stats, |s| {
                    s.target_kbps = step.target_kbps;
                    s.encoder_kbps = applied_kbps;
                });
            }
            if step.state != qos_state {
                log::info!(
                    "qos: {} -> target {} of {} kbps (backlog {:.0} ms, {} PLI in {:.1}s)",
                    step.state.label(),
                    step.target_kbps,
                    qos.base_kbps(),
                    backlog_ms,
                    pli_total.saturating_sub(prev_pli_total),
                    window.as_secs_f64()
                );
                qos_state = step.state;
            }
            // Snapshot for the next window's PLI delta, and restart the clock.
            prev_pli_total = pli_total;
            last_qos = Instant::now();
        }
        // #86: periodic keyframe on the **wall clock**, not on a frame budget.
        // Before this the only scheduled IDR came from `kf_max_dist = 60`, which
        // libvpx counts in encoded frames: ~1 s at 60 fps on a moving picture,
        // but this pipeline sends "on change", so a static desktop encodes
        // `fps / repeat_every` repeats/s and the same 60 frames stretch to
        // minutes. The two failure modes that fixes are opposite — an IDR every
        // second pins the quantizer at `q_max` (#61 experiment D: 100-200 KB per
        // 1080p IDR), and one every few minutes lets the reference chain drift
        // (#53: the picture darkens and encode time grows). A wall-clock period
        // is the only formulation that means the same thing at both ends.
        //
        // Ordered before the PLI block on purpose: a scheduled IDR satisfies a
        // PLI from the same beat, and the debounce below then coalesces it.
        if last_keyframe.map(|t| t.elapsed() >= keyframe_period).unwrap_or(true) {
            let gap = last_keyframe.map(|t| t.elapsed()).unwrap_or_default();
            log::info!(
                "periodic keyframe: {:.1}s since the last IDR (period {:?})",
                gap.as_secs_f64(),
                keyframe_period
            );
            encoder.force_keyframe();
            last_keyframe = Some(Instant::now());
            still_reuse = None;
        }
        // #53: PLI/FIR from the browser -> force the next encode to a keyframe
        // so the receiver re-anchors its reference chain after packet loss.
        // #62: debounced. The browser emits one PLI per lost frame and a
        // keyframe is far bigger than a P-frame, so an unthrottled answer
        // re-creates the loss that asked for it (self-sustaining oscillation).
        //
        // #112: 去抖间隔不能是常数 —— 它必须至少覆盖"上一个关键帧花掉的时间"。
        // VP9 的 1080p 关键帧在这台机器上要 600 ms，而 500 ms 的固定间隔意味着
        // **每一拍都排到了关键帧**：客户端一帧 delta 都收不到，于是继续 PLI，
        // 循环自我维持（实测 loop 掉到 1.6 Hz、`enc_avg` 608 ms、PLI 连成线，
        // 页面上就是黑屏）。按实测编码耗时把间隔放大到它的两倍，中间那些 delta
        // 帧才有机会出场，解出第一帧之后 PLI 自己就停了。
        let keyframe_gap = {
            let enc_ms = stats
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .encode_timing
                .avg_ms();
            KEYFRAME_MIN_INTERVAL.max(Duration::from_millis((enc_ms * 2.0) as u64))
        };
        if handle.keyframe_requested.swap(false, Ordering::SeqCst) {
            let due = match last_keyframe {
                Some(t) => t.elapsed() >= keyframe_gap,
                None => true,
            };
            if due {
                last_keyframe = Some(Instant::now());
                log::info!("client PLI/FIR: forcing keyframe");
                encoder.force_keyframe();
                still_reuse = None;
            } else {
                log::debug!(
                    "PLI coalesced: a keyframe went out less than {keyframe_gap:?} ago"
                );
            }
        }
        // #56: `vb,<N>` from the settings panel -> re-target the encoder; a
        // non-zero override also pins the budget so the fps-scaled automatic
        // re-target below leaves the user's choice in place.
        let bitrate_override = handle.bitrate_override.swap(0, Ordering::SeqCst);
        if bitrate_override > 0 {
            log::info!("client requested bitrate -> {bitrate_override}kbps");
            let kbps = bitrate_override.clamp(200, 40_000);
            encoder.set_bitrate_kbps(kbps);
            // #84: a rate the client asked for is the new ceiling. Leaving the
            // controller pinned to the old (possibly much lower) target would
            // silently ignore the slider.
            qos.set_base(kbps);
            handle.set_throttled(false);
            qos_state = qos::QosState::Normal;
            last_qos = Instant::now();
            // #120: the override *is* the decision from here on, so it replaces
            // whatever the controller had settled on. The controller will not
            // report a change next tick (its base moved with the target), which
            // is exactly why this cannot be left to the QoS branch.
            let applied_kbps = encoder.bitrate();
            bump(&stats, |s| {
                s.target_kbps = kbps;
                s.encoder_kbps = applied_kbps;
            });
        }
        // #50: re-read the live targets every beat (lock-free atomics).
        spf = settings.spf();
        let cur_fps = settings.fps();
        // 铁律：帧尺寸 = 桌面尺寸 = 客户端请求尺寸。
        //
        // 桌面由 `dispatch::display::apply`（RandR CreateMode）真改，采集随之
        // 重开；缩放在这条链路上不存在。所以这里不再有 `min(request, native)`
        // 那种"把画面压进小屏"的钳位 —— 只要两者还没对齐，唯一正确的动作是
        // 重建采集，而不是拿旧尺寸硬编（那会让指针空间与帧尺寸吵架）。
        let (tw, th) = (src_w.max(1), src_h.max(1));
        if (settings.width(), settings.height()) != (tw, th) {
            log::info!(
                "desktop is {tw}x{th} but the client asked {}x{}: rebuilding capture (the resize lands on reopen)",
                settings.width(),
                settings.height()
            );
            return InnerOutcome::Rebuild { from_gdi: worker.is_gdi() };
        }
        if cur_fps != last_fps {
            log::info!(
                "client requested {}: cadence re-based",
                fps_label(cur_fps)
            );
            last_fps = cur_fps;
            next_deadline = Instant::now() + spf;
            // #52: fps change re-targets the bitrate (30 fps is the base of the
            // configured `--bitrate`); a 60 fps session doubles the budget.
            // A #56 user override stays in place until the next `vb` request.
            if handle.bitrate_override.load(Ordering::SeqCst) == 0 {
                let base = bitrate_for(base_bitrate_kbps, cur_fps);
                encoder.set_bitrate_kbps(base);
                // #84: a new fps means a new budget, so the controller's
                // ceiling moves with it (and any back-off is forgotten).
                qos.set_base(base);
                handle.set_throttled(false);
                qos_state = qos::QosState::Normal;
                last_qos = Instant::now();
                // #120: same re-seed as the `vb,` path — the fps-scaled budget
                // is a new decision, not a step the controller will announce.
                let applied_kbps = encoder.bitrate();
                bump(&stats, |s| {
                    s.target_kbps = base;
                    s.encoder_kbps = applied_kbps;
                });
            }
        }
        if (tw, th) != (enc_w, enc_h) {
            log::info!(
                "client requested resolution {tw}x{th}: rebuilding capture/encoder pair"
            );
            return InnerOutcome::Rebuild { from_gdi: worker.is_gdi() };
        }
        // #93: an explicit rebuild request from the control API — the same exit
        // a resolution change takes, which is the only way back from a capture
        // worker that has wedged while the process stayed alive.
        if handle.take_rebuild_request() {
            log::info!("control: capture/encoder rebuild requested over HTTP");
            return InnerOutcome::Rebuild { from_gdi: worker.is_gdi() };
        }
        // #92: rate control cannot be switched under a live libvpx encoder
        // (`vpx_codec_enc_config_set` validates `rc_end_usage` against the
        // config it was initialised with), so a new mode — or a new quantizer
        // while in CQ — takes the same rebuild path as a resolution change.
        let (want_rc, want_crf) = (settings.rate_control(), settings.crf());
        if want_rc != encoder.rate_control() || (want_rc == RateControl::Cq && want_crf != encoder.crf()) {
            log::info!(
                "client requested rate control {} (crf {want_crf}): rebuilding encoder",
                want_rc.as_str()
            );
            return InnerOutcome::Rebuild { from_gdi: worker.is_gdi() };
        }
        // #94: a codec pick is fixed at open as well — it selects which libvpx
        // encoder is instantiated, and the SDP already named one of them for
        // this session. Normally the pick is followed by a session restart (the
        // only way a *negotiated* codec can change), so this fires only if a
        // pick lands in the window before that restart; rebuilding keeps the
        // encoder from disagreeing with the track until then.
        if settings.codec() != encoder.codec() {
            log::info!(
                "client switched codec {} -> {}: rebuilding encoder (session restart follows)",
                encoder.codec().wire(),
                settings.codec().wire()
            );
            return InnerOutcome::Rebuild { from_gdi: worker.is_gdi() };
        }
        // Gate closed: idle beat without touching the capturer or encoder; the
        // deadline keeps advancing so a resume lands on a clean cadence.
        if !handle.is_on() {
            bump(&stats, |s| s.counters.gate_closed += 1);
            if spf.is_zero() {
                // Uncapped: the mailbox still holds the frame that was pending
                // when the gate closed, so waiting on it would return at once
                // and spin. Sleep instead — nothing here is being paced.
                std::thread::sleep(UNCAPPED_WAIT);
            } else {
                settle_beat(&worker, &mut next_deadline, spf);
            }
            continue;
        }

        let beat = Instant::now();
        // Backend snapshot for this beat; the capture thread reports switches
        // through the shared flag, so this never blocks.
        let on_gdi = worker.is_gdi();
        // #59: a session parked on the GDI backend periodically re-opens the
        // capturer (DXGI-first in scrap) so a transient DXGI failure or an
        // idle-desktop misclassification never leaves the stream stuck on the
        // slow, artifact-prone software path. Rebuild is cheap and the outer
        // scheduler falls back to GDI again if DXGI is genuinely gone.
        if on_gdi && allow_gdi_retry {
            let now = Instant::now();
            let due = match last_gdi_retry {
                Some(t) => now.duration_since(t) >= GDI_RETRY_INTERVAL,
                // First beat on GDI: record the timestamp so the interval is
                // measured from the fallback itself, not from a stale reset.
                None => {
                    last_gdi_retry = Some(now);
                    false
                }
            };
            if due {
                log::info!("on gdi for a while: attempting DXGI restore");
                return InnerOutcome::Rebuild { from_gdi: true };
            }
        }

        let cap_start = Instant::now();
        // #65: non-blocking take. The capture thread owns the DXGI wait; this
        // side only pays a mutex + swap (a few microseconds), which is what
        // frees the beat for the 60 fps budget.
        let taken = worker.take();
        cap_wait_sum += cap_start.elapsed().as_secs_f64() * 1000.0;
        cap_wait_n += 1;

        // A parked capture error takes precedence over a frame: run the same
        // recovery chain the inline capturer used to drive.
        if let Some((kind, msg)) = worker.take_error() {
            let e = std::io::Error::new(kind, msg);
            if !on_gdi {
                // Recoverable DXGI family: ConnectionReset / InvalidData / other
                // while still on the DXGI duplication path. Finite rebuild first,
                // permanent GDI switch after the window budget is exhausted.
                match recovery.next_attempt(beat) {
                    Some(n) => {
                        log::warn!("dxgi recovery attempt {n}/{DXGI_RECOVERY_LIMIT}: {e}");
                        handle.emit_event(PipelineEvent::RecoveryStart(n));
                        *abnormal = true;
                        return InnerOutcome::Rebuild { from_gdi: false };
                    }
                    None => {
                        // The worker owns the capturer, so the GDI switch is a
                        // request it applies on its next poll.
                        worker.request_gdi();
                        reason = "dxgi_recovery_exhausted".to_string();
                        log::warn!("fall back to gdi after recovery exhausted: {e}");
                        handle.emit_event(PipelineEvent::FallbackGdi(reason.clone()));
                        handle.emit_event(PipelineEvent::StreamInfo {
                            is_gdi: true,
                            reason: reason.clone(),
                        });
                        *abnormal = true;
                        gdi_err = 0;
                        settle_beat(&worker, &mut next_deadline, spf);
                        continue;
                    }
                }
            } else {
                // Already on GDI: only consecutive GDI errors are fatal.
                gdi_err += 1;
                bump(&stats, |s| s.counters.capture_err = gdi_err);
                log::warn!("gdi capturer error #{gdi_err}: {e}");
                if gdi_err >= GDI_FATAL_LIMIT {
                    let rs = short_reason(&e);
                    handle.emit_event(PipelineEvent::Lost(format!("gdi_fatal: {rs}")));
                    return InnerOutcome::Fatal(format!(
                        "capturer failed under gdi fallback after {gdi_err} consecutive errors: {e:#}"
                    ));
                }
                settle_beat(&worker, &mut next_deadline, spf);
                continue;
            }
        }

        // #70: resolve the OS cursor once per beat, *before* knowing whether a
        // frame arrived, because the WouldBlock branch below must repaint it
        // too. Pointer lock lives on a static desktop most of the time (the
        // page cursor is hidden, the host is not otherwise changing), and that
        // is exactly the case DXGI reports as "no new frame". `update_cursor`
        // is cheap: one `GetCursorInfo`; bitmap work happens only when the
        // cursor identity changes.
        // #111: 一次性的光标自述。放在 `update_cursor` 之前，因为后者只在
        // "形状变了"时才 emit —— 新会话要等的那条事件可能永远不会来。
        if !cursor_read_logged {
            cursor_read_logged = true;
            match cursor_info() {
                Ok(Some(id)) => match cursor_data(id) {
                    Ok(Some(cd)) => log::info!(
                        "#111 host cursor: id {id:#x} {}x{} hot=({},{})",
                        cd.width,
                        cd.height,
                        cd.hotx,
                        cd.hoty
                    ),
                    Ok(None) => log::warn!(
                        "#111 host cursor: id {id:#x} is single-colour or unusable; \
                         the page will keep its own pointer shape"
                    ),
                    Err(err) => log::warn!("#111 host cursor: bitmap capture failed: {err:#}"),
                },
                Ok(None) => log::info!("#111 host cursor: hidden on the host right now"),
                Err(err) => log::warn!("#111 host cursor: GetCursorInfo failed: {err:#}"),
            }
        }

        let cursor = update_cursor(&mut cursor_cache, &mut last_cursor_id, &handle);
        let cursor_on = handle.cursor_inject_on();
        if cursor_on != cursor_was_on {
            // #70: one line per handover, so a "the pointer will not move"
            // report can be settled from the log alone: OFF here means the
            // frontend never sent `SET_NATIVE_CURSOR_RENDERING,1` (a client
            // problem), ON means the server owns the pointer and the `paint=`
            // field of the stats line below has to climb while it moves.
            cursor_was_on = cursor_on;
            log::info!(
                "#70 pointer handover: server-composited cursor {}",
                if cursor_on {
                    "ON (repainting on WouldBlock beats)"
                } else {
                    "OFF (frontend draws it)"
                }
            );
        }
        if !cursor_on {
            // #70: frames sent while the server is *not* compositing carry no
            // pointer. Forget what the last painted frame looked like, so the
            // first repaint after pointer lock is re-entered is always emitted
            // — otherwise an unchanged position + unchanged shape would compare
            // equal to the pre-lock state and be skipped, leaving a pointer-less
            // frame on screen until the user happened to move.
            last_paint = None;
        }

        let Some(mut captured) = taken else {
            // No new frame this beat: an idle desktop WouldBlocks forever — DXGI
            // intentionally yields nothing while the screen is static (an MC main
            // menu can sit still for many seconds). That is normal, not a fault.
            bump(&stats, |s| s.counters.would_block += 1);
            still_beats += 1;
            if still_mark.elapsed() >= STILL_WARN_PERIOD {
                log::warn!(
                    "still desktop: {} WouldBlock beats in {:.1}s with no new frame \
                     (repeat path carrying the cadence; enc_rep={:.1}ms)",
                    still_beats,
                    still_mark.elapsed().as_secs_f64(),
                    stats
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .repeat_encode_timing
                        .avg_ms()
                );
                still_beats = 0;
                still_mark = Instant::now();
            }
            // #70 — THE POINTER-LOCK CASE, do not delete.
            // In gaming mode the frontend hides its own pointer and asks the
            // server to composite the OS one (`SET_NATIVE_CURSOR_RENDERING,1`).
            // Desktop Duplication reports a frame only when the *desktop*
            // changes and never contains the cursor, so a locked pointer on a
            // still screen lands here on every beat. Repainting only on new
            // frames (the pre-#70 behaviour) left the composited pointer frozen
            // while the injected `m2` moves did move the real OS cursor — the
            // "pointer locked, the pointer will not move" report. Repaint from
            // the cursor-free copy whenever the pointer moved, changed shape or
            // vanished, and send that as this beat's frame.
            if cursor_on && !pristine_bgra.is_empty() {
                let want = cursor.as_ref().map(|c| {
                    let (x, y) = cursor_draw_pos(tw, th, src_w, src_h, c);
                    (x, y, c.id)
                });
                if want != last_paint {
                    // `resize` both grows and shrinks, so the geometry change of
                    // a resolution handover needs no special case.
                    cursor_buf.resize(pristine_bgra.len(), 0);
                    cursor_buf.copy_from_slice(&pristine_bgra);
                    if let (Some((px, py, _)), Some(cur)) = (want, cursor.as_ref()) {
                        draw_cursor(
                            &mut cursor_buf,
                            tw as usize * 4,
                            tw as i32,
                            th as i32,
                            px,
                            py,
                            cur,
                        );
                    }
                    let mut yuv_target = yuvfmt.clone();
                    yuv_target.w = tw as usize;
                    yuv_target.h = th as usize;
                    let pb = pixel::bgra(&cursor_buf, tw as usize, th as usize);
                    match convert_to_yuv(&pb, yuv_target, &mut yuv, &mut mid_data) {
                        Ok(()) => {
                            // Same invariant as the new-frame path: `last_yuv`
                            // holds what was encoded last, `yuv` is scratch.
                            std::mem::swap(&mut yuv, &mut last_yuv);
                            let pts = start.elapsed().as_millis() as i64;
                            let rep_start = Instant::now();
                            let rep_result = encoder.encode(EncodeInput::YUV(&last_yuv), pts);
                            let rep_ms = rep_start.elapsed().as_secs_f64() * 1000.0;
                            match rep_result {
                                Ok(Some(encoded)) => {
                                    bump(&stats, |s| {
                                        s.counters.repeat_ok += 1;
                                        s.counters.repeat_frames += 1;
                                        s.last_sample_at = Some(std::time::Instant::now());
                                        s.repeat_encode_timing.add(rep_ms); s.repeat_ms_total += rep_ms; s.repeat_n_total += 1;
                                    });
                                    // #128: a repeat beat before the first new frame has no
                        // snapshot to re-encode (`pristine_bgra` is only filled by
                        // the new-frame path). Encoding the empty buffer made
                        // libvpx answer "len not enough" on every beat, so a
                        // session opened on a still screen logged 30 errors/s and
                        // pushed nothing. Count it as a skip instead — the first
                        // damaged frame fills the snapshot and repeats resume.
                        if pristine_bgra.is_empty() {
                            bump(&stats, |s| s.counters.repeat_skipped += 1);
                            settle_beat(&worker, &mut next_deadline, spf);
                            continue;
                        }
                        forward_chunks(&tx, encoded, &stats, &handle, beat);
                                    last_paint = want;
                                    cursor_repaints += 1;
                                    // 光标移动后参考帧里已经有新指针位置，旧的
                                    // 静止载荷（无指针/旧位置）不能再复用。
                                    still_reuse = None;
                                    // #106: JPEG 观众在静态桌面上靠这一条活着 ——
                                    // WouldBlock 是"桌面没变"，不是"没有画面"。
                                    publish_raw(settings.display(), &cursor_buf, tw, th);
                                }
                                Ok(None) => bump(&stats, |s| s.counters.repeat_skipped += 1),
                                Err(err) => {
                                    log::warn!("cursor repaint encode failed: {err:#}");
                                    bump(&stats, |s| s.counters.encode_err += 1);
                                }
                            }
                            settle_beat(&worker, &mut next_deadline, spf);
                            continue;
                        }
                        Err(err) => {
                            // Fall through to the ordinary repeat path: sending
                            // the previous YUV keeps the cadence and the
                            // reference chain intact.
                            log::warn!("cursor repaint conversion failed: {err:#}");
                            bump(&stats, |s| s.counters.encode_err += 1);
                        }
                    }
                }
            }

            // R2 (#62): re-encode the cached YUV of the last frame. Sending
            // the previous *payload* again would double-apply its residual
            // against the decoder's reference frame (colour smear on any
            // moving content); a fresh encode of identical input yields a
            // near-empty residual and keeps the chain exact.
            // #7 (M7): this path *is* the cadence on a static desktop, so it
            // runs for as long as the gate is open — the still-frame cost is
            // measured separately (`enc_rep=` in the stats line) and a
            // long-unmoving screen is reported once per `STILL_WARN_PERIOD`.
            // #64: throttle to one repeat per `repeat_every`
            // WouldBlock beats. On an idle desktop the un-throttled path
            // emitted ~54 repeat frames/s; the browser's software VP8
            // decoder (720p, VMware virtual CPU) could not keep up and
            // dropped ~3.6% of frames, breaking the P-frame reference chain
            // (mosaic). Every real (new) frame below resets the counter.
            repeat_beat_skip += 1;
            if repeat_beat_skip % repeat_every.max(1) != 0 {
                bump(&stats, |s| s.counters.repeat_skipped += 1);
                settle_beat(&worker, &mut next_deadline, spf);
                continue;
            }
            // #7 (M7): `CLIENT_FRAME_ACK` backpressure. A client that has not
            // acknowledged anything for more than `ACK_WINDOW` still frames is
            // behind; pushing more still frames into it only pays for encodes
            // it will drop. Nothing is lost: the picture is not changing, and
            // the very next real frame resets the count below.
            // 裁决在 `pipeline::ack`：只有"所有还在回执的下行都落后了"才停发。
            // 从未回执的下行不在这张表里，也就不构成否决 —— 它照旧收帧。
            if ack::behind() {
                bump(&stats, |s| s.counters.ack_skipped += 1);
                settle_beat(&worker, &mut next_deadline, spf);
                continue;
            }
            // 这一拍要发一条静止帧：表里每个活跃下行都再落后一帧，直到它回执。
            ack::note_frame();
            if !last_yuv.is_empty() {
                // #7 (M7) — 复用上一帧的静止载荷。
                //
                // 块级 skip 的帧里**没有任何残差**：每个块都是"照抄参考帧"。
                // 所以把同一段码流再发一次是幂等的 —— 解码器再解一遍，重建出
                // 的仍是同一幅参考图，不会像普通 P 帧那样把残差叠两次（R2 的
                // 色污只针对带残差的帧）。于是静止桌面上真正需要编码的只有
                // 第一次那 2 ms，之后每一拍都是 memcpy + 发送。
                //
                // `still_reuse` 只在"画面确实没变"时才存在：新帧、强制关键帧、
                // 光标重绘都会把它清掉（见各分支）。
                if let Some(frame) = still_reuse.clone() {
                    forward_chunks(&tx, frame, &stats, &handle, beat);
                    bump(&stats, |s| {
                        s.counters.repeat_ok += 1;
                        s.counters.repeat_frames += 1;
                        s.counters.repeat_reused += 1;
                        s.last_sample_at = Some(std::time::Instant::now());
                    });
                    // #106: 同上 —— 一条重复帧也是"现在屏幕上是什么"，JPEG 没有
                    // 参考链，重发一张一模一样的画面正是它需要的。
                    if cursor_on && !cursor_buf.is_empty() {
                        publish_raw(settings.display(), &cursor_buf, tw, th);
                    } else {
                        publish_raw(settings.display(), &pristine_bgra, tw, th);
                    }
                } else {
                    let pts = start.elapsed().as_millis() as i64;
                    let rep_start = Instant::now();
                    // #7 (M7): a repeat encodes a frame identical to the reference,
                    // so every block is marked inactive — a block-level skip, not
                    // a second full residual pass.
                    let rep_result = encoder.encode_still(EncodeInput::YUV(&last_yuv), pts);
                    let rep_ms = rep_start.elapsed().as_secs_f64() * 1000.0;
                    match rep_result {
                        Ok((Some(encoded), skipped_blocks)) => {
                            // 只有确认走了块级 skip 才允许复用：回退到整帧编码
                            // 的载荷带残差，重发会让参考链漂移。
                            if skipped_blocks {
                                still_reuse = Some(encoded.clone());
                            }
                            bump(&stats, |s| {
                                s.counters.repeat_ok += 1;
                                s.counters.repeat_frames += 1;
                                s.last_sample_at = Some(std::time::Instant::now());
                                s.repeat_encode_timing.add(rep_ms); s.repeat_ms_total += rep_ms; s.repeat_n_total += 1;
                            });
                            forward_chunks(&tx, encoded, &stats, &handle, beat);
                            if cursor_on && !cursor_buf.is_empty() {
                                publish_raw(settings.display(), &cursor_buf, tw, th);
                            } else {
                                publish_raw(settings.display(), &pristine_bgra, tw, th);
                            }
                        }
                        Ok((None, _)) => bump(&stats, |s| s.counters.repeat_skipped += 1),
                        Err(err) => {
                            log::warn!("repeat encode failed: {err:#}");
                            bump(&stats, |s| s.counters.encode_err += 1);
                        }
                    }
                }
            } else {
                bump(&stats, |s| s.counters.repeat_skipped += 1);
            }

            settle_beat(&worker, &mut next_deadline, spf);
            continue;
        };

        // New frame resets the repeat / fatal counters.
        gdi_err = 0;
        still_beats = 0;
        still_mark = Instant::now();
        repeat_beat_skip = 0;
        // 画面变了：上一帧的静止载荷不再代表屏幕。
        still_reuse = None;
        let _ = captured.seq;

        // #50+#51+#63: convert to YUV. The scale/convert reads straight off the
        // captured buffer (no native-resolution staging copy) — the 6.4 MB copy
        // now happens once, on the capture thread (#65), instead of here.
        // #70 adds exactly one more copy, of the **target-size** result, and it
        // is unconditional: that copy is the cursor-free snapshot the repeat
        // path repaints onto while the desktop is static. See the note on
        // `pristine_bgra`; it is the whole fix for the frozen locked pointer.
        // `cursor` / `cursor_on` were resolved above, before the WouldBlock
        // branch, so both paths composite the same pointer.
        let native_len = (src_w * src_h * 4) as usize;
        // Informational only (the `carry=` field of the stats line): whether a
        // native-size staging copy was needed for the cursor composite or the
        // #60 dump. The target-size snapshot above is not reported here.
        let need_native_copy = cursor_on || dump_frame.is_some();
        last_scale = false;
        last_copy = need_native_copy;

        // #62: the buffer length is the only cheap invariant here, and
        // `copy_from_slice` panics on a mismatch — which used to kill the
        // blocking worker silently (frozen picture, live stats). A desktop resize
        // lands here before the outer scheduler knows about it, so treat it as a
        // rebuild trigger instead.
        if captured.width != src_w
            || captured.height != src_h
            || captured.data.len() < native_len
        {
            log::warn!(
                "frame geometry changed ({}x{}, {} bytes) vs {}x{} ({} bytes): rebuilding",
                captured.width,
                captured.height,
                captured.data.len(),
                src_w,
                src_h,
                native_len
            );
            bump(&stats, |s| s.counters.invalid += 1);
            return InnerOutcome::Rebuild { from_gdi: on_gdi };
        }
        captured.data.truncate(native_len);

        let conv_start = Instant::now();
        // #57 fix: the conversion target must match the *encoded* frame (tw, th),
        // not whatever encoder the loop opened with; deriving it from the encoder
        // can lag a resolution handover and trips scrap's `src rect > dst rect`
        // guard (1920x1080 > 1718x926).
        let mut yuv_target = yuvfmt.clone();
        yuv_target.w = tw as usize;
        yuv_target.h = th as usize;

        // 桌面即帧：不再有缩放分支。`convert_to_yuv` 直接读采集缓冲，
        // 光标合成也直接写在它上面（原来写"目标尺寸的副本"，是为缩放分支
        // 准备的；1:1 之后那份副本只剩 `pristine_bgra` 快照本身）。
        keep_pristine(&mut pristine_bgra, &captured.data);
        pristine_w = src_w;
        pristine_h = src_h;
        if cursor_on {
            last_paint = paint_cursor_state(
                &mut captured.data,
                src_w,
                src_h,
                src_w,
                src_h,
                cursor.as_ref(),
            );
        }
        let pb_view = pixel::bgra(&captured.data, src_w as usize, src_h as usize);
        let conv_result = convert_to_yuv(&pb_view, yuv_target, &mut yuv, &mut mid_data);
        conv_sum += conv_start.elapsed().as_secs_f64() * 1000.0;
        conv_n += 1;
        if let Err(err) = conv_result {
            log::warn!("frame YUV conversion failed: {err:#}");
            bump(&stats, |s| s.counters.encode_err += 1);
            worker.give_back(captured.data);
            settle_beat(&worker, &mut next_deadline, spf);
            continue;
        }
        {
            // #129 诊断：一行看清"编码器要多大 / 我们给了多大"。
            let need_i420 = (tw as usize * th as usize * 3) / 2;
            log::debug!(
                "enc dbg: frame={tw}x{th} yuvfmt={}x{} stride={:?} yuv_len={} need_i420={} scale=false",
                yuvfmt.w,
                yuvfmt.h,
                yuvfmt.stride,
                yuv.len(),
                need_i420
            );
        }
        let input = EncodeInput::YUV(&yuv);
        // `input` borrows `frame`/`yuv` through the encode call below; the live
        // backend this beat already equals the `on_gdi` snapshot taken before
        // `frame()`, so query the capturer again only after encoding completes.

        // #60 diagnostic dump: attribute a smeared frame to capturer / scaler /
        // encoder by landing the pre-scale and post-scale BGRA buffers as BMP
        // files every `DUMP_EVERY` valid frame.
        if let Some(dir) = &dump_frame {
            dump_idx += 1;
            if dump_idx % DUMP_EVERY == 0 {
                let src_name = format!("pre-{dump_idx:05}-{src_w}x{src_h}.bmp");
                write_bgra_bmp(
                    dir.join(src_name),
                    &captured.data,
                    src_w as usize,
                    src_h as usize,
                );
                log::info!("#60 dump: {dump_idx} pre {src_w}x{src_h} + post {tw}x{th}");
            }
        }

        if *abnormal {
            *abnormal = false;
            handle.emit_event(PipelineEvent::Restored);
            handle.emit_event(PipelineEvent::StreamInfo {
                is_gdi: on_gdi,
                reason: reason.clone(),
            });
        }

        // #106: 旁路一帧原始像素给 JPEG 观众（没有订阅者时这是一次原子读）。
        // 位置在 YUV 转换之后、缓冲归还之前：此时 `captured.data` 就是这一拍
        // 真正要编码的画面，光标也已经合成进去了。
        publish_raw(settings.display(), &captured.data, src_w, src_h);

        // #65: hand the native buffer back so the capture thread refills it in
        // place instead of allocating 6.4 MB per frame.
        worker.give_back(std::mem::take(&mut captured.data));

        let enc_start = Instant::now();
        let pts_ms = start.elapsed().as_millis() as i64;
        let encoded = match encoder.encode(input, pts_ms) {
            Ok(Some(encoded)) => Some(encoded),
            Ok(None) => {
                let enc_ms = enc_start.elapsed().as_secs_f64() * 1000.0;
                bump(&stats, |s| {
                    s.counters.encode_no_output += 1;
                    s.encode_timing.add(enc_ms); s.encode_ms_total += enc_ms; s.encode_n_total += 1;
                });
                None
            }
            Err(err) => {
                log::warn!("new-frame encode failed: {err:#}");
                let enc_ms = enc_start.elapsed().as_secs_f64() * 1000.0;
                bump(&stats, |s| {
                    s.counters.encode_err += 1;
                    s.encode_timing.add(enc_ms); s.encode_ms_total += enc_ms; s.encode_n_total += 1;
                });
                None
            }
        };
        // R2 (#62): hand the just-converted YUV to the repeat path. The swap is
        // O(1) and leaves `yuv` holding the previous buffer, which the next
        // conversion overwrites in place (capacity is reused).
        std::mem::swap(&mut yuv, &mut last_yuv);

        if let Some(encoded) = encoded {
            let enc_ms = enc_start.elapsed().as_secs_f64() * 1000.0;
            let pipeline_ms = beat.elapsed().as_secs_f64() * 1000.0;
            bump(&stats, |s| {
                s.counters.new_frames += 1;
                s.counters.encoded_ok += 1;
                // #93: stamped with the same lock as the counter it pairs with.
                s.last_sample_at = Some(std::time::Instant::now());
                s.encode_timing.add(enc_ms); s.encode_ms_total += enc_ms; s.encode_n_total += 1;
                s.pipeline_timing.add(pipeline_ms);
                // #78: the live target, read from the encoder so a `vb,`
                // override and an fps-scaled re-target both show up on the
                // panel's "rate / target" without a second bookkeeping path.
                // #120: that read-back is the *encoder's* number, so it goes in
                // `encoder_kbps`; `target_kbps` is the decision and is written
                // where the decision is made (QoS step, `vb,`, fps re-base).
                // Assigning it here is what made a 1581 kbps stream report a
                // 4527 kbps target whenever the encoder had been re-opened.
                s.encoder_kbps = encoder.bitrate();
                s.first_frame_seen = true;
                s.warmed_up = true;
            });
            // #60: encoded frame dump — a window of raw encoder output as an IVF
            // file, so `ffmpeg -i enc-*.ivf` can decode it off-line and prove
            // whether the artifact originates in the encoder output or later in
            // the RTP/transport path.
            if let Some(dir) = &dump_frame {
                // #94: both codecs emit the same frame list; only the IVF magic
                // in the header differs (VP80 / VP90), so the dump keeps working
                // after a codec pick.
                let dumped = match &encoded.union {
                    Some(base::message_proto::video_frame::Union::Vp8s(frames)) => Some(frames),
                    Some(base::message_proto::video_frame::Union::Vp9s(frames)) => Some(frames),
                    _ => None,
                };
                if let Some(frames) = dumped {
                    for f in &frames.frames {
                        ivf_frames.push((f.data.to_vec(), f.pts));
                    }
                    if ivf_frames.len() >= IVF_WINDOW {
                        let name = format!("enc-{ivf_seq:04}.ivf");
                        write_ivf(
                            dir.join(name),
                            tw as usize,
                            th as usize,
                            // An IVF header's rate field cannot be 0; an
                            // uncapped session is diagnosed as its budget
                            // ceiling, which is the nearest real figure.
                            settings.budget_fps(),
                            encoder.codec(),
                            &ivf_frames,
                        );
                        ivf_seq += 1;
                        ivf_frames.clear();
                    }
                }
            }
            forward_chunks(&tx, encoded, &stats, &handle, beat);
        }

        settle_beat(&worker, &mut next_deadline, spf);
    }
}

/// Split one encoded `VideoFrame` into chunks and hand each to the async
/// forwarder through the bounded queue (#62). A full queue means the transport
/// is behind: the remaining chunks of this frame are dropped and a keyframe is
/// requested, so the receiver re-anchors instead of decoding a partial frame.
/// A closed queue means the session is tearing down.
///
/// #78: the payload of every chunk that made it into the queue is added to
/// `bytes_sent`, and the 250 ms peak tracker sees the same bytes — both must
/// count what was *accepted*, not what was encoded, or a dropped-frame session
/// reports a rate the link never carried.
fn forward_chunks(
    tx: &mpsc::Sender<Sample>,
    encoded: base::message_proto::VideoFrame,
    stats: &Arc<Mutex<PipelineStats>>,
    handle: &PipelineHandle,
    beat: Instant,
) {
    let chunks = video_frame_to_chunks(encoded);
    // #86: whether this frame is an IDR, read off the packet (VP8 `key` flag).
    // The periodic/PLI paths only *request* a keyframe; this is the one place
    // that knows whether one was actually handed to the transport.
    let is_key = chunks.iter().any(|chunk| chunk.key);
    let now = Instant::now();
    let mut accepted = 0u64;
    for chunk in chunks {
        let len = chunk.data.len() as u64;
        match tx.try_send(Sample {
            data: chunk.data,
            beat,
        }) {
            Ok(()) => accepted += len,
            Err(mpsc::error::TrySendError::Full(_)) => {
                bump(stats, |s| s.counters.write_sample_err += 1);
                handle.request_keyframe();
                break;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                bump(stats, |s| s.counters.write_sample_err += 1);
                break;
            }
        }
    }
    if accepted > 0 {
        // One lock for the whole frame: the stats mutex is shared with the
        // capture thread's counters, and a per-chunk bump on a striped frame
        // would contend with it for nothing.
        bump(stats, |s| {
            s.bytes_sent += accepted;
            s.peak.add(accepted, now);
            if is_key {
                s.counters.key_frames += 1;
            }
        });
    }
}

/// Short critical section on the shared statistics lock. The closure never
/// crosses an await; poisoning from a prior panic is treated as empty data.
fn bump<F>(stats: &Arc<Mutex<PipelineStats>>, f: F)
where
    F: FnOnce(&mut PipelineStats),
{
    if let Ok(mut guard) = stats.lock() {
        f(&mut guard);
    }
}

/// Sleep the remainder of the beat; stop early when session cleanup sets the
/// stop flag so a teardown does not wait out a full backoff window.
fn sleep_with_stop(backoff: Duration, handle: &PipelineHandle) {
    let end = Instant::now() + backoff;
    while Instant::now() < end {
        if handle.stopped.load(Ordering::SeqCst) {
            return;
        }
        let remaining = end.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// R1 beat settle: sleep the remainder of the current deadline, then advance
/// the deadline by exactly `spf`. An overrun does not sleep but still snaps the
/// baseline to completion time + spf, so drift never accumulates.
/// C1/C2 (#51): refresh the cursor cache when the OS cursor identity changes;
/// emits the C2 `cursor` message (with a base64 PNG) on appearance / change
/// and a hide message (id 0) when the cursor disappears. Returns the cursor to
/// paint this beat, `None` when hidden or absent.
fn update_cursor(
    cache: &mut Option<CursorData>,
    last_id: &mut Option<u64>,
    handle: &PipelineHandle,
) -> Option<CursorData> {
    match cursor_info() {
        Ok(Some(id)) => {
            if *last_id != Some(id) {
                *last_id = Some(id);
                *cache = match cursor_data(id) {
                    Ok(Some(cd)) => Some(cd),
                    Ok(None) => None,
                    Err(err) => {
                        log::debug!("cursor bitmap capture failed: {err:#}");
                        None
                    }
                };
                if let Some(cd) = &*cache {
                    log::debug!("cursor changed -> id {id:#x} {}x{}", cd.width, cd.height);
                    handle.emit_event(PipelineEvent::Cursor(cd.clone()));
                }
            }
            cache.clone()
        }
        Ok(None) => {
            if last_id.is_some() {
                log::debug!("cursor hidden");
                *last_id = None;
                *cache = None;
                handle.emit_event(PipelineEvent::Cursor(CursorData {
                    id: 0,
                    colors: Vec::new(),
                    width: 0,
                    height: 0,
                    hotx: 0,
                    hoty: 0,
                }));
            }
            None
        }
        Err(err) => {
            log::debug!("cursor info failed: {err:#}");
            None
        }
    }
}

/// C1: where the OS cursor's top-left lands in the final (possibly scaled)
/// frame — the live screen position minus the cursor hotspot.
///
/// Split out of `paint_cursor` so the repeat path (#70) can tell whether a
/// repaint is due (`cursor_draw_pos` changed) without painting into anything.
fn cursor_draw_pos(
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    cur: &CursorData,
) -> (i32, i32) {
    let (ox, oy) = virtual_origin();
    let (csx, csy) = cursor_pos();
    let hx = ((csx - ox) as i64 * dst_w as i64 / src_w.max(1) as i64) as i32;
    let hy = ((csy - oy) as i64 * dst_h as i64 / src_h.max(1) as i64) as i32;
    (hx - cur.hotx, hy - cur.hoty)
}

/// C1: paint the OS cursor at its hotspot position, translated from screen
/// coordinates into the final (possibly scaled) frame coordinates. Returns the
/// top-left it drew at, which the repeat path remembers to detect movement.
fn paint_cursor(
    buf: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    cur: &CursorData,
) -> (i32, i32) {
    let (x, y) = cursor_draw_pos(dst_w, dst_h, src_w, src_h, cur);
    draw_cursor(
        buf,
        dst_w as usize * 4,
        dst_w as i32,
        dst_h as i32,
        x,
        y,
        cur,
    );
    (x, y)
}

/// #70: `paint_cursor` plus the identity a later beat compares against.
/// `None` means "this frame carries no cursor" (hidden or not yet captured),
/// which is itself a state worth repainting *away* when it changes.
fn paint_cursor_state(
    buf: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    cur: Option<&CursorData>,
) -> Option<(i32, i32, u64)> {
    let cur = cur?;
    let (x, y) = paint_cursor(buf, dst_w, dst_h, src_w, src_h, cur);
    Some((x, y, cur.id))
}

/// #70: snapshot a frame *before* the cursor goes onto it, so a repeat beat can
/// repaint on clean pixels. Painting over an already-painted frame would leave
/// a trail of every previous pointer position behind the moving one.
fn keep_pristine(dst: &mut Vec<u8>, src: &[u8]) {
    if dst.len() != src.len() {
        dst.resize(src.len(), 0);
    }
    dst.copy_from_slice(src);
}

/// A frame rate as the server logs it: the number with its unit, or the word
/// for the uncapped case (`settings::FPS_UNCAPPED`), which is not a rate and
/// must not be printed as `0fps` in a line a post-mortem is read from.
fn fps_label(fps: u32) -> String {
    if fps == settings::FPS_UNCAPPED {
        "unlimited".to_owned()
    } else {
        format!("{fps}fps")
    }
}

/// How long an uncapped beat waits for the desktop to produce a frame before
/// giving up and taking the idle path. The wakeup is normally the publish
/// itself (the capture thread notifies the mailbox condvar), so this only
/// bounds how long a stop, a gate change, or a wedged capturer can go
/// unnoticed — 8 ms is two refreshes of a 240 Hz display.
const UNCAPPED_WAIT: Duration = Duration::from_millis(8);

/// Pacing for one beat.
///
/// Capped (`spf > 0`): the sliding deadline below.
///
/// Uncapped (`spf == 0` — the panel's rightmost stop, `settings::FPS_UNCAPPED`):
/// there is no deadline to settle on, so the capture thread's own cadence paces
/// the beat. Blocking on the mailbox is what makes that safe: a still desktop
/// wakes us once per [`UNCAPPED_WAIT`] instead of spinning a core at full
/// speed, and a moving one hands over a frame the instant the screen changes,
/// which is the lowest latency this pipeline can reach. Sleeping a millisecond
/// per beat instead would still be a 1000 Hz timer doing nothing.
fn settle_beat(worker: &CaptureWorker, next_deadline: &mut Instant, spf: Duration) {
    if spf.is_zero() {
        if !worker.has_frame() {
            worker.wait_frame(UNCAPPED_WAIT);
        }
        *next_deadline = Instant::now();
        return;
    }
    // #65: `thread::sleep` still overshoots by ~0.5 ms even at 1 ms timer
    // resolution, which is enough to cap a 60 fps beat at ~58 Hz once the
    // overshoot feeds the next deadline. Sleep up to `SPIN_TAIL` early and spin
    // the rest: ~1.5 ms of spin per beat (~9 % of one core at 60 fps) buys the
    // exact cadence. Skipped for very short beats so a 120 fps target never turns
    // into a busy loop.
    const SPIN_TAIL: Duration = Duration::from_micros(1_500);
    // #7 (M7) — damage pulls the next frame forward, the beat still owns the
    // cadence. Upstream pixelflux words it as "a capture renders on its frame
    // timer; damage/input can pull the *next* frame forward, with a budget".
    // Without the pull, a frame that lands 1 ms after a beat waits out the
    // whole 16.7 ms inside the mailbox: 60 fps on the wire, 60 Hz of *stale*
    // pictures on the page. The pull is bounded to the last third of the
    // interval, so the send rate can never exceed ~1.5x the target and the
    // deadline itself stays where it was (the early start shifts phase, not
    // rate). `has_frame` is a mutex + `is_some`, cheap enough to poll.
    const PULL_LEAD_NUM: u32 = 35; // percent of spf
    let target = *next_deadline;
    let now = Instant::now();
    let pull_lead = spf.mul_f32(PULL_LEAD_NUM as f32 / 100.0);
    let pull_from = target.checked_sub(pull_lead).unwrap_or(target);
    if spf > SPIN_TAIL * 3 {
        if now + SPIN_TAIL < pull_from {
            std::thread::sleep(pull_from - now - SPIN_TAIL);
        }
        // Coarse wait the rest of the way, but hand the beat over as soon as
        // the capture side has something newer than the last encoded frame.
        while Instant::now() < target {
            if worker.has_frame() {
                break;
            }
            let left = target.saturating_duration_since(Instant::now());
            if left > Duration::from_micros(600) {
                std::thread::sleep(Duration::from_micros(600));
            } else {
                while Instant::now() < target {
                    std::hint::spin_loop();
                }
            }
        }
    } else if now < target {
        std::thread::sleep(target - now);
    }
    let done = Instant::now();
    *next_deadline = done.max(target) + spf;
}

/// #60: write a BGRA8 buffer as a 24-bpp bottom-up BMP (BGR rows, standard
/// file layout) for off-line inspection. Only a diagnostic helper: a malformed
/// frame here must never break the stream, so every failure is ignored.
fn write_bgra_bmp(path: PathBuf, data: &[u8], w: usize, h: usize) {
    use std::io::Write;
    if data.len() < w * h * 4 {
        return;
    }
    let row = w * 3;
    let padded = (row + 3) & !3;
    let size = 54 + padded * h;
    let mut buf = vec![0u8; size];
    buf[0] = b'B';
    buf[1] = b'M';
    buf[2..6].copy_from_slice(&(size as u32).to_le_bytes());
    buf[10..14].copy_from_slice(&54u32.to_le_bytes());
    buf[14..18].copy_from_slice(&40u32.to_le_bytes());
    buf[18..22].copy_from_slice(&(w as u32).to_le_bytes());
    buf[22..26].copy_from_slice(&(h as u32).to_le_bytes());
    buf[26..28].copy_from_slice(&1u16.to_le_bytes());
    buf[28..30].copy_from_slice(&24u16.to_le_bytes());
    for y in 0..h {
        let src = (h - 1 - y) * w * 4;
        let dst = 54 + y * padded;
        for x in 0..w {
            let s = src + x * 4;
            let d = dst + x * 3;
            buf[d] = data[s + 2]; // B
            buf[d + 1] = data[s + 1]; // G
            buf[d + 2] = data[s]; // R
        }
    }
    if let Ok(mut f) = std::fs::File::create(path) {
        let _ = f.write_all(&buf);
    }
}

/// #60: wrap a window of raw encoder frames as an IVF file (DKIF header,
/// one 4-byte size + 8-byte pts + payload record per frame) so ffmpeg's VP8/VP9
/// demuxer can play the exact bytes the pipeline produced. Write failures are
/// ignored — diagnostics must never break the stream.
///
/// #94: `codec` only selects the four-byte header magic (`VP80` / `VP90`); the
/// record layout is identical, and ffmpeg keys off that magic to pick the
/// decoder, so a VP9 dump labelled VP80 would decode to noise.
fn write_ivf(
    path: PathBuf,
    w: usize,
    h: usize,
    fps: u32,
    codec: codec::VideoCodec,
    frames: &[(Vec<u8>, i64)],
) {
    use std::io::Write;
    let mut out = Vec::with_capacity(32 + frames.len() * 12 + frames.iter().map(|f| f.0.len()).sum::<usize>());
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(match codec {
        codec::VideoCodec::Vp8 => b"VP80",
        codec::VideoCodec::Vp9 => b"VP90",
    });
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    out.extend_from_slice(&fps.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for (data, pts) in frames {
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(*pts as u64).to_le_bytes());
        out.extend_from_slice(data);
    }
    if let Ok(mut f) = std::fs::File::create(path) {
        let _ = f.write_all(&out);
    }
}

/// Truncate an error for the frontend `system` action: 64 chars max, commas
/// replaced by semicolons so the comma-separated action whitelist stays stable.
fn short_reason(err: &dyn std::error::Error) -> String {
    let raw = err.to_string();
    raw.replace(',', ";").chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #111：晚到的会话靠 `last_cursor()` 补齐指针形状。
    ///
    /// 两处语义必须分开：`None` 是"采集循环还没读到过"（什么都别发，页面的
    /// 形状保持原样），`Some(id == 0)` 是"被控机的指针现在是隐藏的"（要让页面
    /// 把自己的箭头也收起）。把前者当成后者，新观众一进来就会被藏掉指针。
    #[test]
    fn last_cursor_remembers_the_latest_shape_including_hidden() {
        let handle = PipelineHandle::new();
        assert!(
            handle.last_cursor().is_none(),
            "nothing read yet is not the same as hidden"
        );
        handle.emit_event(PipelineEvent::Cursor(CursorData {
            id: 7,
            colors: vec![0; 16],
            width: 2,
            height: 2,
            hotx: 0,
            hoty: 0,
        }));
        assert_eq!(handle.last_cursor().map(|c| c.id), Some(7));
        handle.emit_event(PipelineEvent::Cursor(CursorData {
            id: 0,
            colors: Vec::new(),
            width: 0,
            height: 0,
            hotx: 0,
            hoty: 0,
        }));
        assert_eq!(
            handle.last_cursor().map(|c| c.id),
            Some(0),
            "a hidden pointer is a state worth remembering"
        );
    }

    #[test]
    fn dxgi_budget_allows_three_then_blocks() {
        let mut state = DxgiRecoveryState::new();
        let now = Instant::now();
        assert_eq!(state.next_attempt(now), Some(1));
        assert_eq!(state.next_attempt(now), Some(2));
        assert_eq!(state.next_attempt(now), Some(3));
        assert_eq!(state.next_attempt(now), None);
    }

    #[test]
    fn dxgi_window_resets_after_expiry() {
        let mut state = DxgiRecoveryState::new();
        let now = Instant::now();
        assert_eq!(state.next_attempt(now), Some(1));
        assert_eq!(state.next_attempt(now), Some(2));
        let later = now + DXGI_RECOVERY_WINDOW + Duration::from_millis(1);
        assert_eq!(state.next_attempt(later), Some(1));
    }

    #[test]
    fn dxgi_window_keeps_count_inside_span() {
        let mut state = DxgiRecoveryState::new();
        let now = Instant::now();
        assert_eq!(state.next_attempt(now), Some(1));
        let inside = now + DXGI_RECOVERY_WINDOW - Duration::from_millis(1);
        assert_eq!(state.next_attempt(inside), Some(2));
    }

    #[test]
    fn short_reason_caps_length_and_escapes_commas() {
        let err = std::io::Error::new(
            std::io::ErrorKind::Other,
            "alpha, beta, gamma".repeat(20),
        );
        let s = short_reason(&err);
        assert!(s.len() <= 64);
        assert!(!s.contains(','));
        assert!(s.contains(';'));
    }

}
