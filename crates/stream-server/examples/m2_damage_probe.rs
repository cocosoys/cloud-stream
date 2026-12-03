//! M2 验收探针（XDamage 版）：验证「静止不空转」和「有变化立刻醒」两件事。
//!
//! 用法：`DISPLAY=:98 cargo run --example m2_damage_probe`
//!
//! 三段：
//!   1. 静止 2 s：只允许 1 帧（首帧基线），这段的 CPU 由外层 `time` 量；
//!   2. 单次变化：`xsetroot -solid` 改一次根窗口颜色，量「改屏 → 拿到帧」的延迟；
//!   3. 连打 20 次变化（每 40 ms 一次）：量能不能每次都醒（不漏帧、不合并成 1 帧）。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::process::Command;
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
    // 997 与 4 字节像素跨度互质，抽样覆盖四个通道；用 4096 等分会只命中一个
    // 通道，导致不同颜色算出同一个哈希（上一版 distinct=10 的假象就是这么来的）。
    let mut i = 0;
    while i < d.len() {
        d[i].hash(&mut h);
        i += 997;
    }
    h.finish()
}

fn set_root(color: &str) {
    let _ = Command::new("xsetroot").args(["-solid", color]).status();
}

fn main() -> anyhow::Result<()> {
    log::set_logger(&LOGGER).ok();
    log::set_max_level(LevelFilter::Info);
    println!("DISPLAY = {:?}", std::env::var("DISPLAY").unwrap_or_default());

    let mut worker = CaptureWorker::spawn(0);
    let (w, h) = worker
        .wait_ready(Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("wait_ready failed: {e}"))?;
    println!("ready: {w}x{h}");
    let mut last_hash = 0u64;

    // 基线帧：首帧必须立刻给，不能等 20 ms。
    let t_base = Instant::now();
    let first = loop {
        if worker.wait_frame(Duration::from_millis(500)) {
            if let Some(f) = worker.take() {
                break Some((f, t_base.elapsed()));
            }
        } else {
            break None;
        }
    };
    match first {
        Some((f, dt)) => {
            println!("baseline frame: {}x{} in {:.2} ms", f.width, f.height, dt.as_secs_f64() * 1e3);
            last_hash = hash_of(&f.data);
            worker.give_back(f.data);
        }
        None => println!("baseline frame: NONE (首帧没出来，后面不用看了)"),
    }

    // 1) 静止 2 s：期望 0 帧。
    let mut idle_frames = 0;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        if worker.wait_frame(Duration::from_millis(100)) {
            if let Some(f) = worker.take() {
                idle_frames += 1;
                worker.give_back(f.data);
            }
        }
    }
    println!("idle 2s: frames={idle_frames} (期望 0)");

    // 2) 单次变化 → 延迟。
    set_root("red");
    let t_change = Instant::now();
    let latency = loop {
        if worker.wait_frame(Duration::from_millis(1000)) {
            if let Some(f) = worker.take() {
                let hh = hash_of(&f.data);
                worker.give_back(f.data);
                // worker 只发布「像素变了」的帧，但发布与取帧之间可能覆盖上一轮
                // 的变化，所以要求哈希与上一帧不同才算这次唤醒成功。
                if hh != last_hash {
                    last_hash = hh;
                    break Some((t_change.elapsed(), hh));
                }
                continue;
            }
        } else {
            break None;
        }
    };
    match latency {
        Some((dt, hh)) => println!(
            "single change: wake in {:.2} ms hash={:016x}",
            dt.as_secs_f64() * 1e3,
            hh
        ),
        None => println!("single change: NO FRAME in 1 s（事件没唤醒，A 没生效）"),
    }

    // 3) 连打 20 次，每次换色，间隔 40 ms。
    let colors = ["red", "green", "blue", "white", "black", "yellow", "cyan", "magenta"];
    let mut got = 0;
    let mut hashes = Vec::new();
    let mut max_lat = 0.0f64;
    for i in 0..20 {
        set_root(colors[i % colors.len()]);
        let t = Instant::now();
        loop {
            if worker.wait_frame(Duration::from_millis(500)) {
                if let Some(f) = worker.take() {
                    let hh = hash_of(&f.data);
                    worker.give_back(f.data);
                    if hh == last_hash {
                        continue; // 上一轮变化的迟到发布，不算这次
                    }
                    last_hash = hh;
                    max_lat = max_lat.max(t.elapsed().as_secs_f64() * 1e3);
                    hashes.push(hh);
                    got += 1;
                    break;
                }
            } else {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    println!(
        "burst: sent=20 received={got} distinct={} worst_latency={:.2} ms",
        hashes.len(),
        max_lat
    );
    worker.stop();
    Ok(())
}
