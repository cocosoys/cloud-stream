//! 二进制升级通路：**暂存 → 校验 → 下次启动换面**。
//!
//! 为什么不是"下载完原地覆盖"：Windows 上正在运行的 exe 是有锁的文件，覆盖必然
//! 失败；而"先杀掉自己再替换"会让服务在无人看管时消失 —— 一个把自身搞挂的升级
//! 接口，比没有升级接口糟得多。
//!
//! 所以换成三步，每一步都可以中断而**不损坏现役二进制**：
//! 1. `stage`：下到 `resources\state\upgrade\stream-server.exe`，按调用方给的 sha256 校验，
//!    写 `pending.json`。校验不过就不留文件。这一步不影响在跑的服务。
//! 2. 重启（任务计划 / ERP / 人手），进程退出，文件锁释放。
//! 3. 下次启动最早期 [`apply_pending`]：把**现役** exe 改名成 `*.old`（改名对运行
//!    中的文件是允许的），再把暂存件复制到原路径，删掉 pending。
//!
//! 第 3 步失败（复制不动、权限不够）时会把 `.old` 改回去并保留 pending ——
//! 于是下次启动还能再试一次，而不是留下一台没有主程序的机器。`.old` 不主动删，
//! 它是唯一能回退的东西。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// 暂存件大小上限。装机包是几十 MB 量级，256 MB 已经宽到不该被正常升级碰到，
/// 存在的意义只是"别让一个错 URL 把云机磁盘写满"。
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

/// `<root>\resources\state\upgrade`。没有 root（裸跑、没有安装布局）就没有升级通路 ——
/// 说清楚，而不是写到一个猜出来的目录里。
pub fn dir() -> Option<PathBuf> {
    crate::run::root().map(|root| crate::layout::at(&root, crate::layout::UPGRADE_DIR))
}

fn staged_path(dir: &Path) -> PathBuf {
    dir.join("stream-server.exe")
}

fn pending_path(dir: &Path) -> PathBuf {
    dir.join("pending.json")
}

/// 读接口：现在跑的是什么、有没有待生效的。
pub fn status() -> Value {
    let current = env!("CARGO_PKG_VERSION");
    let Some(dir) = dir() else {
        return json!({
            "ok": true,
            "current": current,
            "staged": Value::Null,
            "supported": false,
            "error": "没有运行根（非安装布局），升级通路不可用",
        });
    };
    let staged = std::fs::read_to_string(pending_path(&dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|mut value| {
            // 文件还在不在，比"曾经暂存过"重要：被清掉的暂存件不能算待生效。
            let present = staged_path(&dir).is_file();
            value["file_present"] = json!(present);
            value
        });
    json!({
        "ok": true,
        "current": current,
        "staged": staged,
        "supported": true,
        "dir": dir.display().to_string(),
    })
}

/// 写接口：下载 + 校验 + 暂存。**不动现役进程**。
pub fn stage(url: &str, sha256: &str, version: &str) -> Result<Value, (u16, String)> {
    let want = sha256.trim().to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err((400, "sha256 必须是 64 位十六进制".to_owned()));
    }
    if !url.starts_with("http://") {
        return Err((
            400,
            format!("只支持 http:// 直链（服务器没有 TLS 客户端栈），收到 {url}"),
        ));
    }
    let dir = dir().ok_or((409, "没有运行根（非安装布局），升级通路不可用".to_owned()))?;
    std::fs::create_dir_all(&dir).map_err(|e| (500, format!("建 {} 失败：{e}", dir.display())))?;

    let tmp = dir.join(format!("stream-server-{}.part", std::process::id()));
    let (bytes, got) = match download(url, &tmp) {
        Ok(out) => out,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err((502, err));
        }
    };
    if got != want {
        let _ = std::fs::remove_file(&tmp);
        return Err((
            400,
            format!("sha256 不符：期望 {want}，实际 {got}（文件已丢弃）"),
        ));
    }
    std::fs::rename(&tmp, staged_path(&dir)).map_err(|e| (500, format!("暂存失败：{e}")))?;

    let pending = json!({
        "version": version.trim(),
        "sha256": want,
        "bytes": bytes,
        "staged_at": crate::version::now_rfc3339(),
    });
    let text = serde_json::to_string_pretty(&pending).unwrap_or_default();
    std::fs::write(pending_path(&dir), text + "\n")
        .map_err(|e| (500, format!("写 pending.json 失败：{e}")))?;

    log::info!(
        "upgrade: 已暂存 {version}（{bytes} 字节，sha256 {}…），重启服务后生效",
        &want[..8]
    );
    Ok(json!({
        "ok": true,
        "staged": pending,
        // 不自动重启：重启意味着所有在跑的会话掉线，"什么时候换"必须是人的决定。
        "restart_required": true,
    }))
}

/// 启动最早期调用：有待生效的就换面。返回一句人类可读的结果（写进日志/health）。
pub fn apply_pending() -> Option<String> {
    let dir = dir()?;
    let pending = std::fs::read_to_string(pending_path(&dir)).ok()?;
    let meta: Value = serde_json::from_str(&pending).ok()?;
    let version = meta
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_owned();
    let staged = staged_path(&dir);
    if !staged.is_file() {
        log::warn!("upgrade: pending.json 指向的暂存件不存在，丢弃该 pending");
        let _ = std::fs::remove_file(pending_path(&dir));
        return Some(format!("{version} 的暂存件已丢失，pending 已丢弃"));
    }

    // 暂存件在落地前再校验一次：它可能是被外部动过的文件（扫描器、人手）。
    let want = meta.get("sha256").and_then(Value::as_str).unwrap_or("");
    match sha256_file(&staged) {
        Ok(got) if got == want => {}
        Ok(got) => {
            log::error!(
                "upgrade: 暂存件 sha256 变了（期望 {want}，实际 {got}），放弃本次升级并丢弃 pending"
            );
            let _ = std::fs::remove_file(pending_path(&dir));
            return Some("暂存件校验失败，已放弃升级".to_owned());
        }
        Err(err) => {
            log::error!("upgrade: 校验暂存件失败：{err}");
            return Some(format!("校验暂存件失败：{err}"));
        }
    }

    let Ok(current) = std::env::current_exe() else {
        log::error!("upgrade: 取不到自身路径，放弃换面");
        return Some("取不到自身路径，放弃升级".to_owned());
    };
    let old = current.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    if let Err(err) = std::fs::rename(&current, &old) {
        // 改不了名多半是权限问题：**不要**继续，留着 pending 下次再说。
        log::error!("upgrade: 现役二进制改名失败（{}）：{err}", current.display());
        return Some(format!("现役二进制改名失败：{err}"));
    }
    if let Err(err) = std::fs::copy(&staged, &current) {
        log::error!("upgrade: 复制暂存件到 {} 失败：{err}，尝试回滚", current.display());
        let _ = std::fs::rename(&old, &current);
        return Some(format!("复制暂存件失败（已回滚）：{err}"));
    }

    let _ = std::fs::remove_file(&staged);
    let _ = std::fs::remove_file(pending_path(&dir));
    log::info!(
        "upgrade: 已换面到 {version}（旧件保留在 {}），本次进程仍是 {}",
        old.display(),
        env!("CARGO_PKG_VERSION")
    );
    Some(format!("已换面到 {version}，下次启动生效"))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开 {} 失败：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读 {} 失败：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 手写一次 HTTP/1.1 GET 落到文件，边写边算 sha256。
///
/// 不用现成客户端：这个 crate 里没有 reqwest/ureq，为一个升级下载引一棵依赖树
/// 不划算；`binding::request_json` 是同一种手写（那里是把正文读进内存）。
/// 只支持 `http://`，因为服务器侧本来就没有 TLS 客户端栈。
fn download(url: &str, dest: &Path) -> Result<(u64, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("只支持 http:// 地址，收到 {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("地址缺少主机部分：{url}"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| format!("端口不合法：{p}"))?),
        None => (authority, 80),
    };

    let mut stream =
        TcpStream::connect((host, port)).map_err(|e| format!("连接 {host}:{port} 失败：{e}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| format!("设置读超时失败：{e}"))?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| format!("设置写超时失败：{e}"))?;
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: cloud-stream/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    stream.write_all(head.as_bytes()).map_err(|e| format!("发送请求失败：{e}"))?;
    stream.flush().ok();

    // 先把头读出来，正文可能紧跟在同一批字节里。
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let head_end = loop {
        if let Some(pos) = find_head_end(&raw) {
            break pos;
        }
        let n = stream.read(&mut buf).map_err(|e| format!("读响应失败：{e}"))?;
        if n == 0 {
            return Err("连接在响应头之前就结束了".to_owned());
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > 64 * 1024 {
            return Err("响应头超过 64KB，疑似不是 HTTP 服务".to_owned());
        }
    };
    let head_text = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("看不懂状态行：{status_line}"))?;
    if !(200..300).contains(&code) {
        return Err(format!("下载失败，HTTP {code}（{url}）"));
    }
    let mut declared: Option<u64> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                declared = value.trim().parse().ok();
            }
            if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                // 分块传输要解码才能算 sha256；不支持就说清楚，而不是把分块头
                // 一起写进二进制里再报"校验失败"。
                return Err("服务器用了 chunked 编码，升级下载暂不支持（请用带 Content-Length 的直链）".to_owned());
            }
        }
    }
    if let Some(total) = declared {
        if total > MAX_BYTES {
            return Err(format!("文件 {total} 字节，超过 {MAX_BYTES} 上限"));
        }
    }

    let mut file = std::fs::File::create(dest).map_err(|e| format!("建 {} 失败：{e}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut pending = raw[head_end..].to_vec();
    loop {
        if !pending.is_empty() {
            written += pending.len() as u64;
            if written > MAX_BYTES {
                return Err(format!("下载超过 {MAX_BYTES} 字节上限"));
            }
            hasher.update(&pending);
            file.write_all(&pending).map_err(|e| format!("写盘失败：{e}"))?;
            pending.clear();
        }
        if let Some(total) = declared {
            if written >= total {
                break;
            }
        }
        let n = stream.read(&mut buf).map_err(|e| format!("读响应失败：{e}"))?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
    }
    file.flush().map_err(|e| format!("落盘失败：{e}"))?;
    if let Some(total) = declared {
        if written != total {
            return Err(format!("下载不完整：声明 {total} 字节，实际 {written}"));
        }
    }
    Ok((written, hex(&hasher.finalize())))
}

fn find_head_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_end_finds_terminator() {
        assert_eq!(find_head_end(b"HTTP/1.1 200 OK\r\n\r\nbody"), Some(19));
        assert_eq!(find_head_end(b"HTTP/1.1 200 OK\r\n"), None);
    }

    #[test]
    fn rejects_bad_sha_and_https() {
        let (code, _) = stage("http://127.0.0.1/x", "zzz", "1").unwrap_err();
        assert_eq!(code, 400);
        let (code, msg) = stage("https://127.0.0.1/x", &"0".repeat(64), "1").unwrap_err();
        assert_eq!(code, 400);
        assert!(msg.contains("http://"), "{msg}");
    }
}
