//! `--selfcheck`：这台机器**现在**能不能接客。
//!
//! 与 `--diagnose` 的分工要说清楚，否则两个命令迟早长成一模一样的东西：
//!
//! - `diagnose` 回答"现场是什么样"：十节原始事实（账户、bundle、运行时、日志、
//!   任务历史、防火墙…），给人看，**不下结论**。
//! - `selfcheck` 回答"能不能用"：逐项 PASS / WARN / FAIL，每一条都写清"现象"和
//!   "谁该补"。给流程用 —— 安装器收尾要它，运维装完第一件事也是它。
//!
//! 为什么必须要有它：`stream-config.toml` 有四十多个字段，一台刚装好的机器通常
//! 只写下来十几个，其余全跑默认值；而"该写的没写"（`game` / `game_instance` /
//! `mc_report_url`）在运行期只表现成"ERP 里点了一下没反应"。把判定提前到装完那
//! 一刻，故障就从"猜"变成"读一行字"。
//!
//! 退出码：有 FAIL → 1；只有 WARN → 0。安装器据此把结论写进安装报告，但不因此
//! 判安装失败（推流本身可能是好的）。

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::binding::{self, BindState};
use crate::configedit;
use crate::configfile;
use crate::game::{InstanceSpec, Paths};

/// 端口探测上限。安装器收尾会同步调这个命令，**卡住比报错更糟**。
const PROBE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Pass,
    Warn,
    Fail,
}

struct Row {
    level: Level,
    head: String,
    notes: Vec<String>,
}

#[derive(Default)]
struct Sheet {
    rows: Vec<Row>,
    fails: usize,
    warns: usize,
}

impl Sheet {
    fn push(&mut self, level: Level, head: impl Into<String>, notes: Vec<String>) {
        match level {
            Level::Fail => self.fails += 1,
            Level::Warn => self.warns += 1,
            Level::Pass => {}
        }
        self.rows.push(Row { level, head: head.into(), notes });
    }

    fn pass(&mut self, head: impl Into<String>, notes: Vec<String>) {
        self.push(Level::Pass, head, notes);
    }

    fn warn(&mut self, head: impl Into<String>, notes: Vec<String>) {
        self.push(Level::Warn, head, notes);
    }

    fn fail(&mut self, head: impl Into<String>, notes: Vec<String>) {
        self.push(Level::Fail, head, notes);
    }

    fn print(&self) {
        for row in &self.rows {
            let tag = match row.level {
                Level::Pass => "PASS",
                Level::Warn => "WARN",
                Level::Fail => "FAIL",
            };
            println!("[{tag}] {}", row.head);
            for note in &row.notes {
                println!("       {note}");
            }
        }
        println!();
        if self.fails > 0 {
            println!("== {} FAIL, {} WARN == 这台机器现在不能接客", self.fails, self.warns);
        } else if self.warns > 0 {
            println!("== 0 FAIL, {} WARN == 可接客，但上面几条会让排查变难", self.warns);
        } else {
            println!("== 全部 PASS ==");
        }
    }
}

/// 参数里有没有 `--selfcheck`。与 `--version`/`--ops`/`--diagnose` 同一类：
/// 一次性动作，早于配置解析，**不进入 `Config`**。
pub fn try_run(argv: &[String]) -> Option<i32> {
    argv.iter().any(|a| a == "--selfcheck").then(|| run(argv))
}

fn run(argv: &[String]) -> i32 {
    let mut sheet = Sheet::default();
    println!("cloud-stream selfcheck");

    let root = crate::run::root();
    match &root {
        Some(root) => println!("  root    {}", root.display()),
        None => println!("  root    （拿不到 exe 目录，下面的路径判定全部标 FAIL）"),
    }

    // ---------------------------------------------------------------- 配置
    let explicit = config_arg(argv);
    let path: Option<PathBuf> = match explicit.as_deref() {
        Some(p) => Some(PathBuf::from(p)),
        None => configfile::resolve(None),
    };
    let mut doc = String::new();
    let mut cfg = crate::config::Config::default();

    match &path {
        None => {
            sheet.fail(
                "找不到 stream-config.toml",
                vec![
                    "现象：服务靠全默认值起来，端口/分辨率/游戏托管全是没配过的样子。".to_owned(),
                    "谁该补：安装器（包内应带一份）或管理员（--config 指过去）。".to_owned(),
                ],
            );
        }
        Some(p) => {
            println!("  config  {}", p.display());
            match std::fs::read_to_string(p) {
                Err(err) => sheet.fail(
                    format!("读不出 {}", p.display()),
                    vec![err.to_string(), "谁该补：确认文件存在、当前账户有读权限。".to_owned()],
                ),
                Ok(text) => {
                    doc = text;
                    match configfile::load(p) {
                        Ok(file) => {
                            let mut warns = Vec::new();
                            file.apply(&mut cfg, &mut warns);
                            let notes: Vec<String> =
                                warns.iter().map(|w| format!("提示：{w}")).collect();
                            sheet.pass(format!("配置文件可解析（{} 个字符）", doc.chars().count()), notes);
                        }
                        Err(err) => sheet.fail(
                            "配置文件解析失败",
                            vec![
                                err,
                                "现象：服务起不来，任务每分钟重试一次，日志里只有一行 TOML 报错。".to_owned(),
                                "谁该补：管理员 —— 用 `--ops rollback` 回上一份快照最快。".to_owned(),
                            ],
                        ),
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- 游戏托管
    if !cfg.game_enabled {
        sheet.fail(
            "游戏托管未开（game = false）",
            vec![
                "现象：ERP 里点“启动”得到 404 unknown game action，页面只报一句“操作失败”。".to_owned(),
                "谁该补：安装器 / 管理员 —— stream-config.toml 写 game = true，重启任务。".to_owned(),
            ],
        );
    } else {
        sheet.pass("游戏托管已开（game = true）", vec![]);
    }

    let id = cfg.game_instance.trim().to_owned();
    let mut paths: Option<Paths> = None;
    // 实例这一项是否过关。后面判断 agent 为什么没起来要用它 —— 一台从没配过
    // `game_instance` 的机器，agent 是**故意**启动即退出的（fail-fast），
    // 那条 ":8090 没应答" 只是同一个根因的第二张脸。不在两处之间连一根线，
    // 管理员就会去查端口、查防火墙、查防火墙之外的东西。
    let mut instance_ok = false;
    match Paths::resolve(&cfg) {
        Ok(p) => {
            println!("  games   {}", p.root.display());
            paths = Some(p);
        }
        Err(err) => sheet.fail(
            "游戏根目录推导不出来",
            vec![err, "谁该补：确认 game_root 合法（绝对路径或相对 exe 目录）。".to_owned()],
        ),
    }

    if id.is_empty() {
        sheet.fail(
            "game_instance 为空",
            vec![
                "现象：所有 /game/* 端点返回 400，云机看着装好了但永远起不了游戏。".to_owned(),
                "谁该补：管理员 —— 写 stream-config.toml 的 game_instance，\
                 或 GET /api/v1/control/ops/config 看当前生效值（S6 起 ERP 可读可写）。".to_owned(),
            ],
        );
    } else if let Some(paths) = &paths {
        let file = paths.instance_file(&id);
        // 文件里到底有没有写这一项，决定了这条 FAIL 该怪谁：写了名字但实例文件
        // 缺失是"资产没放好"；压根没写（跑 `Config::default` 的 `default`）是
        // "这台机器从没配过给谁用"。两种都指向同一处修复，但说法必须不同，
        // 否则管理员会去找一个他从来没写过的名字。
        let configured = !doc.is_empty() && configedit::raw_value(&doc, "game_instance").is_some();
        // S3：实例文件缺失**不再只能靠人手写**。`clients\` 下有客户端时，一条 HTTP
        // 就能让服务自己推导出实例（`game/instance/bootstrap`，见 game::provision）。
        // 判定文案必须给出这条路，否则自检会把人往"手写 json"那条老路上赶。
        let bootstrap_hint = paths
            .clients()
            .is_dir()
            .then(|| {
                format!(
                    "或者让服务自己推：POST /api/v1/control/game/instance/bootstrap \
                     （会从 {} 的目录事实生成 {}）",
                    paths.clients().display(),
                    paths.instances().join(format!("{id}.json")).display()
                )
            })
            .unwrap_or_else(|| {
                format!(
                    "客户端目录下还没有客户端：先用 ERP 下发客户端，再来做自举（{}）",
                    paths.clients().display()
                )
            });
        match InstanceSpec::load(paths, &id) {
            Err(err) => sheet.fail(
                if configured {
                    format!("实例 {id} 读不出来")
                } else {
                    format!("配置里没写 game_instance（正在跑默认值 {id:?}）")
                },
                vec![
                    err,
                    format!(
                        "谁该补：把 {} 放好（至少要有 game.version / client_dir / saves_dir），\
                         或者在 resources\\config\\stream-config.toml 里把 game_instance 写成这台机器真正要用的实例名。",
                        file.map(|p| p.display().to_string())
                            .unwrap_or_else(|_| paths.instances().join(format!("{id}.json")).display().to_string())
                    ),
                    bootstrap_hint,
                ],
            ),
            Ok(spec) => {
                instance_ok = true;
                sheet.pass(
                    format!("实例 {id} 可解析（{} / {}）", spec.game.version.trim(), spec.client_dir.trim()),
                    vec![],
                );
                check_client(paths, &spec, &mut sheet);
            }
        }
    }

    // ---------------------------------------------------------------- 报告回路
    check_report(&cfg, &mut sheet);

    // ---------------------------------------------------------------- TLS
    if let Some(root) = &root {
        let cert = Some(match cfg.tls_cert.as_deref() {
            Some(p) => abs(root, p),
            None => crate::layout::at(root, crate::layout::CERT_FILE),
        });
        let key = Some(match cfg.tls_key.as_deref() {
            Some(p) => abs(root, p),
            None => crate::layout::at(root, crate::layout::KEY_FILE),
        });
        let has = |o: &Option<PathBuf>| o.as_ref().map(|p| p.is_file()).unwrap_or(false);
        match (has(&cert), has(&key)) {
            (true, true) => sheet.pass("TLS 证书与私钥都在", vec![]),
            (false, false) => sheet.warn(
                "没有 TLS 证书（服务走明文 http）",
                vec!["影响：ERP 的云机探针会按明文端口访问；若 WebGame 侧按 https 探，就会一直 502。".to_owned()],
            ),
            (c, k) => sheet.fail(
                format!("TLS 只放了一半（证书 {}，私钥 {}）", yes(c), yes(k)),
                vec![
                    "现象：stream-server 判 https，agent 判 http（或反之）—— 两端口径分叉，探针时好时坏。".to_owned(),
                    "谁该补：管理员 —— resources\\config\\cert.pem 与 key.pem 必须成对，或两个都不放。".to_owned(),
                ],
            ),
        }
    }

    // ---------------------------------------------------------------- 计划任务
    let server_task = crate::tasks::TASK_SERVER;
    let agent_task = crate::tasks::TASK_AGENT;
    if task_exists(server_task) {
        sheet.pass(format!("计划任务 {server_task} 已注册"), vec![]);
    } else {
        sheet.warn(
            format!("查不到计划任务 {server_task}"),
            vec![
                "影响：进程挂了没人拉起来；本次能连上只说明此刻它是手跑着的。".to_owned(),
                "谁该补：安装器（register_task），或确认任务名与 tasks.rs 一致。".to_owned(),
            ],
        );
    }
    if task_exists(agent_task) {
        sheet.pass(format!("计划任务 {agent_task} 已注册"), vec![]);
    } else {
        sheet.warn(
            format!("查不到计划任务 {agent_task}"),
            vec!["影响：ERP 下发客户端/启动会话会 502（agent 是那些请求的落地者）。".to_owned()],
        );
    }

    // ---------------------------------------------------------------- 端口
    if probe(cfg.port) {
        sheet.pass(format!("本机 :{} 在听（串流服务）", cfg.port), vec![]);
    } else {
        sheet.fail(
            format!("本机 :{} 没有应答", cfg.port),
            vec![
                "现象：ERP 的云机探针、WebGame 的 /cloud 入口全部连不上。".to_owned(),
                "谁该补：先看 resources\\logs\\watchdog.log；刚重启的话重跑一次本命令再判。".to_owned(),
            ],
        );
    }

    let (agent_port, from_task) = match agent_port_from_task(agent_task) {
        Some(p) => (p, true),
        None => (crate::tasks::AGENT_PORT_FALLBACK, false),
    };
    if probe(agent_port) {
        sheet.pass(format!("本机 :{agent_port} 在听（会话代理）"), vec![]);
    } else {
        let mut notes = vec!["现象：ERP 下发客户端、启动会话会连不上（agent 没起）。".to_owned()];
        if !instance_ok {
            // S4 之后 agent 不再因为"缺实例"退出（否则新机器永远等不到第一次投递），
            // 所以这不再是"agent 故意退出"的解释，只能是"实例这一项该补，但 agent
            // 该起来还是得起"——两件事分开说，免得把端口问题误判成配置问题。
            notes.push(
                "注意：游戏实例那一项也没过，两项都要修；从 S4 起 agent 不会再因为缺实例\
                 退出，所以这里的没应答是真问题（看 resources\\logs\\agent.log 最后一行）。"
                    .to_owned(),
            );
        }
        if from_task {
            notes.push(format!("端口来自任务 {agent_task} 的命令行。"));
        } else {
            notes.push(format!(
                "端口来自兜底默认值（任务 {agent_task} 没显式传 --port）；若改过端口，这条判定无效。"
            ));
        }
        sheet.warn(format!("本机 :{agent_port} 没有应答"), notes);
    }

    // ---------------------------------------------------------------- 绑定
    let bind = binding::snapshot();
    match bind.state {
        BindState::Bound => {
            let server = bind.server.clone().unwrap_or_default();
            let mut notes = vec![format!("服务器：{server}")];
            if let Some(err) = bind.sync_error.as_deref() {
                notes.push(format!("最近一次同步失败：{err}"));
            }
            let level = if bind.sync_error.is_some() { Level::Warn } else { Level::Pass };
            self_push(&mut sheet, level, "已绑定服务器（ERP 能发现它）", notes);
        }
        BindState::Unbound => sheet.warn(
            "未绑定任何服务器",
            vec![
                "现象：ERP 设备列表里只能靠探针看到它，下发/会话都不可用。".to_owned(),
                "谁该补：管理员在 ERP 里“添加云机”并发一次绑定。".to_owned(),
            ],
        ),
    }

    // ---------------------------------------------------------------- 缺键清单
    if !doc.is_empty() {
        let missing: Vec<&str> = configedit::KEYS
            .iter()
            .map(|k| k.name)
            .filter(|name| configedit::raw_value(&doc, name).is_none())
            .collect();
        if missing.is_empty() {
            sheet.pass("配置文件写全了所有可编辑键", vec![]);
        } else {
            sheet.pass(
                format!("{} 个键没写在文件里（跑默认值）", missing.len()),
                vec![
                    format!("{}", missing.join(", ")),
                    "说明：默认值不是错；写下来是为了让“这台机器和别人不一样”这件事可见。".to_owned(),
                ],
            );
        }
    }

    println!();
    sheet.print();
    if sheet.fails > 0 {
        1
    } else {
        0
    }
}

fn self_push(sheet: &mut Sheet, level: Level, head: impl Into<String>, notes: Vec<String>) {
    sheet.push(level, head, notes);
}

fn yes(b: bool) -> &'static str {
    if b {
        "在"
    } else {
        "缺"
    }
}

fn abs(root: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

/// 客户端目录的三条判定：目录在不在、版本层在不在、版本标记在不在。
///
/// 三条都是"起不来"或"每次都要重下发"的直接原因，但严重程度不同，所以分级也
/// 不同：目录缺失是 FAIL，另外两条是 WARN（自定义布局很常见，误判成 FAIL 会
/// 让管理员从此不信这个命令）。
fn check_client(paths: &Paths, spec: &InstanceSpec, sheet: &mut Sheet) {
    let client = spec.client_path(paths);
    if !client.is_dir() {
        sheet.fail(
            format!("客户端目录不存在：{}", client.display()),
            vec![
                "现象：启动时 java 直接报找不到主类/classpath，日志里只有一行 Java 异常。".to_owned(),
                "谁该补：ERP 里对该设备“下发客户端”，或手工把整包放到该目录。".to_owned(),
            ],
        );
        return;
    }
    sheet.pass(format!("客户端目录在：{}", client.display()), vec![]);

    let ver = spec.game.version.trim();
    let vdir = client.join("versions").join(ver);
    if vdir.is_dir() {
        sheet.pass(format!("versions\\{ver} 存在"), vec![]);
    } else {
        sheet.warn(
            format!("versions\\{ver} 不在客户端里"),
            vec![
                format!("期望：{}", vdir.display()),
                "影响：版本规范 JSON 找不到，启动参数拼不出来；自定义布局可忽略这条。".to_owned(),
            ],
        );
    }

    let mark = client.join("cloud-client.version");
    if mark.is_file() {
        sheet.pass("客户端带版本标记（下发链路认它）", vec![]);
    } else {
        sheet.warn(
            "客户端目录缺 cloud-client.version",
            vec![
                "影响：每次 prepare 都判“客户端过期”，用户每次都要多等一次下发。".to_owned(),
                "谁该补：用 ERP 下发（会写这个文件），而不是手工拷目录。".to_owned(),
            ],
        );
    }
}

/// 上报回路：开关、地址、以及"地址是不是还指着绑定的那台服"。
///
/// 最后一条专门抓换服的现场：机器从 A 服解绑、绑到 B 服，但 `mc_report_url` 还是
/// A 的地址，于是 B 服永远看不到它的会话状态，而日志里只会是"A 服 404"。
fn check_report(cfg: &crate::config::Config, sheet: &mut Sheet) {
    if !cfg.mc_report {
        sheet.warn(
            "未启用上报（mc_report = false）",
            vec![
                "影响：ERP 只能靠探针发现它，会话状态与进服事件都不会有。".to_owned(),
                "说明：绑定时会自动补 true；显式写 false 视为管理员的有意选择。".to_owned(),
            ],
        );
        return;
    }
    let url = cfg.mc_report_url.as_deref().map(str::trim).unwrap_or_default();
    if url.is_empty() {
        sheet.fail(
            "mc_report = true 但没有 mc_report_url",
            vec![
                "现象：上报线程反复失败，ERP 里这台机器像是“从没联过网”。".to_owned(),
                "谁该补：绑定服务器时由 stream-server 自动写入（本次改动）；或手工填。".to_owned(),
            ],
        );
        return;
    }
    let hp = host_port(url);
    let bound = binding::snapshot();
    match (hp, bound.server.as_deref().and_then(host_port)) {
        (Some(a), Some(b)) if a != b => sheet.warn(
            format!("上报地址指向 {a}，但绑定在 {b}"),
            vec![
                "现象：另一台服收到这台机器的上报，当前服的 ERP 永远看不到它的会话。".to_owned(),
                "谁该补：重新绑定一次（绑定会按服务器基址重写这个键）。".to_owned(),
            ],
        ),
        _ => sheet.pass(format!("上报地址可用：{url}"), vec![]),
    }
}

/// `http://host:port/path` → `host:port`（小写）。解析不出就 `None`。
fn host_port(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

fn probe(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, PROBE).is_ok()
}

/// `--config=path` 或 `--config path`。只认第一个，与 `Config::parse` 同口径。
fn config_arg(argv: &[String]) -> Option<String> {
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        if let Some(v) = arg.strip_prefix("--config=") {
            return Some(v.to_owned());
        }
        if arg == "--config" {
            return iter.next().cloned();
        }
    }
    None
}

/// 计划任务在不在。**只判"注册过"**，不判"正在跑" —— 跑没跑由端口判定回答，
/// 那个信号更可靠（任务状态要本地化解析，中文系统上字段名会变）。
fn task_exists(name: &str) -> bool {
    let mut cmd = std::process::Command::new("schtasks");
    cmd.args(["/Query", "/TN", name]);
    hide_window(&mut cmd);
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// 从任务命令行里读 agent 的 `--port=`。读不到就 `None`（调用方退回默认值并说明）。
fn agent_port_from_task(name: &str) -> Option<u16> {
    let mut cmd = std::process::Command::new("schtasks");
    cmd.args(["/Query", "/TN", name, "/XML"]);
    hide_window(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    // `schtasks /XML` 的输出编码随系统代码页变，UTF-16 时会夹着 NUL。参数本身是
    // ASCII，去掉 NUL 再找就够了，不必引一个编码库。
    let text: String = String::from_utf8_lossy(&out.stdout).replace('\0', "");
    let idx = text.find("--port=")?;
    let tail = &text[idx + "--port=".len()..];
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(windows)]
fn hide_window(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_cmd: &mut std::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_port_normalizes() {
        assert_eq!(host_port("http://192.168.59.129:25574/x"), Some("192.168.59.129:25574".into()));
        assert_eq!(host_port("HTTPS://A.B:1"), Some("a.b:1".into()));
        assert_eq!(host_port("http://u:p@h:9/p"), Some("h:9".into()));
        assert_eq!(host_port(""), None);
    }

    #[test]
    fn config_arg_reads_both_forms() {
        let a = vec!["--selfcheck".to_string(), "--config=x.toml".to_string()];
        assert_eq!(config_arg(&a).as_deref(), Some("x.toml"));
        let b = vec!["--config".to_string(), "y.toml".to_string()];
        assert_eq!(config_arg(&b).as_deref(), Some("y.toml"));
        let c = vec!["--selfcheck".to_string()];
        assert_eq!(config_arg(&c), None);
    }
}
