//! `game` 模块里那几处"跟着操作系统走"的常量与判断。
//!
//! 为什么单独一文件而不是散在各处 `#[cfg]`：这几项的取值是**成组**变化的
//! （可执行文件名、JRE 安装根、路径分隔符、natives 分类器），拆开写最容易出现
//! "Linux 上找了 javaw.exe、但 library.path 用了 `;`"这种半对半错的状态。
//! 集中在这里，`--print-java` 打出来的东西就是这套取值本身。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 一个 JRE 根里，真正要执行的那个文件。
///
/// Windows 优先 `javaw.exe`（无控制台）；没有就退 `java.exe`。
/// Linux 上只有 `java`，路径固定。
pub fn java_exe(home: &Path) -> Option<PathBuf> {
    let bin = home.join("bin");
    #[cfg(windows)]
    {
        let w = bin.join("javaw.exe");
        if w.is_file() {
            return Some(w);
        }
        let j = bin.join("java.exe");
        return j.is_file().then_some(j);
    }
    #[cfg(not(windows))]
    {
        let j = bin.join("java");
        j.is_file().then_some(j)
    }
}

/// 历史遗留的固定安装位置。只对"这台机器上现在正好跑在这些路径"有意义。
pub fn legacy_homes() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[r"C:\mc\jre8", r"C:\dev\jdk8\jdk8u504-b01"]
    }
    #[cfg(not(windows))]
    {
        // Linux 上没有"历史遗留"这一说，但发行版把 JDK 装在 /usr/lib/jvm 是常态，
        // 那一条走 `system_roots()`，不占这里的名额。
        &[]
    }
}

/// 系统上的 JDK 发行商安装根。每个根下面的一级子目录是一个 JRE 根。
pub fn vendor_roots() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            r"Java",
            r"Eclipse Adoptium",
            r"Microsoft",
            r"Zulu",
            r"BellSoft",
            r"Amazon Corretto",
            r"AdoptOpenJDK",
            r"Semeru",
        ]
    }
    #[cfg(not(windows))]
    {
        &["/usr/lib/jvm", "/usr/java", "/opt/java", "/opt/jdk"]
    }
}

/// `-Djava.library.path` 的分隔符：Windows 是 `;`，Unix 是 `:`。
pub const PATH_LIST_SEP: char = if cfg!(windows) { ';' } else { ':' };

/// maven 仓库相对路径的分隔符。
pub const MAVEN_SEP: &str = if cfg!(windows) { "\\" } else { "/" };

/// 版本 json 里 `natives.<key>` 的 key。
pub const NATIVES_OS: &str = if cfg!(windows) { "windows" } else { "linux" };

/// 版本 json `rules[].os.name` 的比较值。
///
/// 必须与 [`NATIVES_OS`] 同源。这两处一旦不一致，就会出现"`rules` 按 Windows
/// 放行了库，解压 natives 时却去找 `natives/linux` 段"的自我矛盾 —— 结果是库
/// 选错、natives 一个都解不出来，最后表现为 `UnsatisfiedLinkError` 或黑屏。
pub const OS_NAME: &str = if cfg!(windows) { "windows" } else { "linux" };

/// 版本 json `rules[].os.arch` 的比较值。
///
/// Mojang 的规则里只用 `x86` 表示 32 位、`arm64` 表示 ARM64；64 位 x86 在规则里
/// 干脆不写 `arch`。所以这里**不能**填 `x86`，否则"仅 32 位可用"的库会被判成适用。
pub const OS_ARCH: &str = if cfg!(target_arch = "x86_64") {
    "x86_64"
} else if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "x86"
};

/// 起子进程时的平台收尾。
///
/// Windows：`CREATE_NO_WINDOW` —— 父进程是 GUI 子系统，带出来的控制台会闪黑框。
/// Linux：把子进程放进自己的进程组，服务端被 Ctrl-C / 被容器回收时不会把游戏
/// 一起带走（游戏要活到 `game/stop` 或者玩家自己退出）。
pub fn configure_child(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// 让一个已经在跑的游戏进程收到"该退了"的信号（不含强杀）。
///
/// Windows 走的是 `WM_CLOSE`（在 `host.rs` 的窗口分支里），这条只给 Unix 用。
/// MC 1.12.2 不理会 SIGTERM（JVM 会跑 shutdown hook，但客户端不落盘世界），
/// 所以它等价于"礼貌地敲一下门" —— 后面照样要 `SIGKILL` 收尾。
#[cfg(not(windows))]
pub fn request_stop(pid: u32) -> bool {
    Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(windows)]
pub fn request_stop(_pid: u32) -> bool {
    false
}
