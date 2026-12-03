//! M2 验收探针（生产路径版）：走 `CaptureWorker` —— 采集线程 + 单槽信箱，
//! 也就是 M3 编码循环真正消费的那条路径。
//!
//! 用法：`DISPLAY=:98 cargo run --example m2_worker_probe -- 4`
//!   参数是观察秒数（默认 4 秒）。
//!
//! 验收点：
//!   1. 启动时打印 `displays: ...` topology 行（来自 `CaptureSource::open_at`）；
//!   2. `wait_ready` 拿到的宽高 = 屏幕宽高；
//!   3. 有内容变化时连续出帧，帧率 > 0，且前后帧像素确实在变（不是同一帧重发）。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use log::{LevelFilter, Metadata, Record};
use stream_server::pipeline::capture::CaptureWorker;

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

fn hash_of(d: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    // 抽样哈希：全量 6MB 每帧太慢，取均匀稀疏切片足够区分画面变化。
    let step = (d.len() / 4096).max(1);
    let mut i = 0;
    while i < d.len() {
        d[i].hash(&mut h);
        i += step;
    }
    h.finish()
}

fn main() -> anyhow::Result<()> {
    log::set_logger(&LOGGER).ok();
    log::set_max_level(LevelFilter::Info);

    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    println!("DISPLAY = {:?} observe = {secs}s", std::env::var("DISPLAY").unwrap_or_default());

    let mut worker = CaptureWorker::spawn(0);
    let (w, h) = worker
        .wait_ready(Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("wait_ready failed: {e}"))?;
    println!("ready: capture worker reports {w}x{h}");

    let deadline = Instant::now() + Duration::from_secs(secs);
    let (mut frames, mut distinct, mut last, mut bytes_total) = (0u64, 0u64, 0u64, 0u64);
    let t0 = Instant::now();
    while Instant::now() < deadline {
        if let Some(err) = worker.take_error() {
            println!("capture error: {:?} {}", err.0, err.1);
        }
        if !worker.wait_frame(Duration::from_millis(200)) {
            continue;
        }
        let Some(f) = worker.take() else { continue };
        let hs = hash_of(&f.data);
        frames += 1;
        bytes_total += f.data.len() as u64;
        if hs != last {
            distinct += 1;
            last = hs;
        }
        if frames <= 3 || frames % 30 == 0 {
            println!(
                "frame seq={:<4} {}x{} bytes={} hash={:016x}",
                f.seq,
                f.width,
                f.height,
                f.data.len(),
                hs
            );
        }
        worker.give_back(f.data);
    }
    let elapsed = t0.elapsed().as_secs_f64();
    println!(
        "summary: frames={frames} distinct={distinct} elapsed={elapsed:.2}s fps={:.1} avg_bytes={}",
        frames as f64 / elapsed,
        if frames > 0 { bytes_total / frames } else { 0 }
    );
    worker.stop();
    Ok(())
}
