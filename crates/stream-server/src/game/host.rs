//! 游戏进程的生命周期：起、停、看状态。
//!
//! ## 一条必须守住的规矩：停止不是 kill
//!
//! 这个项目的上一个游戏存档就是被 `taskkill /F` 杀坏的 —— 区块文件停在半写状态，
//! 下次进世界时 `Unexpected end of ZLIB input stream`。MC 在正常退出时会做两件
//! 事：存档落盘、把**内存里的** `options.txt` 整份写回去。强杀两件都不做。
//!
//! 所以 [`GameHost::stop`] 的顺序是：`WM_CLOSE` → 等 `stop_timeout_sec` → 才
//! `TerminateProcess`。宽限期默认 10 秒：一台 4 vCPU 的虚拟机上，从按下关闭到
//! 世界真正写完大约 2–5 秒，10 秒足够，又不会让"点了停止没反应"变成一个投诉。
//!
//! ## 为什么状态里要报窗口
//!
//! 因为这台机器的全屏有一个已知脾气：**一失去焦点就自己最小化**到
//! `-32000,-32000`。进程活着、日志正常、端口照开，只有屏幕上是空的。没有窗口
//! 这一栏，运维看到的永远是 `state=running`，然后怀疑是串流坏了。

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::Mutex;

use super::{DisplayModel, InstanceSpec, Paths};
use crate::config::Config;

/// 一次退出的记录。
#[derive(Debug, Clone, Serialize)]
pub struct Exit {
    /// 退出码。被 `TerminateProcess` 时是那个异常码（如 1），不是 `None`。
    pub code: Option<i32>,
    /// "exited"（自己退的）或 "killed"（宽限期到了被结束）。
    pub reason: &'static str,
    /// 这次退出是不是**我们**让它退的。
    ///
    /// 加这一维是因为 `reason` 只描述"进程怎么没的"，不描述"谁的意思"。主动点
    /// 停止时，1.12.2 的表现恒为"窗口先销毁、javaw 不退出、1 秒后被杀"，于是
    /// `reason` 永远是 `killed-window-gone`、`code` 永远是 1 —— 与一次真崩溃
    /// 长得一模一样。面板上把玩家自己点停的那次显示成"游戏异常退出"，是会让
    /// 人去翻不存在的问题的。
    pub requested: bool,
    pub at_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub class: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub minimized: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub instance: String,
    pub name: String,
    /// `stopped` / `running`
    pub state: &'static str,
    pub pid: Option<u32>,
    pub uptime_secs: u64,
    pub started_at_unix: Option<u64>,
    pub last_exit: Option<Exit>,
    pub restarts: u32,
    /// 云机正处在「客户端主动重启」窗口（`runtime/restarting.txt` 未过期）。
    ///
    /// 画质切档、下发更新都是 stop → start，中间几十秒 `state` 是 `stopped`。
    /// 会话侧（WebGame）光靠「多久没看到在跑」去猜，重启慢一点就把会话判死；
    /// 这个字段是云机的自述：**我在重启，不是玩家退出了**。
    pub restarting: bool,
    /// 重启标记落盘时刻（unix 秒）；不在重启中时为 `None`。
    pub restarting_since: Option<u64>,
    pub display_model: &'static str,
    /// 桌面**现在**的分辨率（`EnumDisplaySettingsW` 读到的实际值）。
    ///
    /// 以前这里报的是"目标尺寸"（`display.width/height`，缺省回落到 1920×1080），
    /// 那是一个愿望而不是事实：一台 1366×768 的机器会把 1920×1080 写进 health，
    /// 人一看"窗口 1366×768 / 显示 1920×1080"就开始查一个不存在的缩放问题。
    pub display_width: u32,
    pub display_height: u32,
    /// 启动时按实例配置算出来的目标尺寸，只用于对比"想要的"和"实际的"。
    pub display_target_width: u32,
    pub display_target_height: u32,
    /// 存档目录下 `crash-reports\*.txt` 的数量。
    ///
    /// 只报数量不报内容：数量变化说明"刚刚崩过"，内容要人去读。把内容塞进 JSON
    /// 会让这个端点在崩溃后突然变成几 MB，而看它的人只是想确认"是不是又崩了"。
    pub crash_reports: usize,
    pub window: Option<WindowInfo>,
}

/// Linux 上那个"把焦点钉在游戏窗口"的看守；Windows 由系统管焦点，占位为空。
#[cfg(not(windows))]
type Keeper = super::focus::Keeper;
#[cfg(windows)]
type Keeper = ();

struct Inner {
    child: Option<Child>,
    started_at: Option<Instant>,
    last_exit: Option<Exit>,
    restarts: u32,
    /// 上一次启动算出来的窗口尺寸。`status()` 拿不到 `Config`（它只是个读接口），
    /// 所以把"启动时定下的尺寸"记在这里，而不是每次去猜一个默认值。
    size: (u32, u32),
    /// Linux 的窗口焦点看守（见 [`super::focus`]）。
    focus_keeper: Option<Keeper>,
}

/// 单实例的游戏托管。由 `app` 创建一次，HTTP 控制端点共享。
pub struct GameHost {
    paths: Paths,
    id: String,
    spec: InstanceSpec,
    inner: Mutex<Inner>,
}

impl GameHost {
    /// 载入实例。实例文件缺失/写错**不是**启动失败：串流本身还能用，运维要能
    /// 通过 `/api/v1/health` 看到"游戏配置坏了"，而不是面对一个起不来的服务。
    pub fn new(cfg: &Config) -> Result<Arc<Self>, String> {
        let paths = Paths::resolve(cfg)?;
        let id = cfg.game_instance.clone();
        let spec = InstanceSpec::load(&paths, &id)?;
        Ok(Arc::new(Self {
            paths,
            id,
            spec,
            inner: Mutex::new(Inner {
                child: None,
                started_at: None,
                last_exit: None,
                restarts: 0,
                size: (0, 0),
                focus_keeper: None,
            }),
        }))
    }

    pub fn instance_id(&self) -> &str {
        &self.id
    }

    /// 本次会话的目标窗口尺寸（实例覆盖优先，0 = 跟随串流分辨率）。
    ///
    /// **必须重读实例文件**：云机会话代理在 prepare 里刚写进去这次会话的 display
    /// （模型/宽高），而本进程启动时缓存的那份还是上一轮的。用缓存算尺寸，就会出现
    /// "ERP 改了分辨率、桌面却按旧值切"的漂移；读失败才退回缓存。
    pub fn target_size_for_session(&self, cfg: &Config) -> (u32, u32) {
        match InstanceSpec::load(&self.paths, &self.id) {
            Ok(fresh) => fresh.target_size(cfg),
            Err(err) => {
                log::warn!("game: 读取实例失败，按进程启动时那份算目标尺寸：{err}");
                self.spec.target_size(cfg)
            }
        }
    }

    /// 起。
    ///
    /// 已经有一个活着的时候返回错误而不是再起一个：同一份 `saves` 上两个 MC
    /// 会同时写 `session.lock`，第二个的表现是"进游戏立刻被踢回主菜单"，而原因
    /// 藏在日志最后一行。
    pub async fn start(&self, cfg: &Config) -> Result<Status, String> {
        self.start_inner(cfg, true).await
    }

    /// `reset_restarts`：手动起 = 新的一轮，自愈配额归零；自愈重启 = 继续消耗配额。
    async fn start_inner(&self, cfg: &Config, reset_restarts: bool) -> Result<Status, String> {
        let mut guard = self.inner.lock().await;
        if let Some(child) = guard.child.as_mut() {
            if let Ok(None) = child.try_wait() {
                return Err(format!(
                    "游戏已经在跑（pid {}），先停止再启动",
                    child.id()
                ));
            }
            // 已经退出的旧进程先收尸，否则下面会以为还在跑。
            guard.child = None;
        }

        // 每次启动都重读实例文件：云游戏会话代理会在 prepare 里刚写一份新的
        // （每会话的 player / saves_dir / game_args），而本进程启动时缓存的那份
        // 早就不再代表当前会话了。旧行为固定用启动时的实例，结果是所有会话都用
        // 同一个 CloudPlayer 名字、存档也全部落回 saves/default。
        let spec = match InstanceSpec::load(&self.paths, &self.id) {
            Ok(fresh) => fresh,
            Err(err) => {
                log::warn!("game: 实例重读失败，沿用进程启动时的那份：{err}");
                self.spec.clone()
            }
        };

        let saves = spec.saves_path(&self.paths);
        std::fs::create_dir_all(&saves)
            .map_err(|e| format!("建存档目录失败 {}：{e}", saves.display()))?;
        std::fs::create_dir_all(self.paths.runtime())
            .map_err(|e| format!("建 runtime 目录失败：{e}"))?;

        // 档位标记在这里落到本会话的 options.txt：MC 只在启动时读这个文件，
        // 所以「写」必须发生在「起」之前，且目录此刻已经建好。
        if let Ok(raw) = std::fs::read_to_string(quality_tier_file(&self.paths)) {
            let tier = raw.trim();
            if !tier.is_empty() {
                match spec.apply_quality_tier(&self.paths, tier) {
                    Ok(detail) => log::info!("game: {detail}"),
                    // 档位写不进去不等于起不来：默认画质仍然可玩。
                    Err(err) => log::warn!("game: 档位应用失败（继续启动）：{err}"),
                }
            }
        }

        let plan = spec.plan(cfg, &self.paths)?;
        // 窗口形态先写进 options.txt。失败只警告：windowed 模式下缺这个文件
        // 游戏照样能起，把它变成"起不来"是过度反应。
        if let Err(err) = spec.write_options(cfg, &self.paths) {
            log::warn!("game: options.txt 未更新（继续启动）：{err}");
        }
        let _ = std::fs::write(self.paths.runtime().join("cmdline.txt"), plan.render());

        log::info!(
            "game: starting {} (pid pending) java={} cwd={} size={}x{} model={:?}",
            self.id,
            plan.java.display(),
            plan.cwd.display(),
            plan.size.0,
            plan.size.1,
            plan.model
        );
        for line in &plan.checks {
            log::info!("game: {line}");
        }
        if !plan.missing.is_empty() {
            log::warn!("game: classpath 缺 {} 项：{:?}", plan.missing.len(), plan.missing);
        }

        let args = plan.args();
        // stdout/stderr 落一份文件，不再丢进 NUL：当 assets\log_configs 缺失时 log4j
        // 默认只往 Console 打，而 JVM / LWJGL 原生层报错（GLFW error、链接失败、主类
        // 找不到）更是在 log4j 初始化之前就只走 stderr。落盘失败只退回 NUL，绝不
        // 因为"写不了控制台日志"让游戏起不来。
        let console_log_path = self.paths.runtime().join("console.log");
        let console_log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&console_log_path);
        let mut cmd = Command::new(&plan.java);
        cmd.args(&args).current_dir(&plan.cwd).stdin(Stdio::null());
        match console_log {
            Ok(out) => match out.try_clone() {
                Ok(err) => {
                    cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
                }
                Err(e) => {
                    log::warn!("game: 复制 console.log 句柄失败（stderr 走 NUL）：{e}");
                    cmd.stdout(Stdio::from(out)).stderr(Stdio::null());
                }
            },
            Err(e) => {
                log::warn!(
                    "game: 打不开控制台日志 {}（stdout/stderr 走 NUL）：{e}",
                    console_log_path.display()
                );
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        // Windows：无控制台窗口；Unix：独立进程组（见 platform::configure_child）。
        super::platform::configure_child(&mut cmd);
        let child = cmd
            .spawn()
            .map_err(|e| format!("启动游戏进程失败（{}）：{e}", plan.java.display()))?;

        log::info!("game: started {} pid={}", self.id, child.id());
        // Linux 没有窗管：谁来给游戏窗口焦点？见 `game::focus` 的模块注释。
        #[cfg(not(windows))]
        let focus_keeper = super::focus::watch("Minecraft");
        #[cfg(windows)]
        let focus_keeper = ();
        guard.focus_keeper = Some(focus_keeper);
        guard.child = Some(child);
        guard.started_at = Some(Instant::now());
        guard.last_exit = None;
        guard.size = plan.size;
        if reset_restarts {
            guard.restarts = 0;
        } else {
            guard.restarts = guard.restarts.saturating_add(1);
        }
        drop(guard);
        // 进程起来了，重启窗口结束：旗子必须在这里撤，否则 `status()` 会一直
        // report `restarting=true`，会话侧就永远等不到「已经恢复」。
        let _ = std::fs::remove_file(restarting_file(&self.paths));
        Ok(self.status().await)
    }

    /// 停。先礼后兵，见模块文档。
    pub async fn stop(&self) -> Result<Status, String> {
        let (mut child, pid) = {
            let mut guard = self.inner.lock().await;
            match guard.child.take() {
                Some(child) => {
                    let pid = child.id();
                    // 进程要停了，看守先撤：留着它每秒去戳一个不存在的窗口没意义。
                    #[cfg(not(windows))]
                    if let Some(k) = guard.focus_keeper.take() {
                        k.stop();
                    }
                    (child, pid)
                }
                None => {
                    #[cfg(not(windows))]
                    {
                        guard.focus_keeper = None;
                    }
                    return Err("游戏没有在跑".to_owned());
                }
            }
        };

        let timeout = Duration::from_secs(self.spec.lifecycle.stop_timeout_sec.max(1));
        let hwnd = find_game_window(pid);
        let mut polite = false;
        if let Some(hwnd) = hwnd {
            polite = post_close(hwnd);
        }
        // Unix 上没有窗口可关，等价动作是 SIGTERM：JVM 会跑 shutdown hook。
        // 注意 MC 1.12.2 的客户端不在这里存世界，所以它只是"敲一下门"，
        // 宽限期到了照样要 SIGKILL —— 与 Windows 的 WM_CLOSE 同义。
        #[cfg(not(windows))]
        {
            polite = super::platform::request_stop(pid);
        }
        log::info!(
            "game: stop requested pid={} window={:?} wm_close={} grace={}s",
            pid,
            hwnd.map(|h| format!("0x{:x}", h)),
            polite,
            timeout.as_secs()
        );

        // 等它自己退，但**窗口一没就不等了**。
        //
        // 2026-11-17 实测（.128，MC 1.12.2 + LWJGL2）：给 LWJGL 窗口发 WM_CLOSE 的
        // 结果是"窗口销毁、javaw 不退出"——进程停在 71 MB，既没有画面也没有日志，
        // 先 SetForegroundWindow 也一样。也就是说这台机器上的 MC **没有**可用的
        // 外部优雅退出路径，早先那次"15 秒后强杀"其实是在等一件不会发生的事。
        //
        // 于是这里的判据从"等够时间"改成"还有没有意义等"：窗口消失后再给 1 秒
        // 收尾（它可能正在写 session.lock），然后结束。这样停止按钮的反馈从
        // 16 秒变成 2 秒，而且不会把一个没有窗口的进程留在 tasks 里。
        let mut waited = Duration::ZERO;
        let mut exit = None;
        let mut window_lost = false;
        let mut lost_at: Option<Duration> = None;
        while waited < timeout {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit = Some(Exit {
                        code: status.code(),
                        reason: "exited",
                        requested: true,
                        at_unix: now_unix(),
                    });
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    log::warn!("game: try_wait 失败：{err}");
                    break;
                }
            }
            if let Some(h) = hwnd {
                if !window_alive(h) {
                    window_lost = true;
                    match lost_at {
                        None => lost_at = Some(waited),
                        Some(t) if waited.saturating_sub(t) >= Duration::from_secs(1) => break,
                        _ => {}
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            waited += Duration::from_millis(200);
        }

        if exit.is_none() {
            let reason = if window_lost { "killed-window-gone" } else { "killed" };
            log::warn!(
                "game: 结束 pid={pid}（reason={reason}, waited={:?}, window_lost={window_lost}）",
                waited
            );
            let _ = child.kill();
            let status = child.wait().ok();
            exit = Some(Exit {
                code: status.and_then(|s| s.code()),
                reason,
                requested: true,
                at_unix: now_unix(),
            });
        }

        let mut guard = self.inner.lock().await;
        guard.last_exit = exit;
        guard.started_at = None;
        drop(guard);
        log::info!("game: stopped {pid}");
        Ok(self.status().await)
    }

    /// 重启 = 停（如果在跑）+ 起。
    ///
    /// 先把「正在重启」的旗子立起来再停：stop 与 start 之间有几秒到几十秒的
    /// `stopped`，会话侧只凭 `game.state` 分不清「重启」和「玩家退出」，
    /// 见 [`restarting_file`] 与 `Status::restarting`。
    pub async fn restart(&self, cfg: &Config) -> Result<Status, String> {
        self.mark_restarting();
        if self.is_running().await {
            self.stop().await?;
        }
        self.start(cfg).await
    }

    /// 立「正在重启」旗（同步落盘，毫秒级）。
    ///
    /// 写失败只影响「重启中」这条语义，不影响重启本身 —— 会话侧还有按时间
    /// 的宽限兜底，所以这里只告警、不阻断。
    fn mark_restarting(&self) {
        let marker = restarting_file(&self.paths);
        if let Some(dir) = marker.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(err) = std::fs::write(&marker, now_unix().to_string()) {
            log::warn!("game: 写重启标记失败 {}：{err}", marker.display());
        }
    }

    /// 记下档位（同步落盘，毫秒级）。
    ///
    /// 拆出来是为了让控制端点**先落盘再返回**：客户端重启要 60–90 秒，不该让
    /// 浏览器干等；而"档位已记下"必须在响应里是真的，否则前端刷新看到旧档会
    /// 以为按钮又没生效。重启由调用方 `restart`。
    pub fn set_quality_tier(&self, tier: &str) -> Result<(), String> {
        if !matches!(tier, "high" | "balanced" | "turbo") {
            return Err(format!("unknown quality tier: {tier}"));
        }
        let marker = quality_tier_file(&self.paths);
        if let Some(dir) = marker.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("建 runtime 目录失败：{e}"))?;
        }
        std::fs::write(&marker, tier)
            .map_err(|e| format!("写档位标记失败 {}：{e}", marker.display()))
    }


    /// 崩溃自愈：非主动退出且退出码非 0 时，等 `restart_backoff_sec` 再起，
    /// 最多 `restart_max` 次。
    ///
    /// 三条判据都是拿代价换来的：
    ///
    /// * **主动 stop 不救**。人点了停止，重启它等于跟人对着干；而且本机的停止
    ///   恒走 kill（见 [`Self::stop`]），退出码非 0 本来就是必然的。
    /// * **退出码 0 不救**。玩家在游戏里点"退出游戏"就是 0，救回来等于把人拽回
    ///   主菜单，还顺手盖掉他刚写的存档。
    /// * **到上限就停**。坏客户端 / 坏驱动会让每次启动都在同一处崩，无限重启
    ///   只会占满 CPU 并把 `logs` 刷爆。
    ///
    /// 重启成功后补一次 autolock：停游戏会自动解锁（见 `http/health.rs` 的
    /// `disarm_if_autolock`），自愈这条路不补，就会留下"游戏在跑、桌面没锁"。
    pub fn spawn_supervisor(self: &Arc<Self>, cfg: Arc<Config>) {
        let max = self.spec.lifecycle.restart_max;
        let backoff = Duration::from_secs(self.spec.lifecycle.restart_backoff_sec.max(1));
        if max == 0 {
            return;
        }
        log::info!(
            "game: 崩溃自愈已启用（最多 {max} 次，退避 {}s）",
            backoff.as_secs()
        );
        let this = Arc::clone(self);
        tokio::spawn(async move {
            // 记住"已经处理过的那次退出"，否则同一个 `last_exit` 会被反复重启。
            let mut handled: Option<u64> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let st = this.status().await;
                if st.state == "running" {
                    continue;
                }
                let Some(exit) = st.last_exit.clone() else { continue };
                if handled == Some(exit.at_unix) {
                    continue;
                }
                handled = Some(exit.at_unix);
                if !should_restart(&exit, st.restarts, max) {
                    // 主动停止与正常退出是日常，不吵；只有"想救但救不动了"才值得一条警告。
                    if !exit.requested && exit.code != Some(0) {
                        log::warn!(
                            "game: 已自愈 {} 次（上限 {max}），这次不重启 —— code={:?}",
                            st.restarts,
                            exit.code
                        );
                    }
                    continue;
                }
                log::warn!(
                    "game: 非正常退出（code={:?}），{}s 后第 {} 次自愈重启",
                    exit.code,
                    backoff.as_secs(),
                    st.restarts + 1
                );
                tokio::time::sleep(backoff).await;
                match this.start_inner(&cfg, false).await {
                    Ok(s) => {
                        log::info!("game: 自愈重启成功 pid={:?}", s.pid);
                        if crate::kiosk::autolock(&cfg) {
                            if let Err(err) = crate::kiosk::engage("autorestart") {
                                log::warn!("kiosk: 自愈后 autolock 失败：{err}");
                            }
                        }
                    }
                    Err(err) => log::warn!("game: 自愈重启失败：{err}"),
                }
            }
        });
    }

    async fn is_running(&self) -> bool {
        let mut guard = self.inner.lock().await;
        match guard.child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    /// 当前状态。会顺手收尸：一个已经退出的子进程在这里被发现并记进 `last_exit`，
    /// 而不是永远留在 `child` 里让 `state` 一直报 `running`。
    pub async fn status(&self) -> Status {
        let mut guard = self.inner.lock().await;

        if let Some(child) = guard.child.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                guard.last_exit = Some(Exit {
                    code: status.code(),
                    reason: "exited",
                    // 没人叫它退 —— 这一条正是崩溃自愈要认的那一类。
                    requested: false,
                    at_unix: now_unix(),
                });
                guard.child = None;
                guard.started_at = None;
            }
        }

        let pid = guard.child.as_ref().map(|c| c.id());
        let uptime_secs = guard.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        let started_at_unix = guard
            .started_at
            .map(|t| now_unix().saturating_sub(t.elapsed().as_secs()));
        let state = if pid.is_some() { "running" } else { "stopped" };
        let last_exit = guard.last_exit.clone();
        let restarts = guard.restarts;
        let size = guard.size;
        drop(guard);

        // "实际"读桌面，"目标"用启动时算的那个。两者不一致本身不是错误
        // （exclusive 下游戏跟着桌面走，尺寸参数只是兜底），但它解释了大量
        // "画面没铺满"的现场，所以两个都报。
        let actual = crate::dispatch::display::current().unwrap_or(size);

        // 重启窗口：标记存在且未过期才算。过期（例如重启失败后再没人把进程拉起来）
        // 一律按「不在重启中」处理 —— 否则会话侧会一直等一个永远不会来的进程。
        let now = now_unix();
        let restarting_since = std::fs::read_to_string(restarting_file(&self.paths))
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|at| now.saturating_sub(*at) <= RESTARTING_TTL_SECS);
        let restarting = restarting_since.is_some();

        // 显示模型也重读：本次会话用哪个模型是 agent 在 prepare 里刚写进实例文件
        // 的，进程启动时缓存的那份可能还是上一轮（甚至上一台机器）的取值。health
        // 报错模型会直接误导判读 —— 明明这局是 exclusive，报 windowed，于是所有
        // "窗口比桌面大"都看着像异常。
        let display_model = match InstanceSpec::load(&self.paths, &self.id)
            .map(|fresh| fresh.display.model)
            .unwrap_or(self.spec.display.model)
        {
            DisplayModel::Exclusive => "exclusive",
            DisplayModel::Windowed => "windowed",
        };

        Status {
            instance: self.id.clone(),
            name: if self.spec.name.is_empty() {
                self.id.clone()
            } else {
                self.spec.name.clone()
            },
            state,
            pid,
            uptime_secs,
            started_at_unix,
            last_exit,
            restarts,
            restarting,
            restarting_since,
            display_model,
            display_width: actual.0,
            display_height: actual.1,
            display_target_width: size.0,
            display_target_height: size.1,
            crash_reports: count_crash_reports(&self.spec.saves_path(&self.paths)),
            window: pid.and_then(describe_window),
        }
    }

}

/// 一次退出该不该救。
///
/// 抽成纯函数是因为循环里那四个 `continue` 的条件就是这段逻辑的全部，
/// 而循环本身在测试里跑不动（要有真进程）。
fn should_restart(exit: &Exit, restarts: u32, max: u32) -> bool {
    max > 0 && !exit.requested && exit.code != Some(0) && restarts < max
}

fn now_unix() -> u64 {
    super::now_unix()
}

/// `crash-reports` 里有多少份报告。目录不存在 = 0（不是错误：新装的世界还没有）。
fn count_crash_reports(saves: &std::path::Path) -> usize {
    let dir = saves.join("crash-reports");
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".txt")
            })
            .count(),
        Err(_) => 0,
    }
}

// ---------------------------------------------------------------- Win32 窗口

#[cfg(windows)]
mod win {
    use super::WindowInfo;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    struct FindCtx {
        pid: u32,
        found: HWND,
        fallback: HWND,
    }

    unsafe fn class_of(hwnd: HWND) -> String {
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..n as usize])
        }
    }

    /// 辅助窗口：同属 javaw 进程，但对它们发 WM_CLOSE 不会让游戏退出，对输入法发还可能弹出输入法框。
    /// 只在精确类名都没命中时用于过滤兜底候选。
    fn is_helper_class(class: &str) -> bool {
        matches!(
            class,
            "IME"
                | "Default IME"
                | "MSCTFIME UI"
                | "D3DFocusWindow"
                | "ConsoleWindowClass"
                | "OleMainThreadWndClass"
                | "GDI+ Window"
        ) || class.starts_with("SunAwt")
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
        let ctx = &mut *(lparam as *mut FindCtx);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.pid {
            return 1;
        }
        let class = class_of(hwnd);
        // 游戏主窗口：LWJGL2（≤1.12.2）类名是 LWJGL，LWJGL3/GLFW（1.13+）类名是 GLFW30。
        // 只认这几个精确类名 + 下面的非辅助可见窗口兜底，避开 D3DFocusWindow / SunAwtToolkit / IME。
        if class == "LWJGL" || class == "GLFW30" {
            ctx.found = hwnd;
            return 0;
        }
        if ctx.fallback == 0 && IsWindowVisible(hwnd) != 0 && !is_helper_class(&class) {
            ctx.fallback = hwnd;
        }
        1
    }

    pub fn find(pid: u32) -> Option<HWND> {
        let mut ctx = FindCtx { pid, found: 0, fallback: 0 };
        unsafe {
            EnumWindows(Some(enum_cb), &mut ctx as *mut FindCtx as LPARAM);
        }
        if ctx.found != 0 {
            Some(ctx.found)
        } else if ctx.fallback != 0 {
            Some(ctx.fallback)
        } else {
            None
        }
    }

    pub fn describe(pid: u32) -> Option<WindowInfo> {
        let hwnd = find(pid)?;
        let class = unsafe { class_of(hwnd) };
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let ok = unsafe { GetWindowRect(hwnd, &mut rect) };
        if ok == 0 {
            return None;
        }
        Some(WindowInfo {
            hwnd: hwnd as u64,
            class,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
            x: rect.left,
            y: rect.top,
            visible: unsafe { IsWindowVisible(hwnd) } != 0,
            minimized: unsafe { IsIconic(hwnd) } != 0,
        })
    }

    pub fn post_close(hwnd: HWND) -> bool {
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 }
    }

    /// 窗口还存不存在。停止逻辑用它判"还有没有等下去的意义"。
    pub fn alive(hwnd: HWND) -> bool {
        unsafe { IsWindow(hwnd) != 0 }
    }
}

#[cfg(windows)]
fn find_game_window(pid: u32) -> Option<windows_sys::Win32::Foundation::HWND> {
    win::find(pid)
}

#[cfg(windows)]
fn describe_window(pid: u32) -> Option<WindowInfo> {
    win::describe(pid)
}

#[cfg(windows)]
fn post_close(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    win::post_close(hwnd)
}

#[cfg(windows)]
fn window_alive(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    win::alive(hwnd)
}

// 非 Windows 上编译通过、行为降级：没有窗口可找，停止只能靠超时强杀。
#[cfg(not(windows))]
fn find_game_window(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(windows))]
fn describe_window(_pid: u32) -> Option<WindowInfo> {
    None
}

#[cfg(not(windows))]
fn post_close(_hwnd: u64) -> bool {
    false
}

#[cfg(not(windows))]
fn window_alive(_hwnd: u64) -> bool {
    false
}

/// 档位标记：控制端点写下它，紧接着的 `start` 把它应用进本会话的 `options.txt`。
///
/// 放 runtime 而不是直接写存档：存档目录是每会话的，控制请求到达时它可能刚被
/// 上一轮收尾删掉、也可能还没被 prepare 建出来。
fn quality_tier_file(paths: &Paths) -> std::path::PathBuf {
    paths.runtime().join("quality-tier.txt")
}

/// 「正在重启」标记的最长有效期（秒）。
///
/// 正常重启 60–120 秒就能起来，旗子由 `start_inner` 在 spawn 成功后撤掉；
/// 这个上限只用来兜住「旗子立了但重启失败、又没人再起」的情况，避免会话侧
/// 无限期地等。600 秒 ≈ 十次正常启动的时间。
const RESTARTING_TTL_SECS: u64 = 600;

/// 「正在重启」标记：`restart()` 在 stop 之前写下 unix 秒，`start` 成功后删除。
///
/// 为什么不用「多久没看到在跑」去推断：那是猜。重启慢一点（这台机器实测
/// 60–90 秒），猜的一方就会把会话判死，玩家点一下画质就掉回登录页。
/// 让云机自己说「我在重启」，会话侧只做一件事：相信它，并给一个上限。
fn restarting_file(paths: &Paths) -> std::path::PathBuf {
    paths.runtime().join("restarting.txt")
}

/// 游戏托管的懒加载槽位：实例文件晚到也能自愈。
///
/// [`GameHost::new`] 要求 `instances\<id>.json` **此刻**存在。但「先装服务、后下发
/// 客户端」的部署顺序里，服务启动的那一刻实例文件还没写出来 —— 以前这个构造失败
/// 是终身的：之后就算实例落了盘，`/api/v1/control/game/*` 也一直 404，只能人工重启
/// 服务（1.7.10 第三轮回归踩到的就是这条）。
///
/// 槽位把「构造」推迟到每次真正要用时重试：实例没来之前照样返回 `None`（调用方
/// 走原来的 404 门），实例一出现自动接上，不需要重启。
pub struct GameSlot {
    cfg: Arc<Config>,
    host: std::sync::Mutex<Option<Arc<GameHost>>>,
    /// 最近一次载入失败的原因（只在启动时打一次 error 日志用）。
    last_err: std::sync::Mutex<String>,
}

impl GameSlot {
    /// 启动时先按原样尝试一次。成败都只在这里记日志，之后的重试不刷屏。
    ///
    /// 必须在 tokio 运行时里构造：载入成功时会顺带挂上崩溃自愈看守（以及开启
    /// `game_autostart` 时的自动拉起），与改造前 `run()` 里挂的是同一批东西。
    pub fn new(cfg: Arc<Config>) -> Self {
        let slot = Self {
            cfg,
            host: std::sync::Mutex::new(None),
            last_err: std::sync::Mutex::new(String::new()),
        };
        if slot.load().is_none() {
            // 失败原因只在启动时说一次：之后每次请求都会再试，但实例没来之前
            // 每次都是同一条 "读不到实例文件"，按请求打日志会把日志刷爆。
            let reason = slot
                .last_err
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            log::error!("game: 托管已启用，但实例载入失败：{reason}（实例写盘后会自动接上，无需重启）");
        }
        slot
    }

    /// 取当前托管对象；还没有就再试着载入一次（实例文件出现后自愈）。
    pub fn get(&self) -> Option<Arc<GameHost>> {
        if let Ok(guard) = self.host.lock() {
            if let Some(host) = guard.as_ref() {
                return Some(Arc::clone(host));
            }
        }
        self.load()
    }

    fn load(&self) -> Option<Arc<GameHost>> {
        let mut guard = match self.host.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(host) = guard.as_ref() {
            return Some(Arc::clone(host));
        }
        match GameHost::new(&self.cfg) {
            Ok(host) => {
                log::info!("game: hosting instance {:?}", host.instance_id());
                // 与改造前 `run()` 里的启动路径同一套语义：崩溃自愈看守无条件挂，
                // autostart 只在配置开启时后台拉起（游戏起来了才 autolock）。
                host.spawn_supervisor(Arc::clone(&self.cfg));
                if self.cfg.game_autostart {
                    let this = Arc::clone(&host);
                    let cfg = Arc::clone(&self.cfg);
                    tokio::spawn(async move {
                        match this.start(&cfg).await {
                            Ok(status) => {
                                log::info!("game: autostart ok pid={:?}", status.pid);
                                if crate::kiosk::autolock(&cfg) {
                                    if let Err(err) = crate::kiosk::engage("autolock") {
                                        log::warn!("kiosk: autolock 失败：{err}");
                                    }
                                }
                            }
                            Err(err) => log::error!("game: autostart failed: {err}"),
                        }
                    });
                }
                *guard = Some(Arc::clone(&host));
                Some(host)
            }
            Err(err) => {
                if let Ok(mut e) = self.last_err.lock() {
                    *e = err;
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_report_count_is_zero_for_missing_dir() {
        let dir = std::env::temp_dir().join("cloud-stream-game-test-no-such-dir");
        assert_eq!(count_crash_reports(&dir), 0);
    }

    #[test]
    fn crash_report_count_ignores_non_txt() {
        let dir = std::env::temp_dir().join("cloud-stream-game-test-crash");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("crash-reports")).unwrap();
        std::fs::write(dir.join("crash-reports").join("a.txt"), "x").unwrap();
        std::fs::write(dir.join("crash-reports").join("b.log"), "x").unwrap();
        assert_eq!(count_crash_reports(&dir), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------- 崩溃自愈判据

    fn exit_at(code: Option<i32>, requested: bool) -> Exit {
        Exit {
            code,
            reason: "exited",
            requested,
            at_unix: 0,
        }
    }

    #[test]
    fn autorestart_rescues_unrequested_nonzero_exit() {
        assert!(should_restart(&exit_at(Some(1), false), 0, 3));
    }

    #[test]
    fn autorestart_ignores_requested_stop() {
        // 本机的 stop 恒为 killed-window-gone + code 1，与真崩溃同形，
        // 只能靠 requested 区分 —— 这也是加这个字段的全部理由。
        assert!(!should_restart(&exit_at(Some(1), true), 0, 3));
    }

    #[test]
    fn autorestart_ignores_clean_quit() {
        // 玩家在游戏里点"退出游戏"。
        assert!(!should_restart(&exit_at(Some(0), false), 0, 3));
    }

    #[test]
    fn autorestart_stops_at_limit() {
        assert!(!should_restart(&exit_at(Some(1), false), 3, 3));
        assert!(should_restart(&exit_at(Some(1), false), 2, 3));
    }

    #[test]
    fn autorestart_is_disabled_when_max_is_zero() {
        assert!(!should_restart(&exit_at(Some(1), false), 0, 0));
    }

    #[test]
    fn autorestart_treats_missing_code_as_crash() {
        // 被外部 TerminateProcess 杀掉时 code 可能是 None，那不是玩家正常退出。
        assert!(should_restart(&exit_at(None, false), 0, 3));
    }
}
