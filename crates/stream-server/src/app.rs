//! 装配层：按固定顺序把各领域模块串成一个可服务的进程。
//!
//! 启动顺序（design 7.2 -> 3.1 -> 6.1-6.5 -> 5.2/5.3 -> 4.3）：
//!
//! 1. 解析命令行，初始化文件日志。
//! 2. (#35) 绑监听：纯 HTTP、httparse 解析、`/api/<app>/signaling/` 上升级
//!    tungstenite。#37 之后 TLS 包住接到的流。
//! 3. (#34) 建媒体会话：SettingEngine、VP8 track、两条 DataChannel、
//!    信令线路上的 offer/answer/ICE。
//! 4. (#36) 启动受门的采集/编码循环，把 Samples 写进 track；周期性把主机与
//!    进程统计发到控制通道。
//!
//! 这个模块是唯一允许"知道所有人"的地方。把启动顺序写成一串语句而不是拆成
//! 若干 `setup_*()`，是因为顺序本身是契约：鉴权策略必须在 bind 之前装好、
//! 硬件探测必须在 bind 之前跑完、默认录音设备必须在采集线程起来之前切好。
//! 拆成函数会让这些相邻性变得不可见，后来者插一行就可能破坏它。

use std::sync::Arc;

use crate::{config, configfile, dispatch, game, http, kiosk, pipeline, platform, security};

/// Stage1 日志过滤器。压低嘈杂的传输内部，同时保留 webrtc ICE 的收集错误可见
/// （hbb_common init_log:455 的写法）。
const LOG_FILTER: &str = "info,rustls=warn,tungstenite=warn,webrtc-sctp=warn,webrtc=warn,webrtc_ice::agent::agent_internal=error,webrtc::peer_connection=error";

/// 初始化 flexi_logger。Stage1 写到工作目录下的 `logs\stream-server.log`；
/// 轮转/保龄/大小清理按 design 9.2 #5 推到 stage4。返回的 handle 挂在任务
/// 局部根上，使其生命周期覆盖整个进程。
fn init_logger(
    cfg: &config::Config,
) -> anyhow::Result<Option<hbb_common::flexi_logger::LoggerHandle>> {
    use hbb_common::flexi_logger::{FileSpec, Logger, WriteMode};

    let logger = if let Some(log_file) = &cfg.log_file {
        // try_from 保持固定文件名（不加启动时间戳后缀），按 design 9.2 #5：
        // logs\stream-server.log，轮转/追加语义属于 stage4。
        let spec = FileSpec::try_from(log_file.to_owned())?;
        if let Some(parent) = log_file.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }
        Logger::try_with_str(LOG_FILTER)?
            .log_to_file(spec)
            .write_mode(WriteMode::Direct)
            .start()?
    } else {
        Logger::try_with_str(LOG_FILTER)?
            .log_to_stderr()
            .write_mode(WriteMode::Direct)
            .start()?
    };

    Ok(Some(logger))
}

/// 进程主体。由 `main.rs` 在 `#[tokio::main]` 之后调用。
///
/// 返回 `Err` 只用于"启动即失败"的情形（端口被占、日志文件不可写、策略拒绝
/// 启动）；运行期的失败都在 `http::serve` 内部消化并记日志，不往上抛 —— 一个
/// 已经在为用户服务的进程不该因为某个会话出错就退出。
pub async fn run() -> anyhow::Result<()> {
    // `--ops` 必须**早于**配置解析，而且早于下面那句 timeBeginPeriod：
    //
    // 1. 早于配置解析：最需要回滚的时刻，常常是配置文件刚被改坏的那一刻。让
    //    "用来救命的那条命令"和"把机器搞坏的那份配置"死在同一个 `exit(2)` 上，
    //    等于把唯一的恢复入口也一起锁掉。
    // 2. 早于任何启动动作：它是一次性动作，不该调高定时器精度、不该绑端口。
    //
    // 参数直接从原始命令行读：`Config` 里没有 `--ops`，也不该有 —— 一次性动作
    // 不进配置文件，这条规则在 `configfile` 的模块文档里已经写死了。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // 三个一次性动作，全部早于配置解析，顺序按"最不可能互相干扰"排：
    //
    //   --version  只回答"我是谁"，不读不写任何东西。
    //   --ops      快照/回滚/校验 —— 配置坏了也要能用。
    //   --update   检查/覆盖/验版本 —— 它要问包里那份 exe 的版本，靠的正是
    //              `--version`，所以那个分支必须在，而且不能依赖配置。
    //
    // 共同点：它们都不会走到下面任何一行启动动作（调高定时器精度、绑端口、
    // 切默认录音设备）。"一次性动作"这四个字在这里是字面意思。
    if let Some(code) = crate::version::try_run(&argv) {
        std::process::exit(code);
    }
    if let Some(code) = crate::ops::try_run(&argv) {
        // 用 exit 而不是 return：这条路径上不该再有任何退出清理被"顺手"引进来
        // （默认录音设备还原之类），它没碰过那些状态。
        std::process::exit(code);
    }
    if let Some(code) = crate::update::try_run(&argv) {
        std::process::exit(code);
    }
    // `--diagnose`：九节现场取证。放在这里而不是更早，是因为它要读配置
    // （端口从 `stream-config.toml` 来）—— 但它**不**经过 `Config::parse`：
    // 配置坏了的时候正是最需要诊断的时候，让诊断死在配置解析上等于白写。
    if let Some(code) = crate::diagnose::try_run(&argv) {
        std::process::exit(code);
    }
    // `--selfcheck`：只回 PASS/WARN/FAIL 与"谁该补"。和 `--diagnose` 一样要读配置、
    // 但**不**经过 `Config::parse` —— 它最该被调用的时刻（刚装完 / 配置刚改坏）
    // 正是 `parse` 会 `exit(2)` 的时刻。
    if let Some(code) = crate::selfcheck::try_run(&argv) {
        std::process::exit(code);
    }
    // `--probe` 必须排在 `--run` 前面：展开 `--run` 时会 spawn 一个探测进程，
    // 而那个进程进来的参数就是 `--probe ...`。两者不会同时出现在一条命令行上，
    // 但这个顺序让“探测进程自己再去展开一次 --run”这种事不可能发生。
    if let Some(code) = crate::run::probe_try_run(&argv) {
        std::process::exit(code);
    }

    // `--run`：把“整包分发的目录布局”展开成一张普通命令行（见 `run.rs`）。
    //
    // 位置是刻意的：晚于上面三个一次性动作（它们更该赢 —— `--version` 和
    // `--run` 一起敲时，人想看的是版本，不是把服务起来），早于下面的配置解析
    // （展开出来的那串参数里就有 `--config`，`Config::parse` 的第一遍扫描要能
    // 看到它）。
    let argv = crate::run::expand_if_requested(argv);

    // #65: Windows 默认定时器粒度（~15.6 ms）会让 beat 的 `sleep` 超调，即使
    // beat 是 5.8 ms，循环也会被压到 ~57 Hz。一毫秒的粒度让 settle sleep 落在
    // 目标上。从 Windows 10 起这个请求的作用域限于本进程。
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Media::timeBeginPeriod(1);
    }
    // 配置错误停在这里，并用**退出码 2** 与运行期失败（端口被占、日志不可写）
    // 区分开：前者的唯一办法是人改文件，看门狗把机器重启一万次也不会好；后者
    // 值得重试。此刻日志还没初始化，所以只能用 eprintln —— 而这句就是用户能
    // 看到的全部，它必须自己说清是哪一份文件、哪一行。
    let mut cfg = match config::Config::parse(argv) {
        Ok(cfg) => Arc::new(cfg),
        Err(err) => {
            // GUI 子系统下 stderr 指向 NUL（见 `boot` 模块），所以这句话通常会
            // 消失 —— 而配置错误恰恰是唯一必须有一个人看到的东西。`--run`
            // 启动时同时写一份进 `logs\watchdog.log`，那是那台机器上仅存的线索。
            eprintln!("config error: {err}");
            if crate::run::launched_by_run() {
                if let Some(root) = crate::run::root() {
                    crate::run::note(&root, &format!("config error: {err}"));
                }
            }
            std::process::exit(2);
        }
    };

    // 一次性动作：把生效配置打出来就退出。放在日志初始化之前是有意的 ——
    // 这段输出会被可视化配置界面或 shell 直接读走，混进一行 `[INFO]` 就解析不了。
    if let Some(format) = cfg.print_config.as_deref() {
        // 来源走 stderr：stdout 必须是**纯配置**，否则"打印出来存成
        // config.toml 再读回来"就不是逐字节相同，回环承诺会破。
        match cfg.config_source.as_deref() {
            Some(path) => eprintln!("# source: {}", path.display()),
            None => eprintln!("# source: none (defaults + command line)"),
        }
        match configfile::render(&cfg, format) {
            Ok(text) => {
                print!("{text}");
                if !text.ends_with('\n') {
                    println!();
                }
            }
            Err(err) => {
                eprintln!("config error: {err}");
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    // 一次性动作：把游戏实例与启动命令行打出来就退出。与 `--print-config`
    // 放在一起、同一个理由 —— 输出是给人和脚本读的，此时日志还没初始化。
    if cfg.print_game {
        match game::report(&cfg) {
            Ok(text) => print!("{text}"),
            Err(err) => {
                eprintln!("game error: {err}");
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    // 一次性动作：这台机器上有哪些 JRE、会选哪一个。与 `--print-game` 同一个位置、
    // 同一个理由（输出给人和脚本读，此时日志还没初始化）。
    if cfg.print_java {
        match game::report_java(&cfg) {
            Ok(text) => print!("{text}"),
            Err(err) => {
                eprintln!("game error: {err}");
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    // 一次性动作：从 stdin 读一行口令，打印哈希。
    //
    // 从 stdin 而不是参数，是这三处共同的考虑：shell 历史、进程列表（`ps`/
    // 任务管理器）、计划任务的 XML —— 都不该出现口令原文。用法是
    // `echo 我的口令 | stream-server.exe --kiosk-hash`。
    if cfg.kiosk_hash {
        use std::io::BufRead;
        let plain = match cfg.kiosk_hash_plain.clone() {
            Some(v) => v,
            None => {
                let mut line = String::new();
                if let Err(err) = std::io::stdin().lock().read_line(&mut line) {
                    eprintln!("kiosk error: 读标准输入失败：{err}");
                    std::process::exit(2);
                }
                line.trim_end_matches(['\r', '\n']).to_owned()
            }
        };
        if plain.is_empty() {
            eprintln!(
                "kiosk error: 口令是空的；用法 `--kiosk-hash <口令>` 或 `echo <口令> | stream-server.exe --kiosk-hash`"
            );
            std::process::exit(2);
        }
        // 纯 ASCII 输出：这一行会被复制粘贴进 `kiosk_password`。
        println!("{}", kiosk::hash_password(&plain));
        return Ok(());
    }

    // 救命通道：解除本机的输入锁定，然后立刻退出。
    //
    // 两条路一起走，因为"服务还在不在"决定了哪条才会生效：
    //   * 服务在跑 → `SetEvent` 让它的钩子线程自己 disarm（钩子必须由装它的
    //     那个进程卸载，外部动不了）；
    //   * 服务不在 → 直接按还原记录把注册表还回去。
    // 两边都是幂等的，同时做不会互相打架。
    if cfg.unlock {
        let signaled = kiosk::signal_disarm(&cfg);
        let file = kiosk::state_path(&cfg);
        let restored = kiosk::policy::restore(&file).unwrap_or_else(|err| {
            eprintln!("kiosk: 还原注册表策略失败：{err}");
            0
        });
        // 纯 ASCII：这条命令的典型用法是 `ssh host "stream-server.exe --unlock"`
        // 再回显，中文在那里必然是乱码。
        println!("UNLOCK signaled={signaled} restored={restored}");
        return Ok(());
    }

    // 一键卸载：把上次遗留的默认录音设备还回去，然后立刻退出。
    //
    // 必须放在所有启动动作之前：这个模式不该绑端口、不该开日志、不该碰采集，
    // 它只是"欠系统的那一次还原"。用 println 而不是 log::info —— 此刻日志还没
    // 初始化，而且调用方（uninstall.cmd）下一步就要删掉整个目录，结果只能从
    // 标准输出读走。
    if cfg.restore_mic {
        let state = cfg
            .log_file
            .as_ref()
            .and_then(|p| p.parent())
            .map(|dir| dir.join("mic-default.json"));
        // 先把"我起来了"打出来：调用方是 uninstall.cmd，它把 stdout 重定向到
        // 临时文件再逐行回显。没有这一行时，"exe 根本没跑起来"（杀软扫描、
        // 文件被锁）和"跑起来了但卡在 COM 里"在窗口上长得一模一样。
        println!("MICRESTORE begin");
        // 在独立线程里做、主线程最多等 5 秒，而不是直接调用：SetDefaultEndpoint
        // 走的是未文档化的 IPolicyConfig，在音频服务换状态、设备被独占或第三方
        // 驱动栈上会长时间不返回。卸载脚本正等着这一行返回才继续，卡死在这里
        // 会让整个卸载停在"还原录音设备"，连文件都删不掉 —— 那恰恰是这个脚本
        // 最不该出现的结局。超时就带着记录文件退出，脚本据此提示手工改回。
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(platform::default_mic::restore_pending(state.as_deref()));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Some(status)) => {
                // 纯 ASCII 是有意的：这几行会被 uninstall.cmd 重定向再 echo 回
                // 一个 GBK 控制台，中文那里必然是乱码。人要读的说明由脚本用
                // 英文写，这里只报事实。
                println!(
                    "MICRESTORE restored | {}/{} roles",
                    status.restored_roles, status.total_roles
                );
                if !status.previous.is_empty() {
                    println!("MICRESTORE not-restored | {}", status.previous.join(", "));
                }
            }
            Ok(None) => println!("MICRESTORE nothing-to-do"),
            Err(_) => {
                println!("MICRESTORE timeout | no answer after 5 s, giving up");
                // 账本留着：调用方会把它备份出去，用户还有据可查。
                std::process::exit(3);
            }
        }
        return Ok(());
    }
    // HDR 重复帧是 DXGI 的概念，Linux（X11）没有这条路径，M2 接 X11 采集时再看。
    #[cfg(windows)]
    if cfg.no_hdr {
        scrap::dxgi::hdr::UNAVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(windows))]
    if cfg.no_hdr {
        log::info!("--no-hdr 在 Linux 上无意义（没有 DXGI HDR 路径）");
    }
    let _logger = init_logger(&cfg)?;

    // 启动事实只能记在 logger 起来之后。`--no-hdr` 那句原本写在上面，
    // 而那时 logger 还不存在，于是它从来没写进过任何文件 —— 顺手修掉。
    if cfg.no_hdr {
        log::info!("HDR duplication disabled by --no-hdr (VMware SVGA fallback)");
    }
    // 启动时刻先钉住：`restart_required()` 拿它当基准，晚一步就会被摇到
    // "配置已生效"那一边（见 `binding::mark_started`）。
    crate::binding::mark_started();
    // "配置从哪来"必须留下一条：之后每一次"我改了为什么没生效"，
    // 答案不是这一行（就是那份文件），就是这一行不存在（根本没有文件）。
    match cfg.config_source.as_deref() {
        Some(path) => log::info!("config: loaded {}", path.display()),
        None => log::info!("config: no config.toml found, using defaults + command line"),
    }

    // 升级换面：**必须在任何端口绑定/任务自愈之前**，也就是在"这台机器开始
    // 对外服务"之前把文件换好。
    //
    // 之所以放在 logger 之后而不是更早：换面的结果（成功、回滚、校验失败）是
    // 事后唯一能查的线索，而那时 logger 还不存在。放在这里，日志一定留得下。
    // 换面只改磁盘上的 exe，本进程继续跑旧 image —— 所以这一步对正在启动的
    // 这次会话完全无害，重不重启由运维决定（见 `upgrade` 模块文档）。
    if let Some(note) = crate::upgrade::apply_pending() {
        log::warn!("upgrade: {note}");
    }

    // Linux 显示服务器：先查环境，再决定"用外面那个 / 自己起一个 / 报不合格"。
    //
    // 放在 logger 之后、任何采集开始之前：判断要用 `xrandr` / `xdpyinfo` 的输出，
    // 而这些结论必须能落进日志（"为什么这台机器上指针会偏"的答案就在这里）。
    // Windows 上没有这一段：那边的显示模式是操作系统原生能力。
    #[cfg(not(windows))]
    {
        use crate::platform::xvfb::StartupDisplay;
        let want = (cfg.width.max(64), cfg.height.max(64));
        // 显示号落在日志目录里：下次启动先试它，而不是"按 socket 文件挑个空的"。
        let state = cfg
            .log_file
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf());
        match crate::platform::xvfb::ensure_session(
            want.0,
            want.1,
            cfg.fps.max(1),
            state.as_deref(),
        ) {
            StartupDisplay::Existing(cap) => {
                log::info!("display: {}（合格，桌面按客户端尺寸真改）", cap.summary());
                crate::dispatch::display::remember_original();
            }
            StartupDisplay::Started(session) => {
                if session.reused() {
                    log::info!("display: 复用 {}", session.describe());
                } else {
                    log::info!("display: 自起 {}", session.describe());
                }
                crate::dispatch::display::remember_original();
            }
            StartupDisplay::Unusable(cap, bin) => {
                // 外面起的服务器不合格，但杀它会连带杀掉别人的桌面会话：只报，不换。
                log::warn!("display: {}（不合格）", cap.summary());
                log::warn!(
                    "display: 带补丁的 Xvfb 已备好：{}；换用它的方式：停用当前 X server，\
                     让 stream-server 以空 DISPLAY 启动，或把 CLOUD_STREAM_XVFB 指向它",
                    bin.display()
                );
            }
            StartupDisplay::None(reason) => {
                log::warn!("display: 没有可用的 X server（{reason}）；采集会打不开，指针映射也无从谈起");
            }
        }
    }

    // 输入锁定：启动即接管。
    //
    // 这里做三件事，且顺序重要：
    // 1. **无条件**检查上一轮的残留 —— 上一版进程可能是被 `taskkill /F` 结束的，
    //    注册表里的 `NoWinKeys`/`DisableTaskMgr` 还在，而改它的进程已经不在了。
    //    这一步在 `kiosk = false` 的部署里也必须跑，否则那台机器会一直带着
    //    "任务管理器被禁用"运行；
    // 2. 需要时装键盘钩子（装上但不 arm，等真正锁定时才拦）；
    // 3. 起解锁事件的等待线程，让 `--unlock` 有地方可去。
    kiosk::recover(&cfg);
    // 上一轮如果是被强杀的，串流期间藏起来的任务栏还留着；启动先还原一次。
    crate::platform::taskbar::restore();

    // #122: ICE 的 UDP 区间必须让外部知道 —— 它是唯一一个"防火墙写错时
    // 服务端一切正常、只有浏览器说媒体路径失败"的参数。日志里有一行，至少
    // 能让人对着它核 `stream-setting.exe --inbound` 放行的是不是同一段。
    match cfg.webrtc_udp_ports() {
        Some((min, max)) => log::info!(
            "webrtc ICE will bind UDP {min}-{max} (open this range inbound for WebRTC; WebSockets needs only TCP {})",
            cfg.port
        ),
        None => log::warn!(
            "--webrtc-udp-port-min/--webrtc-udp-port-max is not a usable range ({}-{}); ICE will bind a random UDP port per session, which no firewall rule can follow",
            cfg.webrtc_udp_port_min,
            cfg.webrtc_udp_port_max
        ),
    }

    // #110: `--video-codec` now only seeds each program's settings — there is
    // no process-wide live value any more. Validated here so a name this build
    // cannot encode is reported once at startup instead of silently becoming
    // VP8 on every program with the panel none the wiser.
    let startup_codec =
        pipeline::codec::VideoCodec::from_wire(&cfg.video_codec).unwrap_or_else(|| {
            log::warn!(
                "unknown --video-codec {:?}, programs will start on vp8 (built in: vp8, vp9)",
                cfg.video_codec
            );
            pipeline::codec::VideoCodec::default()
        });

    // #96: how long a game-mode ghost pointer stays on screen without moving.
    // Announced through `server_settings`, not enforced here — the browser owns
    // the pointer that fades.
    dispatch::ghost::set_idle_secs(cfg.ghost_cursor_idle_secs);
    log::info!(
        "game-mode ghost pointer: fades after {}s without an effective move",
        dispatch::ghost::idle_secs()
    );

    // #124/B: 相对位移是往真光标上累加的，光标贴边之后位移就被系统吞掉。开关
    // 打开后，每次注入 `m2` 之前都会检查光标是否已经贴边，是则先把它拉回中间。
    // 默认关闭，因为它动的是**被控机的真光标**：本机有人坐着用时，那个指针会
    // 被远端拽走。装在这里而不是 sink 里，是因为它是一条运维决定，不是每会话
    // 的状态。
    dispatch::win_input::set_recenter(cfg.pointer_recenter);
    log::info!(
        "pointer edge recentering: {} (relative input only)",
        if dispatch::win_input::recenter_enabled() {
            "on"
        } else {
            "off"
        }
    );

    // #88/#110: 监听面鉴权骨架。策略必须在 bind 之前装好 —— 第一个可能被裁决的
    // 事件是 `serve` 收到的 HTTP 请求，装晚了就会出现"前几个请求按默认放行"
    // 的窗口。策略名拼错时退回 allow-all 而不是退出：本项目的默认本来就是
    // 全放行，退出只会让一个拼写错误变成一次停服；但那声 warn 必须留着。
    //
    // `auto` 是默认值，也是唯一需要看配置才能定下来的名字：
    //   * 没配令牌表 → `allow-all`。单用户机器上"没有身份"就是"就是主人"，
    //     装 `role-based` 会把它自己的键鼠挡掉（匿名身份是 `viewer`）。
    //   * 配了令牌表 → `role-based`。此时每个过门的人都有真身份，让策略去读它
    //     才是"凭据带身份"的意义；否则令牌只决定"能不能进"，进去以后所有人
    //     一样 —— #110 之前正是这个形态。
    let resolved_policy = if cfg.policy.trim().eq_ignore_ascii_case("auto") {
        if cfg.token_gate().is_some() {
            "role-based"
        } else {
            "allow-all"
        }
    } else {
        cfg.policy.as_str()
    };
    let policy = security::policy::by_name(resolved_policy).unwrap_or_else(|| {
        log::warn!(
            "unknown --policy {:?}, falling back to allow-all (builtin: {})",
            cfg.policy,
            security::policy::BUILTIN.join(", ")
        );
        Arc::new(security::AllowAll) as Arc<dyn security::Policy>
    });
    if security::install(policy).is_err() {
        log::warn!(
            "authz policy already installed, keeping {}",
            security::policy_name()
        );
    }
    // 启动本身也算一个被监听的事件：未来可以有"只允许在维护窗口启动"之类的
    // 策略，但现在它的主要作用是让日志里出现第一条 surface，证明链路是通的。
    if !security::allow(security::EventKind::Startup, &security::Principal::default()) {
        anyhow::bail!(
            "startup denied by policy {} (surface=startup)",
            security::policy_name()
        );
    }
    // 措辞刻意避开 `authz deny surface=` 这串：那行是拒绝记录的固定前缀，
    // 提示里带上它会让 `grep -c "authz deny surface="` 永远至少得 1。
    log::info!(
        "authz policy={} surfaces=on (denials are logged with the `authz deny` prefix)",
        security::policy_name()
    );

    // #101: 口令状态必须每次都写进日志，且两种状态各写一句。
    // "没开"和"开了但你没带 token"在浏览器里长得一模一样（一片空白），
    // 唯一的区分点就是这两行。
    //
    // #110: 判据从 `auth_token` 换成整张令牌表 —— 只用 `--auth-grant` 的部署
    // 以前会在日志里说"没开鉴权"，而实际上 401 已经挡在前面了。
    match cfg.token_gate() {
        Some(gate) => log::info!(
            "auth token REQUIRED on /api/* ({} token(s), policy {}) | open the page as {}://<host>:{}?token=<token> \
             (static assets and /api/status stay open)",
            gate.len(),
            security::policy_name(),
            if cfg.tls_enabled() { "https" } else { "http" },
            cfg.port,
        ),
        None => log::info!(
            "auth token disabled | anyone who can reach port {} can drive this machine \
             (set --auth-token <password> to require one)",
            cfg.port,
        ),
    }
    // #110: 报出**身份表**（只有 `tenant:role`，没有令牌本身）。多令牌部署里
    // "我这张令牌是哪个租户的"是排障第一问，而令牌不能进日志 —— 这两条一起
    // 决定了这里只能打身份，不能打口令。
    if !cfg.auth_grants.is_empty() {
        let mut listing: Vec<String> = Vec::new();
        if cfg.auth_token.is_some() {
            listing.push(format!(
                "{}:{} (--auth-token)",
                crate::security::TenantId::DEFAULT,
                "host"
            ));
        }
        for spec in &cfg.auth_grants {
            listing.push(format!("{}:{}", spec.tenant.as_str(), spec.role.as_str()));
        }
        log::info!("auth identity table: {}", listing.join(", "));
    }

    // #95: hardware-encoder reservation. The probe is advisory — this build has
    // no hardware encoder — but it answers the two questions a support report
    // actually asks: "does this machine have an encoder" and "why is the stream
    // software". Probed once, before the listener binds, so the answer is in the
    // log even when the process dies a second later.
    let hw = platform::hwenc::probe();
    log::info!("encoder probe | {}", hw.summary());
    for line in hw.detail() {
        log::info!("encoder probe | {}", line);
    }
    let requested = platform::hwenc::Requested::from_name(&cfg.encoder).unwrap_or_else(|| {
        log::warn!(
            "unknown --encoder {:?}, using auto (builtin: auto, software, nvenc, amf, qsv)",
            cfg.encoder
        );
        platform::hwenc::Requested::Auto
    });
    let (backend, note) = platform::hwenc::decide(requested, &hw)?;
    log::info!("encoder backend={:?} | {}", backend, note);

    // #109: 麦克风写哪个端点。和编码器探测同一个理由——"这台机器有没有能当
    // 麦克风的虚拟设备"是排障会问的第一个问题，答案必须进日志，哪怕进程一秒后
    // 就退出。决议装进进程，麦克风线程和 health 读同一份，避免日志说的端点和
    // 实际写入的端点各说各话。
    let endpoints = platform::virtual_mic::probe();
    log::info!("microphone probe | {}", endpoints.summary());
    for line in endpoints.detail() {
        log::info!("microphone probe | {}", line);
    }
    let mic_target = platform::virtual_mic::resolve(
        &cfg.mic_device,
        &endpoints.render,
        &endpoints.capture,
        endpoints.default_render.as_deref().unwrap_or(""),
        endpoints.parsec_driver,
    );
    if mic_target.usable {
        log::info!(
            "microphone target | provider={} sink={:?} capture={:?} | {}",
            mic_target.provider.as_str(),
            mic_target.sink.as_deref().unwrap_or("(default endpoint)"),
            mic_target.capture.as_deref().unwrap_or(""),
            mic_target.note
        );
    } else {
        // 不可用不是启动失败：视频、输入、文件传输与它无关，把它降级成一条
        // 明确的告警比让整个服务起不来有用得多。
        log::warn!(
            "microphone target | provider={} unusable | {}",
            mic_target.provider.as_str(),
            mic_target.note
        );
    }
    platform::virtual_mic::install(mic_target);

    // P1：把系统默认录音设备切到虚拟麦。
    //
    // 放在启动、不在"第一个麦克风包到达时"，是因为游戏在启动时读一次默认设备
    // 并缓存 —— 等用户点麦克风才切，游戏早就记住了物理麦。`off` 完全不碰系统
    // 设置。失败只降级成告警：视频、输入、文件传输都不依赖它，为了"改不了默认
    // 录音设备"让整个服务起不来是本末倒置。
    let mic_policy = platform::default_mic::Policy::from_name(&cfg.mic_default_device)
        .unwrap_or(platform::default_mic::Policy::Auto);
    // 原值落在日志目录旁边，和日志同生共死：`--log` 指到哪就跟着到哪。停止服务
    // 用的是 Stop-Process -Force，进程没有清理机会，靠这个文件把原值带过下一次
    // 启动，否则一次强杀就让默认录音永远停在虚拟麦上。
    let mic_state = cfg
        .log_file
        .as_ref()
        .and_then(|p| p.parent())
        .map(|dir| dir.join("mic-default.json"));
    if let Some(target) = platform::virtual_mic::target() {
        let mic_default = platform::default_mic::apply(mic_policy, target, mic_state.as_deref());
        if mic_default.action == "failed" {
            log::warn!("microphone default device | {}", mic_default.summary());
        } else {
            log::info!("microphone default device | {}", mic_default.summary());
        }
        for line in &mic_default.previous {
            log::info!("microphone default device | previous {line}");
        }
    }

    // #95: the software knob set. Same policy as `--video-codec`: a name this
    // build does not know keeps the default and says so, because the only
    // reason to pass this flag is to compare against old numbers — silently
    // running the new set would fake the comparison.
    match cfg.tune.trim().to_ascii_lowercase().as_str() {
        "tuned" | "default" | "" => {}
        "legacy" | "none" | "off" => {
            pipeline::encoder::set_legacy_tuning(true);
            log::warn!("--tune legacy: pre-#95 encoder settings (diagnostic only)");
        }
        other => log::warn!(
            "unknown --tune {:?}, keeping tuned (builtin: tuned, legacy)",
            other
        ),
    }
    log::info!(
        "encoder tuning | buf={}ms err_res={} screen={} intra_cap={}% (--tune legacy reproduces pre-#95)",
        pipeline::encoder::tuning().buf_sz_ms,
        pipeline::encoder::tuning().error_resilient,
        pipeline::encoder::tuning().screen_content,
        pipeline::encoder::tuning().max_intra_pct,
    );

    log::info!(
        "stream-server stage1 | listen={}:{} tls={} dist={} app={} video={}x{}@{}fps bitrate={}kbps codec={}",
        cfg.host,
        cfg.port,
        cfg.tls_enabled(),
        cfg.dist.display(),
        cfg.app_name,
        cfg.width,
        cfg.height,
        cfg.fps,
        cfg.bitrate_kbps,
        // #110: the codec the first session will negotiate with. The panel can
        // change it later; the live value now lives on each program.
        startup_codec.wire(),
    );
    log::info!(
        "log_file={} | spf={:.3}ms | upload_dir={} | upload_quota={}",
        cfg.log_file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "stderr".to_owned()),
        cfg.spf().as_secs_f64() * 1000.0,
        // #110: 目录形状变了 —— 每个租户一份子目录。把这件事写进启动日志，因为
        // 旧部署里的文件现在不在 `GET /api/files/` 能看到的位置上了，而"文件
        // 消失了"与"目录换了一层"的排障成本差很远。
        cfg.upload_dir
            .as_ref()
            .map(|p| format!("{} (per tenant: {}/<tenant>)", p.display(), p.display()))
            .unwrap_or_else(|| "disabled".to_owned()),
        if cfg.upload_quota_mb == 0 {
            "unlimited".to_owned()
        } else {
            format!("{} MiB/tenant", cfg.upload_quota_mb)
        },
    );

    // 口令的来源改了：不再在"首次启动且配置里为空"时无条件生成。
    //
    // 云机绑定的模型是"先有归属、再有口令"—— 未绑定 = 刚初始化，管理员手上还
    // 没有这台机器的任何凭据，此时生成的口令只会躺在一个他打不开的配置文件里，
    // 正好把首次绑定堵死。所以：
    //   * 已绑定 → 用绑定时生成的那枚口令（不写回配置文件，避免形成第二个真相）；
    //   * 未绑定 → 不生成，`/api` 在绑定前不鉴权，但服务端只放行页面/探活/绑定
    //     三个面（见 `http::server`），上传与切传输一律 409。
    // `--print-config` / `--ops` 这些一次性动作已经在上面 exit 了，所以这里写盘
    // 只发生在真正要跑服务的时候。`Arc::get_mut` 为 None 说明别处已经克隆过
    // （那时说明运行期早就起来了），不覆盖。
    if let Some(cfg_mut) = Arc::get_mut(&mut cfg) {
        crate::binding::adopt_into(cfg_mut);
    }

    // #36 starts the capture loop after Connected notices are sent; the WS
    // listener, media session and DC hook run from this point on.
    crate::report::spawn(&cfg);
    let serve = http::serve(cfg);
    let outcome = tokio::select! {
        result = serve => result,
        _ = tokio::signal::ctrl_c() => {
            log::info!("stream-server stopping (ctrl-c).");
            Ok(())
        }
    };
    // P1：无论走哪条路退出（正常返回 / Ctrl+C），都把默认录音设备还回去。
    // `taskkill /F` 不会走到这里 —— 那时默认录音会停在虚拟麦上，表现是"本地
    // 麦克风没声音"，见 `platform::default_mic` 的模块文档。
    platform::default_mic::restore();
    outcome
}
