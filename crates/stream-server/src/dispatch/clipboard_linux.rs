//! Linux 剪贴板通道（M5：X11 selection，文本优先）
//!
//! Windows 侧是"打开剪贴板 → 读/写一段内存"，一个函数就完了。X11 完全不是
//! 这个形状：**剪贴板不是一块存储，是一次所有权（selection ownership）**。
//!
//! * **下行（主机 → 浏览器）**：我们要当"请求方"。`XConvertSelection` 问当前
//!   所有者要 `UTF8_STRING`，然后等 `SelectionNotify`；对方可能不回（有的程序
//!   直接拒绝），所以必须有超时，不能死等。数据超过阈值时对方会用 `INCR`
//!   协议分块，得一块一块接。
//! * **上行（浏览器 → 主机）**：我们要当"所有者"。`XSetSelectionOwner` 之后，
//!   别的程序按 Ctrl+V 会向我们发 `SelectionRequest`，**必须有人在事件循环里
//!   应答**——应答晚一步，对方的粘贴就是空的。所以这里有一条常驻线程，持有一
//!   个 1x1 的窗口当 owner。
//!
//! 这一版是**文本优先**：`UTF8_STRING` / `STRING` / `TEXT` 三个 target 全支持，
//! 图片（`image/png`）还没接。上行收到图片会明确记一条 warn 并丢弃，而不是写
//! 一坨二进制进去让粘贴出垃圾。

use std::os::raw::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;

/// 一条下行消息能塞多少原始字节。文本远小于这个值，留在这里是为了和 Windows
/// 侧的分片阈值保持一致（超过就走 `clipboard-msg-start/-data/-end`）。
const DOWNLINK_CHUNK_RAW: usize = 36 * 1024;

#[allow(non_camel_case_types)]
type Display = c_void;
#[allow(non_camel_case_types)]
type Window = c_ulong;
#[allow(non_camel_case_types)]
type Atom = c_ulong;
#[allow(non_camel_case_types)]
type Time = c_ulong;

const PROPERTY_CHANGE_MASK: c_long = 1 << 22;
const PROP_MODE_REPLACE: c_int = 0;
const ANY_PROPERTY_TYPE: Atom = 0;
const XA_STRING: Atom = 31;
const SUCCESS: c_int = 0;

const SEL_NOTIFY: c_int = 31;
const SEL_REQUEST: c_int = 30;
const PROPERTY_NOTIFY: c_int = 28;
const PROPERTY_NEW_VALUE: c_int = 0;

/// `XEvent` 是 24 个 long 的联合体（64 位上是 192 字节）。所有我们要读的字段
/// 都在前 10 个 long 里，按下标取比给每种事件写一个 `#[repr(C)]` 结构安全 ——
/// 少写一个字段就是读到邻居内存。
#[repr(C)]
#[derive(Copy, Clone)]
struct XEvent {
    pad: [c_long; 24],
}

impl XEvent {
    fn at(&self, i: usize) -> c_long {
        self.pad[i]
    }
    fn kind(&self) -> c_int {
        self.pad[0] as c_int
    }
}

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(name: *const c_char) -> *mut Display;
    fn XCloseDisplay(dpy: *mut Display) -> c_int;
    fn XDefaultRootWindow(dpy: *mut Display) -> Window;
    fn XCreateSimpleWindow(
        dpy: *mut Display,
        parent: Window,
        x: c_int,
        y: c_int,
        width: c_uint,
        height: c_uint,
        border_width: c_uint,
        border: c_ulong,
        background: c_ulong,
    ) -> Window;
    fn XInternAtom(dpy: *mut Display, name: *const c_char, only_if_exists: c_int) -> Atom;
    fn XSetSelectionOwner(dpy: *mut Display, selection: Atom, owner: Window, time: Time) -> c_int;
    fn XGetSelectionOwner(dpy: *mut Display, selection: Atom) -> Window;
    fn XConvertSelection(
        dpy: *mut Display,
        selection: Atom,
        target: Atom,
        property: Atom,
        requestor: Window,
        time: Time,
    ) -> c_int;
    fn XGetWindowProperty(
        dpy: *mut Display,
        w: Window,
        property: Atom,
        long_offset: c_long,
        long_length: c_long,
        delete: c_int,
        req_type: Atom,
        actual_type: *mut Atom,
        actual_format: *mut c_int,
        nitems: *mut c_ulong,
        bytes_after: *mut c_ulong,
        prop: *mut *mut u8,
    ) -> c_int;
    fn XChangeProperty(
        dpy: *mut Display,
        w: Window,
        property: Atom,
        type_: Atom,
        format: c_int,
        mode: c_int,
        data: *const u8,
        nelements: c_int,
    ) -> c_int;
    fn XSelectInput(dpy: *mut Display, w: Window, mask: c_long) -> c_int;
    fn XSendEvent(
        dpy: *mut Display,
        w: Window,
        propagate: c_int,
        mask: c_long,
        ev: *mut XEvent,
    ) -> c_int;
    fn XFlush(dpy: *mut Display) -> c_int;
    fn XSync(dpy: *mut Display, discard: c_int) -> c_int;
    fn XFree(data: *mut c_void) -> c_int;
    fn XConnectionNumber(dpy: *mut Display) -> c_int;
    fn XPending(dpy: *mut Display) -> c_int;
    fn XNextEvent(dpy: *mut Display, ev: *mut XEvent) -> c_int;
}

struct Conn {
    dpy: *mut Display,
    win: Window,
    clipboard: Atom,
    utf8: Atom,
    text: Atom,
    targets: Atom,
    incr: Atom,
    sel_data: Atom,
}

unsafe impl Send for Conn {}

impl Conn {
    fn open() -> Option<Conn> {
        unsafe {
            let dpy = XOpenDisplay(std::ptr::null());
            if dpy.is_null() {
                log::debug!("[linux:clipboard] 打不开 $DISPLAY");
                return None;
            }
            let root = XDefaultRootWindow(dpy);
            let win = XCreateSimpleWindow(dpy, root, 0, 0, 1, 1, 0, 0, 0);
            XSelectInput(dpy, win, PROPERTY_CHANGE_MASK);
            Some(Conn {
                dpy,
                win,
                clipboard: XInternAtom(dpy, b"CLIPBOARD\0".as_ptr() as *const c_char, 0),
                utf8: XInternAtom(dpy, b"UTF8_STRING\0".as_ptr() as *const c_char, 0),
                text: XInternAtom(dpy, b"TEXT\0".as_ptr() as *const c_char, 0),
                targets: XInternAtom(dpy, b"TARGETS\0".as_ptr() as *const c_char, 0),
                incr: XInternAtom(dpy, b"INCR\0".as_ptr() as *const c_char, 0),
                sel_data: XInternAtom(dpy, b"SEL_DATA\0".as_ptr() as *const c_char, 0),
            })
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            unsafe { XCloseDisplay(self.dpy) };
        }
    }
}

/// 等 fd 可读，最多 `ms` 毫秒。Xlib 没有带超时的 `XNextEvent`，所以先 poll
/// 再取事件：否则一个不回 `SelectionNotify` 的程序就能把这条线程钉死。
fn wait_readable(fd: c_int, ms: i32) -> bool {
    use hbb_common::libc::{poll, pollfd, POLLIN};
    let mut p = pollfd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    unsafe { poll(&mut p, 1, ms) > 0 }
}

// 取下一个 X 事件，最多等到 `deadline`。**先看 Xlib 自己的队列，再 poll fd**：
// Xlib 一次 read 会把 socket 上的数据全部搬进内部缓冲区，此后 fd 不再可读，
// 后面的 `poll` 会一直等到超时 —— SelectionNotify 明明已经躺在队列里也拿不到，
// 表现为"每次读剪贴板都白等 400 ms，然后靠下一次 target 的请求捡到上一次的回复"。
// `XPending` 会把内部队列和 socket 都算进来，是这里唯一的正确入口。
unsafe fn next_event_within(dpy: *mut Display, fd: c_int, deadline: Instant) -> Option<XEvent> {
    loop {
        if XPending(dpy) > 0 {
            let mut ev = XEvent { pad: [0; 24] };
            XNextEvent(dpy, &mut ev);
            return Some(ev);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        if !wait_readable(fd, left.as_millis().min(i32::MAX as u128) as i32) {
            return None;
        }
    }
}

// ---------------------------------------------------------------------------
// 下行：读主机剪贴板
// ---------------------------------------------------------------------------

/// 一次 `XConvertSelection` 事务。返回文本，或者 None（没有所有者 / 没回 /
/// 内容不是文本）。
fn read_text(timeout: Duration) -> Option<String> {
    let c = unsafe { Conn::open() }?;
    unsafe {
        let owner = XGetSelectionOwner(c.dpy, c.clipboard);
        if owner == 0 {
            log::debug!("[linux:clipboard] CLIPBOARD 当前没有所有者");
            return None;
        }
        // 优先 UTF8_STRING；很多老程序只认 STRING，所以拒绝了再用 STRING 问一次。
        for target in [c.utf8, XA_STRING] {
            if let Some(text) = request_text(&c, target, timeout) {
                return Some(text);
            }
        }
        None
    }
}

unsafe fn request_text(c: &Conn, target: Atom, timeout: Duration) -> Option<String> {
    XConvertSelection(c.dpy, c.clipboard, target, c.sel_data, c.win, 0);
    XFlush(c.dpy);
    let deadline = Instant::now() + timeout;
    let fd = XConnectionNumber(c.dpy);

    // 1) 等 SelectionNotify
    let mut prop = 0 as Atom;
    loop {
        let ev = match next_event_within(c.dpy, fd, deadline) {
            Some(ev) => ev,
            None => {
                log::debug!("[linux:clipboard] 等 SelectionNotify 超时（target {target}）");
                return None;
            }
        };
        if ev.kind() == SEL_NOTIFY {
            // XSelectionEvent: [4]=requestor [5]=selection [6]=target [7]=property
            prop = ev.at(7) as Atom;
            break;
        }
    }
    if prop == 0 {
        log::debug!("[linux:clipboard] 所有者拒绝了 target {target}");
        return None;
    }

    // 2) 读属性；INCR 时分块接
    let (ty, data) = get_property(c, prop, true)?;
    if ty == c.incr {
        let mut out = Vec::new();
        loop {
            let ev = match next_event_within(c.dpy, fd, deadline) {
                Some(ev) => ev,
                None => {
                    log::warn!("[linux:clipboard] INCR 传输超时，已收 {} 字节", out.len());
                    break;
                }
            };
            if ev.kind() != PROPERTY_NOTIFY {
                continue;
            }
            // XPropertyEvent: [4]=window [5]=atom [6]=time [7]=state
            if ev.at(5) as Atom != prop || ev.at(7) as c_int != PROPERTY_NEW_VALUE {
                continue;
            }
            match get_property(c, prop, true) {
                Some((_, chunk)) if chunk.is_empty() => break, // 零长度 = 结束
                Some((_, chunk)) => out.extend_from_slice(&chunk),
                None => break,
            }
        }
        if out.is_empty() {
            return None;
        }
        return Some(String::from_utf8_lossy(&out).into_owned());
    }

    if ty != c.utf8 && ty != c.text && ty != XA_STRING {
        log::debug!("[linux:clipboard] target {target} 回来的类型是 {ty}，不是文本");
        return None;
    }
    if data.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&data).into_owned())
}

unsafe fn get_property(c: &Conn, prop: Atom, delete: bool) -> Option<(Atom, Vec<u8>)> {
    let mut ty: Atom = 0;
    let mut format: c_int = 0;
    let mut nitems: c_ulong = 0;
    let mut after: c_ulong = 0;
    let mut data: *mut u8 = std::ptr::null_mut();
    let rc = XGetWindowProperty(
        c.dpy,
        c.win,
        prop,
        0,
        // long_length 的单位是 32 位字，这里一次要够 1 MiB
        256 * 1024,
        if delete { 1 } else { 0 },
        ANY_PROPERTY_TYPE,
        &mut ty,
        &mut format,
        &mut nitems,
        &mut after,
        &mut data,
    );
    if rc != SUCCESS || data.is_null() {
        return None;
    }
    let bytes = if format == 8 {
        std::slice::from_raw_parts(data, nitems as usize).to_vec()
    } else if format == 32 {
        // 32 位属性按 long 存，小端机上每个 long 的低 4 字节就是值
        let longs = std::slice::from_raw_parts(data as *const c_long, nitems as usize);
        longs
            .iter()
            .flat_map(|v| (*v as u32).to_le_bytes())
            .collect()
    } else {
        Vec::new()
    };
    XFree(data as *mut c_void);
    Some((ty, bytes))
}

// ---------------------------------------------------------------------------
// 上行：当所有者并应答 SelectionRequest
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    /// 待发布到主机剪贴板的文本。`Some` 表示"内容变了，去抢所有权"。
    pending: Mutex<Option<String>>,
    /// 当前我们持有并对外应答的内容。
    serving: Mutex<Option<String>>,
    /// 上行累计收到的字节（面板/日志用）。
    bytes: Mutex<u64>,
    started: AtomicBool,
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(Shared::default)
}

/// 起常驻的 owner 线程。只起一次；失败（没有 DISPLAY）就记一条并放弃，
/// 后续 `publish` 只累加计数器，不报错 —— 剪贴板不通不该让会话失败。
fn ensure_owner_thread() {
    let s = shared();
    if s.started.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("clipboard-owner".to_owned())
        .spawn(|| {
            let Some(c) = (unsafe { Conn::open() }) else {
                log::warn!("[linux:clipboard] 没有 X 连接，上行剪贴板不可用");
                return;
            };
            log::info!("[linux:clipboard] 所有者线程就绪（CLIPBOARD，文本）");
            owner_loop(&c);
        })
        .expect("spawn clipboard-owner");
}

fn owner_loop(c: &Conn) {
    let s = shared();
    let fd = unsafe { XConnectionNumber(c.dpy) };
    loop {
        // 有新的内容要发布：抢所有权 + 记下来准备应答
        {
            let mut p = s.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(text) = p.take() {
                unsafe {
                    XSetSelectionOwner(c.dpy, c.clipboard, c.win, 0);
                    XSync(c.dpy, 0);
                    let owner = XGetSelectionOwner(c.dpy, c.clipboard);
                    if owner != c.win {
                        log::warn!(
                            "[linux:clipboard] 抢所有权失败（owner={owner}，want {}）——\
                             可能有剪贴板管理器在抢",
                            c.win
                        );
                    }
                }
                let n = text.len();
                *s.serving.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
                log::info!("[linux:clipboard] 已发布 {n} 字节到 CLIPBOARD");
            }
        }

        // 等事件；50 ms 一轮，既能让 pending 及时生效，又不空转烧 CPU
        if !wait_readable(fd, 50) {
            continue;
        }
        loop {
            if unsafe { XPending(c.dpy) } <= 0 {
                break;
            }
            let mut ev = XEvent { pad: [0; 24] };
            unsafe { XNextEvent(c.dpy, &mut ev) };
            if ev.kind() == SEL_REQUEST {
                unsafe { answer_request(c, &ev, s) };
            }
        }
    }
}

/// 应答一次 `SelectionRequest`：把内容写进请求方的属性，然后回
/// `SelectionNotify`。`property == None` 表示"这个 target 我不给"。
unsafe fn answer_request(c: &Conn, ev: &XEvent, s: &Shared) {
    // XSelectionRequestEvent: [4]=owner [5]=requestor [6]=selection
    //                          [7]=target  [8]=property  [9]=time
    let requestor = ev.at(5) as Window;
    let target = ev.at(7) as Atom;
    let prop = ev.at(8) as Atom;
    let time = ev.at(9) as Time;

    let text = s
        .serving
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    let mut reply_prop = 0 as Atom;
    match (target, text) {
        // TARGETS：告诉对方我能给什么，粘贴菜单/富文本程序会先问这个
        (t, _) if t == c.targets => {
            let list: [c_long; 4] = [
                c.targets as c_long,
                c.utf8 as c_long,
                XA_STRING as c_long,
                c.text as c_long,
            ];
            XChangeProperty(
                c.dpy,
                requestor,
                prop,
                c.targets,
                32,
                PROP_MODE_REPLACE,
                list.as_ptr() as *const u8,
                list.len() as c_int,
            );
            reply_prop = prop;
        }
        (t, Some(body)) if t == c.utf8 || t == c.text || t == XA_STRING => {
            XChangeProperty(
                c.dpy,
                requestor,
                prop,
                t,
                8,
                PROP_MODE_REPLACE,
                body.as_bytes().as_ptr(),
                body.len() as c_int,
            );
            reply_prop = prop;
        }
        _ => {
            log::debug!("[linux:clipboard] 拒绝 target {target}（暂无对应格式）");
        }
    }

    // XSelectionEvent: [4]=requestor [5]=selection [6]=target [7]=property [8]=time
    let mut note = XEvent { pad: [0; 24] };
    note.pad[0] = SEL_NOTIFY as c_long;
    note.pad[1] = 0;
    note.pad[2] = 1; // send_event = True
    note.pad[3] = c.dpy as c_long;
    note.pad[4] = requestor as c_long;
    note.pad[5] = c.clipboard as c_long;
    note.pad[6] = target as c_long;
    note.pad[7] = reply_prop as c_long;
    note.pad[8] = time as c_long;
    XSendEvent(c.dpy, requestor, 0, 0, &mut note);
    XFlush(c.dpy);
}

fn publish_text(text: String) {
    ensure_owner_thread();
    let n = text.len() as u64;
    *shared().bytes.lock().unwrap_or_else(|e| e.into_inner()) += n;
    *shared().pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
}

// ---------------------------------------------------------------------------
// 下行消息编码（与 Windows 侧同一族）
// ---------------------------------------------------------------------------

fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn clipboard_messages(mime: &str, bytes: &[u8]) -> Vec<String> {
    if bytes.len() < DOWNLINK_CHUNK_RAW {
        return vec![hbb_common::serde_json::json!({
            "type": "clipboard-msg",
            "data": { "mime_type": mime, "content": b64(bytes), "secret": false }
        })
        .to_string()];
    }
    let mut out = vec![hbb_common::serde_json::json!({
        "type": "clipboard-msg-start",
        "data": { "mime_type": mime, "total_size": bytes.len(), "secret": false }
    })
    .to_string()];
    for chunk in bytes.chunks(DOWNLINK_CHUNK_RAW) {
        out.push(
            hbb_common::serde_json::json!({
                "type": "clipboard-msg-data",
                "data": { "content": b64(chunk) }
            })
            .to_string(),
        );
    }
    out.push(
        hbb_common::serde_json::json!({ "type": "clipboard-msg-end", "data": {} }).to_string(),
    );
    out
}

/// 以 `[0x01]` 帧下发到客户端的剪贴板更新。
pub fn read_clipboard_update() -> Vec<String> {
    match read_text(Duration::from_millis(400)) {
        Some(text) => {
            log::info!("REQUEST_CLIPBOARD: 文本 {} 字节", text.len());
            clipboard_messages("text/plain", text.as_bytes())
        }
        None => {
            log::debug!("REQUEST_CLIPBOARD: 主机剪贴板没有文本");
            clipboard_messages("text/plain", b"")
        }
    }
}

/// 媒体 socket 上的剪贴板消息（WS 语法：`clipboard,<b64>`）。
pub fn read_clipboard_ws_messages() -> Vec<String> {
    match read_text(Duration::from_millis(400)) {
        Some(text) => {
            log::info!("clipboard (ws): 文本 {} 字节", text.len());
            vec![format!("clipboard,{}", b64(text.as_bytes()))]
        }
        None => vec!["clipboard,".to_owned()],
    }
}

// ---------------------------------------------------------------------------
// 上行解析
// ---------------------------------------------------------------------------

/// 分片重组状态。和 Windows 侧同一套语法：`cw` / `cws+cwd+cwe`（文本），
/// `cb` / `cbs+cbd+cbe`（二进制）。
#[derive(Default)]
struct ChunkState {
    tid: String,
    mime: String,
    total: u64,
    buf: Vec<u8>,
}

impl ChunkState {
    /// 吃一行，返回"凑齐了"的 (mime, bytes)。
    fn feed(&mut self, line: &str) -> Option<(String, Vec<u8>)> {
        let (head, rest) = line.split_once(',').unwrap_or((line, ""));
        match head {
            "cw" => {
                let bytes = decode_b64(rest)?;
                Some(("text/plain".to_owned(), bytes))
            }
            "cws" => {
                let mut f = rest.splitn(2, ',');
                self.tid = f.next().unwrap_or("").to_owned();
                self.total = f.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                self.mime = "text/plain".to_owned();
                self.buf.clear();
                None
            }
            "cb" => {
                let (mime, payload) = rest.split_once(',')?;
                let bytes = decode_b64(payload)?;
                Some((mime.to_owned(), bytes))
            }
            "cbs" => {
                let mut f = rest.splitn(3, ',');
                self.tid = f.next().unwrap_or("").to_owned();
                self.mime = f
                    .next()
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                self.total = f.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                self.buf.clear();
                None
            }
            "cwd" | "cbd" => {
                let (tid, payload) = rest.split_once(',')?;
                if self.tid != tid {
                    self.tid = tid.to_owned();
                    self.buf.clear();
                }
                self.buf.extend_from_slice(&decode_b64(payload)?);
                None
            }
            "cwe" | "cbe" => {
                if self.tid != rest {
                    self.buf.clear();
                    self.tid.clear();
                    return None;
                }
                let got = self.buf.len() as u64;
                if got == 0 || (self.total > 0 && got != self.total) {
                    log::warn!("clipboard 上行尺寸不符（{got} vs {}），丢弃", self.total);
                    self.buf.clear();
                    self.tid.clear();
                    return None;
                }
                let mime = std::mem::take(&mut self.mime);
                let bytes = std::mem::take(&mut self.buf);
                self.tid.clear();
                Some((mime, bytes))
            }
            _ => {
                log::debug!("unhandled clipboard line: {line}");
                None
            }
        }
    }
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    STANDARD.decode(s).ok().filter(|v| !v.is_empty())
}

/// 剪贴板通道。Linux 侧常驻一条 owner 线程，这里只做解析和投递。
#[derive(Default)]
pub struct ClipboardSink {
    chunk: Mutex<ChunkState>,
    /// 图片目标（`image/png`）提示过一次就不再刷屏
    image_warned: AtomicBool,
}

impl ClipboardSink {
    /// 浏览器发来的剪贴板分片。
    pub fn handle_line(&self, line: &str) {
        let done = {
            let mut st = self.chunk.lock().unwrap_or_else(|p| p.into_inner());
            st.feed(line)
        };
        let Some((mime, bytes)) = done else {
            return;
        };
        if mime.starts_with("text/") {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            log::info!("clipboard 上行：{mime} {} 字节", bytes.len());
            publish_text(text);
            return;
        }
        if !self.image_warned.swap(true, Ordering::Relaxed) {
            log::warn!(
                "clipboard 上行：{mime} {} 字节暂不支持（M5 文本优先，图片随后补）",
                bytes.len()
            );
        }
    }

    /// 上行累计字节数（面板/自检用）。
    pub fn uplink_bytes(&self) -> u64 {
        *shared().bytes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downlink_text_uses_the_message_family_the_page_reads() {
        let msgs = clipboard_messages("text/plain", "hello".as_bytes());
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("\"type\":\"clipboard-msg\""));
        assert!(msgs[0].contains("\"mime_type\":\"text/plain\""));
        assert!(msgs[0].contains("aGVsbG8="));
    }

    #[test]
    fn large_payload_is_framed_with_raw_byte_total() {
        let raw = vec![7u8; DOWNLINK_CHUNK_RAW * 2 + 5];
        let msgs = clipboard_messages("text/plain", &raw);
        assert!(msgs[0].contains("clipboard-msg-start"));
        assert!(msgs[0].contains(&format!("\"total_size\":{}", raw.len())));
        assert!(msgs.last().unwrap().contains("clipboard-msg-end"));
        assert_eq!(msgs.len(), 1 + 3 + 1);
    }

    #[test]
    fn single_chunk_text_is_reassembled() {
        let mut st = ChunkState::default();
        let payload = STANDARD.encode("粘贴进来的文字".as_bytes());
        let got = st.feed(&format!("cw,{payload}")).expect("应有完整载荷");
        assert_eq!(got.0, "text/plain");
        assert_eq!(String::from_utf8_lossy(&got.1), "粘贴进来的文字");
    }

    #[test]
    fn multipart_text_is_reassembled_in_order() {
        let mut st = ChunkState::default();
        assert!(st.feed("cws,t1,6").is_none());
        assert!(st
            .feed(&format!("cwd,t1,{}", STANDARD.encode(b"abc")))
            .is_none());
        assert!(st
            .feed(&format!("cwd,t1,{}", STANDARD.encode(b"def")))
            .is_none());
        let got = st.feed("cwe,t1").expect("凑齐了");
        assert_eq!(got.1, b"abcdef");
    }

    #[test]
    fn multipart_with_wrong_total_is_dropped() {
        let mut st = ChunkState::default();
        st.feed("cws,t2,10");
        st.feed(&format!("cwd,t2,{}", STANDARD.encode(b"abc")));
        assert!(
            st.feed("cwe,t2").is_none(),
            "声明 10 字节实际 3 字节必须丢弃"
        );
    }

    #[test]
    fn image_uplink_is_not_written_as_garbage() {
        // 二进制没有 X 也走到"暂不支持"分支：不 panic、也不发布文本
        let sink = ClipboardSink::default();
        let payload = STANDARD.encode([0x89u8, b'P', b'N', b'G']);
        sink.handle_line(&format!("cb,image/png,{payload}"));
        assert_eq!(sink.uplink_bytes(), 0);
    }
}
