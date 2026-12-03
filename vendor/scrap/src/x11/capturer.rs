use super::ffi::*;
use super::Display;
use hbb_common::{libc, log};
use std::{io, ptr, slice, time::{Duration, Instant}};

/// XDamage 的本地状态。
///
/// 存在的意义：X11 没有 DXGI 那种「阻塞等下一条 presentation」的语义，
/// 原实现只能每 20 ms 把整屏 3.7 MB 读回共享内存再整个 memcmp，静止画面时
/// 实测吃掉 44% 单核。改成订阅 root 的 damage 后，只有真的发生绘制才会被
/// 唤醒去回读。
struct DamageState {
    id: xcb_damage_damage_t,
    /// DAMAGE 扩展的首事件号（`xcb_query_extension` 给出）；事件类型必须和它
    /// 比对，不能写死常量。
    first_event: u8,
}

pub struct Capturer {
    display: Display,
    shmid: i32,
    xcbid: u32,
    buffer: *const u8,

    size: usize,
    saved_raw_data: Vec<u8>, // for faster compare and copy
    /// `None` = 扩展不可用，退回「按 timeout 退避的轮询」路径。
    damage: Option<DamageState>,
}

impl Capturer {
    pub fn new(display: Display) -> io::Result<Capturer> {
        // Calculate dimensions.

        let pixel_width = display.pixfmt().bytes_per_pixel();
        let rect = display.rect();
        let size = (rect.w as usize) * (rect.h as usize) * pixel_width;

        // Create a shared memory segment.

        let shmid = unsafe {
            libc::shmget(
                libc::IPC_PRIVATE,
                size,
                // Everyone can do anything.
                libc::IPC_CREAT | 0o777,
            )
        };

        if shmid == -1 {
            return Err(io::Error::last_os_error());
        }

        // Attach the segment to a readable address.

        let buffer = unsafe { libc::shmat(shmid, ptr::null(), libc::SHM_RDONLY) } as *mut u8;

        if buffer as isize == -1 {
            return Err(io::Error::last_os_error());
        }

        // Attach the segment to XCB.

        let server = display.server().raw();
        let xcbid = unsafe { xcb_generate_id(server) };
        unsafe {
            xcb_shm_attach(
                server,
                xcbid,
                shmid as u32,
                0, // False, i.e. not read-only.
            );
        }

        let mut c = Capturer {
            display,
            shmid,
            xcbid,
            buffer,
            size,
            saved_raw_data: Vec::new(),
            damage: None,
        };
        c.enable_damage();
        Ok(c)
    }

    /// 订阅 root 的 damage。失败（扩展缺失 / 版本请求被拒）就静默留在轮询
    /// 路径上 —— 采集必须能用，事件驱动只是省 CPU。
    fn enable_damage(&mut self) {
        let server = self.display.server().raw();
        let name = b"DAMAGE";
        let (present, first_event) = unsafe {
            let cookie = xcb_query_extension(server, name.len() as u16, name.as_ptr() as *const i8);
            let reply = xcb_query_extension_reply(server, cookie, ptr::null_mut());
            if reply.is_null() {
                return;
            }
            let reply_ref = &*reply;
            let r = (reply_ref.present, reply_ref.first_event);
            libc::free(reply as *mut _);
            r
        };
        if present == 0 {
            log::info!("x11 damage: extension not present, falling back to polling");
            return;
        }
        let ok = unsafe {
            let cookie = xcb_damage_query_version(server, 1, 1);
            let reply = xcb_damage_query_version_reply(server, cookie, ptr::null_mut());
            let ok = !reply.is_null();
            if ok {
                libc::free(reply as *mut _);
            }
            ok
        };
        if !ok {
            log::info!("x11 damage: version query failed, falling back to polling");
            return;
        }

        let id = unsafe { xcb_generate_id(server) };
        unsafe {
            // RAW_RECTANGLES（级别 0）而不是 NON_EMPTY：
            //
            // NON_EMPTY 必须配 `xcb_damage_subtract` 才能反复触发，而 subtract
            // 一定发生在某次「回读之后」——回读窗口内新到的绘制会被这次清空吃掉，
            // 实测连打 20 次变化丢 1 帧。RAW 级别不依赖 subtract：每个绘制请求
            // 一条事件，事件自己排队，回读之前统一排空即可，没有丢帧窗口。
            // 代价是一帧里几百个绘制请求会产生几百条事件，排空就是几次 free，
            // 相对整屏 3.7 MB 的回读可以忽略。
            xcb_damage_create(server, id, self.display.root(), XCB_DAMAGE_REPORT_LEVEL_RAW_RECTANGLES);
            xcb_flush(server);
        }
        self.damage = Some(DamageState { id, first_event });
        // 创建那一刻 root 已有内容，服务器会立刻发一条初始事件；排掉它，
        // 免得第一帧被当成「有新变化」而多回读一次（无副作用，只是干净）。
        self.drain_events();
        log::info!("x11 damage: subscribed (event {first_event}), capture is now event driven");
    }

    pub fn display(&self) -> &Display {
        &self.display
    }

    fn get_image(&self) {
        let rect = self.display.rect();
        unsafe {
            let request = xcb_shm_get_image_unchecked(
                self.display.server().raw(),
                self.display.root(),
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                !0,
                XCB_IMAGE_FORMAT_Z_PIXMAP,
                self.xcbid,
                0,
            );
            let response =
                xcb_shm_get_image_reply(self.display.server().raw(), request, ptr::null_mut());
            libc::free(response as *mut _);
        }
    }

    /// 排空事件队列，返回「有 damage 吗」。非 damage 事件（错误、其它客户端
    /// 的扩展事件）一并丢掉：我们只关心「画面会不会变」。
    fn drain_events(&mut self) -> bool {
        let st = match self.damage.as_mut() {
            Some(st) => st,
            None => return false,
        };
        let first_event = st.first_event;
        let server = self.display.server().raw();
        let mut damaged = false;
        loop {
            let ev = unsafe { xcb_poll_for_event(server) };
            if ev.is_null() {
                break;
            }
            let ty = unsafe { (*ev).response_type & 0x7f };
            if ty == first_event {
                damaged = true;
            }
            unsafe { libc::free(ev as *mut _) };
        }
        damaged
    }

    /// 在连接 fd 上等，最多 `timeout`；返回是否等到了 damage。
    ///
    /// 用 `poll(2)` 而不是 `xcb_wait_for_event`：需要超时，而 xcb 的阻塞等待
    /// 没有超时版本。
    fn wait_damage(&mut self, timeout: Duration) -> bool {
        if self.drain_events() {
            return true;
        }
        if self.damage.is_none() {
            return false;
        }
        let fd = unsafe { xcb_get_file_descriptor(self.display.server().raw()) };
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let ms = (deadline - now).as_millis().max(1).min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
            if r == 0 {
                return false;
            }
            // fd 可读只说明「有东西」，可能是 X 错误或别的扩展事件，排一遍再定。
            if self.drain_events() {
                return true;
            }
        }
    }

    /// 立即回读一次（不等事件），保留给「首帧」与调试用。
    pub fn frame<'b>(&'b mut self) -> std::io::Result<&'b [u8]> {
        self.get_image();
        let result = unsafe { slice::from_raw_parts(self.buffer, self.size) };
        crate::would_block_if_equal(&mut self.saved_raw_data, result)?;
        Ok(result)
    }

    /// 带超时的取帧，`TraitCapturer::frame` 用它。
    ///
    /// * 首帧（还没有任何基线）：立刻回读，别让客户端多等 20 ms。
    /// * 有 damage：等到事件再回读，静止时 CPU ≈ 0。
    /// * 没 damage（扩展不可用）：回读一次，没变就把剩余时间睡掉 —— 这就是
    ///   护栏 B，保证退化路径也不会空转。
    pub fn frame_wait<'b>(&'b mut self, timeout: Duration) -> std::io::Result<&'b [u8]> {
        if self.saved_raw_data.is_empty() {
            return self.frame();
        }
        if self.damage.is_some() {
            if !self.wait_damage(timeout) {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "no damage"));
            }
            self.get_image();
            let result = unsafe { slice::from_raw_parts(self.buffer, self.size) };
            crate::would_block_if_equal(&mut self.saved_raw_data, result)?;
            return Ok(result);
        }
        let t0 = Instant::now();
        match self.frame() {
            Ok(f) => Ok(f),
            Err(e) => {
                let spent = t0.elapsed();
                if spent < timeout {
                    std::thread::sleep(timeout - spent);
                }
                Err(e)
            }
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        unsafe {
            if let Some(st) = self.damage.take() {
                xcb_damage_destroy(self.display.server().raw(), st.id);
                xcb_flush(self.display.server().raw());
            }
            // Detach segment from XCB.
            xcb_shm_detach(self.display.server().raw(), self.xcbid);
            // Detach segment from our space.
            libc::shmdt(self.buffer as *mut _);
            // Destroy the shared memory segment.
            libc::shmctl(self.shmid, libc::IPC_RMID, ptr::null_mut());
        }
    }
}
