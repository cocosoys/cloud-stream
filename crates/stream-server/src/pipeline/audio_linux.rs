//! Linux 音频（M5：PulseAudio）
//!
//! Windows 侧是 WASAPI：下行开 loopback 客户端抓"正在播的声音"，上行把 Opus
//! 解回 PCM 丢给渲染端点。Linux 上这两件事都由 PulseAudio 的 **simple API**
//! 完成，而且比 WASAPI 短得多：
//!
//! - 下行：`pa_simple_new(..., RECORD, "@DEFAULT_MONITOR@")` —— monitor 源就是
//!   "默认输出的回环"，和 WASAPI loopback 是同一个东西。
//! - 上行：`pa_simple_new(..., PLAYBACK, NULL)` + Opus 解码。
//!
//! 用 simple API 不用异步 API 是刻意的：这条线程的全部工作就是"每 20 ms 交出
//! 一帧"，异步 API 的 mainloop 回调模型在这里只会多一层状态机。代价是
//! `pa_simple_read` 是阻塞的 —— 它阻塞的正是这条专用线程，停止靠 `pa_simple_free`
//! 之后的读错误退出（见 `run` 里的 `stop` 检查）。
//!
//! 两个和 Windows 不一样、必须记住的点：
//!
//! 1. **设备名**。`@DEFAULT_MONITOR@` 是 PA 13 起才认的别名；老服务器上要先
//!    `pactl get-default-sink` 再拼 `.monitor`。这里先试别名，失败退回默认源
//!    （可能没有回环，但至少有声音可抓，日志里写明退到了哪）。
//! 2. **没有 PA 守护进程就是没有音频**，不是"静音"。`pa_simple_new` 会失败，
//!    这里如实报错并让线程退出；面板看到的是"音频不可用"，而不是一条永远
//!    没有声音、也没有原因的流。

use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use audiopus::coder::{Decoder, Encoder};
use audiopus::{Application, Bitrate, Channels, SampleRate};
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::webrtc::AudioTrack;

/// 内置默认码率（与 Windows 侧同值）。
const BITRATE_BPS: i32 = 64000;
/// Opus 允许的下限。
const MIN_BPS: i32 = 6000;
/// Opus 允许的上限。
const MAX_BPS: i32 = 128000;

/// 面板音频码率滑块的档位。
pub const BITRATE_STEPS: [u32; 5] = [32_000, 48_000, 64_000, 96_000, 128_000];

/// 一帧 20 ms —— 与 Opus 的默认打包节奏、以及前端的播放抖动缓冲同值。
const FRAME_MS: u32 = 20;
const RATE: u32 = 48_000;
const CHANNELS: u8 = 2;
/// 每声道样本数。
const SAMPLES_PER_FRAME: usize = (RATE as usize / 1000) * FRAME_MS as usize;
/// 交织后的 i16 个数。
const INTS_PER_FRAME: usize = SAMPLES_PER_FRAME * CHANNELS as usize;
/// 交织后的字节数（S16LE）。
const BYTES_PER_FRAME: usize = INTS_PER_FRAME * 2;
/// 一包 Opus 的上限（RFC 6716 §3.4 是 1275，留够余量）。
const OPUS_MAX: usize = 4000;

static NEXT_SINK: AtomicU64 = AtomicU64::new(0);

static CAPTURED_FRAMES: AtomicU64 = AtomicU64::new(0);
static ENCODED_PACKETS: AtomicU64 = AtomicU64::new(0);
static ENCODED_BYTES: AtomicU64 = AtomicU64::new(0);
static SILENCE_FRAMES: AtomicU64 = AtomicU64::new(0);

pub fn default_bitrate_bps() -> i32 {
    BITRATE_BPS
}

pub fn clamp_bps(bps: i32) -> i32 {
    if bps <= 0 {
        BITRATE_BPS
    } else {
        bps.clamp(MIN_BPS, MAX_BPS)
    }
}

/// (采集帧, 编码包, 编码字节, 静音帧)
pub fn totals() -> (u64, u64, u64, u64) {
    (
        CAPTURED_FRAMES.load(Ordering::Relaxed),
        ENCODED_PACKETS.load(Ordering::Relaxed),
        ENCODED_BYTES.load(Ordering::Relaxed),
        SILENCE_FRAMES.load(Ordering::Relaxed),
    )
}

// ---------------------------------------------------------------- libpulse

#[allow(non_camel_case_types)]
type PaSimple = c_void;

/// `pa_sample_spec`。`format` 是枚举（S16LE = 3），`channels` 是 `uint8_t` ——
/// 写成 `c_int` 会让后面三个字段整体错位 4 字节，PA 读到的 rate 就是垃圾。
#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

/// `pa_buffer_attr`：五个 `uint32_t`，`(uint32_t)-1` 表示"用默认"。
#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const PA_SAMPLE_S16LE: c_int = 3;
const PA_STREAM_PLAYBACK: c_int = 1;
const PA_STREAM_RECORD: c_int = 2;
const PA_INVALID: u32 = u32::MAX;

#[link(name = "pulse-simple")]
extern "C" {
    fn pa_simple_new(
        server: *const c_char,
        name: *const c_char,
        dir: c_int,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const PaBufferAttr,
        error: *mut c_int,
    ) -> *mut PaSimple;
    fn pa_simple_read(s: *mut PaSimple, data: *mut c_void, bytes: usize, error: *mut c_int) -> c_int;
    fn pa_simple_write(s: *mut PaSimple, data: *const c_void, bytes: usize, error: *mut c_int)
        -> c_int;
    fn pa_simple_free(s: *mut PaSimple);
}

#[link(name = "pulse")]
extern "C" {
    fn pa_strerror(error: c_int) -> *const c_char;
}

fn pa_err(code: c_int) -> String {
    unsafe {
        let p = pa_strerror(code);
        if p.is_null() {
            format!("pa error {code}")
        } else {
            std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

fn spec() -> PaSampleSpec {
    PaSampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: RATE,
        channels: CHANNELS,
    }
}

/// 开一条下行采集流：先试 `@DEFAULT_MONITOR@`（PA 13+ 的别名），失败退回默认源。
unsafe fn open_record() -> Result<(*mut PaSimple, String)> {
    let ss = spec();
    // 一段 20 ms 的 fragsize：让 `pa_simple_read` 每帧都返回，而不是攒够
    // 几百毫秒才给一次 —— 攒出来的"低延迟"是假的。
    let attr = PaBufferAttr {
        maxlength: PA_INVALID,
        tlength: PA_INVALID,
        prebuf: PA_INVALID,
        minreq: PA_INVALID,
        fragsize: BYTES_PER_FRAME as u32,
    };
    let name = b"stream-server\0".as_ptr() as *const c_char;
    let stream = b"game-audio\0".as_ptr() as *const c_char;

    let mut err = 0;
    let monitor = b"@DEFAULT_MONITOR@\0".as_ptr() as *const c_char;
    let h = pa_simple_new(
        std::ptr::null(),
        name,
        PA_STREAM_RECORD,
        monitor,
        stream,
        &ss,
        std::ptr::null(),
        &attr,
        &mut err,
    );
    if !h.is_null() {
        return Ok((h, "@DEFAULT_MONITOR@".to_owned()));
    }
    let first = pa_err(err);
    err = 0;
    let fallback = pa_simple_new(
        std::ptr::null(),
        name,
        PA_STREAM_RECORD,
        std::ptr::null(),
        stream,
        &ss,
        std::ptr::null(),
        &attr,
        &mut err,
    );
    if fallback.is_null() {
        return Err(anyhow!(
            "PulseAudio 下行打不开：@DEFAULT_MONITOR@ 失败（{first}），默认源也失败（{}）",
            pa_err(err)
        ));
    }
    Ok((fallback, "默认源（无 monitor，抓到的是麦克风）".to_owned()))
}

/// 开一条上行播放流（把远端麦克风放到本机扬声器）。
unsafe fn open_playback() -> Result<*mut PaSimple> {
    let ss = spec();
    let attr = PaBufferAttr {
        maxlength: PA_INVALID,
        tlength: PA_INVALID,
        prebuf: PA_INVALID,
        minreq: PA_INVALID,
        fragsize: PA_INVALID,
    };
    let mut err = 0;
    let h = pa_simple_new(
        std::ptr::null(),
        b"stream-server\0".as_ptr() as *const c_char,
        PA_STREAM_PLAYBACK,
        std::ptr::null(),
        b"mic-uplink\0".as_ptr() as *const c_char,
        &ss,
        std::ptr::null(),
        &attr,
        &mut err,
    );
    if h.is_null() {
        return Err(anyhow!("PulseAudio 上行打不开：{}", pa_err(err)));
    }
    Ok(h)
}

// ---------------------------------------------------------------- fanout

/// 一条下行通道的身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AudioSinkId(pub u64);

/// 一帧编码结果的去向，音频版的 `VideoFanout`。
///
/// 两类 sink 是因为两条传输要的东西不同：WebRTC 观众要一条 `Sample` 让 RTP
/// 自己打包，WebSocket 观众要裸 Opus（它自己拼 `[0x01, 0x00] + opus`）。编码
/// 共用，分帧不共用。
#[derive(Default)]
pub struct AudioFanout {
    tracks: Mutex<Vec<(AudioSinkId, AudioTrack)>>,
    streams: Mutex<Vec<(AudioSinkId, mpsc::Sender<Bytes>)>>,
}

impl AudioFanout {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, track: AudioTrack) -> AudioSinkId {
        let id = AudioSinkId(NEXT_SINK.fetch_add(1, Ordering::Relaxed));
        if let Ok(mut v) = self.tracks.lock() {
            v.push((id, track));
        }
        id
    }

    pub fn attach_stream(&self, tx: mpsc::Sender<Bytes>) -> AudioSinkId {
        let id = AudioSinkId(NEXT_SINK.fetch_add(1, Ordering::Relaxed));
        if let Ok(mut v) = self.streams.lock() {
            v.push((id, tx));
        }
        id
    }

    pub fn detach(&self, id: AudioSinkId) -> bool {
        let mut hit = false;
        if let Ok(mut v) = self.tracks.lock() {
            let before = v.len();
            v.retain(|(k, _)| *k != id);
            hit |= v.len() != before;
        }
        if let Ok(mut v) = self.streams.lock() {
            let before = v.len();
            v.retain(|(k, _)| *k != id);
            hit |= v.len() != before;
        }
        hit
    }

    pub fn sink_count(&self) -> usize {
        let a = self.tracks.lock().map(|v| v.len()).unwrap_or(0);
        let b = self.streams.lock().map(|v| v.len()).unwrap_or(0);
        a + b
    }

    /// 把一个编码包交给每个 sink。
    fn write(&self, data: Bytes, handle: &tokio::runtime::Handle) {
        let tracks: Vec<(AudioSinkId, AudioTrack)> = {
            let guard = self.tracks.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().map(|(id, t)| (*id, t.clone())).collect()
        };
        for (id, track) in tracks {
            if let Err(err) =
                handle.block_on(track.write_sample(data.clone(), Duration::from_millis(FRAME_MS as u64)))
            {
                log::debug!("audio sink {}: write_sample failed: {err}", id.0);
            }
        }
        let streams: Vec<(AudioSinkId, mpsc::Sender<Bytes>)> = {
            let guard = self.streams.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().map(|(id, tx)| (*id, tx.clone())).collect()
        };
        for (id, tx) in streams {
            match tx.try_send(data.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    log::debug!("audio sink {} 落后，丢一帧", id.0)
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }
}

/// 起下行线程。抓 monitor → Opus → 所有 sink。
pub fn spawn(
    fanout: Arc<AudioFanout>,
    stop: Arc<AtomicBool>,
    bps: Arc<AtomicI32>,
    enabled: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let handle = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("audio-loopback".to_owned())
        .spawn(move || {
            if let Err(err) = run(fanout, stop, handle, bps, enabled) {
                log::warn!("audio downlink stopped: {err:#}");
            }
        })
        .expect("spawn audio-loopback thread")
}

fn run(
    fanout: Arc<AudioFanout>,
    stop: Arc<AtomicBool>,
    handle: tokio::runtime::Handle,
    bps: Arc<AtomicI32>,
    enabled: Arc<AtomicBool>,
) -> Result<()> {
    let mut encoder = Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
        .map_err(|e| anyhow!("opus encoder: {e}"))?;
    encoder
        .set_bitrate(Bitrate::BitsPerSecond(BITRATE_BPS))
        .map_err(|e| anyhow!("opus set_bitrate: {e}"))?;
    // 带内 FEC 换一点码率，买的是丢包恢复且不用往返；音频上 NACK 等不起。
    let _ = encoder.set_inband_fec(true);
    let _ = encoder.set_complexity(5);

    let (stream, device) = unsafe { open_record()? };
    log::info!("[linux:audio] PulseAudio 下行就绪：{device}，{RATE} Hz 立体声，{FRAME_MS} ms/帧");

    let mut pcm = vec![0i16; INTS_PER_FRAME];
    // 静音用的 PCM 缓冲区只分配一次（循环里临时 vec 会被借用检查挡下）。
    let silence_pcm = vec![0i16; INTS_PER_FRAME];
    let mut raw = vec![0u8; BYTES_PER_FRAME];
    let mut opus_buf = vec![0u8; OPUS_MAX];
    // 静音帧编码一次、反复用：50 次/秒地重编一坨零，比这段静音本身还贵。
    let mut silence_pkt: Option<Bytes> = None;
    let mut applied_bps = BITRATE_BPS;
    let mut last_enabled = true;
    let mut last_log = Instant::now();

    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let want_bps = bps.load(Ordering::Relaxed);
        if want_bps != applied_bps {
            match encoder.set_bitrate(Bitrate::BitsPerSecond(want_bps)) {
                Ok(()) => {
                    applied_bps = want_bps;
                    log::info!("audio: 编码码率 -> {want_bps} bps");
                }
                Err(err) => log::warn!("audio: set_bitrate({want_bps}) 失败：{err}"),
            }
        }
        let on = enabled.load(Ordering::Relaxed);
        if on != last_enabled {
            last_enabled = on;
            log::info!("audio: 下行{}", if on { "开" } else { "静音（仍保持时间线）" });
        }

        let mut err = 0;
        let rc = unsafe {
            pa_simple_read(stream, raw.as_mut_ptr() as *mut c_void, BYTES_PER_FRAME, &mut err)
        };
        if rc < 0 {
            // 停止时 `pa_simple_free` 会让阻塞的读直接失败 —— 那不是故障。
            if stop.load(Ordering::Relaxed) {
                break Ok(());
            }
            break Err(anyhow!("pa_simple_read 失败：{}", pa_err(err)));
        }
        CAPTURED_FRAMES.fetch_add(1, Ordering::Relaxed);
        for (i, slot) in pcm.iter_mut().enumerate() {
            *slot = i16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
        }

        let packet: Option<Bytes> = if !on {
            SILENCE_FRAMES.fetch_add(1, Ordering::Relaxed);
            match &silence_pkt {
                Some(p) => Some(p.clone()),
                None => None,
            }
        } else {
            None
        };
        let packet = match packet {
            Some(p) => p,
            None => {
                let source: &[i16] = if on { &pcm } else { &silence_pcm };
                let n = encoder
                    .encode(source, &mut opus_buf)
                    .map_err(|e| anyhow!("opus encode: {e}"))?;
                let b = Bytes::copy_from_slice(&opus_buf[..n]);
                if !on && silence_pkt.is_none() {
                    silence_pkt = Some(b.clone());
                }
                ENCODED_PACKETS.fetch_add(1, Ordering::Relaxed);
                ENCODED_BYTES.fetch_add(n as u64, Ordering::Relaxed);
                b
            }
        };
        fanout.write(packet, &handle);

        if last_log.elapsed() >= Duration::from_secs(30) {
            last_log = Instant::now();
            let (cap, pkt, bytes, sil) = totals();
            log::debug!(
                "audio: 采集 {cap} 帧 / 编码 {pkt} 包 / {bytes} B / 静音 {sil} 帧 / sink {}",
                fanout.sink_count()
            );
        }
    };

    unsafe { pa_simple_free(stream) };
    result
}

// ---------------------------------------------------------------- uplink

/// 麦克风上行统计。
#[derive(Debug, Clone, Default)]
pub struct UplinkStats {
    pub packets: u64,
    pub frames: u64,
    pub concealed: u64,
    pub silence: u64,
    pub dropped: u64,
    pub decode_errors: u64,
    pub open: bool,
    pub last_packet_age_ms: Option<u64>,
}

static UP_PACKETS: AtomicU64 = AtomicU64::new(0);
static UP_FRAMES: AtomicU64 = AtomicU64::new(0);
static UP_SILENCE: AtomicU64 = AtomicU64::new(0);
static UP_DROPPED: AtomicU64 = AtomicU64::new(0);
static UP_DECODE_ERRORS: AtomicU64 = AtomicU64::new(0);
static UP_OPEN: AtomicBool = AtomicBool::new(false);
static UP_LAST_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn uplink_stats() -> UplinkStats {
    let last = UP_LAST_MS.load(Ordering::Relaxed);
    UplinkStats {
        packets: UP_PACKETS.load(Ordering::Relaxed),
        frames: UP_FRAMES.load(Ordering::Relaxed),
        concealed: 0,
        silence: UP_SILENCE.load(Ordering::Relaxed),
        dropped: UP_DROPPED.load(Ordering::Relaxed),
        decode_errors: UP_DECODE_ERRORS.load(Ordering::Relaxed),
        open: UP_OPEN.load(Ordering::Relaxed),
        last_packet_age_ms: if last == 0 {
            None
        } else {
            Some(now_ms().saturating_sub(last))
        },
    }
}

/// 上行能不能用：真开一次播放流，能开才算能用。缓存结果，避免面板每秒探测。
pub fn uplink_available() -> std::result::Result<(), String> {
    use std::sync::OnceLock;
    static PROBE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    PROBE
        .get_or_init(|| match unsafe { open_playback() } {
            Ok(h) => {
                unsafe { pa_simple_free(h) };
                Ok(())
            }
            Err(err) => Err(format!("{err:#}")),
        })
        .clone()
}

struct UplinkStream {
    s: *mut PaSimple,
}

// `pa_simple*` 句柄可以跨线程用（PA 的 simple API 文档明确说一次只在一个线程里
// 用即可，不是 Send 的是裸指针本身）。
unsafe impl Send for UplinkStream {}

impl Drop for UplinkStream {
    fn drop(&mut self) {
        unsafe { pa_simple_free(self.s) };
    }
}

/// WS 上的麦克风上行：`[0x02] + Opus(24 kHz 单声道)` → 解码 → 本机扬声器。
pub struct MicUplink {
    dec: Decoder,
    out: UplinkStream,
    pcm: Vec<i16>,
    bytes: Vec<u8>,
}

impl MicUplink {
    pub fn start() -> std::result::Result<Self, String> {
        uplink_available()?;
        // 解码器按 48 kHz 立体声开：前端编码的是 24 kHz 单声道，Opus 自己会
        // 升采样并上混，这里不需要重采样器。
        let dec = Decoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| format!("opus decoder: {e}"))?;
        let s = unsafe { open_playback() }.map_err(|e| format!("{e:#}"))?;
        UP_OPEN.store(true, Ordering::Relaxed);
        log::info!("[linux:audio] PulseAudio 上行就绪（Opus 24 kHz 单声道 → 48 kHz 立体声）");
        Ok(Self {
            dec,
            out: UplinkStream { s },
            pcm: vec![0i16; 5760],
            bytes: Vec::with_capacity(5760 * 2),
        })
    }

    pub fn push(&mut self, opus: &[u8]) -> bool {
        if opus.is_empty() || opus.len() > 1275 {
            UP_DROPPED.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        UP_PACKETS.fetch_add(1, Ordering::Relaxed);
        UP_LAST_MS.store(now_ms(), Ordering::Relaxed);
        let n = match self.dec.decode(Some(opus), &mut self.pcm[..], false) {
            Ok(n) => n,
            Err(err) => {
                UP_DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
                log::debug!("mic: opus decode 失败：{err}");
                return false;
            }
        };
        if n == 0 {
            return false;
        }
        let samples = &self.pcm[..n];
        if samples.iter().all(|&s| s == 0) {
            UP_SILENCE.fetch_add(1, Ordering::Relaxed);
        }
        self.bytes.clear();
        for s in samples {
            self.bytes.extend_from_slice(&s.to_le_bytes());
        }
        let mut err = 0;
        let rc = unsafe {
            pa_simple_write(
                self.out.s,
                self.bytes.as_ptr() as *const c_void,
                self.bytes.len(),
                &mut err,
            )
        };
        if rc < 0 {
            UP_DROPPED.fetch_add(1, Ordering::Relaxed);
            log::debug!("mic: pa_simple_write 失败：{}", pa_err(err));
            return false;
        }
        UP_FRAMES.fetch_add(1, Ordering::Relaxed);
        true
    }
}

impl Drop for MicUplink {
    fn drop(&mut self) {
        UP_OPEN.store(false, Ordering::Relaxed);
    }
}

/// WebRTC 那条麦克风回放（`TrackRemote` → 扬声器）。
///
/// WS 面板那条（[`MicUplink`]）已经通了；WebRTC 这条要按 RTP 收包，属于
/// 另一条链路，M5 先如实留空并在日志里说清楚 —— 静默失败比报错难查得多。
pub fn spawn_uplink(
    _track: Arc<webrtc::track::track_remote::TrackRemote>,
    _stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    log::warn!("[linux:audio] WebRTC 麦克风回放尚未接通（WS 面板上行可用）");
    std::thread::Builder::new()
        .name("audio-uplink".to_owned())
        .spawn(|| {})
        .expect("spawn audio-uplink")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 编码 → 解码回来要是同一条正弦。这条测的是**编码器参数**（48 kHz 立体声、
    /// 20 ms、带内 FEC），也就是"没有 PulseAudio 也能验"的那一半。
    #[test]
    fn tone_survives_encode_decode() {
        let mut enc = Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
            .expect("encoder");
        enc.set_bitrate(Bitrate::BitsPerSecond(64_000)).expect("bitrate");
        let _ = enc.set_inband_fec(true);
        let _ = enc.set_complexity(5);

        let mut pcm = vec![0i16; INTS_PER_FRAME];
        for i in 0..SAMPLES_PER_FRAME {
            // 1 kHz / 0.5 满幅，左右同相
            let t = i as f32 / RATE as f32;
            let s = (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 16000.0;
            pcm[i * 2] = s as i16;
            pcm[i * 2 + 1] = s as i16;
        }
        let mut buf = vec![0u8; OPUS_MAX];
        let n = enc.encode(&pcm, &mut buf).expect("encode");
        assert!(n > 0 && n <= 1275, "一包不得超过 1275 字节，实际 {n}");

        let mut dec = Decoder::new(SampleRate::Hz48000, Channels::Stereo).expect("decoder");
        let mut out = vec![0i16; 5760];
        let got = dec.decode(Some(&buf[..n]), &mut out[..], false).expect("decode");
        assert!(got >= SAMPLES_PER_FRAME, "解出的样本数 {got} 少于一个 20 ms 帧");

        let rms = |v: &[i16]| {
            let sum: f64 = v.iter().map(|&x| (x as f64) * (x as f64)).sum();
            (sum / v.len() as f64).sqrt()
        };
        // `opus_decode` 返回的是**每声道**样本数，交织后是 `got * CHANNELS` 个 i16。
        let decoded = &out[..(got * CHANNELS as usize).min(out.len())];
        let a = rms(&pcm);
        let b = rms(decoded);
        assert!(a > 8000.0, "源信号 RMS 太低：{a}");
        let ratio = b / a;
        assert!(
            (0.7..1.3).contains(&ratio),
            "解码后幅度应基本还原：比值 {:.3}（源 {:.0} → 解 {:.0}，样本 {}）",
            ratio,
            a,
            b,
            got * CHANNELS as usize
        );
    }

    /// fanout 的分发：挂一个 WS sink，写一包，必须收到同一份字节。
    #[test]
    fn fanout_delivers_to_stream_sink() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let handle = rt.handle().clone();
        let fanout = AudioFanout::new();
        let (tx, mut rx) = mpsc::channel(4);
        let id = fanout.attach_stream(tx);

        fanout.write(Bytes::from_static(b"opus-packet"), &handle);
        let got = rx.try_recv().expect("应收到一包");
        assert_eq!(&got[..], b"opus-packet");
        assert_eq!(fanout.sink_count(), 1);
        assert!(fanout.detach(id));
        assert_eq!(fanout.sink_count(), 0);
    }

    /// 设备名与采样规格：`pa_sample_spec` 的字段顺序错了，PA 读到的 rate 会是垃圾。
    #[test]
    fn sample_spec_is_what_pulse_expects() {
        let ss = spec();
        assert_eq!(ss.format, PA_SAMPLE_S16LE);
        assert_eq!(ss.rate, 48_000);
        assert_eq!(ss.channels, 2);
        assert_eq!(std::mem::size_of::<PaSampleSpec>(), 12, "format+rate+channels 必须紧凑");
        assert_eq!(BYTES_PER_FRAME, 3840, "20 ms / 48 kHz / 立体声 / S16");
    }
}
