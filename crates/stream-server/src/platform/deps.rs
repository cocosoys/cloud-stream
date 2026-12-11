//! 运行时动态库自检 —— `--ops deps`。
//!
//! 装完之后最常见的一次失败不是"配错了"，而是"机器上少一个 `.so`"：服务端
//! 起来就 `error while loading shared libraries`，而那时人往往在 SSH 上、看不
//! 到图形界面，也拿不到一句"该装哪个包"。所以把"这个 exe 需要哪些 soname、
//! 哪些找不到、缺的对应哪个 apt 包"做成一条可执行命令，安装器在 `--install`
//! 的收尾阶段调它，人也能随时手动跑。
//!
//! 判定口径刻意是**静态**的：读目标 ELF 的 `DT_NEEDED`，再去 loader 的搜索
//! 路径里找同名文件。不 `dlopen` 自己进程里已有的库 —— 那个进程本来就带着这
//! 些依赖跑起来了，问它等于问"你缺不缺你自己"。
//!
//! 只解析 DT_NEEDED 的直接依赖，不递归依赖它们的依赖：缺的是无人依赖的角落
//! 时（比如某个库自己少一节），报错会由 loader 给出，而那已经不在安装器的
//! 判断范围里。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 一个直接依赖，以及它"缺了会怎样"。
#[derive(Debug, Clone)]
pub struct Dep {
    pub soname: String,
    /// 对应的 Debian/Ubuntu 包名。`None` 表示 glibc 一类的底座库，不该由我们
    /// 提示安装 —— 它缺了这台机器连 `ls` 都跑不起来。
    pub package: Option<String>,
    pub why: &'static str,
}

#[derive(Debug, Default)]
pub struct Report {
    pub exe: PathBuf,
    /// DT_NEEDED 里的全部 soname，按 ELF 里的顺序。
    pub needed: Vec<Dep>,
    /// soname -> 命中的绝对路径。
    pub resolved: Vec<(String, String)>,
    pub missing: Vec<Dep>,
}

impl Report {
    pub fn is_clean(&self) -> bool {
        self.missing.is_empty()
    }

    /// `apt install a b c` 那一行。没有缺的就返回 `None`。
    pub fn install_hint(&self) -> Option<String> {
        let mut pkgs: Vec<&str> = self
            .missing
            .iter()
            .filter_map(|d| d.package.as_deref())
            .collect();
        pkgs.sort_unstable();
        pkgs.dedup();
        if pkgs.is_empty() {
            return None;
        }
        Some(format!("apt install {}", pkgs.join(" ")))
    }
}

/// soname 到 (包名, 缺失后果) 的对照。
///
/// 这张表就是"检查清单"本身：新加一个 C 依赖时，先在这里写清它缺了会退化成
/// 什么，再决定要不要在启动时硬失败。写不进来的（glibc 之类）返回 `None`，
/// 只报"找不到"，不提示装包。
fn describe(soname: &str) -> (Option<String>, &'static str) {
    let exact: &[(&str, &str, &str)] = &[
        (
            "libxcb.so.1",
            "libxcb1",
            "X11 协议层，X11 后端的底座",
        ),
        (
            "libxcb-shm.so.0",
            "libxcb-shm0",
            "共享内存传图；缺了整屏回读会走慢路径",
        ),
        (
            "libxcb-randr.so.0",
            "libxcb-randr0",
            "枚举显示器，`displays:` 那行 topology 靠它",
        ),
        (
            "libxcb-damage.so.0",
            "libxcb-damage0",
            "XDamage 事件驱动采集；缺了不崩，退化成 20ms 轮询（静止 CPU 约 5%）",
        ),
        (
            "libXtst.so.6",
            "libxtst6",
            "XTest 输入注入（M4）；缺了画面能看不能操作",
        ),
        (
            "libsodium.so.23",
            "libsodium23",
            "握手与鉴权用的加密原语",
        ),
        (
            "libopus.so.0",
            "libopus0",
            "音频编码（M5）；缺了音频面板空转",
        ),
        (
            "libX11.so.6",
            "libx11-6",
            "Xlib；XTest / XFixes 的底座",
        ),
        (
            "libXfixes.so.3",
            "libxfixes3",
            "光标形状读取；缺了远端只剩一个默认箭头",
        ),
        (
            "libXrandr.so.2",
            "libxrandr2",
            "分辨率/旋转变化通知",
        ),
        (
            "libXext.so.6",
            "libxext6",
            "X11 扩展公共层（XDamage/XShm 都要它）",
        ),
    ];
    for (name, pkg, why) in exact {
        if *name == soname {
            return (Some((*pkg).to_owned()), why);
        }
    }
    // 版本号跟着 soname 走的库：包名就是 `lib<name><N>`。
    const VERSIONED: &[(&str, &str)] = &[
        ("libvpx.so.", "VP8/VP9 编解码，软件编码后端就是它"),
        ("libavcodec.so.", "FFmpeg 解码侧（JPEG 条纹/其它容器）"),
        ("libavutil.so.", "FFmpeg 公共工具层"),
    ];
    for (prefix, why) in VERSIONED {
        if let Some(ver) = soname.strip_prefix(prefix) {
            let stem = prefix.trim_end_matches(".so.");
            return (Some(format!("{stem}{ver}")), why);
        }
    }
    (None, "基础运行库")
}

/// 读 ELF64 的 `DT_NEEDED`。
///
/// 只支持 ELF64 小端 —— 这个程序的 Linux 产物只有 x86_64/aarch64 两种，都是
/// 这个形状。遇到别的形状返回错误而不是猜：安装器宁愿说"看不懂这个二进制"，
/// 也不要基于猜出来的空清单宣布"依赖齐全"。
pub fn needed_of(exe: &Path) -> Result<Vec<String>, String> {
    let data = std::fs::read(exe).map_err(|e| format!("读不了 {}: {e}", exe.display()))?;
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        return Err(format!("{} 不是 ELF 文件", exe.display()));
    }
    if data[4] != 2 {
        return Err(format!("{} 不是 ELF64（class={}）", exe.display(), data[4]));
    }
    if data[5] != 1 {
        return Err(format!("{} 是大端 ELF，暂不支持", exe.display()));
    }

    let u16_at = |off: usize| -> u16 { u16::from_le_bytes([data[off], data[off + 1]]) };
    let u32_at = |off: usize| -> u32 {
        u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    };
    let u64_at = |off: usize| -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&data[off..off + 8]);
        u64::from_le_bytes(b)
    };

    let shoff = u64_at(0x28) as usize;
    let shentsize = u16_at(0x3A) as usize;
    let shnum = u16_at(0x3C) as usize;
    if shoff == 0 || shnum == 0 || shentsize < 64 {
        return Err(format!("{} 没有节头表", exe.display()));
    }

    // .dynamic 的 sh_link 指向它自己的字符串表。
    let mut dynamic: Option<(usize, usize, usize)> = None; // (offset, size, strtab index)
    for i in 0..shnum {
        let base = shoff + i * shentsize;
        if base + 64 > data.len() {
            break;
        }
        let sh_type = u32_at(base + 4);
        if sh_type == 6 {
            // SHT_DYNAMIC
            dynamic = Some((
                u64_at(base + 0x18) as usize,
                u64_at(base + 0x20) as usize,
                u32_at(base + 0x28) as usize,
            ));
            break;
        }
    }
    let (dyn_off, dyn_size, strtab_idx) = dynamic.ok_or_else(|| {
        format!(
            "{} 里没有 .dynamic —— 静态链接的产物不需要这份清单",
            exe.display()
        )
    })?;

    let strtab_base = shoff + strtab_idx * shentsize;
    if strtab_base + 64 > data.len() {
        return Err(format!("{} 的字符串表节头越界", exe.display()));
    }
    let str_off = u64_at(strtab_base + 0x18) as usize;
    let str_size = u64_at(strtab_base + 0x20) as usize;

    let mut out = Vec::new();
    let mut pos = dyn_off;
    while pos + 16 <= dyn_off + dyn_size && pos + 16 <= data.len() {
        let tag = u64_at(pos);
        let val = u64_at(pos + 8) as usize;
        if tag == 0 {
            break; // DT_NULL
        }
        if tag == 1 {
            // DT_NEEDED
            let start = str_off + val;
            if start < str_off + str_size && start < data.len() {
                let end = data[start..]
                    .iter()
                    .position(|b| *b == 0)
                    .map(|n| start + n)
                    .unwrap_or(data.len());
                if let Ok(name) = std::str::from_utf8(&data[start..end]) {
                    if !name.is_empty() {
                        out.push(name.to_owned());
                    }
                }
            }
        }
        pos += 16;
    }
    Ok(out)
}

/// loader 会去哪些目录找。顺序和 `ld.so` 大体一致：`LD_LIBRARY_PATH` 先，
/// 然后系统目录。
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(path) = std::env::var("LD_LIBRARY_PATH") {
        for part in path.split(':').filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(part));
        }
    }
    for d in [
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/lib64",
        "/usr/lib64",
        "/lib",
        "/usr/lib",
        "/usr/local/lib",
    ] {
        dirs.push(PathBuf::from(d));
    }
    dirs
}

/// `ldconfig -p` 的输出：它读的正是 loader 用的那份缓存，比自己拼路径准。
fn ldconfig_cache() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for exe in ["/sbin/ldconfig", "/usr/sbin/ldconfig", "ldconfig"] {
        let Ok(o) = std::process::Command::new(exe).arg("-p").output() else {
            continue;
        };
        if !o.status.success() {
            continue;
        }
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            // 形如 `	libxcb.so.1 (libc6,x86-64) => /lib/x86_64-linux-gnu/libxcb.so.1`
            if let Some((left, right)) = line.split_once("=>") {
                let name = left.trim().split(' ').next().unwrap_or("").trim();
                let path = right.trim();
                if !name.is_empty() && !path.is_empty() {
                    out.push((name.to_owned(), PathBuf::from(path)));
                }
            }
        }
        break;
    }
    out
}

pub fn check(exe: &Path) -> Result<Report, String> {
    let needed = needed_of(exe)?;
    let cache = ldconfig_cache();
    let dirs = search_dirs();

    let mut report = Report {
        exe: exe.to_path_buf(),
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    for soname in needed {
        if !seen.insert(soname.clone()) {
            continue;
        }
        let (package, why) = describe(&soname);
        let dep = Dep {
            soname: soname.clone(),
            package,
            why,
        };
        let hit = cache
            .iter()
            .find(|(name, _)| *name == soname)
            .map(|(_, p)| p.clone())
            .filter(|p| p.exists())
            .or_else(|| {
                dirs.iter()
                    .map(|d| d.join(&soname))
                    .find(|p| p.exists())
            });
        match hit {
            Some(path) => report
                .resolved
                .push((soname, path.to_string_lossy().into_owned())),
            None => report.missing.push(dep.clone()),
        }
        report.needed.push(dep);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这个模块整个是 Linux 依赖解析（`ldd`/ELF 那一套），它的"拿自己当样本"用例
    /// 在 Windows 上必然红：测试二进制是 PE，不是 ELF64。以前它就这么红着，等于
    /// 让回归基线里长期挂一个已知失败 —— 而"已知失败"会让真正的新失败被忽略。
    #[cfg(target_os = "linux")]
    #[test]
    fn parses_own_exe() {
        // 测试二进制本身就是个 ELF，能读出至少 libc 一条。
        let exe = std::env::current_exe().unwrap();
        let needed = needed_of(&exe).expect("自己这个测试二进制应当是 ELF64");
        assert!(
            needed.iter().any(|n| n.starts_with("libc.so")),
            "任何一个动态链接的 Linux 程序都要 libc，读到的是 {needed:?}"
        );
    }

    #[test]
    fn rejects_non_elf() {
        let dir = std::env::temp_dir();
        let path = dir.join("deps-not-elf.bin");
        std::fs::write(&path, b"not an elf").unwrap();
        assert!(needed_of(&path).is_err());
    }

    #[test]
    fn known_sonames_have_packages() {
        // 清单本身是承诺：这几个包名必须能落成 `apt install` 的实参。
        for s in [
            "libxcb-damage.so.0",
            "libXtst.so.6",
            "libvpx.so.7",
            "libsodium.so.23",
        ] {
            let (pkg, _) = describe(s);
            assert!(pkg.is_some(), "{s} 应当有对应的包名");
        }
        let (pkg, _) = describe("libvpx.so.9");
        assert_eq!(pkg.as_deref(), Some("libvpx9"), "插件版本要跟着 soname 走");
    }

    #[test]
    fn hint_lists_missing_packages_only() {
        let mut r = Report::default();
        r.missing.push(Dep {
            soname: "libxcb-damage.so.0".into(),
            package: Some("libxcb-damage0".into()),
            why: "",
        });
        r.missing.push(Dep {
            soname: "libXtst.so.6".into(),
            package: Some("libxtst6".into()),
            why: "",
        });
        assert_eq!(
            r.install_hint().as_deref(),
            Some("apt install libxcb-damage0 libxtst6")
        );
        assert!(!r.is_clean());
        assert_eq!(Report::default().install_hint(), None);
    }
}
