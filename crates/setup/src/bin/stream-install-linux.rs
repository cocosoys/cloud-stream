//! Linux 安装后端的第一片：**依赖预检**。
//!
//! 这是 `--install` 在 Linux 上的入口（同一个 crate，另一个 bin —— 与
//! `Cargo.toml` 里"双平台策略"那段设计一致，`main.rs` 那套 Win32 窗口不参与）。
//! 现在它只做一件事：把"装完之后服务端能不能起来"里唯一能提前判死的那部分
//! 判掉 —— 动态库缺不缺。
//!
//! 为什么不在这个 exe 里自己写一遍检查：服务端才是"知道自己要什么"的那一方，
//! 它把清单编译进自己的 `--ops deps`（读自己的 ELF `DT_NEEDED`）。安装器只是
//! 问它一句，和 Windows 那边 `stream-setting --install` 去 shell out
//! `stream-server.exe --ops config-get` 是同一套分工 —— 不产生第二份定义。
//!
//! 用法：
//!   stream-install-linux --check [--server <路径>] [--json]
//!   stream-install-linux --install [--dir <目标目录>] [--server <路径>]
//!
//! `--install` 目前等价于 `--check`：解包/注册服务在 Linux 安装器落地时接上，
//! 但**预检必须在解包之前**，否则人会先看到一屏解压日志、再看到
//! `error while loading shared libraries`。

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const EXIT_OK: u8 = 0;
const EXIT_FAILED: u8 = 3;
const EXIT_USAGE: u8 = 2;

fn usage() {
    eprintln!(
        "用法: stream-install-linux <--check|--install> [--server <stream-server 路径>] [--dir <目标目录>] [--json]\n\
         \n\
         --check    只做依赖预检（默认查同目录下的 stream-server）\n\
         --install  安装（当前 = 预检；解包/注册服务待 Linux 安装器落地）"
    );
}

/// 同目录优先，其次看 `PATH`。安装器与它要装的服务端通常并排放。
fn locate_server(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(PathBuf::from(p));
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("stream-server"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("stream-server"));
    }
    for c in &candidates {
        if c.is_file() {
            return Some(c.clone());
        }
    }
    // PATH 里找一遍：不引 which，直接按 PATH 拼。
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':').filter(|s| !s.is_empty()) {
            let c = Path::new(dir).join("stream-server");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut mode: Option<&str> = None;
    let mut server: Option<String> = None;
    let mut json = false;
    let mut dir: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--check" | "--install" => mode = Some(args[i].as_str()),
            "--json" => json = true,
            "--server" => {
                i += 1;
                server = args.get(i).cloned();
                if server.is_none() {
                    usage();
                    return ExitCode::from(EXIT_USAGE);
                }
            }
            "--dir" => {
                i += 1;
                dir = args.get(i).cloned();
                if dir.is_none() {
                    usage();
                    return ExitCode::from(EXIT_USAGE);
                }
            }
            "-h" | "--help" => {
                usage();
                return ExitCode::from(EXIT_OK);
            }
            other => {
                eprintln!("stream-install-linux: 不认识的参数 {other:?}");
                usage();
                return ExitCode::from(EXIT_USAGE);
            }
        }
        i += 1;
    }

    let Some(mode) = mode else {
        usage();
        return ExitCode::from(EXIT_USAGE);
    };

    let Some(server) = locate_server(server.as_deref()) else {
        eprintln!(
            "stream-install-linux: 找不到 stream-server（用 --server 指定，或把它放在这个安装器旁边）"
        );
        return ExitCode::from(EXIT_FAILED);
    };

    // 预检在解包之前：先算"这台机器能不能跑"，再动文件系统。
    // 动作后端是服务端自己（`--ops deps`），这里只负责转述与退出码。
    let mut cmd = Command::new(&server);
    cmd.arg("--ops").arg("deps");
    if json {
        cmd.arg("--ops-json");
    }
    // `--ops-to` 指回自己：安装包里那个二进制就是这个路径，问的正是它。
    cmd.arg("--ops-to").arg(&server);

    match cmd.status() {
        Ok(status) if status.success() => {
            if mode == "--install" {
                match dir.as_deref() {
                    Some(d) => println!(
                        "预检通过。目标目录 {d}：解包/注册服务由 Linux 安装器的下一片接管（当前未实现）。"
                    ),
                    None => println!("预检通过。解包/注册服务由 Linux 安装器的下一片接管（当前未实现）。"),
                }
            }
            ExitCode::from(EXIT_OK)
        }
        Ok(status) => {
            eprintln!(
                "预检失败：{} 退出码 {:?}。先按上面的 `apt install ...` 补齐再装。",
                server.display(),
                status.code()
            );
            ExitCode::from(EXIT_FAILED)
        }
        Err(err) => {
            eprintln!("预检失败：跑不起 {}: {err}", server.display());
            ExitCode::from(EXIT_FAILED)
        }
    }
}
