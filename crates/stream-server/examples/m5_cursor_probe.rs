//! M5 光标验收探针。
//!
//! 走的是服务端真实调用的那几个函数：`cursor_info` → `cursor_data` →
//! `cursor_png_b64` / `draw_cursor`，不另外拼一条路。
//!
//! 用法：
//!   DISPLAY=:98 cargo run --example m5_cursor_probe -- <输出目录>
//!
//! 做四件事：
//!   1. 打印 serial / 尺寸 / 热点 / 指针坐标；
//!   2. 把光标 PNG base64 解开写成文件（页面收到的就是这串）；
//!   3. 在一张白底 1280x720 上按 `cursor_pos()` 合成一次，统计改动像素；
//!   4. 再取一次 serial，确认同一时刻反复读是稳定的（不会每次自增）。

use std::time::Duration;

fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/m5-cursor".to_owned());
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    println!("display = {:?}", std::env::var("DISPLAY"));

    let id = match stream_server::pipeline::cursor_info() {
        Ok(Some(id)) => {
            println!("cursor_info = Some({id:#x})");
            id
        }
        Ok(None) => {
            println!("cursor_info = None（这台 X server 上拿不到光标）");
            return;
        }
        Err(err) => {
            println!("cursor_info = Err({err})");
            return;
        }
    };

    let (px, py) = stream_server::pipeline::cursor_pos();
    println!("cursor_pos  = ({px}, {py})");
    println!("virtual_origin = {:?}", stream_server::pipeline::virtual_origin());

    let cur = match stream_server::pipeline::cursor_data(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            println!("cursor_data = None");
            return;
        }
        Err(err) => {
            println!("cursor_data = Err({err})");
            return;
        }
    };
    println!(
        "cursor_data: {}x{} hot=({}, {}) id={:#x} bytes={}",
        cur.width,
        cur.height,
        cur.hotx,
        cur.hoty,
        cur.id,
        cur.colors.len()
    );

    // 透明度分布：直通 alpha 还原对不对，一眼能看出来（预乘没还原的图里
    // 半透明像素的颜色值会明显偏小）。
    let mut opaque = 0usize;
    let mut semi = 0usize;
    let mut clear = 0usize;
    let mut semi_max = 0u8;
    for px in cur.colors.chunks_exact(4) {
        match px[3] {
            0 => clear += 1,
            255 => opaque += 1,
            a => {
                semi += 1;
                semi_max = semi_max.max(px[0]).max(px[1]).max(px[2]);
                let _ = a;
            }
        }
    }
    println!("alpha: opaque={opaque} semi={semi} clear={clear} semi_max_channel={semi_max}");

    let b64 = stream_server::pipeline::cursor_png_b64(&cur);
    println!("png base64 len = {}", b64.len());
    std::fs::write(format!("{out_dir}/cursor.b64"), &b64).expect("write b64");

    // 合成：白底 1280x720，按服务端那条路贴上去。
    let (w, h) = (1280i32, 720i32);
    let stride = w as usize * 4;
    let mut frame = vec![255u8; stride * h as usize];
    let before = frame.clone();
    // 贴到热点位置 —— 服务端就是这么算的（pos - hot）。
    let dx = px - cur.hotx;
    let dy = py - cur.hoty;
    stream_server::pipeline::draw_cursor(&mut frame, stride, w, h, dx, dy, &cur);
    let changed = before
        .chunks_exact(4)
        .zip(frame.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    println!("composite: 贴在 ({dx}, {dy})，改动像素 {changed} / {}", w * h);
    std::fs::write(
        format!("{out_dir}/composited.rgba"),
        &frame,
    )
    .expect("write rgba");

    // 同一时刻反复读：serial 必须稳定，否则上层每个心跳都会重发一次光标。
    std::thread::sleep(Duration::from_millis(120));
    let again = stream_server::pipeline::cursor_info().ok().flatten();
    println!("cursor_info 再读 = {again:?}（应与上面相同）");
    println!("DONE");
}
