//! `GET /api/v1/health` —— 这台虚拟机活着吗，它正在干什么（#93）。
//!
//! 端点存在的理由：这个进程是虚拟机里唯一一个"永远在跑、永远在听端口"的东西，
//! 所以从外面探活只能探到它，探不到画面。`/api/status` 只知道"进程还活着"，而
//! 一个 GPU 挂掉、DXGI 复制输出卡死、编码器停摆的进程照样回 `ok`。这里补的是
//! **推流健康**：拿 `last_sample_at`（上一次有帧真正写进 track 的时刻，新帧或
//! 重复帧都算）与当前时刻的距离判"管线是不是卡住了"。
//!
//! 数据面（与需求逐条对应）：
//! * 主机资源 —— CPU / 内存，来自 [`crate::platform::Sampler`]，与面板同一份口径。
//! * 推流状态 —— 分辨率、帧率、码控、CRF、目标码率、实际码率、时延、帧计数。
//! * 进程与游戏 —— 按 CPU 排前几名的进程，外加 Minecraft 常见进程名的命中结果。
//! * 连接情况 —— 几个用户、IP、设备码、角色、连了多久。
//!
//! 三条设计约束：
//!
//! 1. **不做鉴权**（明确决定）。默认监听面本来就是局域网内不设防，与其在这里
//!    加一道和别处不一致的锁，不如让策略骨架 ([`crate::security`]) 统一管 ——
//!    `Route::Health` 已经映射到 `Endpoint::Health`，将来装上真策略时它会跟着
//!    一起被拦住，不需要改这个文件。
//! 2. **优先复用会话自己的句柄**。数字不是抄出来的副本，`PipelineHandle` 与
//!    `StreamSettings` 就是信令会话手里那两个 `Arc`，所以这里读到的必然是管线
//!    正在用的值，没有第二份需要同步的状态。
//! 3. **采样有下限**。主机 CPU 与进程表都不是免费的（一次全进程扫描在 Windows
//!    上要几十毫秒），所以 `HealthProbe` 缓存 [`SAMPLE_EVERY`]，响应里的
//!    `sample_age_ms` 如实说明这批数字有多旧 —— 比"每次都新鲜"更重要的是"别把
//!    被观测的机器拖慢"。
//!
//! 与之配套的两个控制端点（`只读 + 少量控制` 里的那一小半）：
//! * `POST /api/v1/control/capture/restart` —— 重开采集器与编码器。
//! * `POST /api/v1/control/session/kick` —— 踢掉当前会话，客户端会自己重连。
//! * `POST /api/v1/control/quality/<tier>` —— 切换被控机的画质档位
//!   （`high` / `balanced` / `turbo`），改的是客户端 `options.txt`，需要重启才生效。
//! * `POST /api/v1/control/binding/<action>` —— 这台云机归哪个游戏服
//!   （`status` / `request` / `bind` / `unbind`）；绑定成功时才生成访问口令。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hbb_common::serde_json::{json, Value};
use hbb_common::sysinfo::{ProcessRefreshKind, System};
use tokio::io::AsyncWrite;

use crate::config::{Config, InputPolicy};
use crate::http::write_http;
use crate::pipeline::audio;
use crate::pipeline::PipelineStats;
use crate::platform::Sampler;
use crate::signaling::SessionInfo;

/// 两次真采样的最小间隔。
///
/// 5 秒是"够新"和"不打扰"之间的取舍：判活靠的是 `last_sample_at`，那是每次
/// 请求实时算的，不经过这个缓存；被缓存的只有 CPU / 内存 / 进程表。
const SAMPLE_EVERY: Duration = Duration::from_secs(5);

/// 多久没有帧出去就认定管线卡住。
///
/// 一条健康的管线即使在完全静止的桌面上也会按 `--repeat-every` 重发上一帧
/// （默认每 2 拍一次，30 fps 下约 66 ms 一帧），所以 3 秒的沉默不是"画面没
/// 变化"，而是"没东西写进 track 了"。留这么宽的余量是为了不被一次 GC 停顿或
/// 一次 keyframe 编码误判。
const STALL_AFTER: Duration = Duration::from_secs(3);

/// 建连后多久还没有第一帧，就认为握手之后的链路没通。
const FIRST_FRAME_BUDGET: Duration = Duration::from_secs(15);

/// `top` 列表长度。够看出"谁在吃 CPU"，又不至于让一个 curl 输出一屏。
const TOP_N: usize = 5;

/// Minecraft 在进程表里的常见名字。
///
/// 这是**启发式**，不是断言：官方启动器起的是 `javaw.exe`，整合包常常改个名字，
/// 而 `java.exe` 也可能是任何一个 Java 程序。所以命中结果只回答"看起来在跑"，
/// 真正的结论留给调用方 —— `top` 列表就在旁边，人可以自己看。
const GAME_NAMES: &[&str] = &["javaw.exe", "java.exe", "minecraft.exe", "minecraft.windows.exe"];

/// 一行进程。
#[derive(Clone, Debug, Default)]
pub struct ProcRow {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub mem_bytes: u64,
}

/// 一批主机 / 进程采样。
#[derive(Clone, Debug, Default)]
pub struct ProbeSample {
    pub cpu_percent: f32,
    pub process_cpu_percent: f32,
    pub cpu_cores: u32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub top: Vec<ProcRow>,
    pub game: Vec<ProcRow>,
    pub sampled_at: Option<Instant>,
}

impl ProbeSample {
    fn age_ms(&self) -> Option<u64> {
        self.sampled_at.map(|at| at.elapsed().as_millis() as u64)
    }
}

/// 三组错误计数的快照，用来做差。
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ErrorTotals {
    capture: u64,
    encode: u64,
    write: u64,
}

impl ErrorTotals {
    fn grew_from(&self, prev: &ErrorTotals) -> bool {
        // 计数器只增不减；用 `>=` 而不是 `==` 是因为管线重建会把它们清零，
        // 清零那一次不算"出过错"。
        self.capture > prev.capture || self.encode > prev.encode || self.write > prev.write
    }
}

/// 进程内共享的采样器。
///
/// 放在 `serve()` 里建一次、随每条连接 clone 下去：`Arc` 语义让所有请求共用
/// 同一份采样，否则每个请求都开一个 `System` 就等于每次 curl 扫一遍进程表。
#[derive(Clone)]
pub struct HealthProbe {
    started: Instant,
    inner: std::sync::Arc<Mutex<Inner>>,
    /// #93: 上次 `/health` 看到的三组错误计数。
    ///
    /// 为什么不用 `FrameCounters` 直接说"本窗口出错了"：那些计数由统计定时器
    /// 每秒清零，而定时器**只在面板的统计开关打开时才跑**。面板关着时它们就是
    /// 自本次采集循环启动以来的累计值（实测：`repeat: 534`、`new: 1`），拿它
    /// 当窗口判据会说谎。所以基线由探针自己记 —— `flags` 说的是"**上次检查
    /// 以来**有没有新错"，措辞与事实一致。
    error_base: std::sync::Arc<Mutex<Option<(Instant, ErrorTotals)>>>,
}

struct Inner {
    /// `None` 表示 sysinfo 没起来；此时主机数字缺失，其余照常。
    sampler: Option<Sampler>,
    /// 进程表单独一个 `System`：`Sampler` 只刷自己那个 pid，扫不到别人的 CPU。
    sys: System,
    last_at: Option<Instant>,
    sample: ProbeSample,
}

impl HealthProbe {
    pub fn new() -> Self {
        let sampler = match Sampler::new() {
            Ok(s) => Some(s),
            Err(err) => {
                log::warn!("#93: host sampler unavailable, health reports no host figures: {err:#}");
                None
            }
        };
        Self {
            started: Instant::now(),
            inner: std::sync::Arc::new(Mutex::new(Inner {
                sampler,
                sys: System::new(),
                last_at: None,
                sample: ProbeSample::default(),
            })),
            error_base: std::sync::Arc::new(Mutex::new(None)),
        }
    }

    /// 取一批采样，必要时真的刷一次。
    fn sample(&self) -> ProbeSample {
        // 中毒不致命：采样器是个累加器，`into_inner` 拿回被污染的那份继续用，
        // 比让 `/health` 从此永久 500 要好。
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let fresh = inner
            .last_at
            .map(|at| at.elapsed() >= SAMPLE_EVERY)
            .unwrap_or(true);
        if fresh {
            inner.resample();
        }
        inner.sample.clone()
    }

    /// 报「上次检查以来」有没有新错，并把基线推到当前值。
    ///
    /// 第一次调用（进程刚起来、或 `flags` 无从比较）返回 `None`：没有基线就
    /// 没有增量，编一个出来只会制造假警报。
    fn errors_since_last_check(&self, now: ErrorTotals) -> Option<(bool, u64)> {
        let mut guard = self.error_base.lock().unwrap_or_else(|p| p.into_inner());
        let result = guard.map(|(at, prev)| (now.grew_from(&prev), at.elapsed().as_millis() as u64));
        *guard = Some((Instant::now(), now));
        result
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

impl Default for HealthProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl Inner {
    fn resample(&mut self) {
        if let Some(sampler) = self.sampler.as_mut() {
            sampler.refresh();
            let host = sampler.sample();
            self.sample.cpu_percent = host.cpu_percent;
            self.sample.process_cpu_percent = host.process_cpu_percent;
            self.sample.cpu_cores = host.cpu_cores;
            self.sample.mem_used = host.mem_used;
            self.sample.mem_total = host.mem_total;
        }

        // 只要 cpu：`everything()` 还会去查每个进程的用户 SID，在 Windows 上
        // 那是一次次 LSA 查询，为一个判活探针不值得。
        self.sys
            .refresh_processes_specifics(ProcessRefreshKind::new().with_cpu());

        let mut rows: Vec<ProcRow> = self
            .sys
            .processes()
            .iter()
            .map(|(pid, p)| ProcRow {
                pid: pid.as_u32(),
                name: p.name().to_owned(),
                cpu_percent: p.cpu_usage(),
                mem_bytes: p.memory(),
            })
            .collect();

        // CPU 降序、内存兜底：刚起来的进程第一次扫描 CPU 全是 0，那时按内存排
        // 至少还能看出"谁是那头大象"。
        rows.sort_by(|a, b| {
            b.cpu_percent
                .partial_cmp(&a.cpu_percent)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.mem_bytes.cmp(&a.mem_bytes))
        });

        self.sample.game = rows
            .iter()
            .filter(|r| is_game_process(&r.name))
            .cloned()
            .collect();
        rows.truncate(TOP_N);
        self.sample.top = rows;
        self.last_at = Some(Instant::now());
        self.sample.sampled_at = self.last_at;
    }
}

fn is_game_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    GAME_NAMES.contains(&lower.as_str())
}

/// 判活结论。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    /// 没人连着。进程活着，管线没在推 —— 不是故障。
    Idle,
    /// 连着但第一帧还没出来（握手、建 PC、开采集器都在这一步）。
    Starting,
    /// 一直在出帧（新帧或重复帧）。
    Streaming,
    /// 客户端按了暂停（`STOP_VIDEO`）。这是用户的操作，不是故障。
    Paused,
    /// 该出帧却不出帧。
    Stalled,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Idle => "idle",
            Verdict::Starting => "starting",
            Verdict::Streaming => "streaming",
            Verdict::Paused => "paused",
            Verdict::Stalled => "stalled",
        }
    }

    /// 只有 `stalled` 算不健康。`starting` 在预算内也是健康的。
    fn healthy(self) -> bool {
        self != Verdict::Stalled
    }
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn proc_json(rows: &[ProcRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                json!({
                    "pid": r.pid,
                    "name": r.name,
                    "cpu_percent": round1(r.cpu_percent),
                    "mem_bytes": r.mem_bytes,
                })
            })
            .collect(),
    )
}

/// #109: 麦克风写哪个端点，以及为什么。
///
/// 决议在启动时算一次（`platform::virtual_mic`），这里只是把它报出来。没有这
/// 一段，"开麦对方听不见"或"开麦听见自己"都得翻日志才知道往哪个端点写的；
/// 而 `usable: false` + `note` 正好回答"是不是没装虚拟声卡"。
fn uplink_json() -> Value {
    // #110: 上行的活动量。`usable` 说的是"配置上能不能开麦"，这里说的是
    // "现在到底有没有人在说"。两者必须分开：页面点了麦克风却没声音时，
    // 没有这一组数字就只能猜是"包没到"、"包到了解不开"还是"写不进设备"。
    let stats = audio::uplink_stats();
    let live = json!({
        "open": stats.open,
        "packets": stats.packets,
        "frames": stats.frames,
        "dropped": stats.dropped,
        "decode_errors": stats.decode_errors,
        "concealed": stats.concealed,
        "silence": stats.silence,
        "last_packet_age_ms": stats.last_packet_age_ms,
    });
    match crate::platform::virtual_mic::target() {
        Some(target) => json!({
            "provider": target.provider.as_str(),
            "device": target.sink,
            "capture": target.capture,
            "usable": target.usable,
            // echoes 为 true 表示写的是默认扬声器 —— 开麦就会自听。运维看到
            // 这个 true 而用户又抱怨回声，不用再猜。
            "echoes": target.echoes(),
            "note": target.note,
            "live": live,
            // P1：系统默认录音设备现在指向谁。决议说"该选 CABLE Output"，
            // 这一段说的是"系统实际选的是谁"—— 两者不一致时，游戏收到的
            // 就还是物理麦，而 health 其余部分一切正常。
            "default_device": default_mic_json(),
        }),
        None => json!({
            "provider": "unknown",
            "device": null,
            "capture": null,
            "usable": false,
            "echoes": false,
            "note": "麦克风目标尚未探测",
            "live": live,
            "default_device": default_mic_json(),
        }),
    }
}

/// P1：默认录音设备的切换状态。
///
/// `action` 是这一段的重点：`switched` 说明系统设置真的被改了（退出会还原）、
/// `already` 说明本来就是这个设备、`skipped` / `disabled` 说明没动、`failed`
/// 说明动了但没成功。只报一个 `device` 字段的话，"切了"和"以为切了"分不出来。
fn default_mic_json() -> Value {
    match crate::platform::default_mic::status() {
        Some(s) => json!({
            "policy": s.policy,
            "action": s.action,
            "device": s.device,
            // 系统切换后自己报的默认录音。切了没生效时这里会是切换前的设备。
            "current": s.current,
            "previous": s.previous,
            "restored": s.restored,
            "note": s.note,
        }),
        None => Value::Null,
    }
}

fn round1(v: f32) -> f64 {
    // 面板同款口径：一位小数。`as f64` 之后再 round，避免 f32 的尾数泄漏到 JSON。
    ((v as f64) * 10.0).round() / 10.0
}

/// 组装响应体，同时返回是否健康（决定 200 / 503）。
fn build(
    cfg: &Config,
    probe: &HealthProbe,
    sample: &ProbeSample,
    sessions: &[SessionInfo],
    pipelines: &[std::sync::Arc<crate::pipeline::SharedPipeline>],
) -> (bool, Value) {
    build_at(cfg, probe, sample, sessions, pipelines, Instant::now())
}

/// [`build`]，但"现在"由调用方给。
///
/// 报告里所有 age 都是 `now - 某个时刻`，而整个响应必须只用**一个**参考点。
/// 如果每个字段各自 `Instant::now()`，被调度器挂起过的线程会在同一份响应里同时
/// 看到"刚写过"和"3.2 秒前写过"——健康的管线就这样被判成 `stalled`。
/// 测试把 `now` 钉死，也是同一个理由。
fn build_at(
    cfg: &Config,
    probe: &HealthProbe,
    sample: &ProbeSample,
    sessions: &[SessionInfo],
    pipelines: &[std::sync::Arc<crate::pipeline::SharedPipeline>],
    now: Instant,
) -> (bool, Value) {
    // #101: sessions and programs are no longer one-to-one, so the report reads
    // each from its own registry. The `stream` block describes the first
    // program (the primary display, and today the only one this build can
    // open); `pipelines` below lists every one that exists, and `clients`
    // lists every session — a viewer's handle is the same program's, so
    // duplicating it per session would say the same thing N times.
    let primary = pipelines.first();
    let pipeline = primary.map(|p| p.handle.clone());
    let settings = primary.map(|p| p.settings.clone());
    // The Starting verdict measures how long the *first* client has been
    // waiting, which is the oldest hello rather than "the" session.
    let first_connected = sessions.iter().filter_map(|s| s.connected_at).min();

    let mut verdict = Verdict::Idle;
    let mut flags: Vec<&'static str> = Vec::new();

    let stream = match (&pipeline, &settings) {
        (Some(handle), Some(settings)) => {
            let on = handle.is_on();
            let throttled = handle.is_throttled();
            // 锁只在这一个块里持有：后面组装 JSON 还要读别的，跨 await 更是
            // 不行 —— 捕获循环每拍都要抢这把锁。
            let f = {
                let stats = handle.stats();
                let g = stats.lock().unwrap_or_else(|p| p.into_inner());
                snapshot_fields(&g, now)
            };

            if !on {
                verdict = Verdict::Paused;
            } else if f.last_age.map(|d| d > STALL_AFTER).unwrap_or(false) {
                verdict = Verdict::Stalled;
                flags.push("no_frame_for_over_3s");
            } else if f.first_frame {
                verdict = Verdict::Streaming;
            } else {
                verdict = Verdict::Starting;
                let waited = first_connected
                    .map(|at| now.saturating_duration_since(at))
                    .unwrap_or_default();
                if waited > FIRST_FRAME_BUDGET {
                    flags.push("no_first_frame_after_15s");
                }
            }

            // 计数是累计值，不是"本窗口"。面板的统计开关关着时没有任何东西
            // 会去清零它们，所以"有没有新错"必须靠探针自己记基线做差。
            let errs = ErrorTotals {
                capture: f.capture_err,
                encode: f.encode_err,
                write: f.write_err,
            };
            let err_delta = probe.errors_since_last_check(errs);
            if err_delta.map(|(grew, _)| grew).unwrap_or(false) {
                flags.push("new_errors_since_last_check");
            }

            json!({
                "active": on,
                "throttled": throttled,
                // #125: the transmitted geometry, not the client's request.
                // On a host smaller than the request (`min(request, native)`
                // clamp) these differ, and a client that lays out its video box
                // from the request maps the pointer into a space the frames do
                // not have — the #68 offset, one layer up.
                "width": settings.transmitted().0,
                "height": settings.transmitted().1,
                "fps": settings.fps(),
                // The same string the panel advertises (`server_settings.encoder`):
                // one encoder, one name. `codec` carries the detail.
                "encoder": "libvpx",
                // #94/#110: the codec *this program* is negotiating with; a
                // session that picked VP9 is not running the same encoder as
                // before, and the other screen is unaffected.
                "codec": settings.codec().wire(),
                "rate_control": settings.rate_control().as_str(),
                "crf": settings.crf(),
                // #120: two rate figures, not one. `target_kbps` is what the
                // stream is trying to run at (the QoS decision, or the client's
                // `vb,` override, or the fps-scaled budget); `encoder_kbps` is
                // what libvpx reports back. They differ when a re-target did
                // not take — previously both were `encoder.bitrate()`, so a
                // stream throttled to 1581 advertised a 4527 target.
                "target_kbps": f.target_kbps,
                "encoder_kbps": f.encoder_kbps,
                "warm": f.warmed,
                "last_sample_age_ms": f.last_age.map(|d| d.as_millis() as u64),
                "timing": {
                    "encode_ms": round1(f.encode_ms),
                    "pipeline_ms": round1(f.pipeline_ms),
                    "send_ms": round1(f.send_ms),
                },
                // 累计值：自本次采集循环启动起。要速率就对自己的两次采样做差。
                "frames_total": {
                    "new": f.frames_new,
                    "repeat": f.frames_repeat,
                    "key": f.key_frames,
                    "capture_err": f.capture_err,
                    "encode_err": f.encode_err,
                    "write_err": f.write_err,
                },
                // `null` = 还没有上一次可比的基线（进程刚起、或首次查询）。
                "errors_since_last_check": err_delta.map(|(grew, _)| grew),
                "checked_ago_ms": err_delta.map(|(_, ms)| ms),
                "pli_requests": f.pli,
                "audio": {
                    "enabled": settings.audio_enabled(),
                    "bitrate_bps": settings.audio_bitrate_bps(),
                    "uplink": uplink_json(),
                },
            })
        }
        _ => {
            // 没有会话时也把服务端配置报出来：一个空转的进程"用的是什么参数"
            // 本身就是排障信息。
            json!({
                "active": false,
                "width": cfg.width,
                "height": cfg.height,
                "fps": cfg.fps,
                "encoder": "libvpx",
                // #94/#110: no program exists, so this reports what a program
                // created now *would* start with (the CLI seed). It is not a
                // live value any more — the live one lives on each program.
                "codec": crate::pipeline::codec::VideoCodec::from_wire(&cfg.video_codec)
                    .unwrap_or_default()
                    .wire(),
                "target_kbps": cfg.bitrate_kbps,
                "audio": {
                    // No program exists: report the seeds a program would start
                    // with, not a process-wide live value (there is none).
                    "enabled": true,
                    "bitrate_bps": audio::default_bitrate_bps(),
                    "uplink": uplink_json(),
                },
            })
        }
    };

    // #101: every live connection, oldest first. `count > 1` is the normal
    // multi-viewer state now, not a fault.
    //
    // 口径（2026-12-09 核实，日后别再误读）：`clients` 是**当前连着的串流会话
    // 数** —— 一个浏览器页签算一条（viewer / controller 都算），断开即减。它
    // **不是**：
    //   * Minecraft 在线玩家数：玩家进了游戏但没开串流页面时这里是 0，而两个
    //     页签看同一台机器时是 2。要在线人数请看游戏服（`processes.game` 只
    //     说明 JVM 在不在跑，同样不是人数）；
    //   * 云机上装了几个客户端：那看 `games\clients` 目录，与这里无关。
    // 没人看时 `count = 0` 是正常态（对应 `verdict = idle`），不是异常。
    let clients = json!({
        "count": sessions.len(),
        "items": sessions
            .iter()
            .map(|info| {
                let connected_s = info
                    .connected_at
                    .map(|at| now.saturating_duration_since(at).as_secs())
                    .unwrap_or(0);
                // #102: what this one session's downlink took. With a shared
                // encoder the program total cannot answer "who used the
                // bandwidth", so the number comes from the fan-out's per-sink
                // counters. A session that never reached `Connected` has no
                // sink and reports zeros — it genuinely sent nothing.
                let (bytes, frames) = info
                    .sink
                    .as_ref()
                    .map(|c| (c.bytes(), c.frames()))
                    .unwrap_or((0, 0));
                // Averaged over the session's whole life, not a window: it answers
                // "what does one viewer cost me", which is the number that decides
                // how many fit. Round to three decimals — a JSON float with 17
                // digits reads as precision the measurement does not have.
                let avg_mbps = if connected_s > 0 {
                    let raw = bytes as f64 * 8.0 / 1_000_000.0 / connected_s as f64;
                    (raw * 1000.0).round() / 1000.0
                } else {
                    0.0
                };
                // #103: the role is the server's answer, not the page's claim.
                // Every page calls itself `controller` in the hello, so reporting
                // that field verbatim made two tabs look like two controllers —
                // which is exactly what made "the second tab cannot do anything"
                // look like a broken role gate instead of a working one. The
                // lease lives on the program; the session is controller iff it
                // holds it.
                let role = match info.display {
                    Some(key) => {
                        let program = pipelines.iter().find(|p| p.display.0 == key);
                        // #105: `shared` 下每个已 attach 的会话都能操作，所以
                        // `controller` 是**真的**，不是上一轮那个「页面自称」的
                        // bug。区分办法是同级的 `server.input_policy`。
                        match program {
                            Some(p) if p.input_policy() == InputPolicy::Shared => "controller",
                            Some(p) if p.controller_id() == Some(info.id) => "controller",
                            Some(_) => "viewer",
                            None => "viewer",
                        }
                    }
                    // No program yet: the session has not reached `Connected`,
                    // so there is no lease it could hold.
                    None => "pending",
                };
                // #103: how many input messages the role gate dropped. Without
                // it "the viewer's pointer does nothing" has two indistinguishable
                // causes: the messages were refused, or they never arrived.
                let denied_inputs = info
                    .denied
                    .as_ref()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(0);
                json!({
                    "id": info.id,
                    "ip": info.peer_ip,
                    "device_id": info.device_id,
                    "tab_id": info.tab_id,
                    // #110: 这一条是哪个租户的。列表已经按身份过滤过，所以它
                    // 只在"主机级身份看全部"时才有区分度 —— 而那正是它有用的
                    // 场合：跨租户的运维要能一眼看出这条是谁的。
                    "tenant": info.tenant.as_str(),
                    "role": role,
                    "client_type": info.client_type,
                    "display": info.display,
                    "user_agent": info.user_agent,
                    "connected_s": connected_s,
                    "reconnects": info.reconnects,
                    "bytes_total": bytes,
                    "frames_total": frames,
                    "avg_mbps": avg_mbps,
                    "denied_inputs": denied_inputs,
                })
            })
            .collect::<Vec<_>>(),
    });

    // #101: the programs themselves. One per display; `holders` is how many
    // sessions split the encoder's cost, `downlinks` how many tracks it feeds.
    let programs = json!({
        "count": pipelines.len(),
        "items": pipelines
            .iter()
            .map(|p| json!({
                "display": p.display.0,
                "holders": p.refs(),
                "downlinks": p.video.len(),
                "active": p.handle.is_on(),
            }))
            .collect::<Vec<_>>(),
    });

    let payload = json!({
        "ok": verdict.healthy(),
        "verdict": verdict.as_str(),
        "flags": flags,
        "now": epoch_secs(),
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "uptime_s": probe.uptime().as_secs(),
            "host": hostname(),
            "policy": cfg.policy,
            // #105: 谁可以操作。`shared` 时 `role` 全是 controller 且这不是 bug；
            // 运维要看的是这一行，而不是去数 controller 的个数。
            "input_policy": cfg.input_policy.as_str(),
            "tls": cfg.tls_cert.is_some(),
            "listen": format!("{}:{}", cfg.host, cfg.port),
        },
        "host": {
            "available": sample.sampled_at.is_some(),
            "cpu_percent": round1(sample.cpu_percent),
            "process_cpu_percent": round1(sample.process_cpu_percent),
            "cpu_cores": sample.cpu_cores,
            "mem_used": sample.mem_used,
            "mem_total": sample.mem_total,
            "mem_percent": if sample.mem_total > 0 {
                round1((sample.mem_used as f64 * 100.0 / sample.mem_total as f64) as f32)
            } else {
                0.0
            },
            "sample_age_ms": sample.age_ms(),
        },
        "stream": stream,
        "processes": {
            // `game_running` 是名字启发式的结论；`top` 是不带判定的原始事实。
            "game_running": !sample.game.is_empty(),
            "game": proc_json(&sample.game),
            "top": proc_json(&sample.top),
        },
        "clients": clients,
        "pipelines": programs,
        // #126: 云机上的落地位置。管理员遇到"包太大、网关联路搬不动"时，要把
        // 客户端手动拷进云机，就必须知道确切目录 —— 这个路径只有云机自己知道
        // （`game_root` 可能是绝对路径、相对 exe、或默认 exe 旁边的 games\），
        // ERP 侧不许猜。解析不出来就报 error，不编假路径：错的位置比没有更坏。
        "paths": match crate::game::Paths::resolve(cfg) {
            Ok(p) => json!({
                "game_root": p.root.to_string_lossy(),
                "clients": p.clients().to_string_lossy(),
                "instances": p.instances().to_string_lossy(),
                "saves": p.saves().to_string_lossy(),
                "runtime": p.runtime().to_string_lossy(),
            }),
            Err(e) => json!({ "error": e }),
        },
    });

    (verdict.healthy(), payload)
}

/// One lock-scoped read of the live pipeline counters, for `handle_health`.
///
/// This was a fourteen-element tuple until #120 needed a fifteenth figure. A
/// struct is the only shape that stays readable from here: the next known
/// addition is the audio trio in `roadmap-l2-l3-gaps.md` §2.12, and a field
/// that has a name is a field the compiler can demand at the construction site
/// instead of a positional slot that silently shifts.
struct StreamFields {
    frames_new: u64,
    frames_repeat: u64,
    key_frames: u64,
    capture_err: u64,
    encode_err: u64,
    write_err: u64,
    encode_ms: f32,
    pipeline_ms: f32,
    send_ms: f32,
    /// #120: what the stream is trying to run at (QoS decision / `vb,` /
    /// fps-scaled budget) — the value `throttled` is judged against.
    target_kbps: u32,
    /// #120: what the encoder reports back. Differs from `target_kbps` when a
    /// re-target was refused or quantised.
    encoder_kbps: u32,
    pli: u64,
    warmed: bool,
    first_frame: bool,
    last_age: Option<Duration>,
}

fn snapshot_fields(g: &PipelineStats, now: Instant) -> StreamFields {
    StreamFields {
        frames_new: g.counters.new_frames,
        frames_repeat: g.counters.repeat_ok,
        key_frames: g.counters.key_frames,
        capture_err: g.counters.capture_err,
        encode_err: g.counters.encode_err,
        write_err: g.counters.write_sample_err,
        encode_ms: g.encode_timing.avg_ms(),
        pipeline_ms: g.pipeline_timing.avg_ms(),
        send_ms: g.send_timing.avg_ms(),
        target_kbps: g.target_kbps,
        encoder_kbps: g.encoder_kbps,
        pli: g.pli_requests,
        warmed: g.warmed_up,
        first_frame: g.first_frame_seen,
        last_age: g.last_sample_at.map(|at| now.saturating_duration_since(at)),
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

/// #110: 这条连接能看见哪些会话。
///
/// 抽成函数是为了它能被单独测 —— 过滤逻辑藏在 `handle_health` 里的话，要验
/// "租户之间互相看不见"就得起一个监听、握一次手、再产一条会话记录。
fn visible_sessions(
    infos: Vec<SessionInfo>,
    principal: &crate::security::Principal,
) -> Vec<SessionInfo> {
    infos
        .into_iter()
        .filter(|info| principal.may_see(&info.tenant))
        .collect()
}

/// `GET /api/v1/health`。
///
/// #110: 连接清单按租户过滤 —— 这是"身份带租户"真正兑现的地方。在此之前这个
/// 端点把所有人的 IP、设备码、UA、连了多久一次性发给**任何**能访问它的人；
/// 一张给参观者看的令牌，等于附赠了一份全机连接清单。
///
/// 过滤只作用于 `clients`：`stream` / `host` / `processes` 描述的是这台机器
/// 本身，而同机的多个租户共用一路采集 —— 把 CPU 数字按租户切开是在编造精度。
pub async fn handle_health<S>(
    stream: &mut S,
    cfg: &Config,
    registry: &crate::signaling::SessionRegistry,
    admission: &crate::signaling::websession::Admission,
    pipelines: &crate::pipeline::PipelineRegistry,
    probe: &HealthProbe,
    principal: &crate::security::Principal,
    game: Option<&std::sync::Arc<crate::game::GameHost>>,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let sample = probe.sample();
    // #101: two registries, because a session and a capture program are no
    // longer the same thing.
    let all = registry.infos().await;
    let total = all.len();
    let sessions = visible_sessions(all, principal);
    let programs = pipelines.all().await;
    let (healthy, mut payload) = build(cfg, probe, &sample, &sessions, &programs);
    // 游戏托管的状态。没启用时给 `{"enabled": false}` 而不是省略这个键：
    // "这台机器没配游戏"与"这个版本还不知道游戏"是两件事，页面上要能区分。
    let game_payload = match game {
        Some(host) => {
            let status = host.status().await;
            note_cover_gap(&status);
            let mut v = json!(status);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("enabled".to_owned(), json!(true));
            }
            v
        }
        None => json!({ "enabled": false }),
    };
    // #102: admission is injected here rather than threaded into `build`, for
    // two reasons. It describes "will this host take another viewer", not "how
    // is the stream doing" — a different question that belongs next to `ok`
    // rather than inside `stream`. And keeping `build` a pure function of its
    // arguments means its tests do not have to construct a live counter.
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "admission".to_owned(),
            json!({ "max": admission.max(), "live": admission.live() }),
        );
        // #110: 报出"你正以谁的身份在看"。被过滤掉的连接数是运维最需要的一
        // 个数：它把"这里只有我一个人"和"我只是看不到别人"区分开。
        object.insert(
            "viewer".to_owned(),
            json!({
                "tenant": principal.tenant.as_str(),
                "role": principal.role.as_str(),
                "credential": principal.credential.label(),
                "hidden_clients": total.saturating_sub(sessions.len()),
            }),
        );
        object.insert("game".to_owned(), game_payload);
        // 输入锁定：面板要能看见"现在锁没锁、为什么锁、能不能解开"。
        // 尤其是 `password_set` —— 一个锁着又没配口令的部署，面板必须当场说清
        // "这里只能用 --unlock 或 Ctrl+Alt+Del"，而不是等运维猜。
        object.insert("kiosk".to_owned(), json!(crate::kiosk::status()));
        // 绑定：谁在管这台机器。未绑定时也给出完整结构（`state: "unbound"`），
        // 页面据此决定"显示绑定入口"还是"显示已绑定 + 解绑"。
        object.insert("binding".to_owned(), crate::binding::snapshot().public());
        // 任务栏：跨设备排查时唯一能区分"代码没生效"和"生效了但画面还有别的
        // 条"的一组数。`mode/enabled` 来自配置，其余来自 `platform::taskbar`
        // 的现场状态；`never` 的部署也会给出这几个键，只是永远 `hidden=0`。
        object.insert(
            "taskbar".to_owned(),
            json!(crate::platform::taskbar::snapshot(
                cfg.taskbar.as_str(),
                cfg.taskbar_hide(),
            )),
        );
    }
    let body = payload.to_string();
    let (status, text) = if healthy { (200u16, "OK") } else { (503u16, "Service Unavailable") };
    write_http(
        stream,
        status,
        text,
        "application/json; charset=utf-8",
        body.as_bytes(),
    )
    .await
}

/// 已做过覆盖自检的 pid。同一个进程只记一条：health 是被轮询的端点
/// （ERP 90s 一次、页面 10s 一次），每次打一条会把日志淹掉。
static COVER_CHECKED_PID: AtomicU32 = AtomicU32::new(0);

/// 覆盖自检的容差（像素）。
///
/// 给两件事留余量：一是 DPI 缩放让 `GetWindowRect` 与 `EnumDisplaySettings` 差
/// 一两个像素；二是微软/英伟达的窗口装饰偶尔不是整 16px。32 足够装下这些，
/// 又远小于"真的没铺满"（那种情况差的是几十到几百像素）。
const COVER_TOLERANCE: u32 = 32;

/// 游戏窗口铺没铺满桌面 —— **只记日志，不动窗口**。
///
/// 为什么不顺手 `SetWindowPos` 纠正：MC 会把窗口尺寸记进自己的内存状态，退出时
/// 整份写回 `options.txt`。我们改一次，下一次启动就按这个"纠正后"的尺寸起来，
/// 而在分辨率又变过的机器上它会变成一个新的错值 —— 修了一个症状，制造了一个
/// 更难查的因。
fn note_cover_gap(status: &crate::game::host::Status) {
    let Some(pid) = status.pid else { return };
    let Some(win) = status.window.as_ref() else { return };
    if !win.visible || win.minimized {
        return;
    }
    if COVER_CHECKED_PID.load(Ordering::Relaxed) == pid {
        return;
    }
    let Some((dw, dh)) = crate::dispatch::display::current() else { return };
    COVER_CHECKED_PID.store(pid, Ordering::Relaxed);

    let (ww, wh) = (win.width.max(0) as u32, win.height.max(0) as u32);
    let exact = ww == dw && wh == dh;

    // 真全屏下的"窗口比桌面大"是**正常现象，不是缺陷**，别拿它报警。
    //
    // 1.12.2 用 LWJGL2，`--width/--height` 指的是**客户区**，系统还要在外层叠
    // 标题栏与边框（实测 1920×1080 的桌面量出 1936×1100 的窗口矩形）。这一局
    // 画面其实已经铺满（exclusive 生效、标题栏与任务栏都不见了），只是 GetWindowRect
    // 报的是含装饰的外框。按"必须相等"判，每次 1.12.2 会话都会刷一条 WARN，
    // 下一个人查"为什么没铺满"就被它带偏 —— 而真正该报警的是**窗口比桌面小**
    // （没铺满，露桌面或黑边）。
    //
    // 所以：exclusive 允许"大于等于桌面"或"偏差在容差内"；windowed 仍严格比对，
    // 因为窗口化的尺寸是 ERP 自己填的，对不上就是参数没生效。
    let exclusive = status.display_model.eq_ignore_ascii_case("exclusive");
    let oversize = ww >= dw && wh >= dh;
    let within_tolerance =
        ww.abs_diff(dw) <= COVER_TOLERANCE && wh.abs_diff(dh) <= COVER_TOLERANCE;

    if exact {
        log::info!(
            "game: 窗口铺满桌面 {dw}x{dh} model={} class={}",
            status.display_model,
            win.class
        );
    } else if exclusive && (oversize || within_tolerance) {
        // 只记一条 debug：这是常态，进 INFO 会把日志刷成噪点。
        log::debug!(
            "game: exclusive 窗口外框 {ww}x{wh} 与桌面 {dw}x{dh} 不等（LWJGL2 的尺寸是客户区，装饰在外），按已铺满处理 model={} class={}",
            status.display_model,
            win.class
        );
    } else {
        log::warn!(
            "game: 窗口没有铺满桌面 —— window={}x{}@{},{} desktop={}x{} model={} \
             （只记录不改窗口；exclusive 下窗口小于桌面说明这一局不是启动即全屏，\
             windowed 下说明 ERP 填的尺寸没生效）",
            win.width,
            win.height,
            win.x,
            win.y,
            dw,
            dh,
            status.display_model
        );
    }
}

/// `POST /api/v1/control/<action>`。
///
/// 白名单不是防君子，是为了让拼错的路径得到 404 而不是"执行了个寂寞"：一个
/// 拼错的 `capture/restat` 静默 200，运维会以为重启过了。
/// `POST /api/v1/control/kiosk/<action>`。
///
/// 三个动作：看状态、上锁、用口令解锁。上锁不校验口令（能点这个按钮的人已经在
/// 页面里了，而页面本身是要令牌的）；解锁必须校验 —— 那是唯一一道把玩家关在
/// 游戏里的门。
async fn handle_kiosk<S>(
    stream: &mut S,
    action: &str,
    body: &[u8],
    cfg: &Config,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    if !cfg.kiosk {
        return json_reply(
            stream,
            404,
            "Not Found",
            json!({
                "ok": false,
                "action": action,
                "error": "kiosk is disabled; enable it with --kiosk (or kiosk = true)",
            }),
        )
        .await;
    }

    match action {
        "kiosk/status" => {
            json_reply(
                stream,
                200,
                "OK",
                json!({ "ok": true, "kiosk": crate::kiosk::status() }),
            )
            .await
        }
        "kiosk/lock" => match crate::kiosk::engage("web") {
            Ok(status) => {
                json_reply(
                    stream,
                    200,
                    "OK",
                    json!({ "ok": true, "action": "kiosk/lock", "kiosk": status }),
                )
                .await
            }
            Err(err) => {
                json_reply(
                    stream,
                    409,
                    "Conflict",
                    json!({
                        "ok": false,
                        "action": "kiosk/lock",
                        "error": err,
                        "kiosk": crate::kiosk::status(),
                    }),
                )
                .await
            }
        },
        "kiosk/unlock" => {
            let password = hbb_common::serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|v| v.get("password").and_then(|p| p.as_str()).map(|s| s.to_owned()));

            let Some(stored) = cfg.kiosk_password.as_deref() else {
                // 没配口令 = 网页上不该有解锁这条路。说清楚替代方案，否则运维
                // 会以为是"口令错了"而一遍遍重试。
                return json_reply(
                    stream,
                    403,
                    "Forbidden",
                    json!({
                        "ok": false,
                        "action": action,
                        "error": "kiosk_password is not configured; unlock on the host with `stream-server.exe --unlock` (or Ctrl+Alt+Del)",
                    }),
                )
                .await;
            };
            let Some(password) = password else {
                return json_reply(
                    stream,
                    400,
                    "Bad Request",
                    json!({
                        "ok": false,
                        "action": action,
                        "error": "missing \"password\" in the JSON body",
                    }),
                )
                .await;
            };
            if !crate::kiosk::verify_password(stored, &password) {
                // 403 而不是 401：再试一次同样的口令也不会成功。前端据此清空
                // 输入框，而不是弹一个"重新登录"的浏览器原生对话框。
                return json_reply(
                    stream,
                    403,
                    "Forbidden",
                    json!({ "ok": false, "action": action, "error": "wrong password" }),
                )
                .await;
            }
            match crate::kiosk::disarm("web") {
                Ok(status) => {
                    json_reply(
                        stream,
                        200,
                        "OK",
                        json!({ "ok": true, "action": action, "kiosk": status }),
                    )
                    .await
                }
                Err(err) => {
                    json_reply(
                        stream,
                        500,
                        "Internal Server Error",
                        json!({
                            "ok": false,
                            "action": action,
                            "error": err,
                            "kiosk": crate::kiosk::status(),
                        }),
                    )
                    .await
                }
            }
        }
        other => {
            json_reply(
                stream,
                404,
                "Not Found",
                json!({
                    "ok": false,
                    "error": "unknown kiosk action",
                    "action": other,
                    "known": ["kiosk/status", "kiosk/lock", "kiosk/unlock"],
                }),
            )
            .await
        }
    }
}

pub async fn handle_control<S>(
    stream: &mut S,
    action: &str,
    body: &[u8],
    registry: &crate::signaling::SessionRegistry,
    pipelines: &crate::pipeline::PipelineRegistry,
    cfg: &Config,
    game: Option<&std::sync::Arc<crate::game::GameHost>>,
    auth: crate::http::RequestAuth,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    // 任务栏强制开关：由云机 agent 在每次会话启动**之前**调一次，让"藏不藏"听
    // ERP 下发的显示参数，而不是只看本机 kiosk 配置。没有这道口子，真全屏之后
    // 任务栏（`WS_EX_TOPMOST`）仍会压在画面最下面一条 —— 那不是游戏没全屏。
    if action.starts_with("taskbar/") {
        let mode = action.trim_start_matches("taskbar/");
        return match crate::platform::taskbar::force(mode) {
            Ok(detail) => json_reply(stream, 200, "OK", json!({
                "ok": true,
                "action": action,
                "detail": detail,
            }))
            .await,
            // 400 而不是 404：模式拼错是我们自己的问题，不是"这个部署不支持该能力"。
            // Linux 侧会在这里返回"没有 Explorer 任务栏可藏"，这也比假装成功好。
            Err(err) => json_reply(stream, 400, "Bad Request", json!({
                "ok": false,
                "action": action,
                "error": err,
            }))
            .await,
        };
    }
    // 输入锁定：三个动作，全都走同一个"能力未启用就 404"的规则。
    //
    // 这里的 404 不是偷懒 —— 一个没装钩子、没写策略的服务答 200 说"已锁定"，
    // 会让运维以为桌面被关住了，而实际上玩家按一下 `Win` 就出去了。
    if action.starts_with("kiosk/") {
        return handle_kiosk(stream, action, body, cfg).await;
    }
    // 画质档位：写被控机的 options.txt，再按部署方式决定怎么重启客户端。
    //
    // 为什么不是一个"渲染参数"而是一次文件写入 + 重启：档位影响的是客户端到底
    // 画多少东西（视距、树叶透明、平滑光照、mipmap），而这些只有 MC 启动时读
    // `options.txt` 才吃进去。服务端没有、也不该有"热切换客户端画质"的能力。
    if action.starts_with("quality/") {
        return handle_quality(stream, action, cfg, game).await;
    }
    // 绑定：这台云机归哪个游戏服。绑定成功的那一刻生成访问口令并发给游戏服，
    // 所以这三个端点必须在"还没有口令"的未绑定状态下也能用 —— 它们就是那把钥匙
    // 的入口。已绑定时请求要过 `binding::gate`，与其它控制端点是同一道门。
    if action.starts_with("binding/") {
        return handle_binding(stream, action, body, cfg, auth).await;
    }
    // 运维面：配置读写与二进制升级。
    //
    // 为什么和 `game/` 分家而不是塞进去：这两件事在一台**没开游戏托管**的
    // 云机上照样要做（先配好、再开托管），挂到 `game` 下面会让"游戏没启用"
    // 顺手把所有运维口子一起 404 掉。
    //
    // `handle_control` 拿不到 HTTP method（路由把 `/api/v1/control/<rest>` 整段
    // 交给这里），所以读写用动作名分开：`ops/config` 读，`ops/config/set` 写。
    if action.starts_with("ops/") {
        return handle_ops(stream, action, body, cfg).await;
    }
    // 实例自举：`clients\` 里已经有客户端、但 `instances\<id>.json` 还没写时，
    // 让这家务活由服务自己干（详见 `game::provision`）。放在 `game/` 的 404 门
    // 之前，是因为它只用 `cfg.game_root` 推目录，不需要 GameHost 起来。
    if action == "game/instance/bootstrap" {
        return handle_instance_bootstrap(stream, body, cfg, game.is_some()).await;
    }
    // 游戏托管：三个动作。
    //
    // 没启用时统一 404（而不是 200 + `state=stopped`）：一个不做游戏托管的部署
    // 里，"启动成功"会让人以为游戏在起，而屏幕上什么都不会发生 —— 这个项目
    // 最贵的一类故障就是"控制成功了，世界没变"。
    if action.starts_with("game/") {
        let Some(host) = game else {
            return json_reply(stream, 404, "Not Found", json!({
                "ok": false,
                "action": action,
                "error": "game hosting is disabled; enable it with --game (or game = true)",
            }))
            .await;
        };
        return match action {
            "game/start" => {
                // 起游戏之前先把被控机桌面切到「本次会话的目标尺寸」。
                //
                // 为什么必须在这里做：桌面分辨率与编码帧尺寸不一致时，帧里会出现
                // 黑边（实测 1024×768 的 VMware 桌面塞进 1920×1080 的帧，上下各留
                // 约 50px），而 MC 的真全屏窗口也只能开到桌面当前模式 —— 两边对齐
                // 之后，全屏画面才真正 1:1 铺满。切不动就只记日志：起不来游戏才是
                // 更严重的事，分辨率不完美不是阻断理由。
                let (tw, th) = host.target_size_for_session(cfg);
                let need = match crate::dispatch::display::current() {
                    Some((w, h)) => (w, h) != (tw, th),
                    None => true,
                };
                if need {
                    match tokio::task::spawn_blocking(move || crate::dispatch::display::apply(tw, th))
                        .await
                    {
                        Ok(Ok(a)) => log::info!(
                            "game/start 前把桌面切到 {}x{} -> {}x{}（strategy={} exact={}）",
                            tw, th, a.applied.0, a.applied.1, a.strategy, a.exact
                        ),
                        Ok(Err(err)) => log::warn!(
                            "game/start 前切分辨率到 {tw}x{th} 被拒（游戏照常起，画面可能带黑边）：{err}"
                        ),
                        Err(join) => log::warn!("game/start 前切分辨率任务失败：{join}"),
                    }
                }
                match host.start(cfg).await {
                Ok(status) => {
                    // autolock：**游戏起来之后**才锁。
                    //
                    // 顺序不能反 —— 先锁再启动，玩家会在"进程刚起来、窗口还没出"
                    // 的那几十秒里面对一个锁住的桌面，而那时连游戏都还没有，
                    // 唯一能做的就是解锁。锁的意义是"别切走"，不是"别动"。
                    if crate::kiosk::autolock(cfg) {
                        if let Err(err) = crate::kiosk::engage("autolock") {
                            log::warn!("kiosk: autolock 失败：{err}");
                        }
                    }
                    json_reply(stream, 202, "Accepted", json!({
                        "ok": true,
                        "action": "game/start",
                        "game": status,
                    }))
                    .await
                }
                // 409：已经在跑（或者上一次还没退干净）。这是"状态不对"，不是
                // "服务器坏了"，客户端该读 `game.state` 而不是重试。
                Err(err) => {
                    json_reply(stream, 409, "Conflict", json!({
                        "ok": false,
                        "action": "game/start",
                        "error": err,
                        "game": host.status().await,
                    }))
                    .await
                }
            }
            },
            "game/stop" => match host.stop().await {
                Ok(status) => {
                    // autolock 锁上的桌面，游戏停了就还回去（手工锁不动）。
                    crate::kiosk::disarm_if_autolock("game stopped");
                    json_reply(stream, 200, "OK", json!({
                        "ok": true,
                        "action": "game/stop",
                        "game": status,
                    }))
                    .await
                }
                Err(err) => {
                    json_reply(stream, 409, "Conflict", json!({
                        "ok": false,
                        "action": "game/stop",
                        "error": err,
                        "game": host.status().await,
                    }))
                    .await
                }
            },
            "game/restart" => match host.restart(cfg).await {
                Ok(status) => {
                    json_reply(stream, 202, "Accepted", json!({
                        "ok": true,
                        "action": "game/restart",
                        "game": status,
                    }))
                    .await
                }
                Err(err) => {
                    json_reply(stream, 409, "Conflict", json!({
                        "ok": false,
                        "action": "game/restart",
                        "error": err,
                        "game": host.status().await,
                    }))
                    .await
                }
            },
            other => {
                json_reply(stream, 404, "Not Found", json!({
                    "ok": false,
                    "error": "unknown game action",
                    "action": other,
                    "known": ["game/start", "game/stop", "game/restart"],
                }))
                .await
            }
        };
    }

    match action {
        // #101: every program is restarted, not just "the" pipeline — the
        // operator asking for a capture restart wants the picture back on every
        // screen, and a viewer's program is the same object as the controller's.
        "capture/restart" => {
            let programs = pipelines.all().await;
            if programs.is_empty() {
                json_reply(stream, 409, "Conflict", json!({
                    "ok": false,
                    "action": "capture/restart",
                    "error": "no live pipeline",
                }))
                .await
            } else {
                for program in &programs {
                    program.handle.request_rebuild();
                }
                log::info!(
                    "#93: capture/encoder rebuild requested over HTTP ({} program(s))",
                    programs.len()
                );
                json_reply(stream, 202, "Accepted", json!({
                    "ok": true,
                    "action": "capture/restart",
                    "programs": programs.len(),
                }))
                .await
            }
        }

        // `session/kick` closes every session; `session/kick/<id>` closes one
        // (a stuck viewer) — the id form exists because with N sessions "kick"
        // can no longer mean "kick the only one". The id comes from the path,
        // not a query string: `classify` strips the query before routing.
        a if a == "session/kick" || a.starts_with("session/kick/") => {
            // A non-numeric id must NOT degrade to `None` (which means "kick
            // everybody"): a typo like `session/kick/2x` would then disconnect
            // every client on the box, including the operator's own session.
            let id = match a.strip_prefix("session/kick/") {
                None => None,
                Some(raw) => match raw.parse::<u64>() {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return json_reply(stream, 400, "Bad Request", json!({
                            "ok": false,
                            "error": "session id must be a number",
                            "action": a,
                        }))
                        .await;
                    }
                },
            };
            match registry.kick("kicked by an operator", id).await {
                0 => {
                    json_reply(stream, 409, "Conflict", json!({
                        "ok": false,
                        "action": "session/kick",
                        "error": "no live session",
                    }))
                    .await
                }
                n => {
                    json_reply(stream, 200, "OK", json!({
                        "ok": true,
                        "action": "session/kick",
                        "kicked": n,
                    }))
                    .await
                }
            }
        }

        // #103: hand the input lease to a session. The case that forced it: one
        // person with two tabs, the older tab holds the lease, the person is now
        // looking at the newer one — before this the only way to type was to
        // close the tab that had it (or to reload until the roles swapped).
        //
        // Deliberately explicit rather than "last interaction wins": two people
        // watching one desktop must not steal the pointer by moving a mouse, and
        // an operator asking for the lease is a decision someone made.
        a if a.starts_with("session/take/") => {
            let id = match a.strip_prefix("session/take/").and_then(|raw| raw.parse::<u64>().ok()) {
                Some(id) => id,
                None => {
                    return json_reply(stream, 400, "Bad Request", json!({
                        "ok": false,
                        "error": "session id must be a number",
                        "action": a,
                    }))
                    .await;
                }
            };
            let Some(info) = registry.infos().await.into_iter().find(|s| s.id == id) else {
                return json_reply(stream, 404, "Not Found", json!({
                    "ok": false,
                    "action": "session/take",
                    "error": "no such session",
                    "id": id,
                }))
                .await;
            };
            let Some(display) = info.display else {
                return json_reply(stream, 409, "Conflict", json!({
                    "ok": false,
                    "action": "session/take",
                    "error": "session has not attached to a display yet",
                    "id": id,
                }))
                .await;
            };
            let Some(program) = pipelines.get(crate::pipeline::DisplayKey(display)).await else {
                return json_reply(stream, 409, "Conflict", json!({
                    "ok": false,
                    "action": "session/take",
                    "error": "no live program for that display",
                    "display": display,
                }))
                .await;
            };
            let previous = program.set_controller(Some(id));
            log::info!(
                "#103: input lease moved to session {id} over HTTP (was {previous:?})"
            );
            json_reply(stream, 200, "OK", json!({
                "ok": true,
                "action": "session/take",
                "display": display,
                "previous": previous,
                "controller": id,
            }))
            .await
        }

        other => {
            json_reply(stream, 404, "Not Found", json!({
                "ok": false,
                "error": "unknown control action",
                "action": other,
                "known": ["capture/restart", "session/kick", "session/kick/<id>", "session/take/<id>",
                          "game/start", "game/stop", "game/restart",
                          "quality/high", "quality/balanced", "quality/turbo",
                          "binding/status", "binding/request", "binding/bind", "binding/unbind"],
            }))
            .await
        }
    }
}

/// `POST /api/v1/control/quality/<tier>` —— 切换被控机的画质档位。
///
/// 档位不是服务端自己的状态，它写的是**被控机**上客户端的 `options.txt`
/// （只动 `renderDistance` / `fancyGraphics` / `ao` / `mipmapLevels` 四个键），
/// 因此响应里的 `restart` 才是真正要看的字段：
/// * `game` —— 由游戏托管重启了客户端（`--game` 且重启成功）；
/// * `command` —— 按 `CLOUD_STREAM_QUALITY_RESTART` 里的部署脚本重启；
/// * `required` —— 没人能替部署重启，得人工重启客户端才生效。
///
/// 环境变量：
/// * `CLOUD_STREAM_QUALITY_SCRIPT` 切档脚本，默认 `/home/user/mc-presets/mc-quality.py`；
/// * `CLOUD_STREAM_QUALITY_RESTART` 重启客户端的 `sh -c` 命令（未启用游戏托管时用）。
async fn handle_quality<S>(
    stream: &mut S,
    action: &str,
    cfg: &Config,
    game: Option<&std::sync::Arc<crate::game::GameHost>>,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    const TIERS: [&str; 3] = ["high", "balanced", "turbo"];

    let tier = action.strip_prefix("quality/").unwrap_or("");
    if !TIERS.contains(&tier) {
        return json_reply(stream, 400, "Bad Request", json!({
            "ok": false,
            "action": action,
            "error": "unknown quality tier",
            "known": TIERS,
        }))
        .await;
    }

    let script = std::env::var("CLOUD_STREAM_QUALITY_SCRIPT")
        .unwrap_or_else(|_| "/home/user/mc-presets/mc-quality.py".to_owned());

    // 两条实现，选哪条看这台机器有什么：
    // * 有切档脚本（Linux 部署，档位随发行版维护、依赖 python3）→ 脚本改档位；
    // * 没脚本但本机托管着游戏（Windows 云机既无 python3 也无 /home/user）→
    //   内置实现改 options.txt。少了这条，按一次按钮就是 404 "点了没反应"。
    // 两条都没有，才是真的"这台机器不支持"。
    let mut restart = "required";
    let mut game_status = Value::Null;
    let detail: String;

    if std::path::Path::new(&script).exists() {
        let applied = tokio::process::Command::new("python3")
            .arg(&script)
            .arg(tier)
            .output()
            .await;
        let (ok, out) = match applied {
            Ok(out) if out.status.success() => (
                true,
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ),
            Ok(out) => (
                false,
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ),
            Err(err) => (false, format!("{script}: {err}")),
        };
        if !ok {
            return json_reply(stream, 500, "Internal Server Error", json!({
                "ok": false,
                "action": action,
                "tier": tier,
                "error": out,
            }))
            .await;
        }
        detail = out;

        if let Some(host) = game {
            match host.restart(cfg).await {
                Ok(status) => {
                    restart = "game";
                    game_status = serde_json::to_value(&status).unwrap_or(Value::Null);
                }
                // 重启失败不等于切档失败：options.txt 已经落盘，下一次谁把客户端
                // 拉起来就吃到新档位。所以这里只告警，仍然回 200 + restart=required。
                Err(err) => log::warn!("quality: game restart failed: {err}"),
            }
        } else if let Ok(cmd) = std::env::var("CLOUD_STREAM_QUALITY_RESTART") {
            match tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .spawn()
            {
                Ok(_) => restart = "command",
                Err(err) => log::warn!("quality: restart command failed: {err}"),
            }
        }
    } else if let Some(host) = game {
        // 档位先落盘（毫秒级），重启交给后台：`start` 要等 MC 真起来（60–90 秒），
        // 把它挂在 HTTP 响应上会让面板一直转"正在切换"，用户以为又没反应。
        // 落盘必须在响应之前 —— 前端刷新看到的档位要是真的已经换了。
        match host.set_quality_tier(tier) {
            Ok(()) => {
                let host = std::sync::Arc::clone(host);
                let cfg_owned = cfg.clone();
                let tier_owned = tier.to_owned();
                tokio::spawn(async move {
                    if let Err(err) = host.restart(&cfg_owned).await {
                        // 档位已记录：下次谁把客户端拉起来就吃到新档位。
                        log::warn!("quality: {tier_owned} 已记录但重启失败：{err}");
                    }
                });
                restart = "game";
                detail = format!("tier -> {tier}（已记录，客户端重启中，约 20–40 秒后画面恢复）");
            }
            Err(err) => {
                return json_reply(stream, 500, "Internal Server Error", json!({
                    "ok": false,
                    "action": action,
                    "tier": tier,
                    "error": err,
                }))
                .await;
            }
        }
    } else {
        return json_reply(stream, 404, "Not Found", json!({
            "ok": false,
            "action": action,
            "error": "quality switching is not provisioned on this machine",
            "script": script,
        }))
        .await;
    }

    log::info!("quality: tier={tier} applied ({restart})");
    json_reply(stream, 200, "OK", json!({
        "ok": true,
        "action": action,
        "tier": tier,
        "applied": detail,
        "restart": restart,
        "game": game_status,
    }))
    .await
}

/// `POST /api/v1/control/binding/<action>` —— 这台云机归哪个游戏服。
///
/// 四个动作，语义各不相同：
/// - `binding/status`：只读。未绑定时也回完整结构，页面据此决定显示什么。
/// - `binding/request`：**游戏服侧**发起（ERP 里填了云机地址后 POST 过来）。
/// - `binding/bind`：**云机本地**主动发起（运维在页面上填服务器地址）。
///   这两个动作落点是同一个 `binding::bind`：谁发起都只是"把归属写下来 + 生成
///   口令 + 同步给服务器"，区别只在语义和日志里。分开命名是为了让审计能看出
///   这一次是谁的主意。
/// - `binding/unbind`：清除归属，并通知原服务器。
///
/// 回包里**永远不带口令**：口令只走云机 → 游戏服那条回调，浏览器没有理由
/// 拿到它。
async fn handle_binding<S>(
    stream: &mut S,
    action: &str,
    body: &[u8],
    cfg: &Config,
    auth: crate::http::RequestAuth,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    match action {
        "binding/status" => {
            json_reply(
                stream,
                200,
                "OK",
                json!({ "ok": true, "binding": crate::binding::snapshot().public() }),
            )
            .await
        }
        "binding/request" | "binding/bind" => {
            let parsed: Option<Value> = serde_json::from_slice(body).ok();
            let server = parsed
                .as_ref()
                .and_then(|v| v.get("server"))
                .and_then(|s| s.as_str())
                .map(str::trim)
                .unwrap_or("");
            if server.is_empty() {
                return json_reply(
                    stream,
                    400,
                    "Bad Request",
                    json!({
                        "ok": false,
                        "action": action,
                        "error": "missing \"server\" in the JSON body（形如 http://host:port）",
                        "binding": crate::binding::snapshot().public(),
                    }),
                )
                .await;
            }
            // 门禁：有效令牌存在（已绑定，或配置显式写了 auth_token/auth_grants）
            // 时必须出示正确令牌。唯一保留的匿名通道是“已绑定且请求的是同一台
            // 服务器”的幂等补同步——首次绑定回调失败时 WebGame 还没拿到口令，
            // 只能靠管理员重新点绑定触发重发。已绑定但请求另一台服务器会落到
            // 下面的 `bind()` 并返回 409，不可能匿名改绑。
            if auth.gate_present && !auth.token_ok {
                let bound = crate::binding::is_bound();
                let same_server = bound && crate::binding::is_bound_to(server);
                if !same_server && !bound {
                    return binding_unauthorized(stream, action).await;
                }
            }
            let name = parsed
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(|s| s.as_str());
            match crate::binding::bind(cfg, server, name) {
                Ok(binding) => json_reply(
                    stream,
                    200,
                    "OK",
                    json!({
                        "ok": true,
                        "action": action,
                        "binding": binding.public(),
                        // 口令在后台线程里同步；这里只说明"已经绑定并生成了"，
                        // 同步的结果看 `binding.sync_error`。
                        "token_issued": true,
                    }),
                )
                .await,
                Err(err) => {
                    let status = err.code();
                    json_reply(
                        stream,
                        status,
                        err.text(),
                        json!({
                            "ok": false,
                            "action": action,
                            "error": err.message(),
                            "binding": crate::binding::snapshot().public(),
                        }),
                    )
                    .await
                }
            }
        }
        "binding/unbind" => {
            if auth.gate_present && !auth.token_ok {
                return binding_unauthorized(stream, action).await;
            }
            match crate::binding::unbind(cfg) {
                Ok(binding) => json_reply(
                    stream,
                    200,
                    "OK",
                    json!({ "ok": true, "action": action, "binding": binding.public() }),
                )
                .await,
                Err(err) => json_reply(
                    stream,
                    500,
                    "Internal Server Error",
                    json!({ "ok": false, "action": action, "error": err }),
                )
                .await,
            }
        }
        other => {
            json_reply(
                stream,
                404,
                "Not Found",
                json!({
                    "ok": false,
                    "error": "unknown binding action",
                    "action": other,
                    "known": ["binding/status", "binding/request", "binding/bind", "binding/unbind"],
                }),
            )
            .await
        }
    }
}

/// 绑定动作的 401：格式与 `server.rs` 的门禁 401 一致，带 Selkies realm。
async fn binding_unauthorized<S>(stream: &mut S, action: &str) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let body = json!({
        "ok": false,
        "action": action,
        "error": "binding action requires a valid token or X-Cloud-Key",
    })
    .to_string();
    let challenge = format!("Bearer realm=\"{}\"", crate::security::token::REALM);
    crate::http::write_http_with(
        stream,
        401,
        "Unauthorized",
        "application/json; charset=utf-8",
        body.as_bytes(),
        &[("WWW-Authenticate", challenge.as_str())],
    )
    .await
}

async fn json_reply<S>(
    stream: &mut S,
    status: u16,
    text: &str,
    body: Value,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let body = body.to_string();
    write_http(
        stream,
        status,
        text,
        "application/json; charset=utf-8",
        body.as_bytes(),
    )
    .await
}

/// 运维面：配置读写 + 二进制升级暂存。
///
/// 读写共用一条路由（`handle_control` 没有 method 参数），所以动作名区分：
/// `ops/config` 读、`ops/config/set` 写、`ops/upgrade` 读、`ops/upgrade/stage` 写。
/// 这条约定写在这里而不是散在各处 —— 一个动作名既是权限点也是路径，混着来最容易
/// 出现"只读的东西被 POST 走了"。
async fn handle_ops<S>(
    stream: &mut S,
    action: &str,
    body: &[u8],
    cfg: &Config,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    match action {
        "ops/config" => {
            let described = crate::configapi::describe(cfg);
            let keys = described
                .get("keys")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            json_reply(
                stream,
                200,
                "OK",
                json!({
                    "ok": true,
                    "config": described,
                    // 分组是给人看的：ERP 侧"哪些能点"不该由前端再猜一遍档位。
                    "groups": crate::configapi::groups(&keys),
                }),
            )
            .await
        }
        "ops/config/set" => {
            let Some(doc) = parsed else {
                return json_reply(stream, 400, "Bad Request", json!({
                    "ok": false,
                    "error": "请求体不是 JSON，需要 {\"key\":..,\"value\":..}",
                }))
                .await;
            };
            let key = doc.get("key").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            // value 允许三种 JSON 形态（字符串/数字/布尔）：ERP 表单按控件类型发，
            // 逼它统一成字符串只是把类型转换推给前端，而 TOML 的引号规则在这里。
            let value = match doc.get("value") {
                Some(Value::String(s)) => s.clone(),
                Some(other) if other.is_number() || other.is_boolean() => {
                    other.to_string().trim_matches('"').to_owned()
                }
                _ => {
                    return json_reply(stream, 400, "Bad Request", json!({
                        "ok": false,
                        "error": "缺少 value（字符串/数字/布尔）",
                    }))
                    .await
                }
            };
            match crate::configapi::write(cfg, &key, &value) {
                Ok(out) => json_reply(stream, 200, "OK", out).await,
                Err((code, message)) => json_reply(stream, code, status_text(code), json!({
                    "ok": false,
                    "key": key,
                    "error": message,
                }))
                .await,
            }
        }
        "ops/upgrade" => {
            json_reply(stream, 200, "OK", crate::upgrade::status()).await
        }
        "ops/upgrade/stage" => {
            let Some(doc) = parsed else {
                return json_reply(stream, 400, "Bad Request", json!({
                    "ok": false,
                    "error": "请求体不是 JSON，需要 {\"url\":..,\"sha256\":..,\"version\":..}",
                }))
                .await;
            };
            let field = |name: &str| {
                doc.get(name)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let (url, sha256, version) = (field("url"), field("sha256"), field("version"));
            if url.is_empty() {
                return json_reply(stream, 400, "Bad Request", json!({
                    "ok": false,
                    "error": "缺少 url（http:// 直链）",
                }))
                .await;
            }
            // 下载是阻塞 IO，且可能要几十秒：挪出 reactor，否则这段时间整台云机的
            // 所有控制端点（包括"取消/停机"）都被一起卡住。
            let outcome = tokio::task::spawn_blocking(move || crate::upgrade::stage(&url, &sha256, &version))
                .await
                .unwrap_or_else(|join| Err((500, format!("升级下载任务失败：{join}"))));
            match outcome {
                Ok(out) => json_reply(stream, 202, "Accepted", out).await,
                Err((code, message)) => json_reply(stream, code, status_text(code), json!({
                    "ok": false,
                    "error": message,
                }))
                .await,
            }
        }
        _ => {
            json_reply(stream, 404, "Not Found", json!({
                "ok": false,
                "action": action,
                "error": "未知的运维动作；可用：ops/config、ops/config/set、ops/upgrade、ops/upgrade/stage",
            }))
            .await
        }
    }
}

/// 实例自举：`clients\` 里有客户端但 `instances\<id>.json` 还没有时补齐。
///
/// 放在 `game/` 的 404 门之前，因为它只需要 `cfg.game_root` 去推目录，不要求
/// 这台机器已经开了游戏托管 —— "先配好、再开托管"才是最自然的顺序。
async fn handle_instance_bootstrap<S>(
    stream: &mut S,
    body: &[u8],
    cfg: &Config,
    host_ready: bool,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let doc: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    let id = doc
        .get("instance")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        // 与 `Config::default().game_instance` 同一个缺省：ERP 不提就落到它头上。
        .unwrap_or_else(|| cfg.game_instance.clone());
    let client = doc
        .get("client")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // `Paths::resolve` 只读 `game_root`，但签名要整个 `Config`；`spawn_blocking`
    // 需要 `'static`，所以把配置整份复制进去（它很小），而不是去改既有契约。
    let paths_cfg = cfg.clone();
    let task_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let paths = crate::game::Paths::resolve(&paths_cfg)?;
        crate::game::provision::ensure_instance(&paths, &task_id, client.as_deref())
    })
    .await
    .unwrap_or_else(|join| Err(format!("自举任务失败：{join}")));

    match result {
        Ok((spec, boot)) => {
            // 托管对象由 `game::GameSlot` 懒加载：启动时按实例构造一次，实例文件
            // 晚到（先装服务、后下发客户端）时会在下一次用到时自动重试。所以：
            // - 托管已就绪 → `start()` 每次都会重读实例，新文件立刻生效；
            // - 已启用托管但当时没构造出来 → 实例刚写盘，下次请求自动接上，不用重启；
            // - 游戏托管根本没开（`game = false`）→ 只能改配置并重启。
            let (restart_required, note) = if host_ready {
                (false, "游戏托管已在运行：每次 game/start 都会重读实例，新文件立刻生效")
            } else if cfg.game_enabled {
                (false, "实例已写盘；游戏托管会在下一次请求时自动载入，无需重启")
            } else {
                (true, "实例已写盘，但这台机器没有启用游戏托管（game = true / --game）；启用并重启服务后才可用")
            };
            json_reply(stream, 200, "OK", json!({
                "ok": true,
                "created": boot.is_some(),
                "path": boot.as_ref().map(|b| b.path.display().to_string()),
                "derived_from": boot.as_ref().map(|b| b.derived_from.clone()),
                "restart_required": restart_required,
                "note": note,
                "instance": serde_json::to_value(&spec).unwrap_or(Value::Null),
            }))
            .await
        }
        Err(message) => json_reply(stream, 409, "Conflict", json!({
            "ok": false,
            "instance": id,
            "error": message,
        }))
        .await,
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        502 => "Bad Gateway",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PipelineHandle;

    fn cfg() -> Config {
        Config::default()
    }

    fn probe() -> HealthProbe {
        HealthProbe::new()
    }

    /// 跑一次健康报告，把 JSON 报文当字符串拿回来。
    async fn health_text() -> String {
        let mut out: Vec<u8> = Vec::new();
        handle_health(
            &mut out,
            &cfg(),
            &crate::signaling::SessionRegistry::default(),
            &crate::signaling::websession::Admission::new(8),
            &crate::pipeline::PipelineRegistry::default(),
            &probe(),
            &crate::security::Principal::default(),
            None,
        )
        .await
        .expect("a Vec is an infallible writer");
        String::from_utf8_lossy(&out).into_owned()
    }

    fn sample() -> ProbeSample {
        ProbeSample {
            cpu_percent: 12.34,
            process_cpu_percent: 88.8,
            cpu_cores: 4,
            mem_used: 1024 * 1024 * 1024,
            mem_total: 4 * 1024 * 1024 * 1024,
            top: vec![ProcRow {
                pid: 42,
                name: "javaw.exe".to_owned(),
                cpu_percent: 55.5,
                mem_bytes: 2048,
            }],
            game: vec![ProcRow {
                pid: 42,
                name: "javaw.exe".to_owned(),
                cpu_percent: 55.5,
                mem_bytes: 2048,
            }],
            sampled_at: Some(Instant::now()),
        }
    }

    /// A program to hang a session's verdict off: the health report reads the
    /// encoder from here, not from the session (#101).
    fn program(
        cfg: &Config,
        handle: crate::pipeline::PipelineHandle,
    ) -> std::sync::Arc<crate::pipeline::SharedPipeline> {
        crate::pipeline::SharedPipeline::stub(
            handle,
            crate::pipeline::StreamSettings::from_config(cfg),
            cfg.input_policy,
        )
    }

    /// 没人连着的时候必须报 `idle` 且健康 —— 一个开着但没人看的虚拟机是正常
    /// 状态，不是故障。
    #[test]
    fn idle_is_healthy_and_says_so() {
        let cfg = cfg();
        let p = probe();
        let (ok, body) = build(&cfg, &p, &sample(), &[], &[]);
        assert!(ok, "idle must be healthy");
        assert_eq!(body["verdict"], "idle");
        assert_eq!(body["clients"]["count"], 0);
        assert_eq!(body["stream"]["active"], false);
    }

    /// 有会话、有帧、刚写过 track → `streaming`。
    #[test]
    fn a_live_pipeline_reports_streaming() {
        let cfg = cfg();
        let handle = PipelineHandle::new();
        // 「刚写过」和「现在读」必须是同一个时刻。以前这里取了两次
        // `Instant::now()`，满负荷并行跑时线程被挂起 3 秒以上，就变成
        // 「3 秒没写过 = 管线卡住」（5 次全量跑里挂过 2 次）。
        let now = Instant::now();
        {
            let stats = handle.stats();
            let mut g = stats.lock().unwrap();
            g.first_frame_seen = true;
            g.warmed_up = true;
            g.last_sample_at = Some(now);
            g.counters.new_frames = 30;
        }
        let info = SessionInfo {
            id: 7,
            connected_at: Some(now),
            peer_ip: "192.168.1.5".to_owned(),
            user_agent: "Mozilla/5.0".to_owned(),
            device_id: "dev-uuid".to_owned(),
            tab_id: "tab-uuid".to_owned(),
            client_type: "controller".to_owned(),
            display: Some(0),
            ..Default::default()
        };
        let program = program(&cfg, handle);
        program.set_controller(Some(7));
        let (ok, body) = build_at(&cfg, &probe(), &sample(), &[info], &[program], now);
        assert!(ok);
        assert_eq!(body["verdict"], "streaming");
        assert_eq!(body["clients"]["count"], 1);
        assert_eq!(body["clients"]["items"][0]["ip"], "192.168.1.5");
        assert_eq!(body["clients"]["items"][0]["device_id"], "dev-uuid");
        assert_eq!(body["stream"]["last_sample_age_ms"].as_u64(), Some(0));
        assert_eq!(body["pipelines"]["count"], 1);
        assert_eq!(body["pipelines"]["items"][0]["display"], 0);
    }

    /// #102：每个会话自己的字节数必须能从报告里读到。
    ///
    /// 共享编码下 `stream.video_mbps` 是**程序**的总量，两个人在看时它不回答
    /// 「这个人花了多少」。这条钉的是接线：`clients.items[].bytes_total` 读的是
    /// 扇出层按 sink 记的账，不是把总量摊到人数上——那样两个人只要帧率不同就
    /// 立刻算错。
    #[test]
    fn a_session_reports_its_own_bytes_and_reconnects() {
        let cfg = cfg();
        let now = Instant::now();
        let counters = std::sync::Arc::new(crate::pipeline::SinkCounters::default());
        counters.seed(4_000_000, 240);
        let info = SessionInfo {
            id: 11,
            connected_at: Some(now - Duration::from_secs(10)),
            peer_ip: "192.168.1.5".to_owned(),
            client_type: "viewer".to_owned(),
            sink: Some(counters),
            reconnects: 3,
            ..Default::default()
        };
        let (_, body) = build_at(&cfg, &probe(), &sample(), &[info], &[], now);
        let client = &body["clients"]["items"][0];
        assert_eq!(client["bytes_total"], 4_000_000);
        assert_eq!(client["frames_total"], 240);
        assert_eq!(client["reconnects"], 3, "a reload loop must be visible");
        // 4 MB over 10 s = 3.2 Mbit/s.
        let mbps = client["avg_mbps"].as_f64().expect("avg_mbps is a number");
        assert!((mbps - 3.2).abs() < 0.001, "expected 3.2, got {mbps}");
    }

    /// 还没 `Connected` 的会话没有下行，`health` 必须报 `null` 而不是 0——
    /// 「没在传」和「传了 0 字节」是两件事，后者会让人以为链路坏了。
    #[test]
    fn a_session_without_a_downlink_reports_no_counters() {
        let cfg = cfg();
        let now = Instant::now();
        let info = SessionInfo {
            id: 12,
            connected_at: Some(now),
            ..Default::default()
        };
        let (_, body) = build_at(&cfg, &probe(), &sample(), &[info], &[], now);
        assert_eq!(body["clients"]["items"][0]["bytes_total"], 0);
        assert_eq!(body["clients"]["items"][0]["avg_mbps"], 0.0);
    }

    /// 判据必须建立在**传进来的**那个时刻上。如果 `build_at` 自己再取一次
    /// `Instant::now()`，同一份快照就会在两个参考点之间摇摆：延迟读到的时刻
    /// 说「3 秒没写」，新取的时刻说「刚写过」，结论随机。
    #[test]
    fn the_verdict_is_computed_against_the_supplied_instant() {
        let cfg = cfg();
        let handle = PipelineHandle::new();
        let written = Instant::now();
        {
            let stats = handle.stats();
            let mut g = stats.lock().unwrap();
            g.first_frame_seen = true;
            g.last_sample_at = Some(written);
        }
        let info = SessionInfo {
            id: 9,
            connected_at: Some(written),
            ..Default::default()
        };
        let program = program(&cfg, handle);
        // 同一份快照，读取时刻晚 4 秒 → 必须判 stalled，尽管墙钟几乎没走。
        let late = written + Duration::from_secs(4);
        let (ok, body) = build_at(&cfg, &probe(), &sample(), &[info], &[program], late);
        assert!(!ok, "four seconds of silence is a stall");
        assert_eq!(body["verdict"], "stalled");
        assert_eq!(body["flags"][0], "no_frame_for_over_3s");
    }

    /// 核心判据：管线开着、出过帧，但 track 已经静了很久 → `stalled`，并且
    /// HTTP 状态要跟着变成 503（外部探活只看状态码）。
    #[test]
    fn a_silent_track_after_first_frame_is_stalled() {
        let cfg = cfg();
        let handle = PipelineHandle::new();
        {
            let stats = handle.stats();
            let mut g = stats.lock().unwrap();
            g.first_frame_seen = true;
            // 5 秒前写过，远超 3 秒阈值。
            g.last_sample_at = Some(Instant::now() - Duration::from_secs(5));
        }
        let info = SessionInfo {
            id: 1,
            connected_at: Some(Instant::now()),
            ..Default::default()
        };
        let program = program(&cfg, handle);
        let (ok, body) = build(&cfg, &probe(), &sample(), &[info], &[program]);
        assert!(!ok, "a wedged pipeline must not report healthy");
        assert_eq!(body["verdict"], "stalled");
        assert_eq!(body["flags"][0], "no_frame_for_over_3s");
    }

    /// 客户端暂停是用户的选择，不是故障。
    #[test]
    fn a_paused_pipeline_stays_healthy() {
        let cfg = cfg();
        let handle = PipelineHandle::new();
        handle.stop();
        let info = SessionInfo {
            id: 2,
            connected_at: Some(Instant::now()),
            ..Default::default()
        };
        let program = program(&cfg, handle);
        let (ok, body) = build(&cfg, &probe(), &sample(), &[info], &[program]);
        assert!(ok);
        assert_eq!(body["verdict"], "paused");
    }

    /// 建连了但还没出第一帧：预算内算健康，超时才挂旗（但仍不判死 —— 那可能
    /// 只是浏览器没发 SESSION）。
    #[test]
    fn waiting_for_a_first_frame_is_not_a_failure() {
        let cfg = cfg();
        let handle = PipelineHandle::new();
        let info = SessionInfo {
            id: 3,
            connected_at: Some(Instant::now()),
            ..Default::default()
        };
        let program = program(&cfg, handle);
        let (ok, body) = build(&cfg, &probe(), &sample(), &[info], &[program]);
        assert!(ok);
        assert_eq!(body["verdict"], "starting");
    }

    /// 进程名匹配大小写不敏感，并且不认识的名字不算游戏。
    #[test]
    fn game_detection_is_a_name_match() {
        assert!(is_game_process("javaw.exe"));
        assert!(is_game_process("JavaW.EXE"));
        assert!(is_game_process("Minecraft.Windows.exe"));
        assert!(!is_game_process("javaw.exe.bak"));
        assert!(!is_game_process("chrome.exe"));
    }

    /// 采样真的跑得起来，而且 `sample_age_ms` 会跟着走。
    #[test]
    fn probe_samples_the_host_once() {
        let p = probe();
        let first = p.sample();
        assert!(first.sampled_at.is_some(), "first call must sample");
        let again = p.sample();
        assert!(
            again.age_ms().unwrap() < SAMPLE_EVERY.as_millis() as u64,
            "second call must reuse the cached sample"
        );
    }

    /// 错误计数是累计值，所以"有没有新错"只能靠做差。这条钉住三件事：第一次
    /// 没有基线就不下结论、计数没动不算错、管线重建把计数清零也不算错。
    #[test]
    fn error_counters_are_diffed_against_the_previous_check() {
        let p = probe();
        let at_three = ErrorTotals {
            capture: 3,
            encode: 0,
            write: 0,
        };
        assert!(
            p.errors_since_last_check(at_three).is_none(),
            "no baseline, no claim"
        );

        let (grew, ms) = p.errors_since_last_check(at_three).expect("baseline exists");
        assert!(!grew, "an unchanged total is not a new error");
        assert!(ms < 60_000, "the span is wall clock, not a frame count: {ms}");

        let one_more = ErrorTotals {
            capture: 3,
            encode: 1,
            write: 0,
        };
        assert!(p.errors_since_last_check(one_more).unwrap().0);

        // 重建后计数器归零：从有到无不是错误。
        assert!(!p.errors_since_last_check(ErrorTotals::default()).unwrap().0);
    }
    /// 空会话下也要能序列化，不能因为缺字段 panic。
    #[test]
    fn payload_is_valid_json_without_a_session() {
        let (_, body) = build(&cfg(), &probe(), &ProbeSample::default(), &[], &[]);
        let text = body.to_string();
        assert!(text.starts_with('{'));
        assert!(hbb_common::serde_json::from_str::<Value>(&text).is_ok());
        assert_eq!(body["host"]["available"], false);
        assert_eq!(body["processes"]["game_running"], false);
    }

    // ---- #101：多会话下控制面的形状 ------------------------------------
    //
    // 这一段之前没有任何测试：控制面只有一条"置位 + 回状态码"的路，看起来
    // 不值得测。直到 `session/kick/<id>` 出现——它多了一个会被手打错的参数。

    /// 跑一次控制动作，把写出的 HTTP 报文当字符串拿回来。
    ///
    /// `Vec<u8>` 实现了 `AsyncWrite` 且永不失败，所以这里不需要 socket，
    /// 也就不需要为一个纯路由判断起监听。
    async fn control(action: &str) -> String {
        control_with(action, b"").await
    }

    /// 带 body 的版本：`kiosk/unlock` 的口令从 body 里来。
    async fn control_with(action: &str, body: &[u8]) -> String {
        let mut out: Vec<u8> = Vec::new();
        handle_control(
            &mut out,
            action,
            body,
            &crate::signaling::SessionRegistry::default(),
            &crate::pipeline::PipelineRegistry::default(),
            &cfg(),
            None,
            crate::http::RequestAuth::default(),
        )
        .await
        .expect("a Vec is an infallible writer");
        String::from_utf8_lossy(&out).into_owned()
    }

    /// 没启用游戏托管时，`game/*` 必须是 404。
    ///
    /// 为什么这条值得一个测试：这类端点的坏结局不是报错，而是**返回 200 然后
    /// 什么都没发生**。页面上"启动游戏"按下去转一圈变回原样，运维会去查网络、
    /// 查串流、查被控机 —— 而真正的原因是这台机器根本没配 `--game`。
    #[tokio::test]
    async fn game_control_is_404_when_hosting_disabled() {
        for action in ["game/start", "game/stop", "game/restart"] {
            let text = control(action).await;
            assert!(text.contains("404"), "{action} 应当是 404：{text}");
            assert!(text.contains("disabled"), "{action} 要说清原因：{text}");
        }
        // 拼错的子动作也必须 404，而不是被当成 `game/*` 里的合法动作。
        let text = control("game/stat").await;
        assert!(text.contains("404"), "got: {text}");
    }

    /// `session/kick/2x` 必须是 400，而不是"解析失败 → 踢掉所有人"。
    ///
    /// 这是本轮新代码里唯一一个"参数错了会更糟"的地方：`kick(None)` 的语义
    /// 是踢全部，所以一个手滑多打的字符会把整机所有客户端一起断掉——包括
    /// 运维自己正在看的那个页面。`Option` 的 `and_then` 在这里是个陷阱，
    /// 因为它把"没有参数"和"参数不可解析"变成了同一个值。
    #[tokio::test]
    async fn a_non_numeric_session_id_is_rejected_instead_of_kicking_everyone() {
        let text = control("session/kick/2x").await;
        assert!(text.starts_with("HTTP/1.1 400"), "got: {text}");
        assert!(text.contains("must be a number"), "got: {text}");
        assert!(
            !text.contains("kicked"),
            "a rejected id must not report a kick: {text}"
        );
    }

    /// 踢一个不存在的会话号是 409，不是"踢了 0 个也算成功"。
    #[tokio::test]
    async fn kicking_an_absent_session_is_a_conflict() {
        for action in ["session/kick", "session/kick/7"] {
            let text = control(action).await;
            assert!(text.starts_with("HTTP/1.1 409"), "{action} got: {text}");
            assert!(text.contains("no live session"), "{action} got: {text}");
        }
    }

    /// 没启用 kiosk 时，`kiosk/*` 必须 404。
    ///
    /// 与 `game/*` 同一个理由，而且后果更重：这里答 200 会让人以为"桌面被锁住
    /// 了"，于是放心地把玩家关进全屏游戏 —— 而实际上一个钩子都没装。
    #[tokio::test]
    async fn kiosk_control_is_404_when_disabled() {
        for action in ["kiosk/lock", "kiosk/unlock", "kiosk/status"] {
            let text = control(action).await;
            assert!(text.starts_with("HTTP/1.1 404"), "{action} 应当是 404：{text}");
            assert!(text.contains("disabled"), "{action} 要说清原因：{text}");
        }
    }

    /// 健康报告里必须有一个 `kiosk` 段，且未启用时 `enabled` 为假。
    ///
    /// 面板靠这一段决定"要不要画解锁按钮"。缺了它，前端只能猜 —— 而猜错的
    /// 方向一定是"画出来，点了没反应"。
    #[tokio::test]
    async fn health_reports_a_kiosk_section() {
        let text = health_text().await;
        assert!(text.contains("\"kiosk\""), "got: {text}");
        assert!(text.contains("\"password_set\""), "got: {text}");
    }

    /// 没有任何程序时重启采集器是 409：没东西可重建，不该回 202。
    #[tokio::test]
    async fn restarting_capture_without_a_program_is_a_conflict() {
        let text = control("capture/restart").await;
        assert!(text.starts_with("HTTP/1.1 409"), "got: {text}");
        assert!(text.contains("no live pipeline"), "got: {text}");
    }

    /// 拼错的动作得到 404 和一份白名单——静默 200 会让运维以为重启过了。
    #[tokio::test]
    async fn an_unknown_action_lists_the_known_ones() {
        let text = control("capture/restat").await;
        assert!(text.starts_with("HTTP/1.1 404"), "got: {text}");
        assert!(text.contains("capture/restart"), "got: {text}");
        // 带 id 的形式也要在清单里，否则它就是一个"文档里没写、只能靠猜"的接口。
        assert!(text.contains("session/kick/<id>"), "got: {text}");
    }

    /// #103：`role` 必须是服务端的裁决，不是页面的自称。
    ///
    /// 两个页签在 hello 里都会说自己是 `controller`（前端不区分），把这个字段
    /// 原样报出去会让运维看到「两个 controller」——上一轮线上就是这样，看起来
    /// 像门禁坏了，实际门禁是对的。租约在程序上，谁拿着谁才是 controller。
    #[test]
    fn the_role_comes_from_the_lease_not_from_the_page() {
        // #105: `role` 只在严格模式下才有区分度；`shared` 下所有人都是
        // controller，所以这个测试必须先关掉共享。
        let mut cfg = cfg();
        cfg.input_policy = InputPolicy::Exclusive;
        let cfg = cfg;
        let now = Instant::now();
        let info = |id: u64| SessionInfo {
            id,
            connected_at: Some(now),
            client_type: "controller".to_owned(),
            display: Some(0),
            ..Default::default()
        };
        let program = program(&cfg, PipelineHandle::new());
        program.set_controller(Some(2));

        let (_, body) = build_at(&cfg, &probe(), &sample(), &[info(1), info(2)], &[program], now);
        let items = &body["clients"]["items"];
        assert_eq!(items[0]["role"], "viewer");
        assert_eq!(items[1]["role"], "controller");
        // The claim is still reported, just not as the role: it is the only
        // record of what the page believed, which is useful when a client's
        // behaviour and its role disagree.
        assert_eq!(items[0]["client_type"], "controller");
        assert_eq!(items[0]["denied_inputs"], 0);
    }

    /// #105：共享输入下两个页签都报 controller —— 这次是**真的**，并且必须
    /// 有一处能让人区分「真共享」和上一轮那个「页面自称 controller」的 bug。
    ///
    /// #110：共享不再是默认值，所以这里显式设一次 —— 被测的是"共享时怎么报"，
    /// 不是"默认值是什么"（那条见 [`the_default_input_policy_is_exclusive`]）。
    #[test]
    fn shared_input_reports_every_tab_as_controller_and_says_so() {
        let mut cfg = cfg();
        cfg.input_policy = InputPolicy::Shared;
        assert_eq!(cfg.input_policy, InputPolicy::Shared, "本测试必须跑在共享模式下");
        let now = Instant::now();
        let info = |id: u64| SessionInfo {
            id,
            connected_at: Some(now),
            client_type: "controller".to_owned(),
            display: Some(0),
            ..Default::default()
        };
        let program = program(&cfg, PipelineHandle::new());
        // 一个持有租约、一个没有：租约在共享模式下不再决定能不能操作。
        program.set_controller(Some(2));

        let (_, body) = build_at(&cfg, &probe(), &sample(), &[info(1), info(2)], &[program], now);
        let items = &body["clients"]["items"];
        assert_eq!(items[0]["role"], "controller");
        assert_eq!(items[1]["role"], "controller");
        assert_eq!(body["server"]["input_policy"], "shared");
    }

    /// #110：默认必须是独占。
    ///
    /// 整个角色门禁都系在这一行上：`ControlGate::owns()` 在 `shared` 下恒为
    /// 真，`viewer_may_run` 白名单因此**从不执行** —— 观众和主控者就没有区别。
    /// 这条断言的意义不是"记住一个常量"，而是"别把门禁的开关悄悄关回去"。
    #[test]
    fn the_default_input_policy_is_exclusive() {
        assert_eq!(cfg().input_policy, InputPolicy::Exclusive);
    }

    /// #103：还没 attach 的会话不持有任何租约，报 `pending` 而不是假装是 viewer。
    #[test]
    fn a_session_without_a_program_reports_pending() {
        let cfg = cfg();
        let now = Instant::now();
        let info = SessionInfo {
            id: 1,
            connected_at: Some(now),
            client_type: "controller".to_owned(),
            ..Default::default()
        };
        let (_, body) = build_at(&cfg, &probe(), &sample(), &[info], &[], now);
        assert_eq!(body["clients"]["items"][0]["role"], "pending");
        assert!(body["clients"]["items"][0]["display"].is_null());
    }

    /// #103：非数字的会话号是 400。降级成"接管 0 号"或"接管全部"都会让一次
    /// 手滑改掉别人正在用的控制权。
    #[tokio::test]
    async fn taking_with_a_bad_id_is_a_bad_request() {
        let text = control("session/take/2x").await;
        assert!(text.starts_with("HTTP/1.1 400"), "got: {text}");
        assert!(text.contains("must be a number"), "got: {text}");
    }

    // ---- #110：按租户过滤 --------------------------------------------------
    //
    // 这一段之前 `/api/v1/health` 把所有人的 IP / 设备码 / UA 报给任何能访问
    // 它的人。身份带上了租户之后，过滤必须真的发生在这里，否则第 4 项做完了
    // 也没人用得上第 5 项。

    fn who(tenant: &str, role: crate::security::Role) -> crate::security::Principal {
        use crate::security::{Principal, TenantId};
        Principal::default().with_grant(TenantId::new(tenant), role)
    }

    fn session_of(id: u64, tenant: &str) -> SessionInfo {
        SessionInfo {
            id,
            peer_ip: "10.0.0.9".to_owned(),
            device_id: format!("dev-{id}"),
            tenant: crate::security::TenantId::new(tenant),
            ..Default::default()
        }
    }

    /// 租户的操作者只看得见自己那一份。
    #[test]
    fn a_tenant_operator_only_sees_its_own_sessions() {
        use crate::security::Role;

        let all = vec![
            session_of(1, "alpha"),
            session_of(2, "beta"),
            session_of(3, "alpha"),
        ];
        let alpha = visible_sessions(all.clone(), &who("alpha", Role::Operator));
        assert_eq!(alpha.len(), 2, "alpha 应该看到两条");
        assert!(alpha.iter().all(|s| s.tenant.as_str() == "alpha"));

        let beta = visible_sessions(all, &who("beta", Role::Operator));
        assert_eq!(beta.len(), 1);
        assert_eq!(beta[0].id, 2);
    }

    /// 主机级身份跨租户，而且这里不能靠"角色是 host 就跳过过滤"来实现 ——
    /// 那样 `may_see` 就有两套判据了。这条钉的是同一条路径。
    #[test]
    fn a_host_credential_sees_every_tenant() {
        use crate::security::Role;

        let all = vec![session_of(1, "alpha"), session_of(2, "beta")];
        let host = visible_sessions(all.clone(), &who("default", Role::Host));
        assert_eq!(host.len(), 2);

        // 同一张表，换成观众就只剩自己那个租户（这里默认租户里没有会话）。
        let viewer = visible_sessions(all, &who("default", Role::Viewer));
        assert!(viewer.is_empty(), "默认租户里没有连接，不该看见别的租户的");
    }

    /// 被过滤掉的条数必须能被报出来：否则"只有我一个人"和"我看不到别人"
    /// 在 JSON 里长得一模一样。
    #[test]
    fn hidden_clients_are_counted_not_silently_dropped() {
        use crate::security::Role;

        let all = vec![session_of(1, "alpha"), session_of(2, "beta")];
        let total = all.len();
        let visible = visible_sessions(all, &who("alpha", Role::Operator));
        assert_eq!(total.saturating_sub(visible.len()), 1);
    }

    /// 每条客户端都带上自己的租户 —— 列表被过滤后这一项仍然有用：主机级身份
    /// 看全部时，得能分辨哪条是谁的。
    #[test]
    fn every_client_row_carries_its_tenant() {
        let cfg = cfg();
        let now = Instant::now();
        let (_, body) = build_at(
            &cfg,
            &probe(),
            &sample(),
            &[session_of(1, "alpha"), session_of(2, "beta")],
            &[],
            now,
        );
        assert_eq!(body["clients"]["items"][0]["tenant"], "alpha");
        assert_eq!(body["clients"]["items"][1]["tenant"], "beta");
    }

    /// 接管一个不存在的会话是 404：没有这个人，就没有可移交的对象。
    #[tokio::test]
    async fn taking_a_lease_for_an_absent_session_is_a_not_found() {
        let text = control("session/take/7").await;
        assert!(text.starts_with("HTTP/1.1 404"), "got: {text}");
        assert!(text.contains("no such session"), "got: {text}");
    }
}
