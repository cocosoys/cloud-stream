//! M2 验收探针：把 X11 采集真跑一次，打印 topology 行 + 帧的宽高/步长。
//!
//! 用法：`DISPLAY=:99 cargo run --example m2_capture_probe`
//!
//! 走的是服务端自己的 `pipeline::capture::CaptureSource`，不是直接调 scrap，
//! 所以这条路径一通，M3 的编码循环拿到的就是同一份数据。

use std::time::Duration;

use log::{LevelFilter, Metadata, Record};
use scrap::{Frame, TraitPixelBuffer};
use stream_server::pipeline::capture::{geometry_at, CaptureSource};

struct StdoutLogger;
impl log::Log for StdoutLogger {
    fn enabled(&self, _m: &Metadata) -> bool {
        true
    }
    fn log(&self, r: &Record) {
        println!("[{:<5}] {}", r.level(), r.args());
    }
    fn flush(&self) {}
}
static LOGGER: StdoutLogger = StdoutLogger;

fn main() -> anyhow::Result<()> {
    log::set_logger(&LOGGER).ok();
    log::set_max_level(LevelFilter::Info);

    println!("DISPLAY = {:?}", std::env::var("DISPLAY").unwrap_or_default());

    // 可选参数：display 索引（默认 0 = 主屏），用来验证 open_at 的多屏选择。
    let index: u32 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // topology：协议编号顺序（primary 在前）。
    for i in 0..4u32 {
        if let Some(g) = geometry_at(i) {
            println!(
                "geometry[{i}] = {}x{} @ ({}, {})",
                g.width, g.height, g.origin.0, g.origin.1
            );
        }
    }

    let mut src = CaptureSource::open_at(index)?;
    let (w, h) = src.dimensions();
    println!(
        "opened: name={:?} {}x{} gdi={}",
        src.display_name(),
        w,
        h,
        src.is_gdi()
    );

    // 连抓 3 帧，确认不是"只有第一帧好看"。
    for n in 0..3 {
        match src.frame(Duration::from_millis(500)) {
            Ok(Frame::PixelBuffer(pb)) => {
                let stride = pb.stride();
                println!(
                    "frame[{n}]: {}x{} pixfmt={:?} stride={:?} bytes={}",
                    pb.width(),
                    pb.height(),
                    pb.pixfmt(),
                    stride,
                    pb.data().len()
                );
            }
            Ok(Frame::Texture((p, _))) => println!("frame[{n}]: texture {p:?}"),
            Err(e) => println!("frame[{n}]: error {e}"),
        }
    }
    Ok(())
}
