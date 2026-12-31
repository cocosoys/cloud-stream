//! 云机绑定（binding）：这台云机现在归哪个游戏服，以及绑定之后才有的访问口令。
//!
//! # 为什么绑定不是配置项
//!
//! 绑定关系里有一条**由云机自己生成**的访问口令。它不能写进 `stream-config.toml`：
//! 绑定之后游戏服会下发整份配置，那份配置一旦覆盖了文件，绑定关系就跟着没了 ——
//! 云机会把自己解绑，而且是在"服务器认为它还绑着"的时候。所以绑定单独落在
//! `state/binding.json`，配置可以随便下发，绑定不受影响。
//!
//! # 状态机
//!
//! ```text
//!   unbound ──服侧 POST binding/request（带 server 地址）──▶ bound
//!   unbound ──云机本地 binding/bind（自己发起）────────────▶ bound
//!   bound(A) ──云机本地 unbind / 服侧解约──────────────────▶ unbound
//! ```
//!
//! 没有 TTL，也没有超时回收：一次绑定要么被显式解除，要么一直在。页面显示的
//! "已绑定 A"就是这个文件的内容，重启不丢。
//!
//! # 首次信任
//!
//! `unbound` 且配置里没有口令时，`/api` **完全不鉴权** —— 那是"刚起来、还没人
//! 认领"的机器。为了让这个窗口尽量短，未绑定时服务端只放行页面、探活和绑定
//! 端点，上传/下载/切传输一律 409（见 `http::server`）。绑定成功的那一刻生成
//! 32 字符口令并同步给游戏服，之后每个请求都要它。
//!
//! # 和游戏服的接口
//!
//! 云机只认一个"服务器基址"（管理员在 ERP 里填的就是它），
//! 下面三个路径由 WebGame 插件实现（支持 http:// 与 https://；SOYS 网关强制 TLS
//! 时由 WebGame 告知 https 地址，本端用 rustls 客户端并对自签证书宽容）：
//!
//! - `POST {server}/api/plugins/WebGame/cloud/bind`   —— 同步口令与云机地址
//! - `POST {server}/api/plugins/WebGame/cloud/unbind` —— 解约通知
//! - `GET  {server}/api/plugins/WebGame/cloud/profile?address=...` —— 拉整份配置
//!
//! 回调失败不影响绑定成立：状态以云机本地为准，失败只写日志并暴露在
//! `binding/status` 的 `sync_error` 里，管理员可以重试（再 POST 一次同地址是幂等的）。

use std::convert::TryFrom;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use crate::config::Config;

/// 与游戏服通信的连接/读写超时。绑定是低频动作，给足 5 秒。
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// 读回包的上限。整份配置是几百行，1 MiB 够了，也挡住了"对端回一坨视频"。
const MAX_BODY: usize = 1024 * 1024;
/// WebGame 插件在游戏服上的固定前缀。
const CLOUD_BASE: &str = "/api/plugins/WebGame/cloud";

/// 允许随绑定下发到本机的配置键。
///
/// 这是一张**白名单**，不是黑名单：黑名单会在配置文件新增键时默认放行，而这里
/// 每一个键都意味着"游戏服能改这台机器的一项行为"。自举项（`port`、`auth_token`、
/// `tls_*`、`mc_report_*`、`dist`、`upload_dir`、`log`、`mic_device`）永不下发 ——
/// 改了端口等于云机自己失联，改了上报地址等于把心跳指向别处。
pub const PROFILE_KEYS: &[&str] = &[
    "width",
    "height",
    "fps",
    "bitrate",
    "keyframe_secs",
    "repeat_every",
    "video_codec",
    "encoder",
    "mode",
    "input_policy",
    "display",
    "taskbar",
    "no_hdr",
    "mic_default_device",
];

/// 绑定状态。只有两态：绑了某一台服，或者没绑。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BindState {
    Unbound,
    Bound,
}

impl Default for BindState {
    fn default() -> Self {
        Self::Unbound
    }
}

/// 落盘的那份状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    pub state: BindState,
    /// 服务器基址，绑定键。`None` = 未绑定。
    #[serde(default)]
    pub server: Option<String>,
    /// 展示名（ERP 里填的"服务器 A"），只用于页面和日志。
    #[serde(default)]
    pub server_name: Option<String>,
    /// 绑定时生成的口令。**不对外暴露**（见 [`Self::public`]）。
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub since: Option<u64>,
    /// 最近一次成功应用的配置版本号，来自游戏服。
    #[serde(default)]
    pub revision: Option<u64>,
    /// 最近一次下发/回调失败的原因。成功时清空。
    #[serde(default)]
    pub sync_error: Option<String>,
    /// 最近一次成功写配置的时间（epoch 秒）。比进程启动晚就是"要重启才生效"。
    #[serde(default)]
    pub applied_at: Option<u64>,
}

impl Default for Binding {
    fn default() -> Self {
        Self {
            state: BindState::Unbound,
            server: None,
            server_name: None,
            token: None,
            since: None,
            revision: None,
            sync_error: None,
            applied_at: None,
        }
    }
}

impl Binding {
    /// 给页面/健康报告看的版本：**去掉口令**。
    ///
    /// 口令是这个进程里第二敏感的东西（第一是桌面本身）。页面上没有任何一处需要
    /// 它 —— 前端只调本机端点，凭据是页面自己的 cookie。
    pub fn public(&self) -> Value {
        json!({
            "state": self.state,
            "server": self.server,
            "server_name": self.server_name,
            "since": self.since,
            "revision": self.revision,
            "sync_error": self.sync_error,
            "applied_at": self.applied_at,
            "restart_required": self.restart_required(),
        })
    }

    /// 配置写进去之后进程还没重启 —— 端口/编码器参数这类东西不会热生效。
    pub fn restart_required(&self) -> bool {
        match (self.applied_at, started_at()) {
            (Some(applied), started) => applied > started,
            _ => false,
        }
    }
}

/// 绑定失败的两类原因：状态不对，或者地址不对。
#[derive(Debug)]
pub enum BindError {
    /// 已经绑在别人身上（或者同地址但请求被视为冲突）。
    AlreadyBound(String),
    /// 地址不是可用的 `http://host:port`。
    BadServer(String),
    /// 写状态文件失败。
    Io(String),
}

impl BindError {
    pub fn code(&self) -> u16 {
        match self {
            BindError::AlreadyBound(_) => 409,
            BindError::BadServer(_) => 400,
            BindError::Io(_) => 500,
        }
    }

    pub fn text(&self) -> &'static str {
        match self {
            BindError::AlreadyBound(_) => "Conflict",
            BindError::BadServer(_) => "Bad Request",
            BindError::Io(_) => "Internal Server Error",
        }
    }

    pub fn message(&self) -> String {
        match self {
            BindError::AlreadyBound(owner) => format!(
                "this machine is already bound to {owner}; that server must release it first"
            ),
            BindError::BadServer(err) => err.clone(),
            BindError::Io(err) => err.clone(),
        }
    }
}

static STATE: OnceLock<Mutex<Binding>> = OnceLock::new();
static STARTED: OnceLock<u64> = OnceLock::new();

fn started_at() -> u64 {
    *STARTED.get_or_init(epoch)
}

/// 进程启动时刻，必须在开机时主动钉一次（`app::run` 里）。
///
/// 懒初始化看着更省事，但 `restart_required()` 的判据是"配置写入时刻 > 启动
/// 时刻"：谁先调用谁定时间。如果第一次调用发生在配置写入之后（页面上第一次
/// 轮询 `binding/status` 通常正是这时候），启动时刻就被记成了"现在"，于是
/// 刚下发的新配置被判定为"不需要重启" —— 界面说不用重启，用户就不会重启，
/// 而他看到的画面仍然是旧参数。
pub fn mark_started() {
    let _ = started_at();
}

fn epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn state_path() -> Option<PathBuf> {
    // 测试与特殊部署可以指到别处；默认跟运行根走，和 `resources/state/backups` 同一棵树。
    if let Ok(dir) = std::env::var("CLOUD_STREAM_STATE_DIR") {
        return Some(PathBuf::from(dir).join("binding.json"));
    }
    crate::run::root().map(|root| crate::layout::at(&root, crate::layout::BINDING_FILE))
}

fn load_from_disk() -> Binding {
    let Some(path) = state_path() else {
        return Binding::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Binding>(&text) {
            Ok(binding) => {
                log::info!(
                    "binding: 已加载 {}（state={:?}, server={:?}）",
                    path.display(),
                    binding.state,
                    binding.server
                );
                binding
            }
            Err(err) => {
                // 坏文件不致命：按未绑定起来，但必须喊一声 —— 否则下一次绑定会
                // 悄悄覆盖掉管理员以为还在的关系。
                log::warn!("binding: {} 解析失败（{err}），按未绑定处理", path.display());
                Binding::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Binding::default(),
        Err(err) => {
            log::warn!("binding: 读不出 {}：{err}，按未绑定处理", path.display());
            Binding::default()
        }
    }
}

fn state() -> &'static Mutex<Binding> {
    STATE.get_or_init(|| Mutex::new(load_from_disk()))
}

fn persist(binding: &Binding) -> Result<(), String> {
    let Some(path) = state_path() else {
        return Err("找不到运行根，绑定状态无处落盘".to_owned());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {} 失败：{e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(binding).map_err(|e| format!("序列化失败：{e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &text).map_err(|e| format!("写 {} 失败：{e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("替换 {} 失败：{e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 当前状态（克隆）。页面、健康报告、端点都从这里读。
pub fn snapshot() -> Binding {
    state()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn is_bound() -> bool {
    state()
        .lock()
        .map(|guard| guard.state == BindState::Bound)
        .unwrap_or(false)
}

/// 绑定后生成的口令。未绑定时恒 `None` —— 这就是"完全初始化状态没有密钥"。
pub fn token() -> Option<String> {
    state()
        .lock()
        .ok()
        .and_then(|guard| guard.token.clone())
        .filter(|t| !t.trim().is_empty())
}

/// 这一次请求要不要口令：配置里的令牌表 ∪ 绑定生成的令牌。
///
/// 每次请求现算，所以绑定成功的一刻起就生效，不用重启 —— 在此之前这台机器是
/// 敞开的（未绑定 = 刚初始化），绑定是那个窗口的关门动作。
pub fn gate(cfg: &Config) -> Option<crate::security::TokenGate> {
    let mut grants = cfg.token_grants();
    if let Some(token) = token() {
        grants.push((
            token,
            crate::security::token::Grant::new(
                crate::security::TenantId::DEFAULT,
                crate::security::Role::Host,
            ),
        ));
    }
    crate::security::TokenGate::from_grants(grants)
}

/// 启动时接管口令：
/// - 已绑定 → 用绑定里的口令填进 `cfg`（配置里自己写了口令时以配置为准）；
/// - 未绑定 → **不生成**，只记一条日志。
///
/// 取代原来无条件调用的 `ensure_auth_token`：那会在云机刚起来、还没人认领的
/// 时候就生成一个口令，而管理员此刻根本拿不到它（它只写在配置文件里），正好
/// 把"首次绑定"这条路堵死。
pub fn adopt_into(cfg: &mut Config) {
    let configured = cfg
        .auth_token
        .as_deref()
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);
    if configured {
        return;
    }
    match (snapshot(), token()) {
        (binding, Some(token)) if binding.state == BindState::Bound => {
            cfg.auth_token = Some(token.clone());
            if cfg.mc_report && cfg.mc_report_key.is_none() {
                cfg.mc_report_key = Some(token);
            }
            log::info!(
                "binding: 已绑定 {:?}，使用绑定时生成的口令（不写回配置文件）",
                binding.server
            );
        }
        _ => {
            log::warn!(
                "binding: 未绑定 —— 不生成访问口令；绑定成功后自动生成并同步给游戏服"
            );
        }
    }
}

/// 规范化管理员填的服务器地址：去空白、去尾斜杠、接受 `http://` 与 `https://`。
///
/// 早期只支持明文 HTTP（SOYS 网关默认 25574 明文）；现在网关常开同端口 TLS 并
/// 以 426 拒绝明文 HTTP，所以 https 地址必须被接受并原样保留 scheme。
fn normalize(server: &str) -> Result<String, BindError> {
    let trimmed = server.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(BindError::BadServer("server 不能为空".to_owned()));
    }
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", rest)
    } else {
        return Err(BindError::BadServer(format!(
            "只支持 http:// 或 https:// 地址，收到 {trimmed}"
        )));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(BindError::BadServer(format!("地址缺少主机部分：{trimmed}")));
    }
    // 主机里带空格/中文说明是粘贴错了，早点挡住比在回调时超时好查。
    if authority.chars().any(|c| c.is_whitespace()) {
        return Err(BindError::BadServer(format!("地址里有空白：{trimmed}")));
    }
    Ok(format!(
        "{scheme}://{authority}{}",
        rest[authority.len()..].trim_end_matches('/')
    ))
}

/// 当前绑定是否就是给定的这台服务器（只比较 host:port，忽略 http/https）。
///
/// 绑定面收紧后，已绑定同服务器的幂等重试仍允许匿名，用于首次回调同步失败
/// 后由管理员再次点「绑定」补发令牌；改绑到另一台服务器则不能匿名通过。
pub fn is_bound_to(server: &str) -> bool {
    let Some(owner) = state().lock().ok().and_then(|guard| {
        if guard.state == BindState::Bound {
            guard.server.clone()
        } else {
            None
        }
    }) else {
        return false;
    };
    match (authority_key(&owner), authority_key(server)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// 云机自己的可连地址（报给游戏服，用来反查/回调）。
///
/// 在 E2B 这类平台后面，这里探到的是**容器内网卡**，不等于公网地址。所以它只是
/// 个提示值：真正可信的来源是游戏服自己看到的 TCP 对端地址。宁可给一个注释过的
/// 近似值，也不假装知道公网映射。
pub fn self_address(cfg: &Config) -> String {
    if let Some(ip) = cfg
        .mc_report_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("http://{ip}:{}", cfg.port);
    }
    let probe = cfg.mc_report_url.as_deref().unwrap_or("http://192.168.1.1");
    let ip = crate::report::local_ipv4(probe);
    format!("http://{ip}:{}", cfg.port)
}

/// 建立绑定。已绑在**同一个**地址上是幂等的（再点一次不会生成新口令、也不会
/// 把自己的关系掀掉）；绑在别人身上直接拒绝。
pub fn bind(cfg: &Config, server: &str, name: Option<&str>) -> Result<Binding, BindError> {
    let server = normalize(server)?;

    let (binding, token) = {
        let mut guard = state()
            .lock()
            .map_err(|_| BindError::Io("绑定状态锁已损坏".to_owned()))?;
        if guard.state == BindState::Bound {
            // 同一台服务器（主机:端口一致）即使协议从 http 升级到 https 也视为同一关系：
            // SOYS 网关开启 TLS 后，管理员再点一次「绑定」就能把归属切到 https 并重试同步，
            // 不必手工删 state/binding.json。绑在别人身上才拒绝。
            let same_endpoint = match (guard.server.as_deref(), authority_key(&server)) {
                (Some(old), Some(new)) => authority_key(old).as_deref() == Some(new.as_str()),
                _ => false,
            };
            if guard.server.as_deref() == Some(server.as_str()) || same_endpoint {
                let mut changed = false;
                if guard.server.as_deref() != Some(server.as_str()) {
                    log::info!(
                        "binding: 同一台服务器协议变更 {} -> {}",
                        guard.server.as_deref().unwrap_or("-"),
                        server
                    );
                    guard.server = Some(server.clone());
                    changed = true;
                }
                // 幂等：地址一样就是同一段关系。顺手补一次名字（ERP 里可能改名了）。
                if let Some(name) = name.map(str::trim).filter(|s| !s.is_empty()) {
                    if guard.server_name.as_deref() != Some(name) {
                        guard.server_name = Some(name.to_owned());
                        changed = true;
                    }
                }
                if changed {
                    let clone = guard.clone();
                    let _ = persist(&clone);
                }
                let same = guard.clone();
                drop(guard);
                // 幂等也要补派生键：升级前就绑好的机器（`mc_report_url` 还是模板里
                // 那个旧地址、或压根没写）只能靠"再点一次绑定"被治好。少了这一行，
                // 存量机器永远不会自动纠正，而它们看起来一切正常。
                apply_server_defaults(&server, cfg.config_source.clone());
                // 幂等这一次也要重发回调并拉一遍配置：上一次回调可能因 426/断网失败，
                // 或者 ERP 刚改过配置 —— 云机不会自己轮询，靠这次重试补齐。
                if let Some(token) = same.token.clone() {
                    let address = self_address(cfg);
                    let target = cfg.config_source.clone();
                    let name_out = same.server_name.clone().unwrap_or_default();
                    let since = same.since.unwrap_or_else(epoch);
                    notify_server(server.clone(), token, name_out, since, address, target);
                }
                return Ok(same);
            }
            let owner = guard
                .server_name
                .clone()
                .or_else(|| guard.server.clone())
                .unwrap_or_else(|| "另一台服务器".to_owned());
            return Err(BindError::AlreadyBound(owner));
        }

        let token = crate::configfile::generate_token();
        let binding = Binding {
            state: BindState::Bound,
            server: Some(server.clone()),
            server_name: name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            token: Some(token.clone()),
            since: Some(epoch()),
            revision: None,
            sync_error: None,
            applied_at: None,
        };
        persist(&binding).map_err(BindError::Io)?;
        *guard = binding.clone();
        (binding, token)
    };

    log::info!(
        "binding: 绑定到 {}（{}），已生成本机口令",
        server,
        binding.server_name.as_deref().unwrap_or("-")
    );

    let address = self_address(cfg);
    let name_out = binding.server_name.clone().unwrap_or_default();
    let since = binding.since.unwrap_or_else(epoch);
    // 配置文件路径在这里就定下来：回调线程里没有 `Config`，而"下发到哪一份"
    // 必须和"这次启动读的是哪一份"是同一个答案 —— 用 `--config` 部署时尤其
    // 如此，否则会写到一个没人读的默认路径上，且看起来一切正常。
    let target = cfg.config_source.clone();
    // 绑定的那一刻，是全流程里唯一"知道这台机器归哪台服"的时刻 —— 由服务器基址
    // 派生的键就在这里落盘，模板里从此不必写死任何一台服的地址。
    //
    // 必须在这里**同步**做完，不能挪进下面的线程：`pull_profile` 稍后会对同一份
    // 文件做读-改-写，两个写者交错会互相覆盖（那个 bug 的表现是"上报地址偶尔
    // 变回默认值"，只在绑定的那一瞬间复现）。
    apply_server_defaults(&server, target.clone());
    // 回调与拉配置都在后台：绑定的"成立"以本地状态为准，网络慢不能把端点拖住。
    notify_server(server, token, name_out, since, address, target);

    Ok(binding)
}

/// 归一化后的服务器地址取出 `host:port`（小写），用于判断是否是同一台服务器。
fn authority_key(server: &str) -> Option<String> {
    let rest = server.split_once("://").map(|(_, r)| r).unwrap_or(server);
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_ascii_lowercase())
    }
}

/// 后台把口令同步给游戏服，成功后拉一遍整份配置。
///
/// 回调失败（例如 426）时不拉配置：否则后者的错误会把真正的失败原因覆盖掉。
#[allow(clippy::too_many_arguments)]
fn notify_server(
    server: String,
    token: String,
    name_out: String,
    since: u64,
    address: String,
    target: Option<PathBuf>,
) {
    let machine = crate::report::host_name();
    std::thread::spawn(move || {
        let body = json!({
            "state": "bound",
            "address": address,
            "token": token,
            "name": name_out,
            "machine": machine,
            "machineClass": crate::platform::machine_class(),
            "since": since,
            "client": "cloud-stream",
            "version": env!("CARGO_PKG_VERSION"),
        })
        .to_string();
        let synced = match request_json("POST", &format!("{server}{CLOUD_BASE}/bind"), Some(&token), Some(&body)) {
            Ok((status, text)) if (200..300).contains(&status) => {
                // SOYS 网关把业务结果放在 `{code,msg,data}` 里，HTTP 可能仍是 200。
                // 只看状态码会把 409（地址已被别的机器绑走）记成"同步成功"，
                // 之后每次下发都是 401，而日志里写着一切正常。
                if let Some(code) = envelope_code(&text) {
                    if !(200..300).contains(&code) {
                        let msg = format!(
                            "同步口令被拒：业务码 {code} {}",
                            text.chars().take(200).collect::<String>()
                        );
                        log::warn!("binding: {msg}");
                        record_error(Some(msg));
                        // 这里不再拉配置：被拒的绑定必然 401，拉一次只会把 409 的原因
                        // 覆盖成"口令不匹配"，反而更难查。
                        return;
                    }
                }
                log::info!("binding: 口令已同步给 {server}（HTTP {status}）");
                record_error(None);
                true
            }
            Ok((status, text)) => {
                let msg = format!("同步口令被拒：HTTP {status} {}", text.chars().take(200).collect::<String>());
                log::warn!("binding: {msg}");
                record_error(Some(msg));
                false
            }
            Err(err) => {
                let msg = format!("同步口令失败：{err}");
                log::warn!("binding: {msg}");
                record_error(Some(msg));
                false
            }
        };
        // 同步都没成功（例如 426/连接失败）就别再拉配置：否则后者的错误会把
        // 真正的失败原因覆盖掉，现场只看到"拉取配置被拒"，误导排查方向。
        if !synced {
            return;
        }
        pull_profile(&server, &token, &address, target);
    });
}

/// 解除绑定：清掉本地状态，尽力通知原服务器。
///
/// 顺序是刻意的 —— **先落盘再通知**。反过来的话，通知成功而写盘失败，云机会在
/// 重启后回到"仍绑着 A"，而 A 已经把这条记录删了，两边永久不一致。
pub fn unbind(cfg: &Config) -> Result<Binding, String> {
    let old = {
        let mut guard = state().lock().map_err(|_| "绑定状态锁已损坏".to_owned())?;
        if guard.state == BindState::Unbound {
            return Ok(guard.clone());
        }
        let old = guard.clone();
        let cleared = Binding::default();
        persist(&cleared)?;
        *guard = cleared.clone();
        old
    };
    log::info!("binding: 已解除与 {:?} 的绑定", old.server);

    if let Some(server) = old.server.clone() {
        let address = self_address(cfg);
        let machine = crate::report::host_name();
        std::thread::spawn(move || {
            let body = json!({
                "state": "unbound",
                "address": address,
                "machine": machine,
                "client": "cloud-stream",
            })
            .to_string();
            match request_json("POST", &format!("{server}{CLOUD_BASE}/unbind"), None, Some(&body)) {
                Ok((status, _)) if (200..300).contains(&status) => {
                    log::info!("binding: 解约通知已送达 {server}（HTTP {status}）");
                }
                Ok((status, _)) => log::warn!("binding: 解约通知被拒：{server} -> HTTP {status}"),
                Err(err) => log::warn!("binding: 解约通知失败：{server} -> {err}"),
            }
        });
    }

    Ok(Binding::default())
}

fn record_error(err: Option<String>) {
    if let Ok(mut guard) = state().lock() {
        guard.sync_error = err;
        let clone = guard.clone();
        let _ = persist(&clone);
    }
}

/// 找配置文件：优先环境变量指定的那一份，其次新布局下的
/// `resources\config\stream-config.toml`。
fn profile_target() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("CLOUD_STREAM_CONFIG") {
        return Some(PathBuf::from(path));
    }
    crate::configfile::resolve(None)
}

/// 绑定时把"由服务器基址派生"的键写进配置。
///
/// 只碰两个键，且两个键的策略**不同**（这个差别是刻意的）：
///
/// - `mc_report_url`：**总是**重写成 `<server>/api/plugins/WebGame/cloud/report`。
///   绑定的语义就是"这台机器归这台服"，上报地址跟着归属走。旧值不同时留一行
///   info —— 那是运维唯一能看到"它被改过"的地方。
/// - `mc_report`：**只在文件里没有这个键时**补 `true`。管理员显式写了 `false`
///   表示"我就是要它不上报"，那是有意的选择，不该被一次绑定覆盖掉。
///
/// 失败只记 `sync_error` 并继续：绑定的"成立"以本地状态为准，配置写不进去不该
/// 让一次绑定整体失败（与 [`pull_profile`] 同一个口径）。
fn apply_server_defaults(server: &str, target: Option<PathBuf>) {
    let path = match target.or_else(profile_target) {
        Some(p) => p,
        None => {
            log::warn!("binding: 找不到配置文件，跳过上报地址派生");
            return;
        }
    };
    let doc = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            log::warn!("binding: 读不出 {}（{err}），跳过上报地址派生", path.display());
            return;
        }
    };

    let url = format!("{}{CLOUD_BASE}/report", server.trim_end_matches('/'));
    let before = crate::configedit::raw_value(&doc, "mc_report_url");
    // 值必须交给 `format_value` 转成 TOML 字面量：`set` 只负责替换/追加那一行，
    // 不负责加引号。直接传裸 URL 会写出 `mc_report_url = http://...`，于是紧接着
    // 的 `validate` 报"第 N 行 invalid string"，整个派生静默失败（真机踩到过）。
    let url_toml = match toml_value("mc_report_url", &url) {
        Ok(v) => v,
        Err(err) => {
            log::warn!("binding: {err}");
            record_error(Some(err));
            return;
        }
    };
    let mut next = crate::configedit::set(&doc, "mc_report_url", &url_toml);
    if crate::configedit::raw_value(&next, "mc_report").is_none() {
        let flag = toml_value("mc_report", "true").unwrap_or_else(|_| "true".to_owned());
        next = crate::configedit::set(&next, "mc_report", &flag);
        log::info!("binding: 配置里没有 mc_report，补成 true（否则 ERP 看不到会话状态）");
    }
    if next == doc {
        log::debug!("binding: 上报地址已是 {url}，无需改写");
        return;
    }
    if let Err(err) = crate::configedit::validate(&next) {
        let msg = format!("派生上报地址后配置校验失败：{err}");
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    }
    match crate::configedit::write_atomic(&path, &next) {
        Ok(()) => log::info!(
            "binding: 上报地址已改为 {url}（原值 {}）",
            before.unwrap_or_else(|| "未写".to_owned())
        ),
        Err(err) => {
            let msg = format!("写上报地址失败：{err}");
            log::warn!("binding: {msg}");
            record_error(Some(msg));
        }
    }
}

/// 把一个原始值变成 TOML 里的字面量（文本加单引号、布尔保持裸 `true`）。
///
/// `configedit::set` 只做"替换这一行/追加这一行"，不碰值的形态；形态由
/// [`crate::configedit::format_value`] 决定。任何写配置的地方都必须走它，
/// 否则写出来的是一份"文本上像 TOML、解析起来不是"的文件。
fn toml_value(key: &str, raw: &str) -> Result<String, String> {
    let key = crate::configedit::find(key)
        .ok_or_else(|| format!("configedit::KEYS 里没有 {key}，无法安全写入"))?;
    crate::configedit::format_value(key, raw)
}

/// 从游戏服拉整份配置并按白名单应用到本机。
///
/// 失败只写日志和 `sync_error`，**不回滚已生效的配置**：上一版是能跑的，为了
/// 一份拉到一半的配置把它换掉，等于拿一台正在服务的机器赌网络。
fn pull_profile(server: &str, token: &str, address: &str, target: Option<PathBuf>) {
    let url = format!("{server}{CLOUD_BASE}/profile?address={}", percent_encode(address));
    let (status, text) = match request_json("GET", &url, Some(token), None) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("拉取配置失败：{err}");
            log::warn!("binding: {msg}");
            record_error(Some(msg));
            return;
        }
    };
    if !(200..300).contains(&status) {
        let msg = format!(
            "拉取配置被拒：HTTP {status} {}",
            text.chars().take(200).collect::<String>()
        );
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    }
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("配置回包不是 JSON：{err}");
            log::warn!("binding: {msg}");
            record_error(Some(msg));
            return;
        }
    };
    // WebGame 的回包是 AjaxResult 信封（{code,msg,data}），config/revision 在 data 里；
    // 但配置下发这个契约本身只承诺"给我一份 config"，所以两种形状都认 ——
    // 直接把裸对象当回包的老实现在这里继续有效，不会因为服务端换了信封就静默丢配置。
    let root = parsed
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(&parsed);
    let Some(config) = root.get("config").and_then(Value::as_object) else {
        let msg = "配置回包缺少 config 对象".to_owned();
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    };
    let revision = root.get("revision").and_then(Value::as_u64);

    // 空 config 不是失败：ERP 里这台设备刚建好、还没有人保存过参数，本机保持
    // 现状才是对的。以前这里会走到下面 `applied == 0` 的分支，把"还没有配置"
    // 记成 `sync_error: 下发配置里没有任何可应用的键` —— 于是每台刚绑好的机器
    // 都顶着一行红字，而它什么都没做错。
    if config.is_empty() {
        log::info!("binding: 服务器上还没有保存过配置（config 为空），本机保持现状");
        record_error(None);
        return;
    }

    let Some(path) = target.or_else(profile_target) else {
        let msg = "找不到配置文件，无法应用下发配置".to_owned();
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    };
    let mut doc = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => {
            let msg = format!("读 {} 失败：{err}", path.display());
            log::warn!("binding: {msg}");
            record_error(Some(msg));
            return;
        }
    };

    let mut applied = 0usize;
    let mut skipped: Vec<&str> = Vec::new();
    for (key, value) in config {
        if !PROFILE_KEYS.contains(&key.as_str()) {
            skipped.push(key);
            continue;
        }
        let Some(raw) = scalar(value) else {
            skipped.push(key);
            continue;
        };
        // 形态必须按 `configedit::KEYS` 那张表转成 TOML 字面量：JSON 里的
        // `"vp9"` 到这里是裸 `vp9`，直接写进去等于把字符串写成标识符，下一次
        // `validate` 会把**整份**下发配置判死（表现是"下发成功但配置没变"）。
        // 以前这里只做了 `scalar()`，等于把这一层校验让给了下游的解析器。
        let text_value = match toml_value(key, &raw) {
            Ok(v) => v,
            Err(err) => {
                log::info!("binding: 下发键 {key} 的值不接受（{err}），跳过");
                skipped.push(key);
                continue;
            }
        };
        // `set` 会做类型/枚举校验（`configedit::find` 里那张表），非法值原样写
        // 进去会被 `validate` 挡在落盘之前 —— 两道检查是有意的：一道在改，一道
        // 在写，出问题时知道是哪一步拒绝了。
        doc = crate::configedit::set(&doc, key, &text_value);
        applied += 1;
    }
    if !skipped.is_empty() {
        log::info!("binding: 下发配置跳过了不接受的键：{skipped:?}");
    }
    if applied == 0 {
        let msg = "下发配置里没有任何可应用的键".to_owned();
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    }
    if let Err(err) = crate::configedit::validate(&doc) {
        // 校验失败就整份放弃：半份配置比旧配置危险得多。
        let msg = format!("下发配置校验失败（未落盘）：{err}");
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    }
    if let Err(err) = crate::configedit::write_atomic(&path, &doc) {
        let msg = format!("写 {} 失败：{err}", path.display());
        log::warn!("binding: {msg}");
        record_error(Some(msg));
        return;
    }
    log::info!(
        "binding: 已应用下发配置（{applied} 个键，revision {revision:?} → {}）",
        path.display()
    );

    if let Ok(mut guard) = state().lock() {
        guard.revision = revision;
        guard.applied_at = Some(epoch());
        guard.sync_error = None;
        let clone = guard.clone();
        let _ = persist(&clone);
    }
}

/// 从 `{code,...}` 信封里取业务码；不是信封（裸对象/空串）返回 `None`。
///
/// 存在的原因：游戏服是 SOYS 网关，业务失败也常常回 200 + `code:409`。
/// 只看 HTTP 状态码会把失败记成成功，这是唯一一处必须看包体的地方。
fn envelope_code(text: &str) -> Option<i64> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    parsed.get("code").and_then(Value::as_i64)
}

/// TOML 只吃标量；数组/表在这套下发协议里不支持（没有一项配置是数组）。
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 查询串里的 `:`/`/` 也编码。对端按标准 percent-decode 处理，不需要额外约定。
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 出站连接的最小读写接口：明文 `TcpStream` 与 rustls `StreamOwned` 共用。
trait IoStream: Read + Write {}
impl<T: Read + Write> IoStream for T {}

/// 自签证书接受器：SOYS 网关在 MC 端口就地 TLS，证书是首次启动时机器自签的，
/// 云机没有它的 CA 链。WebGame 反方向调云机时同样是 trust-all，这里保持一致；
/// 传的是本机生成的访问口令，仍比明文 HTTP 好（且不会被 426 拒绝）。
#[derive(Debug)]
struct TrustAnyServerCert;

impl ServerCertVerifier for TrustAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_client_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS 客户端协议版本配置失败：{e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustAnyServerCert))
            .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

/// 手写一次 HTTP/1.1，返回状态码与正文。
///
/// 支持 `http://` 与 `https://`：SOYS 网关开启同端口 TLS 强制策略时明文会回
/// 426 Upgrade Required，此时 WebGame 给出的对外地址就是 https。TLS 走 rustls
/// （stream-server 已有依赖），仅用于绑定回调/拉配置这类低频小请求。
fn request_json(
    method: &str,
    url: &str,
    key: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(format!("只支持 http:// 或 https:// 地址，收到 {url}"));
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("地址缺少主机部分：{url}"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| format!("端口不合法：{p}"))?),
        None => (authority, if tls { 443 } else { 80 }),
    };

    let tcp =
        TcpStream::connect((host, port)).map_err(|e| format!("连接 {host}:{port} 失败：{e}"))?;
    tcp.set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("设置读超时失败：{e}"))?;
    tcp.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("设置写超时失败：{e}"))?;
    let mut stream: Box<dyn IoStream> = if tls {
        let config = tls_client_config()?;
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|e| format!("TLS 主机名不合法（{host}）：{e}"))?;
        let conn = ClientConnection::new(config, server_name)
            .map_err(|e| format!("建立 TLS 客户端失败：{e}"))?;
        Box::new(StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };

    let body = body.unwrap_or("");
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         User-Agent: cloud-stream/{}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(key) = key {
        head.push_str(&format!("X-Cloud-Key: {key}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str("\r\n");
    head.push_str(body);

    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("发送失败：{e}"))?;
    stream.flush().ok();

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_BODY {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => break,
            // 对端直接关连接没发 TLS close_notify 时，数据已收全，按结束处理。
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                break
            }
            Err(err) => return Err(format!("读取响应失败：{err}")),
        }
    }
    if raw.is_empty() {
        return Err("对端没有返回任何内容".to_owned());
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, payload) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| "响应行无法解析".to_owned())?
        .parse::<u16>()
        .map_err(|_| "状态码不是数字".to_owned())?;
    Ok((status, payload.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_accepts_http_and_https() {
        assert_eq!(normalize("http://10.0.0.2:25574/").unwrap(), "http://10.0.0.2:25574");
        assert_eq!(normalize("https://10.0.0.2:25574/").unwrap(), "https://10.0.0.2:25574");
        assert!(normalize("ftp://a.example").is_err());
        assert!(normalize("  ").is_err());
    }

    /// 回归：SOYS 网关开启同端口 TLS 后，明文 HTTP 会回 426；`request_json` 必须能用
    /// https 连上自签证书的服务端并拿到 JSON 正文（http 路径保持可用）。
    #[test]
    fn request_json_supports_https_self_signed() {
        use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

        let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let cert = generated.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(generated.key_pair.serialize_der());
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap();
        let server_config = Arc::new(server_config);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(server_config).unwrap();
            let mut tls = StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 4096];
            let n = tls.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /x HTTP/1.1\r\n"), "unexpected request: {req}");
            let body = "{\"code\":200,\"msg\":\"ok\"}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            tls.write_all(resp.as_bytes()).unwrap();
            tls.flush().unwrap();
            tls.conn.send_close_notify();
            let _ = tls.sock.shutdown(std::net::Shutdown::Both);
        });

        let url = format!("https://127.0.0.1:{port}/x");
        let (status, body) = request_json("GET", &url, Some("k"), None).unwrap();
        handle.join().unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"code\":200,\"msg\":\"ok\"}");
    }

    /// 写配置的值必须过 `format_value`：文本要带单引号，布尔要裸 `true`。
    ///
    /// 这条用例钉的是真机上踩到的那个坑 —— 绑定时把裸 URL 交给 `set`，写出
    /// `mc_report_url = http://...`，紧接着 `validate` 报"invalid string"，
    /// 于是"绑定即派生上报地址"整条静默失效，而日志之外看不出任何异常。
    #[test]
    fn toml_value_formats_by_key_kind() {
        assert_eq!(
            toml_value("mc_report_url", "http://192.168.59.129:25574/x").unwrap(),
            "'http://192.168.59.129:25574/x'"
        );
        assert_eq!(toml_value("mc_report", "true").unwrap(), "true");
        assert_eq!(toml_value("fps", "30").unwrap(), "30");
        // 表里没有的键一律拒绝，而不是写一行没人认识的 TOML 进去。
        assert!(toml_value("no_such_key", "x").is_err());
        // 文本里带单引号写不进 TOML 的单引号字符串，必须报错而不是写坏。
        assert!(toml_value("mc_report_url", "http://a/it's").is_err());
    }

    #[test]
    fn profile_whitelist_excludes_bootstrap_keys() {
        for key in ["port", "auth_token", "mc_report_url", "dist", "upload_dir"] {
            assert!(!PROFILE_KEYS.contains(&key), "{key} 不该可下发");
        }
        for key in ["fps", "bitrate", "width", "height"] {
            assert!(PROFILE_KEYS.contains(&key), "{key} 应该可下发");
        }
    }

    #[test]
    fn percent_encode_escapes_scheme_and_slashes() {
        assert_eq!(
            percent_encode("http://10.0.0.2:8080"),
            "http%3A%2F%2F10.0.0.2%3A8080"
        );
    }

    #[test]
    fn public_view_hides_token() {
        let binding = Binding {
            state: BindState::Bound,
            server: Some("http://a".to_owned()),
            token: Some("secret".to_owned()),
            ..Binding::default()
        };
        let view = binding.public().to_string();
        assert!(!view.contains("secret"));
        assert!(view.contains("\"bound\""));
    }
}
