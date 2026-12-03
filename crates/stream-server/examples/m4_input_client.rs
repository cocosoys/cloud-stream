//! M4 验收客户端：连 `/api/websockets`，按前端的 C 组语法发输入行。
//!
//! 用法：
//!   cargo run --example m4_input_client -- ws://... 6 scripts/m4_input.txt
//!
//! 每行格式 `<毫秒延迟> <要发的行>`；注释以 `#` 开头。发的是**和浏览器一样
//! 的字符串**（`m,x,y,mask,mag` / `kd,<keysym>` …），所以这条路径验证的
//! 就是真实链路：WS 文本帧 → `classify` → `InputSink::handle_line`。

use std::io::BufRead;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .unwrap_or_else(|| "ws://127.0.0.1:18110/api/websockets?token=m4test".to_owned());
    let script = args.next().unwrap_or_else(|| "-".to_owned());

    let (ws, _) = tokio_tungstenite::connect_async(&url).await?;
    let (mut sink, mut stream) = ws.split();

    // 先把服务端推来的控制帧读掉（AUTH_SUCCESS / MODE / settings / info），
    // 顺手确认这条会话是 controller 角色 —— 观众发输入会被门禁拒掉，那和
    // "注入坏了"长得一模一样。
    let mut got_info = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline && !got_info {
        match tokio::time::timeout(Duration::from_millis(600), stream.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                if t.contains("AUTH_SUCCESS") || t.starts_with("MODE") {
                    println!("server: {t}");
                }
                if t.contains("\"info\"") {
                    got_info = true;
                    println!("server: stream_info received");
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(other) => {
                println!("ws: {other:?}");
                break;
            }
            Err(_) => {}
        }
    }

    let lines: Vec<(u64, String)> = if script == "-" {
        // 默认脚本：移动 → 左键按下 → 抬起 → 再移动 → 敲 a。
        vec![
            (300, "m,400,300,0,0".into()),
            (600, "m,400,300,1,0".into()),
            (300, "m,400,300,0,0".into()),
            (400, "m,700,500,0,0".into()),
            (400, "p,1".into()),
            (300, "kd,97".into()),
            (250, "ku,97".into()),
        ]
    } else {
        let f = std::fs::File::open(&script)?;
        std::io::BufReader::new(f)
            .lines()
            .filter_map(|l| {
                let l = l.ok()?;
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') {
                    return None;
                }
                let (ms, rest) = t.split_once(' ')?;
                Some((ms.parse::<u64>().ok()?, rest.trim().to_owned()))
            })
            .collect()
    };

    for (delay_ms, line) in lines {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        println!("-> {line}");
        sink.send(Message::Text(line.clone().into())).await?;
    }

    // 让服务端把最后几条注入完，再断开。
    tokio::time::sleep(Duration::from_millis(800)).await;
    println!("done");
    Ok(())
}
