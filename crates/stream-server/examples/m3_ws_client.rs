//! M3 验收客户端：连 `/api/websockets`，按前端的线上格式收帧，落成 IVF。
//!
//! 用法：
//!   cargo run --example m3_ws_client -- ws://127.0.0.1:18091/api/websockets?token=m3test 8 /tmp/m3.ivf
//!
//! 为什么落 IVF 而不是自己解：IVF 是 libvpx 的原生容器（32 字节头 + 每帧
//! `[u32 长度][u64 时间戳][裸码流]`），`ffmpeg -i out.ivf out.png` 就能解。
//! 这样「画面到底对不对」交给成熟的解码器判定，客户端只负责证明
//! 「服务端真的在往外推不同内容的帧」。
//!
//! 线上格式（`http/ws_media.rs` 模块注释，前端 `selkies-ws-core.js` 是唯一规范）：
//! 12 字节头 `[type=0x04][codec<<4|key][frameId u16be][y u16be][w u16be][h u16be][ref u16be]`
//! + 裸码流。

use std::io::Write;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

const HEADER_LEN: usize = 12;

fn codec_fourcc(codec_id: u8) -> &'static [u8; 4] {
    match codec_id {
        3 => b"VP90",
        _ => b"VP80",
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .unwrap_or_else(|| "ws://127.0.0.1:18091/api/websockets?token=m3test".to_owned());
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);
    let out = args
        .next()
        .unwrap_or_else(|| "/tmp/m3.ivf".to_owned());

    println!("connect {url}  observe={secs}s  out={out}");
    let (ws, _resp) = tokio_tungstenite::connect_async(&url).await?;
    let (mut sink, mut stream) = ws.split();

    let deadline = Instant::now() + Duration::from_secs(secs);
    let t0 = Instant::now();

    let mut frames = 0u64;
    let mut keyframes = 0u64;
    let mut bytes = 0u64;
    // IVF 头要等第一帧到了才知道宽高与 fourcc，先攒着。
    let mut ivf: Option<std::fs::File> = None;
    let mut seq: u64 = 0;
    let mut last_w = 0u16;
    let mut last_h = 0u16;
    let mut first_gap: Option<f64> = None;
    let mut prev_ts: Option<Instant> = None;
    let mut max_gap = 0.0f64;
    let mut min_ts = f64::MAX;

    while Instant::now() < deadline {
        let timeout = (deadline - Instant::now()).min(Duration::from_millis(500));
        match tokio::time::timeout(timeout, stream.next()).await {
            Ok(Some(Ok(Message::Binary(buf)))) => {
                if buf.len() <= HEADER_LEN {
                    continue;
                }
                let kind = buf[0];
                if kind != 0x04 {
                    // 0x01 音频 / 0x03 JPEG 条纹：这条验证只关心整帧视频。
                    continue;
                }
                let codec_and_key = buf[1];
                let codec_id = codec_and_key >> 4;
                let is_key = codec_and_key & 0x0f != 0;
                let frame_id = u16::from_be_bytes([buf[2], buf[3]]);
                let w = u16::from_be_bytes([buf[6], buf[7]]);
                let h = u16::from_be_bytes([buf[8], buf[9]]);
                let payload = &buf[HEADER_LEN..];

                if frames == 0 {
                    // 第一帧必须是关键帧，否则浏览器也没法起解。
                    println!(
                        "first frame: type=0x04 codec_id={codec_id} key={is_key} id={frame_id} {w}x{h} payload={} B",
                        payload.len()
                    );
                    let mut f = std::fs::File::create(&out)?;
                    // IVF 文件头
                    let mut hdr = Vec::with_capacity(32);
                    hdr.extend_from_slice(b"DKIF");
                    hdr.extend_from_slice(&0u16.to_le_bytes()); // version
                    hdr.extend_from_slice(&32u16.to_le_bytes()); // header length
                    hdr.extend_from_slice(codec_fourcc(codec_id));
                    hdr.extend_from_slice(&w.to_le_bytes());
                    hdr.extend_from_slice(&h.to_le_bytes());
                    hdr.extend_from_slice(&30u32.to_le_bytes()); // rate
                    hdr.extend_from_slice(&1u32.to_le_bytes()); // scale
                    hdr.extend_from_slice(&0u32.to_le_bytes()); // frame count（未知，填 0）
                    hdr.extend_from_slice(&0u32.to_le_bytes()); // unused
                    f.write_all(&hdr)?;
                    ivf = Some(f);
                }
                if let Some(f) = ivf.as_mut() {
                    f.write_all(&(payload.len() as u32).to_le_bytes())?;
                    f.write_all(&seq.to_le_bytes())?;
                    f.write_all(payload)?;
                    seq += 1;
                }
                if is_key {
                    keyframes += 1;
                }
                frames += 1;
                bytes += payload.len() as u64;
                last_w = w;
                last_h = h;
                if let Some(p) = prev_ts {
                    let gap = p.elapsed().as_secs_f64() * 1e3;
                    max_gap = max_gap.max(gap);
                    if first_gap.is_none() {
                        first_gap = Some(gap);
                    }
                }
                prev_ts = Some(Instant::now());
                let _ = frame_id;
            }
            Ok(Some(Ok(Message::Text(t)))) => {
                // 控制面：AUTH_SUCCESS / MODE / server_settings / stream_info ...
                let short: String = t.chars().take(160).collect();
                println!("text: {short}");
            }
            Ok(Some(Ok(Message::Close(c)))) => {
                println!("closed: {c:?}");
                break;
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => {
                println!("ws error: {e}");
                break;
            }
            Ok(None) => {
                println!("stream ended");
                break;
            }
            Err(_) => {} // 单次等待超时，继续到总截止时间
        }
        let _ = sink.flush().await;
    }

    // 把 timebase 里那个占位的 frame count 补上，ffmpeg 认头但不依赖它，写对更好。
    if let Some(mut f) = ivf {
        use std::io::Seek;
        f.seek(std::io::SeekFrom::Start(24))?;
        f.write_all(&(frames as u32).to_le_bytes())?;
        f.flush()?;
    }

    let elapsed = t0.elapsed().as_secs_f64();
    println!(
        "summary: frames={frames} keyframes={keyframes} {last_w}x{last_h} bytes={bytes} elapsed={elapsed:.2}s fps={:.1} avg_payload={} first_gap={:?}ms max_gap={max_gap:.1}ms",
        frames as f64 / elapsed,
        if frames > 0 { bytes / frames } else { 0 },
        first_gap.map(|g| format!("{g:.1}")).unwrap_or_else(|| "n/a".to_owned()),
    );
    let missing = 0.0f64.max(0.0);
    let _ = missing;
    let _ = min_ts;
    Ok(())
}
