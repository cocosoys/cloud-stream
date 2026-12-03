//! Upbound command routing and downbound message whitelist (design 5.5 / 5.7).
//!
//! Stage1 boundary: the A-group side effects and outbound JSON are wired in the
//! signaling/webrtc assembly (stage 5.2/5.3, task #35); this module owns the
//! classifier, the builders and the input sink trait.

// 双平台切开（M1）：Windows 实现原样保留在 clipboard_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "clipboard_win.rs"]
pub mod clipboard;
#[cfg(not(windows))]
#[path = "clipboard_linux.rs"]
pub mod clipboard;
pub mod clipboard_image;
pub mod commands;
// #89: host display-mode control (the "match my viewport" toolbar switch).
// 双平台切开（M1）：Windows 实现原样保留在 display_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "display_win.rs"]
pub mod display;
#[cfg(not(windows))]
#[path = "display_linux.rs"]
pub mod display;
// #17: virtual gamepad (ViGEmBus). The frontend has sent `js,*` since the WR
// core was written; this is the missing injection half, plus the rumble uplink
// that carries motor state back to the client's pad.
// 双平台切开（M1）：Windows 实现原样保留在 gamepad_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "gamepad_win.rs"]
pub mod gamepad;
#[cfg(not(windows))]
#[path = "gamepad_linux.rs"]
pub mod gamepad;
// #96: how long the game-mode ghost pointer stays on screen (a number to
// announce; the page runs the timer).
pub mod ghost;
// #90: host UI scaling and pointer DPI (the screen section's two knobs).
// 双平台切开（M1）：Windows 实现原样保留在 hostui_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "hostui_win.rs"]
pub mod hostui;
#[cfg(not(windows))]
#[path = "hostui_linux.rs"]
pub mod hostui;
pub mod input_stub;
pub mod output;
// 双平台切开（M1）：Windows 实现原样保留在 win_input_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "win_input_win.rs"]
pub mod win_input;
#[cfg(not(windows))]
#[path = "win_input_linux.rs"]
pub mod win_input;

pub use clipboard::{ClipboardSink, read_clipboard_update};
pub use commands::{classify, settings_identity, Action};
pub use gamepad::GamepadHub;
pub use input_stub::InputSinkRef;
pub use win_input::WinInputSink;
pub use output::{
    connection, cursor, pipeline, server_settings, stream_info, stream_stats, system, StreamInfo,
    StreamStats,
};
