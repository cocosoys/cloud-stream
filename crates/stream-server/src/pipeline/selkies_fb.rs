//! SELKIES-FRAMEBUFFER 1.0 客户端：读 Xvfb 共享出来的屏幕，零拷贝、按 tile 拿变化。
//!
//! 原来的路：`XShmGetImage` 让**服务端**把整屏拷进我们的共享段（一次全屏拷贝），
//! 再用 `XDamage` 问"哪儿变了"（一次往返）。屏幕一大，光这两件事就在每个帧预算里
//! 占 1–2 ms，而且每次都要整屏。
//!
//! 这条路：Xvfb 把屏幕像素放在一个 memfd 里（`res/xvfb/patches/
//! xvfb-zero-copy-shared-framebuffer.patch`），我们只读地映射它；每个客户端自己的
//! watch 是另一个 memfd，里面是一张 16x16 的 tile 位图，服务端在每次绘制**之前**
//! 把要画的 tile 置位，绘制**结束**时如果 watch 已 armed 就 signal 一个 eventfd。
//! 于是：
//!
//! * 不需要请求就能知道"变了没有"（等 eventfd），静止桌面一次 syscall 都不花；
//! * 变的范围精确到 16x16，拷贝只拷这些 tile；
//! * 没有服务端整屏拷贝，没有 `XDamage` 往返；
//! * 一致性靠 fb 头里的 `seq`：绘制期间是奇数，读完再读一次，两次相同才算这一帧。
//!
//! ## 连接
//!
//! FD 传递要求本地 socket 连接（服务端只对 local client 放行）。xlib 不暴露
//! "从应答里收 fd"，xcb 的公开 API 也没有，所以这里自己走一遍 X11 连接：
//! `/tmp/.X11-unix/X<n>` → setup（同 uid 本地连接不需要 cookie）→ 98
//! QueryExtension → 扩展里的 QueryVersion / Watch。这条连接只发三个请求，
//! 应答按顺序读，不需要事件循环。
//!
//! 服务端契约（补丁里的注释）：
//!
//! ```text
//! 0 QueryVersion(major, minor) -> major, minor
//! 1 Watch(watch, drawable)     -> 3 fds：屏幕的 memfd（只读）、watch 的 memfd、
//!                                eventfd；另附 width/height/stride/bpp/
//!                                pixel_offset/tile
//! 2 Unwatch(watch)
//! ```

use std::convert::TryInto;
use std::io;
use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};

use hbb_common::libc;

/// 扩展名字，必须与补丁里的 `SELKIES_FRAMEBUFFER_NAME` 一致。
const EXT_NAME: &str = "SELKIES-FRAMEBUFFER";
/// X11 的 `QueryExtension` 主 opcode。
const OP_QUERY_EXTENSION: u8 = 98;
/// fb 头：`magic, version, width, height, stride, bpp, pixel_offset, retired, seq`。
const HEAD_MAGIC: u32 = 0x4246_4B53;
const HEAD_VERSION: u32 = 1;
/// watch 头：`magic, version, tile, tiles_x, tiles_y, armed`，之后是位图。
const WATCH_HEAD_LEN: usize = 24;
/// 重试上限：服务端一直在画的时候，硬追一帧没有意义，放弃这一轮、下一轮再来。
const READ_ATTEMPTS: u32 = 4;

/// 为什么打不开共享帧缓冲。调用方据此决定"退回 scrap"还是真失败。
#[derive(Debug)]
pub enum OpenError {
    /// 服务端没有这个扩展（库存 Xvfb、或屏幕在 GPU 上）。
    Unsupported(String),
    /// 有扩展但连接/映射失败，值得记 warn。
    Failed(io::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Unsupported(why) => write!(f, "not offered: {why}"),
            OpenError::Failed(err) => write!(f, "{err}"),
        }
    }
}

/// 一次 `Watch` 的成果：三个 fd 加一段几何。
struct Shared {
    fd: RawFd,
    watch_fd: RawFd,
    event_fd: RawFd,
    width: u32,
    height: u32,
    stride: u32,
    pixel_offset: u32,
    tile: u32,
}

/// 一个活着的共享屏幕。
pub struct Framebuffer {
    sock: RawFd,
    opcode: u8,
    /// 下一个 watch 的 X 资源 id（resize 之后要重新 Watch）。
    next_id: u32,
    id_base: u32,
    root: u32,
    shared: Shared,
    /// framebuffer 映射（只读）与它覆盖的 memfd 长度。
    fb_map: *const u8,
    fb_len: usize,
    /// watch 映射（读写）。
    watch_map: *mut u8,
    watch_len: usize,
    tiles_x: u32,
    tiles_y: u32,
    /// 已经拷过整屏一次；之后只拷脏 tile。
    primed: bool,
    /// 上一轮留下的脏 tile 数（统计用）。
    last_tiles: u32,
}

// 这个结构只被采集线程持有；裸指针不跨线程。
unsafe impl Send for Framebuffer {}

impl Framebuffer {
    /// 连上 `display`（`:90` 这种），watch 它的第 `screen` 块屏。
    pub fn open(display: &str, screen: u32) -> Result<Self, OpenError> {
        let num = parse_display(display).ok_or_else(|| {
            OpenError::Unsupported(format!("display {display:?} is not a local :N socket"))
        })?;
        let sock = connect_unix(num).map_err(OpenError::Failed)?;
        let (id_base, root) = setup(sock, screen).map_err(OpenError::Failed)?;
        let opcode = match query_extension(sock) {
            Ok(Some(op)) => op,
            Ok(None) => {
                close(sock);
                return Err(OpenError::Unsupported(format!("server has no {EXT_NAME}")));
            }
            Err(err) => {
                close(sock);
                return Err(OpenError::Failed(err));
            }
        };
        let (major, minor) = query_version(sock, opcode).map_err(OpenError::Failed)?;
        log::info!("selkies-fb: extension {EXT_NAME} {major}.{minor} opcode {opcode}");

        let mut fb = Self {
            sock,
            opcode,
            next_id: id_base | 1,
            id_base,
            root,
            shared: Shared {
                fd: -1,
                watch_fd: -1,
                event_fd: -1,
                width: 0,
                height: 0,
                stride: 0,
                pixel_offset: 0,
                tile: 16,
            },
            fb_map: std::ptr::null(),
            fb_len: 0,
            watch_map: std::ptr::null_mut(),
            watch_len: 0,
            tiles_x: 0,
            tiles_y: 0,
            primed: false,
            last_tiles: 0,
        };
        fb.watch().map_err(OpenError::Failed)?;
        Ok(fb)
    }

    /// 当前屏幕尺寸（Watch 时报的）。
    pub fn dimensions(&self) -> (u32, u32) {
        (self.shared.width, self.shared.height)
    }

    /// 上一次 `read` 拷了多少个 16x16 tile（0 = 没有变化）。
    pub fn last_tiles(&self) -> u32 {
        self.last_tiles
    }

    /// 等一次变化，把变化的像素拷进 `out`（BGRA，紧排）。
    ///
    /// 返回 `false` = 这段时间屏幕没动（或刚好在绘制中途，这一轮跳过）。
    /// 第一次成功读会拷整屏（`primed`），之后只拷脏 tile —— `out` 里其余像素
    /// 还是上一次的内容，正好是编码器要的"整帧"。
    pub fn read(&mut self, timeout: Duration, out: &mut Vec<u8>) -> io::Result<bool> {
        let need = self.shared.width as usize * self.shared.height as usize * 4;
        if out.len() != need {
            out.resize(need, 0);
            self.invalidate();
        }
        // 第一次（或换过 fb 之后）位图是全 1，不用等信号：直接整屏读一次。
        if !self.primed {
            if self.retired() {
                self.watch()?;
            }
            let tiles = self.copy(out)?;
            self.last_tiles = tiles;
            self.primed = tiles > 0;
            return Ok(tiles > 0);
        }
        // 服务端只在 `armed` 时发 eventfd：绘制发生在两次等待之间时，位已经
        // 置上但信号丢了。所以每次先看位图，有脏就不等信号（否则会漏掉半屏
        // 内容，直到下一次有人碰屏幕）。
        //
        // #130: 一次绘制期间 X server 可能 signal 好几次，而位图里那些位已经
        // 被上一轮拷走并清掉了 —— 于是"被唤醒 + 零个脏 tile"会成串出现。旧
        // 实现每遇到一次就 `return Ok(false)`，采集循环因此以 800+ Hz 空转
        // （实测 `it_s=825`、`empty_us=1.13ms`，一个整核烧在 poll + 加锁上，
        // 约等于 11% 的整机）。这里改成用一个**总期限**把这些假唤醒吸收掉：
        // 只有期限真的到了才算"这一拍没有新画面"。
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.has_dirty() {
                if self.retired() {
                    log::info!("selkies-fb: framebuffer retired (screen resized), watching again");
                    self.watch()?;
                    return Ok(false);
                }
                let tiles = self.copy(out)?;
                if tiles > 0 {
                    self.last_tiles = tiles;
                    self.primed = true;
                    return Ok(true);
                }
                // 位图被读了但一块也没拷出来（draw 中途）：下一个循环再等。
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || !self.wait(left)? {
                if self.retired() {
                    self.watch()?;
                }
                self.last_tiles = 0;
                return Ok(false);
            }
        }
    }

    /// 等 eventfd 被 signal。超时返回 false。
    /// 把位图整体置 1：`out` 不可信（新的、别人的、尺寸变过）时，下一次
    /// 拷贝必须整屏重来，否则只拷脏 tile 会让其余像素保持旧值 / 全 0。
    fn invalidate(&mut self) {
        let words = ((self.tiles_x as usize * self.tiles_y as usize) + 63) / 64;
        if words > 0 {
            let bits = unsafe { self.watch_map.add(WATCH_HEAD_LEN) as *mut u64 };
            for i in 0..words {
                unsafe { std::ptr::write_volatile(bits.add(i), u64::MAX) };
            }
        }
        self.primed = false;
    }

    /// 位图里有没有置位的 tile（26 个字，一次缓存行扫）。
    fn has_dirty(&self) -> bool {
        if self.watch_map.is_null() {
            return false;
        }
        let words = ((self.tiles_x as usize * self.tiles_y as usize) + 63) / 64;
        let bits = unsafe { self.watch_map.add(WATCH_HEAD_LEN) as *const u64 };
        for w in 0..words {
            if unsafe { std::ptr::read_volatile(bits.add(w)) } != 0 {
                return true;
            }
        }
        false
    }

    fn wait(&mut self, timeout: Duration) -> io::Result<bool> {
        // armed 必须在等之前置位：服务端只在 armed 时才 signal，
        // 而且绘制结束那一刻才置，错过一次就整轮空转。
        store_u32(self.watch_map, 20, 1);
        let mut pfd = libc::pollfd {
            fd: self.shared.event_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let n = unsafe { libc::poll(&mut pfd, 1, ms.max(0)) };
        if n == 0 {
            return Ok(false);
        }
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // 把计数读空；eventfd 是累加的，一次读到 0 就够。
        let mut count: u64 = 0;
        let r = unsafe { libc::read(self.shared.event_fd, &mut count as *mut u64 as *mut _, 8) };
        if r < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err);
            }
        }
        Ok(true)
    }

    /// 按 tile 位图把变化拷出来，返回拷了多少 tile（0 = 位图空）。
    fn copy(&mut self, out: &mut Vec<u8>) -> io::Result<u32> {
        let bits = unsafe { self.watch_map.add(WATCH_HEAD_LEN) as *mut u64 };
        let width = self.shared.width as usize;
        let height = self.shared.height as usize;
        let stride = self.shared.stride as usize;
        let src = unsafe { self.fb_map.add(self.shared.pixel_offset as usize) };
        let tile = self.shared.tile.max(1) as usize;
        let out_stride = width * 4;
        let mut copied_total = 0u32;

        for attempt in 0..READ_ATTEMPTS {
            // 绘制中途（seq 奇数）不能读；等一拍再来。
            let seq_before = unsafe { self.seq() };
            if seq_before & 1 == 1 {
                std::thread::sleep(Duration::from_micros(200));
                continue;
            }

            // 拷一块就立刻清掉它的位：这样"边拷边画"的 tile 会被服务端重新
            // 置位，下一轮只补这几块，而不是整屏重来。
            let mut copied_this = 0u32;
            for ty in 0..self.tiles_y as usize {
                let y0 = ty * tile;
                if y0 >= height {
                    break;
                }
                let hpx = tile.min(height - y0);
                let row_bits = ty * self.tiles_x as usize;
                let is_set = |bit: usize| -> bool {
                    let word = unsafe { std::ptr::read_volatile(bits.add(bit / 64)) };
                    word >> (bit % 64) & 1 == 1
                };
                let clear = |bit: usize| {
                    let slot = unsafe { &*(bits.add(bit / 64) as *const std::sync::atomic::AtomicU64) };
                    slot.fetch_and(!(1u64 << (bit % 64)), std::sync::atomic::Ordering::SeqCst);
                };
                let mut tx = 0usize;
                while tx < self.tiles_x as usize {
                    if !is_set(row_bits + tx) {
                        tx += 1;
                        continue;
                    }
                    // 连续脏 tile 合并成一条 memcpy：整屏重绘时一行就是 54 块，
                    // 一条 86 KB 的拷贝，而不是 54 条 1 KB。
                    let run_start = tx;
                    let mut run_end = tx + 1;
                    while run_end < self.tiles_x as usize && is_set(row_bits + run_end) {
                        run_end += 1;
                    }
                    let x0 = run_start * tile;
                    let wpx = ((run_end - run_start) * tile).min(width - x0);
                    for row in 0..hpx {
                        let sy = y0 + row;
                        let dx = sy * out_stride + x0 * 4;
                        let sx = sy * stride + x0 * 4;
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src.add(sx),
                                out.as_mut_ptr().add(dx),
                                wpx * 4,
                            );
                        }
                    }
                    for bit in row_bits + run_start..row_bits + run_end {
                        clear(bit);
                    }
                    copied_this += (run_end - run_start) as u32;
                    tx = run_end;
                }
            }

            if copied_this == 0 {
                return Ok(copied_total);
            }
            copied_total += copied_this;

            let seq_after = unsafe { self.seq() };
            if seq_after == seq_before {
                return Ok(copied_total);
            }
            if attempt + 1 == READ_ATTEMPTS {
                log::debug!("selkies-fb: seq moved during read ({seq_before}->{seq_after}), keeping the partial frame");
            }
        }
        Ok(copied_total)
    }

    /// fb 头里的 `seq`（偏移 32：magic/version/width/height/stride/bpp/
    /// pixel_offset/retired 是 8 个 `u32`，`seq` 紧随其后，8 字节对齐）。
    unsafe fn seq(&self) -> u64 {
        std::ptr::read_volatile(self.fb_map.add(32) as *const u64)
    }

    /// 屏幕被 resize 换成了新 memfd：重新 Watch。
    fn retired(&self) -> bool {
        unsafe { std::ptr::read_volatile(self.fb_map.add(28) as *const u32) != 0 }
    }

    /// 重新 Watch（首次与 resize 之后都走这里）。
    fn watch(&mut self) -> io::Result<()> {
        self.unmap();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(2);
        let (shared, fds) = watch_request(self.sock, self.opcode, id, self.root)?;
        self.shared = shared;
        let (fb_fd, watch_fd, _event_fd) = (fds[0], fds[1], fds[2]);

        let head = read_head(fb_fd)?;
        if head.0 != HEAD_MAGIC || head.1 != HEAD_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("framebuffer head magic/version {:#x}/{}", head.0, head.1),
            ));
        }
        let fb_len = self.shared.pixel_offset as usize + self.shared.stride as usize * self.shared.height as usize;
        let watch_len = file_size(watch_fd).unwrap_or_else(|| {
            let tiles = ((self.shared.width + self.shared.tile - 1) / self.shared.tile) as usize
                * ((self.shared.height + self.shared.tile - 1) / self.shared.tile) as usize;
            WATCH_HEAD_LEN + tiles.div_ceil(64) * 8
        });

        self.fb_map = map_read_only(fb_fd, fb_len)?;
        self.fb_len = fb_len;
        self.watch_map = map_read_write(watch_fd, watch_len)?;
        self.watch_len = watch_len;
        // 头是 magic(0) version(4) tile(8) tiles_x(12) tiles_y(16) armed(20)，
        // 位图紧跟其后（24）。早前按 8/12 读，把 tile 当成了 tiles_x，
        // 于是位图下标与 tile 坐标全错位 —— 读到的是别人的 tile。
        self.tiles_x = unsafe { std::ptr::read_volatile(self.watch_map.add(12) as *const u32) };
        self.tiles_y = unsafe { std::ptr::read_volatile(self.watch_map.add(16) as *const u32) };
        if self.tiles_x == 0 || self.tiles_y == 0 {
            self.tiles_x = (self.shared.width + self.shared.tile - 1) / self.shared.tile;
            self.tiles_y = (self.shared.height + self.shared.tile - 1) / self.shared.tile;
        }
        self.primed = false;
        // 位图初始是全 1（服务端这么做），所以第一次一定整屏拷。
        log::info!(
            "selkies-fb: watching {}x{} stride={} tile={} ({}x{} tiles)",
            self.shared.width,
            self.shared.height,
            self.shared.stride,
            self.shared.tile,
            self.tiles_x,
            self.tiles_y
        );
        Ok(())
    }

    fn unmap(&mut self) {
        if !self.fb_map.is_null() && self.fb_len > 0 {
            unsafe { libc::munmap(self.fb_map as *mut _, self.fb_len) };
        }
        if !self.watch_map.is_null() && self.watch_len > 0 {
            unsafe { libc::munmap(self.watch_map as *mut _, self.watch_len) };
        }
        self.fb_map = std::ptr::null();
        self.watch_map = std::ptr::null_mut();
        self.fb_len = 0;
        self.watch_len = 0;
        for fd in [self.shared.fd, self.shared.watch_fd, self.shared.event_fd] {
            if fd >= 0 {
                close(fd);
            }
        }
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        self.unmap();
        close(self.sock);
    }
}

fn file_size(fd: RawFd) -> Option<usize> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return None;
    }
    Some(st.st_size as usize)
}

fn read_head(fd: RawFd) -> io::Result<(u32, u32, u32, u32)> {
    let mut buf = [0u8; 32];
    let r = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut _, 32, 0) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u32::from_le_bytes(buf[0..4].try_into().unwrap()),
        u32::from_le_bytes(buf[4..8].try_into().unwrap()),
        u32::from_le_bytes(buf[8..12].try_into().unwrap()),
        u32::from_le_bytes(buf[12..16].try_into().unwrap()),
    ))
}

fn map_read_only(fd: RawFd, len: usize) -> io::Result<*const u8> {
    let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd, 0) };
    if p as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(p as *const u8)
}

fn map_read_write(fd: RawFd, len: usize) -> io::Result<*mut u8> {
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if p as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(p as *mut u8)
}

fn store_u32(base: *mut u8, offset: usize, value: u32) {
    unsafe { std::ptr::write_volatile(base.add(offset) as *mut u32, value) };
}

fn close(fd: RawFd) {
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
}

/// `:90` / `:90.0` / `unix:90` → 90。远程 display（`host:90`）不支持：FD 传递
/// 只对本地连接有效。
fn parse_display(display: &str) -> Option<u32> {
    let rest = display.strip_prefix("unix:").unwrap_or(display);
    let rest = rest.strip_prefix(':')?;
    let num = rest.split('.').next()?;
    num.parse().ok()
}

fn connect_unix(num: u32) -> io::Result<RawFd> {
    let path = format!("/tmp/.X11-unix/X{num}");
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut addr = libc::sockaddr_un {
        sun_family: libc::AF_UNIX as u16,
        ..unsafe { std::mem::zeroed() }
    };
    {
        let bytes = path.as_bytes();
        for (i, b) in bytes.iter().enumerate() {
            addr.sun_path[i] = *b as libc::c_char;
        }
    }
    let r = unsafe {
        libc::connect(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_un>() as libc::c_uint,
        )
    };
    if r < 0 {
        let err = io::Error::last_os_error();
        close(fd);
        return Err(err);
    }
    Ok(fd)
}

/// 发一条请求并读到一条应答，带上服务端传过来的 FD。
fn call(fd: RawFd, payload: &[u8], want: usize) -> io::Result<(Vec<u8>, Vec<RawFd>)> {
    let mut off = 0;
    while off < payload.len() {
        let r = unsafe { libc::send(fd, payload[off..].as_ptr() as *const _, payload.len() - off, 0) };
        if r <= 0 {
            return Err(io::Error::last_os_error());
        }
        off += r as usize;
    }
    let mut data = Vec::new();
    let mut fds = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while data.len() < want {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "X reply timed out"));
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, left.as_millis() as i32) };
        if n == 0 {
            continue;
        }
        let (chunk, more) = recv_with_fds(fd)?;
        if chunk.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "X connection closed"));
        }
        data.extend_from_slice(&chunk);
        fds.extend(more);
    }
    Ok((data, fds))
}

fn recv_with_fds(fd: RawFd) -> io::Result<(Vec<u8>, Vec<RawFd>)> {
    let mut buf = vec![0u8; 8192];
    // 控制缓冲按 8 字节对齐，够放 8 个 fd。
    let mut ctrl = [0u64; 24];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut _,
        iov_len: buf.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut _;
    msg.msg_controllen = std::mem::size_of_val(&ctrl) as _;
    let r = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT) };
    if r < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            std::thread::sleep(Duration::from_millis(1));
            return Ok((Vec::new(), Vec::new()));
        }
        return Err(err);
    }
    buf.truncate(r as usize);
    let mut fds = Vec::new();
    unsafe {
        let mut cmsg = (msg.msg_control as *const u8).cast::<libc::cmsghdr>();
        let header = std::mem::size_of::<libc::cmsghdr>();
        // 单条控制消息就够（服务端一次最多 3 个 fd）。
        if !cmsg.is_null() && (*cmsg).cmsg_len as usize > header {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*cmsg).cmsg_len as usize - header) / std::mem::size_of::<RawFd>();
                let base = (cmsg as *const u8).add(header) as *const RawFd;
                for i in 0..count {
                    fds.push(std::ptr::read_unaligned(base.add(i)));
                }
            }
        }
    }
    Ok((buf, fds))
}

/// setup：byte order + 协议版本 + 空授权。本地同 uid 连接不需要 cookie
/// （Xvfb 是我们自己起的、没有 `-auth`）。
fn setup(fd: RawFd, screen: u32) -> io::Result<(u32, u32)> {
    let req = [
        b'l', 0u8, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let (data, _) = call(fd, &req, 8)?;
    if data[0] != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("X setup refused (status {})", data[0]),
        ));
    }
    let extra = u16::from_le_bytes([data[6], data[7]]) as usize * 4;
    let mut head = data;
    while head.len() < 8 + extra {
        let more = recv_with_fds(fd)?.0;
        if more.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        head.extend_from_slice(&more);
    }
    let id_base = u32::from_le_bytes(head[12..16].try_into().unwrap());
    let n_vendor = u16::from_le_bytes([head[24], head[25]]) as usize;
    let n_formats = head[29] as usize;
    let mut off = 40 + n_vendor.div_ceil(4) * 4 + n_formats * 8;
    for _ in 0..screen {
        let n_depths = head[off + 39] as usize;
        let mut o = off + 40;
        for _ in 0..n_depths {
            let n_visual = u16::from_le_bytes([head[o + 2], head[o + 3]]) as usize;
            o += 8 + n_visual * 24;
        }
        off = o;
    }
    let root = u32::from_le_bytes(head[off..off + 4].try_into().unwrap());
    Ok((id_base, root))
}

fn query_extension(fd: RawFd) -> io::Result<Option<u8>> {
    let name = EXT_NAME.as_bytes();
    let padded = name.len().div_ceil(4) * 4;
    let mut req = Vec::with_capacity(8 + padded);
    req.push(OP_QUERY_EXTENSION);
    req.push(0);
    req.extend_from_slice(&((2 + padded / 4) as u16).to_le_bytes());
    req.extend_from_slice(&(name.len() as u16).to_le_bytes());
    req.extend_from_slice(&[0u8; 2]);
    req.extend_from_slice(name);
    req.resize(8 + padded, 0);
    let (data, _) = call(fd, &req, 32)?;
    if data[8] == 0 {
        return Ok(None);
    }
    Ok(Some(data[9]))
}

fn query_version(fd: RawFd, opcode: u8) -> io::Result<(u32, u32)> {
    let req = [opcode, 0, 3, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    let (data, _) = call(fd, &req, 32)?;
    Ok((
        u32::from_le_bytes(data[8..12].try_into().unwrap()),
        u32::from_le_bytes(data[12..16].try_into().unwrap()),
    ))
}

fn watch_request(fd: RawFd, opcode: u8, watch: u32, drawable: u32) -> io::Result<(Shared, Vec<RawFd>)> {
    let req = [
        opcode, 1, 3, 0,
        watch.to_le_bytes()[0], watch.to_le_bytes()[1], watch.to_le_bytes()[2], watch.to_le_bytes()[3],
        drawable.to_le_bytes()[0], drawable.to_le_bytes()[1], drawable.to_le_bytes()[2], drawable.to_le_bytes()[3],
    ];
    let (data, fds) = call(fd, &req, 32)?;
    if data[0] != 1 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("Watch failed (error reply type {})", data[0]),
        ));
    }
    if fds.len() < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Watch returned {} fd(s), expected 3", fds.len()),
        ));
    }
    let field = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    Ok((
        Shared {
            fd: fds[0],
            watch_fd: fds[1],
            event_fd: fds[2],
            width: field(8),
            height: field(12),
            stride: field(16),
            pixel_offset: field(24),
            tile: field(28),
        },
        fds,
    ))
}
