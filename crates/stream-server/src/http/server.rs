//! HTTP/HTTPS accept loop, request routing and the WebSocket upgrade
//! (design 2.2, 5.1, 5.2).
//!
//! Stage1 split:
//! * `GET /api/status` — liveness probe. JSON since #106: the dashboard reads
//!   `current_mode` / `enable_dual_mode` from it to pick a transport; the
//!   deploy wrapper and the watchdog only check the status code.
//! * `GET /api/<app>/signaling/` — tungstenite WebSocket upgrade; the session
//!   handshake and SDP/ICE exchange live in `signaling::websession`.
//! * Every other GET — served from `--dist` by `http::static`.
//!
//! TLS (#37): `Config::tls_enabled()` decides between a plain `TcpStream` and a
//! `tokio_rustls` wrapped stream. The routing code below is generic over
//! `AsyncRead + AsyncWrite + Unpin` so the same handlers serve both transports;
//! `PrefixedStream` replays the head bytes already consumed before tungstenite
//! parses the request a second time for the 101 upgrade. Static and probe
//! responses are written by hand with a fixed `Connection: close`.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{anyhow, Result};
use httparse::Status;
use log;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::handshake::server::{Request, Response},
    tungstenite::http::HeaderValue,
    WebSocketStream,
};
use tokio_rustls::{rustls, TlsAcceptor};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

use crate::config::Config;
use crate::http::{classify, file_transfer, header_value, r#static, write_http, Route};
use crate::pipeline::PipelineRegistry;
use crate::security::{self, Endpoint, EventKind};
use crate::signaling::websession::{self, Admission};
use crate::signaling::SessionRegistry;

/// 把路由映射成鉴权骨架认的端点（#88）。
///
/// 映射写成独立函数而不是内联在 `handle_inner` 里，是因为它是**唯一**一处
/// 需要跟着 `Route` 变化的地方：以后加端点时，编译器不会提醒你补策略，
/// 但补在这里至少只有一处会漏。
/// 在 101 响应里回显一个子协议。
///
/// 浏览器（Chrome/Edge）在握手请求带了非空的 `Sec-WebSocket-Protocol` 时，
/// 若服务端 101 不回选定的子协议，会直接判握手失败（`readyState=3`）。
/// selkies 前端只在令牌来自 URL 片段时才发 `selkies, selkies.token.<b64url>`，
/// 所以缺这一行会让「片段令牌」页面永远停在重连横幅上。
///
/// 选择顺序：`selkies` 优先（它是协议名，令牌子协议只用于鉴权）；其次任意
/// 非令牌子协议；都没有才回显令牌子协议。令牌本身已经是客户端发来的，
/// 回显它不额外泄露。
fn echo_ws_subprotocol(req: &Request, mut resp: Response) -> Response {
    let offered = req
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let chosen = offered
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .min_by_key(|name| {
            if name.eq_ignore_ascii_case("selkies") {
                0
            } else if name.starts_with(crate::security::token::PROTOCOL_PREFIX) {
                2
            } else {
                1
            }
        });
    if let Some(name) = chosen {
        if let Ok(value) = HeaderValue::from_bytes(name.as_bytes()) {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", value);
        }
    }
    resp
}

fn surface_of(route: &Route) -> EventKind {
    EventKind::Http(match route {
        Route::Status => Endpoint::Status,
        Route::Upload => Endpoint::Upload,
        Route::Files { .. } => Endpoint::Files,
        Route::Signaling { .. } => Endpoint::Signaling,
        // #93: 报告与控制分开映射 —— 前者是观测（谁连着、推流健不健康），
        // 后者会重开采集器或踢人，将来分级时必须是两道门。
        Route::Health => Endpoint::Health,
        Route::Control { .. } => Endpoint::Control,
        // #99: 清单把全站的文件名和哈希一次性摊开，属于侦察面，单独一类而不是
        // 并进 `Static` —— 将来"能拉页面"和"能点出整棵文件树"可以分权。
        Route::Manifest => Endpoint::Manifest,
        // 版本与健康同属**只读观测**面：都不改任何状态，都只回答"这台机器
        // 是什么"。不新开一个 `Endpoint` 变体，是因为每加一个就得在策略表里
        // 多一处"忘了配"，而这里分权的收益是零 —— 想知道版本的人本来就能从
        // 健康报告里读到同一件事。
        Route::Version => Endpoint::Health,
        // P2: 待服务端取走的报到数据；只读观测面，与 Version/Health 同类。
        Route::ReportOutbox => Endpoint::Health,
        Route::Static(_) => Endpoint::Static,
        // #106: 媒体 socket 与信令同一个端点面 —— 两者都是"给我一路画面"的升级
        // 路径，区别只在线上格式。给它单开一类，就得到策略表里再加一处"忘了配"
        // 的地方，而默认值会比现在更宽松还是更严，取决于表的写法：不值得赌。
        Route::WebSockets => Endpoint::Signaling,
        // #106: 切传输是一次写操作（前端会据此重载页面），归到控制面。
        Route::Switch => Endpoint::Control,
        // #28: 截图读的是屏幕内容，不是上传目录 —— 给它自己的面，将来
        // "能看画面"和"能拉文件"才分得开。
        Route::Screenshot => Endpoint::Screenshot,
        Route::NotFound => Endpoint::NotFound,
    })
}

/// Maximum accepted size of a plain HTTP request head before the first body
/// byte. Static GETs and the signaling handshake carry none.
const MAX_HEAD: usize = 16 * 1024;

/// Read bytes until the empty line (`\r\n\r\n`) closes the request head. A
/// single `read` may deliver head and body together; the bytes past the head
/// terminator are returned as `extra` so a POST body is never lost (the 4 KiB
/// read chunk frequently contains the first body bytes).
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return if buf.is_empty() {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before request head"))
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "truncated request head"))
            };
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(idx) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let end = idx + 4;
            return Ok((buf[..end].to_vec(), buf[end..].to_vec()));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head exceeds 16 KiB",
            ));
        }
    }
}

/// A stream that first replays the already-read request head, then proxies the
/// raw inner stream. `accept_hdr_async` reads the HTTP request again; replaying
/// the head keeps those bytes from being lost. All fields are `Unpin`, so the
/// stream itself is `Unpin` as required by the async wrapper bounds.
struct PrefixedStream<S> {
    head: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: Unpin> Unpin for PrefixedStream<S> {}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.head.len() {
            let remaining = self.head.len() - self.pos;
            let n = std::cmp::min(remaining, buf.remaining());
            buf.put_slice(&self.head[self.pos..self.pos + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Windows：监听 socket 默认带 `HANDLE_FLAG_INHERIT`，而游戏托管起的
/// `javaw.exe` 是子进程 —— 它会把 8081 的监听句柄一起继承走。
///
/// 现场表现：更新脚本杀掉 stream-server 之后，`netstat` 里还留着一条
/// `LISTENING 8081`（PID 已不存在），新进程每次 bind 都是 10048；
/// 只有把那个 javaw 也关掉（或重启整机）监听才会消失。这属于"服务更新一次就
/// 死一次"的运维级缺陷，所以在 bind 成功后立刻清掉继承标志：监听句柄只属于
/// 本进程，子进程继承不到。
#[cfg(windows)]
fn release_socket_inheritance(listener: &tokio::net::TcpListener) {
    use std::os::windows::io::AsRawSocket;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(hobject: *mut core::ffi::c_void, dwmask: u32, dwflags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    // 0 是失败。失败不该拖垮服务（端口已经绑上了），但必须留痕：
    // 下次再遇到僵尸监听，日志里能直接看到"这台机器没清掉继承"。
    let raw = listener.as_raw_socket() as usize as *mut core::ffi::c_void;
    let rc = unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) };
    if rc == 0 {
        log::warn!(
            "http: 未能清除 8081 监听句柄的继承标志 —— 更新并杀掉本进程后，\
             游戏子进程可能继续占着端口"
        );
    }
}

/// Build the rustls acceptor when both certificate and key paths are supplied;
/// `None` keeps the plain HTTP stage1 fallback. Self-signed PEM chains are
/// expected on the LAN deploy; client auth is disabled.
fn build_tls_acceptor(cfg: &Config) -> Result<Option<TlsAcceptor>> {
    let (Some(cert_path), Some(key_path)) = (&cfg.tls_cert, &cfg.tls_key) else {
        return Ok(None);
    };

    let cert_pem = std::fs::read(cert_path)
        .map_err(|err| anyhow!("read TLS certificate {} failed: {err}", cert_path.display()))?;
    let key_pem = std::fs::read(key_path)
        .map_err(|err| anyhow!("read TLS key {} failed: {err}", key_path.display()))?;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<_, _>>()
        .map_err(|err| anyhow!("parse TLS certificate PEM: {err}"))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificate section in {}", cert_path.display()));
    }
    let cert_count = certs.len();
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|err| anyhow!("parse TLS private key PEM: {err}"))?;

    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|err| anyhow!("configure TLS server: {err}"))?;

    log::info!("TLS certificate {} loaded ({} certificate section(s))", cert_path.display(), cert_count);
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

/// One accepted TCP connection: route the request, answer static/status, or
/// hand the upgraded signaling socket to the session task.
///
/// #88: `peer` is carried all the way down so the policy sees who is asking.
/// Before this it only appeared in a debug log line, which meant a future
/// allow-list had nothing to match on at the one point every request passes.
async fn handle_connection<S>(
    stream: S,
    cfg: Arc<Config>,
    registry: SessionRegistry,
    admission: Admission,
    pipelines: PipelineRegistry,
    chunks: file_transfer::ChunkStore,
    health: crate::http::HealthProbe,
    peer: std::net::IpAddr,
    game: Option<Arc<crate::game::GameHost>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if let Err(err) = handle_inner(
        stream, cfg, registry, admission, pipelines, chunks, health, peer, game,
    )
    .await
    {
        log::debug!("connection closed: {err:#}");
    }
}

async fn handle_inner<S>(
    mut stream: S,
    cfg: Arc<Config>,
    registry: SessionRegistry,
    admission: Admission,
    pipelines: PipelineRegistry,
    chunks: file_transfer::ChunkStore,
    health: crate::http::HealthProbe,
    peer: std::net::IpAddr,
    game: Option<Arc<crate::game::GameHost>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (head, mut extra) = read_head(&mut stream).await?;
    let mut headers: [httparse::Header<'_>; 64] =
        std::array::from_fn(|_| httparse::Header { name: "", value: &[] });
    let mut req = httparse::Request::new(&mut headers);
    let Status::Complete(_) = req.parse(&head)? else {
        return Err(anyhow!("incomplete HTTP request"));
    };

    let method = req.method.unwrap_or("GET");
    let path = req.path.unwrap_or("/");
    let route = classify(path, &cfg.app_name);

    // #88: 每个请求的第一个副作用点。裁决放在方法检查之前 —— 一个被判死的
    // 客户端不该还能从 405/413 这些响应里读到任何东西。
    //
    // 注意 `Route::Files` 同时承载"列目录"和"下载"，两者都是读，所以统一映射
    // 到 `Endpoint::Files`；真正的写入口只有 `Endpoint::Upload`。
    // #101: 口令先于策略。顺序是有意的 —— 没出示凭据的人不该先收到
    // "403 Forbidden"，那等于告诉他"这里有东西，只是你没被允许"。
    //
    // 两类豁免：
    //   * `Static` —— 前端 bundle 本身。Selkies 前端是 MPL 开源的，代码里没有
    //     秘密；而且页面必须能打开，否则用户连"这机器要口令"都看不到，只能
    //     看到一片空白 —— 那正是本项目花了几轮才消掉的"启动了但没效果"。
    //   * `Status` —— 部署脚本的探活口径，正文只有 `ok` 两个字。
    //   * `Control{binding/*}` —— 绑定面。它是口令墙之前的引导通道：
    //     `request` 由游戏服发起（ERP 手里永远没有 `--auth-token`，白名单也
    //     从不下发它），`bind|unbind` 用云机自己的 `X-Cloud-Key` 兜底，页面
    //     上的绑定浮层则跑在同一源里、拿不到口令。把这条路关在口令墙后面，
    //     等于"云机一旦带口令启动就永远绑不上"——端到端跑的时候正是这么炸的。
    let binding_surface = matches!(
        &route,
        Route::Control { action } if action.starts_with("binding/")
    );
    let grant = match crate::binding::gate(&cfg) {
        Some(gate) if !(matches!(route, Route::Static(_) | Route::Status) || binding_surface) => {
            match gate.check_request(&headers, path) {
                Some(grant) => Some(grant),
                None => {
                    // `WWW-Authenticate` 必须带 `Bearer realm="Selkies"`：前端的
                    // `auth-guard.js` 按这个前缀区分"令牌不匹配"（重载也没用，
                    // 所以不重载）和"Basic 墙"（重载才能重新登录）。少了它，
                    // 输错口令的页面会每 30 秒自刷一次且永远好不了。
                    let challenge =
                        format!("Bearer realm=\"{}\"", crate::security::token::REALM);
                    crate::http::write_http_with(
                        &mut stream,
                        401,
                        "Unauthorized",
                        "text/plain; charset=utf-8",
                        b"401 Unauthorized: this server requires a token; append ?token=<token> to the page URL\n",
                        &[("WWW-Authenticate", challenge.as_str())],
                    )
                    .await?;
                    return Ok(());
                }
            }
        }
        _ => None,
    };

    // #110: 身份里现在带着租户与角色 —— 策略与 `/api/v1/health` 的过滤都从
    // 这里取判据，而不是从"有没有出示令牌"反推。
    let principal = crate::security::token::principal(peer, grant.clone());
    // 绑定面同样绕开策略表：它必须在"没有任何身份"时也能走 —— 游戏服的
    // `request` 与页面浮层的 `status/bind` 都是匿名调用，`unbind` 自带
    // `X-Cloud-Key`。策略表里 `Control` 面是给"已认领机器"的运维动作准备的，
    // 拿它挡引导通道只会把绑定永远锁死。
    if !binding_surface && !crate::security::allow(surface_of(&route), &principal) {
        write_http(
            &mut stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"403 Forbidden\n",
        )
        .await?;
        return Ok(());
    }

    // 未绑定 = 刚初始化的云机。此时可能一个口令都还没有（见 `binding::adopt_into`），
    // 所以"能打开页面"是必须的 —— 但一个还没人认领的机器不该同时是一个可写文件
    // 服务器：上传（写盘）、文件树（读任意上传目录）、切传输（会打断在看的页面）
    // 三类在绑定前一律 409。其余面（探活、串流、控制动作）照常，否则管理员连
    // 画质面板都点不动，也就没法在绑定前做任何验收。
    if !crate::binding::is_bound()
        && matches!(route, Route::Upload | Route::Files { .. } | Route::Switch)
    {
        write_http(
            &mut stream,
            409,
            "Conflict",
            "application/json; charset=utf-8",
            br#"{"ok":false,"code":"binding_required","error":"this machine is not bound yet; bind it from the game server (POST /api/v1/control/binding/request) first"}"#,
        )
        .await?;
        return Ok(());
    }

    // #67: POST /api/upload carries the raw body; every other method is 405.
    if method == "POST" {
        // #106: 模式菜单的入口。放在 upload 之前，因为它的 body 很小且是要解析的
        // JSON，而 upload 那条路会把整段字节写进磁盘目录。
        if matches!(route, crate::http::Route::Switch) {
            let clen = header_value(&headers, "Content-Length")
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            // 一个 `{"mode":"websockets"}` 是 24 字节；四位数的上限够宽松，也够
            // 挡住"往这个端点灌一百兆"这种最省事的滥用。
            if clen > 4096 {
                write_http(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    "application/json; charset=utf-8",
                    br#"{"status":"error","message":"switch body too large"}"#,
                )
                .await?;
                return Ok(());
            }
            let mut body = Vec::with_capacity(clen);
            body.extend_from_slice(&extra);
            extra.clear();
            let need = clen.saturating_sub(body.len());
            if need > 0 {
                let mut rest = vec![0u8; need];
                stream.read_exact(&mut rest).await?;
                body.extend_from_slice(&rest);
            }
            let _ = crate::http::ws_media::handle_switch(&mut stream, &body).await;
            return Ok(());
        }
        if matches!(route, crate::http::Route::Upload) {
            let clen = header_value(&headers, "Content-Length")
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            // 这里**不设业务上限**：一次上传能有多大是 WebGame 侧的决定，云机再
            // 拍一个数只会在两边漂移之后变成"面板说行、云机回 413"。
            //
            // 但预分配不能跟着 `Content-Length` 走 —— 那是客户端说了算的数，
            // 一次 `Vec::with_capacity(2 GiB)` 就等于一个请求换一次内存放大。
            // 只按实际到达的数据增长；能放下多少由系统和租户配额决定。
            let mut body = Vec::with_capacity(clen.min(8 * 1024 * 1024));
            body.extend_from_slice(&extra);
            extra.clear();
            let need = clen.saturating_sub(body.len());
            if need > 0 {
                let mut rest = vec![0u8; need];
                stream.read_exact(&mut rest).await?;
                body.extend_from_slice(&rest);
            }
            let _ = file_transfer::handle_upload(&mut stream, &headers, &body, &cfg, &chunks, &principal).await;
            return Ok(());
        }
        // #93: the write surface is two POSTs; everything else on POST stays 405
        // so a stray form post cannot look like it did something.
        if let crate::http::Route::Control { action } = &route {
            // 控制端点的 body 只有一种用途：`kiosk/unlock` 的口令。上限 4 KiB
            // 与 `/api/switch` 同一个理由 —— 够宽松，也够挡住"往这里灌一百兆"。
            let clen = header_value(&headers, "Content-Length")
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            if clen > 4096 {
                write_http(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    "application/json; charset=utf-8",
                    br#"{"status":"error","message":"control body too large"}"#,
                )
                .await?;
                return Ok(());
            }
            let mut body = Vec::with_capacity(clen);
            body.extend_from_slice(&extra);
            extra.clear();
            let need = clen.saturating_sub(body.len());
            if need > 0 {
                let mut rest = vec![0u8; need];
                stream.read_exact(&mut rest).await?;
                body.extend_from_slice(&rest);
            }
            let _ = crate::http::health::handle_control(
                &mut stream,
                action,
                &body,
                &registry,
                &pipelines,
                &cfg,
                game.as_ref(),
            )
            .await;
            return Ok(());
        }
        write_http(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            b"405 Method Not Allowed",
        )
        .await?;
        return Ok(());
    }

    if method != "GET" {
        write_http(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            b"405 Method Not Allowed",
        )
        .await?;
        return Ok(());
    }

    match route {
        crate::http::Route::Files { rel } => {
            let _ = file_transfer::handle_files(&mut stream, &rel, &cfg, &principal).await;
            return Ok(());
        }

        // A GET to the upload endpoint is a method mismatch.
        crate::http::Route::Upload => {
            write_http(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain; charset=utf-8",
                b"405 Method Not Allowed",
            )
            .await?;
            return Ok(());
        }
        // #106: JSON, not the old plain-text `ok`. The dashboard's
        // `detectInitialMode()` (`main.jsx`) parses this body and uses it to
        // decide which transport to start and whether to draw the panel's
        // mode switch; against `ok\n` it threw, swallowed the error, and the
        // page fell through to the core's hard default — which used to be a
        // WebSocket connection to an endpoint this server did not have.
        //
        // The probe's *status code* is what the deploy wrapper and the
        // watchdog check, so the body change costs them nothing.
        crate::http::Route::Status => {
            let body = serde_json::json!({
                "status": "ok",
                "current_mode": cfg.default_mode,
                "enable_dual_mode": true,
                "transports": ["webrtc", "websockets"],
            })
            .to_string();
            write_http(
                &mut stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
            .await?;
        }

        // #93: the probing endpoint. Answers 200 when the pipeline is healthy or
        // simply idle, 503 when the process is up but frames stopped going out —
        // that distinction is the whole point, `Route::Status` cannot make it.
        crate::http::Route::Health => {
            let _ = crate::http::health::handle_health(
                &mut stream,
                &cfg,
                &registry,
                &admission,
                &pipelines,
                &health,
                // #110: 谁在问，决定报多少。
                &principal,
                game.as_ref(),
            )
            .await;
            return Ok(());
        }

        // P2: 服务端主动来取报到（云机不再出站 POST，绕开强制 HTTPS 的 426）。
        // 与 Version 一样 no-store：取到的必须是此刻这一份，缓存等于让服务端
        // 永远看不到新机器。
        crate::http::Route::ReportOutbox => {
            let body = crate::report::outbox_json();
            crate::http::write_http_with(
                &mut stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
                &[("Cache-Control", "no-store")],
            )
            .await?;
            return Ok(());
        }

        // 版本与构建指纹。刻意**不带 ETag、明确 no-store**：更新器问"现在跑的
        // 是哪一版"时，答案必须是此刻这一份。缓存住它，等于让它对着一个已经
        // 被替换掉的版本判断要不要升级 —— 而这类错误只会表现为"更新器一直说
        // 已是最新"，没人会去怀疑缓存头。
        crate::http::Route::Version => {
            let body = crate::version::as_json().to_string();
            crate::http::write_http_with(
                &mut stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
                &[("Cache-Control", "no-store")],
            )
            .await?;
            return Ok(());
        }

        // #99: the bundle's hash table. Same bytes the build wrote, so a client
        // can diff its cache against the server instead of re-downloading.
        crate::http::Route::Manifest => {
            let inm = header_value(&headers, "If-None-Match")
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or("");
            match crate::http::manifest::body(&cfg.dist) {
                Some((_, etag)) if crate::http::etag_matches(inm, &etag) => {
                    crate::http::write_not_modified(&mut stream, "no-cache", Some(&etag))
                        .await?;
                }
                Some((bytes, etag)) => {
                    crate::http::write_http_with(
                        &mut stream,
                        200,
                        "OK",
                        "application/json; charset=utf-8",
                        bytes.as_slice(),
                        &[("Cache-Control", "no-cache"), ("ETag", etag.as_str())],
                    )
                    .await?;
                }
                None => {
                    crate::http::write_http(
                        &mut stream,
                        404,
                        "Not Found",
                        "application/json; charset=utf-8",
                        br#"{"status":"error","message":"this dist has no .asset-manifest.json"}"#,
                    )
                    .await?;
                }
            }
            return Ok(());
        }

        // #28: one PNG of the frame that is on screen *now*.
        //
        // Deliberately not "serve the last encoded frame": the pipeline keeps a
        // cursor-free BGRA snapshot at target size every beat, so a screenshot
        // can be taken between keyframes and without waiting for the desktop to
        // change. `capture` sets a flag the beat loop reads, then waits for the
        // encoder thread; the wait is bounded so a dead pipeline answers 503
        // with a reason instead of hanging the connection.
        crate::http::Route::Screenshot => {
            match crate::pipeline::screenshot::capture(
                crate::pipeline::screenshot::CAPTURE_TIMEOUT,
            )
            .await
            {
                Ok(shot) => {
                    log::info!(
                        "screenshot: {}x{} png={}B encode={}ms",
                        shot.width,
                        shot.height,
                        shot.png.len(),
                        shot.encode_ms
                    );
                    crate::http::write_http_with(
                        &mut stream,
                        200,
                        "OK",
                        "image/png",
                        &shot.png,
                        &[
                            ("Cache-Control", "no-store"),
                            ("Content-Disposition", "inline; filename=\"screenshot.png\""),
                        ],
                    )
                    .await?;
                }
                Err(err) => {
                    // 503, not 404: the endpoint exists and is authorized, the
                    // thing it photographs does not exist right now.
                    log::info!("screenshot: refused: {err}");
                    let body = format!("503 Service Unavailable: {err}\n");
                    crate::http::write_http(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await?;
                }
            }
            return Ok(());
        }

        // 只读的两条运维动作允许 GET：`ops/config`（这台机器到底在跑什么配置）
        // 与 `ops/upgrade`（有没有待生效的包）都是**幂等读**，用一个 GET 去探测
        // 是运维的本能，也是 ERP 面板最自然的做法。除此之外的 Control 动作一律
        // 保持 POST-only —— 一个 GET 不该改变世界。
        crate::http::Route::Control { action }
            if action == "ops/config" || action == "ops/upgrade" =>
        {
            crate::http::health::handle_control(
                &mut stream,
                &action,
                &[],
                &registry,
                &pipelines,
                &cfg,
                game.as_ref(),
            )
            .await?;
            return Ok(());
        }

        // The control surface is POST-only; a GET is a method mismatch.
        crate::http::Route::Control { .. } => {
            write_http(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain; charset=utf-8",
                b"405 Method Not Allowed",
            )
            .await?;
            return Ok(());
        }

        // #106: same for the transport switch. A GET here would look like a probe
        // that always "succeeds" while changing nothing.
        crate::http::Route::Switch => {
            write_http(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain; charset=utf-8",
                b"405 Method Not Allowed",
            )
            .await?;
            return Ok(());
        }

        crate::http::Route::Signaling { .. } => {
            // #88: 路径匹配放行不等于允许开会话。"这个 URL 存不存在"和"你能
            // 不能拿到一路画面"是两个问题，前者在 `Endpoint::Signaling` 判过，
            // 后者在这里判 —— 未来的观众/操作员分级就落在这一道上。
            if !security::allow(EventKind::Signaling, &principal) {
                write_http(
                    &mut stream,
                    403,
                    "Forbidden",
                    "text/plain; charset=utf-8",
                    b"403 Forbidden\n",
                )
                .await?;
                return Ok(());
            }
            let upgrade = header_value(&headers, "Upgrade")
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or("");
            let connection = header_value(&headers, "Connection")
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or("");
            let is_ws = upgrade.eq_ignore_ascii_case("websocket")
                && connection
                    .split([',', ' '])
                    .any(|p| p.eq_ignore_ascii_case("upgrade"));
            if !is_ws {
                write_http(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    b"400 Expected WebSocket upgrade",
                )
                .await?;
                return Ok(());
            }

            // #102: 准入放在升级**之前**。拒绝一个还在握手的客户端，比让它建
            // PeerConnection、走完 SDP、再被一条关闭码踹掉便宜得多；而且 101
            // 之后的拒绝只能靠关闭码表达，前端读到的是"连上又断"，会当成网络
            // 抖动进入重连循环 —— 那正是限流想避免的负载。
            //
            // `Retry-After` 是有用的：前端的重连是带退避的，没有这个头它只能按
            // 自己的节奏试；有了它，一个被拒的页面至少知道"别人占满了"，而不是
            // "服务端坏了"。
            let Some(permit) = admission.try_enter() else {
                let body = format!(
                    "{{\"status\":\"error\",\"message\":\"session limit reached ({}); retry after a holder disconnects\"}}",
                    admission.max()
                );
                crate::http::write_http_with(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                    &[("Retry-After", "5")],
                )
                .await?;
                log::warn!(
                    "signaling refused from {peer}: {} of {} slots in use",
                    admission.live(),
                    admission.max()
                );
                return Ok(());
            };

            // #93: hand the identity down so `/api/v1/health` can name the
            // client. `User-Agent` is the only fingerprint a browser volunteers;
            // the rest (`client_device_id`) comes in the hello.
            //
            // Built **before** `head` is moved into `PrefixedStream` — `headers`
            // borrows those bytes, so reading a header afterwards does not
            // compile.
            let client = crate::signaling::ClientMeta {
                ip: peer.to_string(),
                user_agent: header_value(&headers, "User-Agent")
                    .and_then(|v| std::str::from_utf8(v).ok())
                    .unwrap_or("")
                    .to_owned(),
            };

            let prefixed = PrefixedStream { head, pos: 0, inner: stream };
            // The route was already classified as signaling; the callback only
            // confirms the request method/token with tungstenite and accepts.
            let ws: WebSocketStream<PrefixedStream<S>> = accept_hdr_async(prefixed, |req: &Request, resp: Response| {
                Ok(echo_ws_subprotocol(req, resp))
            })
            .await
            .map_err(|err| anyhow!("signaling upgrade failed: {err}"))?;

            // WebRTC 这条线同样得把被控端任务栏藏起来。
            //
            // 任务栏带 `WS_EX_TOPMOST`，MC 的全屏窗口（`fullscreen:true`，
            // 实测 0,0 整屏）压不过它，采到的是桌面合成结果 —— 画面底部永远
            // 压着开始菜单和时钟，玩家看到的就是"没按 F11 的样子"。
            // `ws_media` 那条线早就在 `ws_media.rs` 里挂了这个守卫，信令这条
            // 一直漏着：同一个页面走 WebRTC 时任务栏就回来了。守卫跟着会话走，
            // 藏不藏看 `taskbar` 配置（`auto` = 跟着 kiosk），引用计数、多屏枚举
            // 与看门狗都在 `platform::taskbar`。
            let _taskbar = cfg
                .taskbar_hide()
                .then(crate::platform::taskbar::TaskbarHide::acquire);

            websession::run(ws, cfg, registry, pipelines, client, permit, grant).await?;
        }

        // #106: 画面走 WebSocket 的那条线。和信令是同一个升级动作，但**下游没有
        // 一处共享**：这里发的是 12 字节头 + 裸码流，不开 PeerConnection，也不进
        // 信令状态机。混在一个分支里，媒体客户端会停在"等 HELLO"上，页面一片空白
        // 而日志一切正常 —— 这类"接上了但没画面"正是这一版要消灭的形态。
        //
        // 裁决复用 `Endpoint::Signaling` + `EventKind::Signaling`：能开一路画面的
        // 人就能用任一传输看这一路画面，传输方式不是权限维度。等真的出现
        // "只许看、不许开 PeerConnection" 的需求，再单独分一个端点。
        crate::http::Route::WebSockets => {
            if !security::allow(EventKind::Signaling, &principal) {
                write_http(
                    &mut stream,
                    403,
                    "Forbidden",
                    "text/plain; charset=utf-8",
                    b"403 Forbidden\n",
                )
                .await?;
                return Ok(());
            }
            let upgrade = header_value(&headers, "Upgrade")
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or("");
            let connection = header_value(&headers, "Connection")
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or("");
            let is_ws = upgrade.eq_ignore_ascii_case("websocket")
                && connection
                    .split([',', ' '])
                    .any(|p| p.eq_ignore_ascii_case("upgrade"));
            if !is_ws {
                // 前端的重连探针会 GET 这个路径而不升级（`scheduleReconnect`
                // 用一次普通请求问"服务还在不在"），所以这里必须给一个明确的
                // 4xx 而不是挂住 —— 探针读到 400 就知道该重开 socket 了。
                write_http(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    b"400 Expected WebSocket upgrade\n",
                )
                .await?;
                return Ok(());
            }
            // 与信令同一道闸：拒绝放在 101 之前，前端能读到 503 + Retry-After
            // 并退避；101 之后再拒只能靠关闭码，页面会当成网络抖动。
            let Some(permit) = admission.try_enter() else {
                let body = format!(
                    "{{\"status\":\"error\",\"message\":\"session limit reached ({}); retry after a holder disconnects\"}}",
                    admission.max()
                );
                crate::http::write_http_with(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "application/json; charset=utf-8",
                    body.as_bytes(),
                    &[("Retry-After", "5")],
                )
                .await?;
                log::warn!(
                    "websockets refused from {peer}: {} of {} slots in use",
                    admission.live(),
                    admission.max()
                );
                return Ok(());
            };

            let prefixed = PrefixedStream { head, pos: 0, inner: stream };
            let ws: WebSocketStream<PrefixedStream<S>> =
                accept_hdr_async(prefixed, |req: &Request, resp: Response| {
                    Ok(echo_ws_subprotocol(req, resp))
                })
                    .await
                    .map_err(|err| anyhow!("websockets upgrade failed: {err}"))?;
            crate::http::ws_media::run(ws, cfg, registry.clone(), pipelines, permit, peer, grant).await?;
        }

        crate::http::Route::Static(rel) => {
            let url_path = rel.to_string_lossy();
            match r#static::serve(&cfg.dist, &url_path)? {
                Some(file) => {
                    // #99: revalidate instead of re-send. The tag is the file's
                    // SHA-256 from the build's hash table, so a hit here proves
                    // the client's copy is byte-identical — 304 carries no body.
                    let inm = header_value(&headers, "If-None-Match")
                        .and_then(|v| std::str::from_utf8(v).ok())
                        .unwrap_or("");
                    let etag = file.etag.as_deref();
                    if etag.map(|tag| crate::http::etag_matches(inm, tag)).unwrap_or(false) {
                        crate::http::write_not_modified(&mut stream, file.cache_control, etag)
                            .await?;
                    } else {
                        let mut extra: Vec<(&str, &str)> =
                            vec![("Cache-Control", file.cache_control)];
                        if let Some(tag) = etag {
                            extra.push(("ETag", tag));
                        }
                        crate::http::write_http_with(
                            &mut stream,
                            200,
                            "OK",
                            &file.mime,
                            file.bytes.as_slice(),
                            &extra,
                        )
                        .await?;
                    }
                }
                None => {
                    let missing = r#static::not_found();
                    crate::http::write_http(
                        &mut stream,
                        404,
                        "Not Found",
                        &missing.mime,
                        missing.bytes.as_slice(),
                    )
                    .await?;
                }
            }
        }

        crate::http::Route::NotFound => {
            write_http(
                &mut stream,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                b"404 Not Found",
            )
            .await?;
        }
    }

    Ok(())
}

/// Bind the listener and accept connections until the process stops. When a
/// TLS certificate chain is supplied, every accepted stream is handed through
/// the rustls acceptor before routing.
pub async fn serve(cfg: Arc<Config>) -> Result<()> {
    let acceptor = build_tls_acceptor(&cfg)?;
    let addr = format!("{}:{}", cfg.host, cfg.port);
    // 绑定失败必须落到 `logs\watchdog.log`，否则现场查不成：这个 exe 是 GUI 子
    // 系统（`windows_subsystem = "windows"`），`main` 返回的 Err 只会进 stderr，
    // 而计划任务拉起的进程根本没有 stderr —— 现象就变成"服务一分钟重启一次，
    // 日志里每轮都写着 PREFLIGHT listening，却找不到半句原因"。
    //
    // 2026-12-09 真实踩过一次：8081 被一个**已经退出**的进程留下的监听项占着
    // （`netstat` 显示 PID 880，`tasklist /FI "PID eq 880"` 说没有这个进程），
    // TCP 能三次握手但没人 accept，于是探测进程的 `connect` 成功、报了
    // `PREFLIGHT listening`，而正式服务每次 bind 都失败并静默退出，形成 60 秒
    // 一轮的死循环。那次的日志里一行 bind 错误都没有，是靠重启整机才恢复的。
    let listener = match TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(err) => {
            if let Some(root) = crate::run::root() {
                crate::run::note(
                    &root,
                    &format!(
                        "BIND 失败 {addr}：{err} —— 端口可能已被占用，先跑 \
                         `netstat -ano | findstr :{}` 看占用者 PID；\
                         若该 PID 用 `tasklist /FI \"PID eq <PID>\"` 查不到，就是进程已死、\
                         socket 表还没释放的残留监听，只有重启本机才会清掉。\
                         此时上一行若有 PREFLIGHT listening，那是探测进程连上了一个\
                         并非本服务在听的端口，不代表服务正常。",
                        cfg.port
                    ),
                );
            }
            return Err(anyhow!("bind {addr} failed: {err}"));
        }
    };

    #[cfg(windows)]
    release_socket_inheritance(&listener);

    if acceptor.is_some() {
        log::info!("listening on https://{addr} (TLS rustls 1.2/1.3)");
    } else {
        log::warn!("listening on http://{addr} (plain HTTP stage1 fallback; no TLS certificate)");
    }

    let registry = SessionRegistry::default();

    // 游戏托管：实例在服务起来时载入一次。
    //
    // 载入失败**不拖垮服务** —— 串流本身还能用，页面上还能看到 `/api/v1/health`
    // 里那句话。把"实例 json 少了个字段"升级成"整个被控端不上线"，是让一个
    // 配置错误变成一次停机。
    let game = if cfg.game_enabled {
        match crate::game::GameHost::new(&cfg) {
            Ok(host) => {
                log::info!("game: hosting instance {:?}", host.instance_id());
                Some(host)
            }
            Err(err) => {
                log::error!("game: 托管已启用，但实例载入失败：{err}");
                None
            }
        }
    } else {
        None
    };

    // autostart：后台起，不挡监听循环。游戏要几十秒才到主菜单，而端口现在就该
    // 能应答 —— 部署脚本的健康检查不会等它。
    if let Some(host) = game.clone() {
        if cfg.game_autostart {
            let cfg_for_game = cfg.clone();
            tokio::spawn(async move {
                match host.start(&cfg_for_game).await {
                    Ok(status) => {
                        log::info!("game: autostart ok pid={:?}", status.pid);
                        // 与 `POST control/game/start` 同一条规则：游戏起来了才锁。
                        if crate::kiosk::autolock(&cfg_for_game) {
                            if let Err(err) = crate::kiosk::engage("autolock") {
                                log::warn!("kiosk: autolock 失败：{err}");
                            }
                        }
                    }
                    Err(err) => log::error!("game: autostart failed: {err}"),
                }
            });
        }
    }
    // 崩溃自愈：`restart_max = 0` 时它自己什么都不做，所以无条件挂上。
    if let Some(host) = game.as_ref() {
        host.spawn_supervisor(cfg.clone());
    }
    // #102: how many sessions may hold the stream at once. One shared encoder
    // means "one more viewer" is not free — it costs a packetizer pass and a
    // full copy of the bitrate — so the bound exists to protect the people
    // already watching, not to ration a license. Default 8, `--max-sessions`.
    let admission = Admission::new(cfg.max_sessions);
    log::info!("session admission: at most {} live signaling session(s)", admission.max());
    // #101: one program per display, shared by every session attached to it.
    // Held here rather than per connection because a capture outlives the
    // session that opened it whenever a second viewer is still watching.
    let pipelines = PipelineRegistry::default();
    // #67: one chunked-upload registry per process; each upload slice is an
    // independent TCP connection, so the registry is shared across them.
    let chunks = file_transfer::new_chunk_store();
    // #93: one probe per process, shared by every connection. Per-connection
    // probes would each own a sysinfo `System` and re-scan the process table on
    // every request — the observer would become the load.
    let health = crate::http::HealthProbe::new();
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let cfg = cfg.clone();
                let registry = registry.clone();
                let admission = admission.clone();
                let pipelines = pipelines.clone();
                let chunks = chunks.clone();
                let health = health.clone();
                let game = game.clone();
                match &acceptor {
                    Some(_) => {
                        // TlsAcceptor wraps an Arc<ServerConfig>; clone it into
                        // the spawned task so the borrowed reference does not
                        // need a 'static lifetime on the local acceptor binding.
                        let acc = acceptor.clone().unwrap();
                        tokio::spawn(async move {
                            match acc.accept(stream).await {
                                Ok(tls) => {
                                    handle_connection(
                                        tls, cfg, registry, admission, pipelines, chunks, health,
                                        peer.ip(), game,
                                    )
                                    .await
                                }
                                Err(err) => {
                                    log::debug!("TLS handshake failed from {peer}: {err:#}")
                                }
                            }
                        });
                    }
                    None => {
                        tokio::spawn(async move {
                            handle_connection(
                                stream, cfg, registry, admission, pipelines, chunks, health,
                                peer.ip(), game,
                            )
                            .await;
                        });
                    }
                }
                log::debug!("accepted connection from {peer}");
            }
            Err(err) => {
                log::warn!("accept failed: {err}");
            }
        }
    }
}
