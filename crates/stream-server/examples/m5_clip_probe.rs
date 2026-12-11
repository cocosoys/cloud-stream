//! M5 剪贴板验收探针。
//!
//! 两条方向各验一次，走的都是服务端真实调用的函数：
//!   DISPLAY=:98 m5_clip_probe read            // 读主机 CLIPBOARD（外部程序写的）
//!   DISPLAY=:98 m5_clip_probe write "文字"     // 写成 CLIPBOARD（外部程序来粘贴）
//!
//! 联合 `xclip` 用，就能验"跨进程"而不是自己跟自己说话。

#[cfg(not(windows))]
use std::time::Duration;

/// 这个探针验的是 X11 的 CLIPBOARD 所有权，Windows 上没有对应语义；
/// `ClipboardSink::uplink_bytes()` 也只存在于 Linux 实现里。
#[cfg(windows)]
fn main() {
    eprintln!("m5_clip_probe 只用于 Linux/X11（需要 DISPLAY 与 xclip）");
}

#[cfg(not(windows))]
fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "read".to_owned());
    println!("display = {:?}  mode = {mode}", std::env::var("DISPLAY"));

    match mode.as_str() {
        "read" => {
            let msgs = stream_server::dispatch::clipboard::read_clipboard_update();
            println!("read_clipboard_update -> {} 条", msgs.len());
            for m in &msgs {
                println!("  dc: {m}");
            }
            let ws = stream_server::dispatch::clipboard::read_clipboard_ws_messages();
            println!("read_clipboard_ws_messages -> {} 条", ws.len());
            for m in &ws {
                println!("  ws: {m}");
            }
        }
        "write" => {
            let text = std::env::args().nth(2).unwrap_or_default();
            let sink = stream_server::dispatch::clipboard::ClipboardSink::default();
            let b64 = {
                use base64::engine::general_purpose::STANDARD;
                use base64::Engine;
                STANDARD.encode(text.as_bytes())
            };
            sink.handle_line(&format!("cw,{b64}"));
            println!("已投递 {} 字节，等 owner 线程抢所有权…", text.len());
            std::thread::sleep(Duration::from_millis(600));
            println!("uplink_bytes = {}", sink.uplink_bytes());
        }
        "hold" => {
            // 写成 CLIPBOARD 后保持连接 N 秒：X11 的剪贴板内容活在 owner 进程里，
            // 进程一退内容就没了 —— 外部程序要在这段时间内来粘贴。
            let text = std::env::args().nth(2).unwrap_or_default();
            let secs: u64 = std::env::args()
                .nth(3)
                .and_then(|s| s.parse().ok())
                .unwrap_or(8);
            let sink = stream_server::dispatch::clipboard::ClipboardSink::default();
            let b64 = {
                use base64::engine::general_purpose::STANDARD;
                use base64::Engine;
                STANDARD.encode(text.as_bytes())
            };
            sink.handle_line(&format!("cw,{b64}"));
            std::thread::sleep(Duration::from_millis(600));
            println!("HOLDING {} 字节，{secs}s 内可粘贴", sink.uplink_bytes());
            std::thread::sleep(Duration::from_secs(secs));
        }
        other => println!("未知模式 {other}（read | write <text> | hold <text> <secs>）"),
    }
}
