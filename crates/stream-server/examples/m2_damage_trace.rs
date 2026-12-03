//! 逐次追踪：每一次改色 → 到底有没有拿到「与上一帧不同」的帧。
//! 直接走 `CaptureSource`（不经 worker），把丢帧点打出来。
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::process::Command;
use std::time::{Duration, Instant};

use log::{LevelFilter, Metadata, Record};
use scrap::{Frame, TraitPixelBuffer};
use stream_server::pipeline::capture::CaptureSource;

struct L;
impl log::Log for L {
    fn enabled(&self, _m: &Metadata) -> bool {
        true
    }
    fn log(&self, r: &Record) {
        println!("[{:<5}] {}", r.level(), r.args());
    }
    fn flush(&self) {}
}
static LOGGER: L = L;

fn full_hash(d: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    // 997 是质数，与 4 字节像素跨度互质，抽样能覆盖四个通道
    let mut i = 0;
    while i < d.len() {
        d[i].hash(&mut h);
        i += 997;
    }
    h.finish()
}

fn main() -> anyhow::Result<()> {
    log::set_logger(&LOGGER).ok();
    log::set_max_level(LevelFilter::Info);
    let mut src = CaptureSource::open_primary()?;
    let (w, h) = src.dimensions();
    println!("opened {w}x{h}");

    let colors = ["red", "green", "blue", "white", "black", "yellow", "cyan", "magenta"];
    let mut prev = 0u64;
    let mut miss = 0;
    for i in 0..20 {
        let c = colors[i % colors.len()];
        let _ = Command::new("xsetroot").args(["-solid", c]).status();
        let t0 = Instant::now();
        let mut got = None;
        // 300 ms 内一直尝试，记录第一次拿到帧的时刻
        while t0.elapsed() < Duration::from_millis(300) {
            match src.frame(Duration::from_millis(50)) {
                Ok(Frame::PixelBuffer(pb)) => {
                    let hs = full_hash(pb.data());
                    got = Some((t0.elapsed(), hs));
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        match got {
            Some((dt, hs)) => {
                let same = hs == prev;
                if same {
                    miss += 1;
                }
                println!(
                    "{i:>2} {:<8} frame in {:>6.2} ms hash={:016x}{}",
                    c,
                    dt.as_secs_f64() * 1e3,
                    hs,
                    if same { "  <== 与上一帧相同" } else { "" }
                );
                prev = hs;
            }
            None => {
                miss += 1;
                println!("{i:>2} {:<8} NO FRAME in 300 ms  <== 没唤醒", c);
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    println!("summary: 20 次改色，异常 {miss} 次");
    Ok(())
}
