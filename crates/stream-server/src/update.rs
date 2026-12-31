//! 更新器：把"新的一包"换成"正在跑的这份"，换坏了能退回去。
//!
//! 四动作矩阵里「更新」这一行原本只有「失败可回滚」和「版本可判断」是通的，
//! 「可视化」和「程序可调用」两格空着 —— 更新这件事本身只能靠开发机上的
//! `deploy.ps1` 手工完成。这个模块是那两格。
//!
//! # 一次更新由四段组成
//!
//! ```text
//! 1. 问包      包里那个 stream-server.exe 自己说它是哪一版
//! 2. 比版本    比当前这一份新，才继续（--update-force 可以跳过这道门）
//! 3. 留底+覆盖 先拍一份完整快照，再逐个文件拷过去；锁着的改名让路
//! 4. 验版本    再问一次"你现在是哪一版"，答不上来或答错就自动回滚
//! ```
//!
//! 第 4 段是这个模块存在的理由。没有它，"更新"就只是"拷贝一组文件"——
//! 拷完之后机器处于什么状态，没有人知道。有了它，最坏结果是**退回原样**，
//! 而不是"起不来了，去翻文档吧"。
//!
//! # 更新包的形状
//!
//! 就是一个和运行目录同构的目录（`deploy.ps1` 打出来的那种）：
//!
//! ```text
//! update\
//!   stream-server.exe
//!   resources\config\stream-config.toml
//!   resources\web\selkies-web\...
//! ```
//!
//! 默认位置是 exe 旁边的 `update\`，也可以用 `--update-from` 指到别处。
//! 刻意**不支持** zip 和 URL：那需要引入解压库和一个 HTTP 客户端，而当前的
//! 部署链（`deploy.ps1` 拷目录到目标机）本来就是目录形态。等真有"从网上下"
//! 的需求时，加的是"把 zip 解到 `update\`"这一步，而不是改这个模块的语义。
//!
//! # 两处刻意的不对称
//!
//! * **只增不删。** 包里有、目录里没有的文件会被加进去；目录里有、包里没有的
//!   文件**不动**。删文件的判断只能靠一份"应该有什么"的清单，而猜错一次就是
//!   删掉用户的存档。旧版本留下的多余 DLL 占几百 KB，代价远小于误删。
//! * **让路的文件不删，改名。** 锁着的文件（正在跑的就是 exe 自己）先改名成
//!   `.rollback-old` 再拷新的，和 `ops::rollback` 同一套手法：判错一次不该
//!   让人丢文件。
//!
//! # 谁不能覆盖
//!
//! 包里带的那几份"这台机器是谁"的文件 —— 配置、令牌、证书 —— **默认不覆盖**。
//! 它们和机器绑定（端口、口令、证书指纹），而包里的那一份是模板：一辆车的
//! 合格证不该在下一次保养时被换成新车的那张。要覆盖得显式 `--update-overwrite-config`。

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ops;

/// 更新包的默认落地位置：`%ProgramData%\cloud-stream\update`。
///
/// 三条理由，按重要性排：
///
/// 1. **不在运行目录里。** 更新前要拍一份完整快照，而快照扫的是运行目录；
///    包要是住在里面，每更新一次就把几十兆的安装包也备一份，回滚时还会把包
///    一起"还原"（内容一样，但屏幕上看起来像回滚没生效）。把它放在外面，
///    快照的语义就是纯粹的"这台机器原来的样子"。
/// 2. **不随卸载消失。** 卸载会 `rmdir /s` 整个安装目录。包在外面留着，
///    "卸载 → 重装"可以直接用同一份，不用再传一次三十兆。
/// 3. **和卸载备份同一处**（`%ProgramData%\cloud-stream\`）。运维只需要记住
///    一个目录：这个产品的数据在 `ProgramData\cloud-stream` 下面。
///
/// 也可以用 `--update-from` 指到任何地方；这个默认值只负责"最不用解释的
/// 那种用法不需要敲参数"。
pub fn default_source_dir(root: &Path) -> PathBuf {
    if let Some(program_data) = std::env::var_os("ProgramData") {
        if !program_data.is_empty() {
            return PathBuf::from(program_data)
                .join("cloud-stream")
                .join("update");
        }
    }
    // 取不到环境变量（极少见：非 Windows 或环境被清过）：退到安装目录的
    // **外面**。宁可让人多找一个目录，也不要落进运行目录里 —— 那会把上面
    // 第 1 条的理由反过来。
    root.parent()
        .map(|p| p.join("cloud-stream-update"))
        .unwrap_or_else(|| root.join("update"))
}

/// 更新包里这两类目录永远不参与覆盖（相对运行根）。
///
/// `resources/state`：快照就住在里面，把包里的空目录盖上去等于抹掉全部回退历史。
/// `resources/logs`：目标机的日志是这台机器的运行记录，不是包的内容。
const PROTECTED_DIRS: &[&str] = &[
    crate::layout::STATE_DIR,
    crate::layout::LOGS_DIR,
    crate::layout::GAME_DIR,
    crate::layout::DIAGNOSTICS_DIR,
];

/// 只属于这台机器的文件（相对运行根）。包里有同名的也不覆盖（除非显式要求）。
const IDENTITY_FILES: &[&str] = &[
    crate::layout::CONFIG_FILE,
    crate::layout::CERT_FILE,
    crate::layout::KEY_FILE,
];

/// 热更新包（zip）里的受管程序白名单。配置/state/logs/game/diagnostics 永远不进包。
const MANAGED_ROOT_FILES: &[&str] = &[
    "stream-server.exe",
    "cloud-session-agent.exe",
    "vigemclient.dll",
    "vcruntime140.dll",
];

const MANAGED_DIRS: &[&str] = &["resources/web/", "resources/agent/"];

const PROTECTED_PREFIXES: &[&str] = &[
    "resources/config/",
    "resources/state/",
    "resources/logs/",
    "resources/game/",
    "resources/diagnostics/",
];

const MANIFEST_REL: &str = crate::layout::MANIFEST_FILE;

/// 更新包里每个受管文件的 SHA-256 与大小。`resources/manifest.json` 里
/// 除了原有的整包信息，还带这一份 `files` 列表；zip 更新时按它逐文件校验。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackageManifest {
    #[serde(default)]
    pub files: Vec<PackageFile>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub built_at: Option<String>,
}

/// 路径归一化 + 安全检查：统一 `/`，拒绝绝对路径、`..`、盘符和空组件。
fn safe_rel_path(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\0')
        || trimmed.contains(':')
    {
        return Err(format!("更新包包含非法路径：{raw:?}"));
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("更新包包含越界路径：{raw:?}"));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn is_managed_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    if lower == MANIFEST_REL {
        return true;
    }
    if MANAGED_ROOT_FILES.iter().any(|f| f.eq_ignore_ascii_case(&lower)) {
        return true;
    }
    MANAGED_DIRS
        .iter()
        .any(|prefix| lower.starts_with(prefix) && lower.len() > prefix.len())
}

fn is_protected_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    PROTECTED_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// 旧清单里列过、新版包里已经删掉的受管文件才允许清理。根程序与 manifest
/// 不靠清单删除（避免配置缺失时误删 exe）；只清 web/agent 这类纯资源文件。
fn is_removable_stale_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    MANAGED_DIRS
        .iter()
        .any(|prefix| lower.starts_with(prefix) && lower.len() > prefix.len())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("{}: 打不开: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: 读失败: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// 更新包是 zip 时解到运行根外的 `%ProgramData%\cloud-stream\update-staging\staging-<pid>-<seq>`
/// （无法确定 ProgramData 时退回系统临时目录）。只解受管路径，拒绝 zip-slip；
/// 解完逐文件核对 manifest 里的 SHA-256（缺文件/多文件都报错）。
pub fn extract_update_zip(zip_path: &Path, root: &Path) -> Result<(PathBuf, PackageManifest), String> {
    let entries = read_zip_directory(zip_path)?;
    let manifest_entry = entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case(MANIFEST_REL))
        .ok_or_else(|| format!("更新包缺少 {MANIFEST_REL}（无法校验文件哈希）"))?;
    let manifest_raw = read_zip_entry(zip_path, manifest_entry)?;
    let manifest: PackageManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| format!("{MANIFEST_REL} 解析失败：{e}"))?;
    if manifest.files.is_empty() {
        return Err(format!("{MANIFEST_REL} 里没有 files 清单，拒绝无校验更新"));
    }

    let mut expected = std::collections::HashMap::new();
    for f in &manifest.files {
        let rel = safe_rel_path(&f.path)?;
        if rel != f.path || !is_managed_path(&rel) || rel.eq_ignore_ascii_case(MANIFEST_REL) {
            return Err(format!("{MANIFEST_REL} 含有非受管或非规范路径：{}", f.path));
        }
        if f.sha256.len() != 64 || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{MANIFEST_REL} 中 {} 的 sha256 不合法", f.path));
        }
        if expected.insert(rel.clone(), f.clone()).is_some() {
            return Err(format!("{MANIFEST_REL} 里路径重复：{rel}"));
        }
    }

    let staging_root = update_staging_dir(root);
    if staging_root.exists() {
        let _ = fs::remove_dir_all(&staging_root);
    }
    fs::create_dir_all(&staging_root)
        .map_err(|e| format!("{}: 建暂存目录失败: {e}", staging_root.display()))?;

    let mut seen = std::collections::HashSet::new();
    let result = (|| -> Result<(), String> {
        for entry in &entries {
            if entry.is_dir {
                continue;
            }
            let rel = safe_rel_path(&entry.name)?;
            if is_protected_path(&rel) {
                // 完整 bundle zip 里会带模板配置等；更新器永远忽略它们。
                continue;
            }
            if rel.eq_ignore_ascii_case(MANIFEST_REL) {
                let dest = staging_root.join("resources").join("manifest.json");
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("建目录失败: {e}"))?;
                }
                fs::write(&dest, &manifest_raw).map_err(|e| format!("写 manifest 失败: {e}"))?;
                continue;
            }
            if !is_managed_path(&rel) {
                return Err(format!("更新包包含非受管路径（拒绝）：{rel}"));
            }
            let Some(spec) = expected.get(&rel) else {
                return Err(format!("更新包里的 {rel} 未在 {MANIFEST_REL} 中声明"));
            };
            let dest = staging_root.join(ops::string_to_rel(&rel));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: 建目录失败: {e}", parent.display()))?;
            }
            let (size, hash) = extract_zip_entry_to_file(zip_path, entry, &dest)?;
            if size != spec.size {
                return Err(format!(
                    "{rel} 大小不符：manifest {} 字节，实际 {size} 字节",
                    spec.size
                ));
            }
            if hash != spec.sha256.to_ascii_lowercase() {
                return Err(format!("{rel} SHA-256 不符：manifest 校验失败"));
            }
            seen.insert(rel);
        }
        for rel in expected.keys() {
            if !seen.contains(rel) {
                return Err(format!("更新包缺少清单里声明的文件：{rel}"));
            }
        }
        Ok(())
    })();

    if let Err(err) = result {
        let _ = fs::remove_dir_all(&staging_root);
        return Err(err);
    }
    Ok((staging_root, manifest))
}

/// 暂存目录必须位于运行根之外：更新包覆盖程序文件时，暂存内容不能混进
/// 受管根目录或被快照/清理逻辑误删。每次解压用独立序号，避免并发/同 PID 冲突。
fn update_staging_dir(root: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("cloud-stream").join("update-staging"))
        .unwrap_or_else(|| {
            root.parent()
                .map(|p| p.join("cloud-stream-update-staging"))
                .unwrap_or_else(|| std::env::temp_dir().join("cloud-stream-update-staging"))
        });
    base.join(format!(
        "staging-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

#[derive(Debug, Clone)]
struct ZipEntry {
    name: String,
    is_dir: bool,
    flags: u16,
    method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

fn le_u16(buf: &[u8], off: usize) -> Result<u16, String> {
    let b = buf
        .get(off..off + 2)
        .ok_or_else(|| "zip 文件结构截断".to_owned())?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn le_u32(buf: &[u8], off: usize) -> Result<u32, String> {
    let b = buf
        .get(off..off + 4)
        .ok_or_else(|| "zip 文件结构截断".to_owned())?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_zip_directory(path: &Path) -> Result<Vec<ZipEntry>, String> {
    let mut file = File::open(path).map_err(|e| format!("{}: 打不开: {e}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|e| format!("{}: 读元信息失败: {e}", path.display()))?
        .len();
    if len < 22 {
        return Err(format!("{}: 不是有效 zip（文件太小）", path.display()));
    }
    let tail_len = len.min(65_557) as usize;
    file.seek(SeekFrom::Start(len - tail_len as u64))
        .map_err(|e| format!("zip 定位失败: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("zip 读取目录尾失败: {e}"))?;
    let eocd = tail
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| format!("{}: 不是有效 zip（找不到 EOCD）", path.display()))?;
    let total = le_u16(&tail, eocd + 10)? as usize;
    let cd_size = le_u32(&tail, eocd + 12)? as u64;
    let cd_offset = le_u32(&tail, eocd + 16)? as u64;
    if total == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err("不支持 ZIP64 更新包，请重新用普通 zip 打包".to_owned());
    }
    let cd_size = cd_size as usize;
    if cd_offset + cd_size as u64 > len {
        return Err("zip 中央目录越界".to_owned());
    }
    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("zip 定位中央目录失败: {e}"))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)
        .map_err(|e| format!("zip 读取中央目录失败: {e}"))?;

    let mut entries = Vec::with_capacity(total);
    let mut pos = 0usize;
    for _ in 0..total {
        if pos + 46 > cd.len() || &cd[pos..pos + 4] != b"PK\x01\x02" {
            return Err("zip 中央目录项损坏".to_owned());
        }
        let flags = le_u16(&cd, pos + 8)?;
        let method = le_u16(&cd, pos + 10)?;
        let csize = le_u32(&cd, pos + 20)? as u64;
        let usize_ = le_u32(&cd, pos + 24)? as u64;
        let name_len = le_u16(&cd, pos + 28)? as usize;
        let extra_len = le_u16(&cd, pos + 30)? as usize;
        let comment_len = le_u16(&cd, pos + 32)? as usize;
        let local_off = le_u32(&cd, pos + 42)? as u64;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end > cd.len() {
            return Err("zip 文件名越界".to_owned());
        }
        let name = String::from_utf8_lossy(&cd[name_start..name_end]).into_owned();
        if flags & 1 != 0 {
            return Err(format!("不支持加密 zip 条目：{name}"));
        }
        if method != 0 && method != 8 {
            return Err(format!("不支持的 zip 压缩方式 {method}：{name}"));
        }
        if csize == 0xffff_ffff || usize_ == 0xffff_ffff || local_off == 0xffff_ffff {
            return Err("不支持 ZIP64 更新包".to_owned());
        }
        let is_dir = name.ends_with('/') || name.ends_with('\\');
        entries.push(ZipEntry {
            name,
            is_dir,
            flags,
            method,
            compressed_size: csize,
            uncompressed_size: usize_,
            local_header_offset: local_off,
        });
        pos = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn zip_entry_data_start(file: &mut File, entry: &ZipEntry) -> Result<u64, String> {
    file.seek(SeekFrom::Start(entry.local_header_offset))
        .map_err(|e| format!("zip 定位本地头失败: {e}"))?;
    let mut head = [0u8; 30];
    file.read_exact(&mut head)
        .map_err(|e| format!("zip 读取本地头失败: {e}"))?;
    if &head[0..4] != b"PK\x03\x04" {
        return Err(format!("zip 本地头签名不对：{}", entry.name));
    }
    let name_len = u16::from_le_bytes([head[26], head[27]]) as u64;
    let extra_len = u16::from_le_bytes([head[28], head[29]]) as u64;
    Ok(entry.local_header_offset + 30 + name_len + extra_len)
}

fn zip_entry_reader<'a>(
    file: &'a mut File,
    entry: &ZipEntry,
) -> Result<Box<dyn Read + 'a>, String> {
    let start = zip_entry_data_start(file, entry)?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("zip 定位数据失败: {e}"))?;
    let limited = file.take(entry.compressed_size);
    match entry.method {
        0 => Ok(Box::new(limited)),
        8 => Ok(Box::new(DeflateDecoder::new(limited))),
        other => Err(format!("不支持的 zip 压缩方式 {other}")),
    }
}

fn read_zip_entry(path: &Path, entry: &ZipEntry) -> Result<Vec<u8>, String> {
    if entry.uncompressed_size > 4 * 1024 * 1024 {
        return Err(format!("{}: manifest 过大", entry.name));
    }
    let mut file = File::open(path).map_err(|e| format!("{}: 打不开: {e}", path.display()))?;
    let mut reader = zip_entry_reader(&mut file, entry)?;
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {} 失败: {e}", entry.name))?;
    if out.len() as u64 != entry.uncompressed_size {
        return Err(format!("{}: 解压大小不符", entry.name));
    }
    Ok(out)
}

fn extract_zip_entry_to_file(
    path: &Path,
    entry: &ZipEntry,
    dest: &Path,
) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("{}: 打不开: {e}", path.display()))?;
    let mut reader = zip_entry_reader(&mut file, entry)?;
    let out = File::create(dest).map_err(|e| format!("{}: 创建失败: {e}", dest.display()))?;
    let mut writer = BufWriter::new(out);
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("解压 {} 失败: {e}", entry.name))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > entry.uncompressed_size {
            return Err(format!("{}: 解压后超出声明大小", entry.name));
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("{}: 写失败: {e}", dest.display()))?;
    }
    writer
        .flush()
        .map_err(|e| format!("{}: 刷新失败: {e}", dest.display()))?;
    if size != entry.uncompressed_size {
        return Err(format!(
            "{}: 解压大小不符（期望 {}，实际 {size}）",
            entry.name, entry.uncompressed_size
        ));
    }
    let hash = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((size, hash))
}

/// 校验同目录的 `<zip>.sha256`（如果存在）。发布构建会生成它；手工拷贝只带 zip
/// 也能靠包内 manifest 校验各文件哈希。
fn verify_zip_sidecar(path: &Path) -> Result<Option<String>, String> {
    let sidecar = PathBuf::from(format!("{}.sha256", path.display()));
    if !sidecar.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&sidecar)
        .map_err(|e| format!("{}: 读失败: {e}", sidecar.display()))?;
    let want = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{}: sha256 格式不合法", sidecar.display()));
    }
    let got = sha256_file(path)?;
    if got != want {
        return Err(format!(
            "{}: SHA-256 不符（期望 {want}，实际 {got}）",
            path.display()
        ));
    }
    Ok(Some(got))
}

/// 默认源：`%ProgramData%\cloud-stream\update`（目录），不存在时找同目录最新的
/// `cloud-stream-update-*.zip`。`--update-from` 可以直接指目录或 zip 文件。
fn default_source_path(root: &Path) -> Option<PathBuf> {
    let dir = default_source_dir(root);
    if dir.is_dir() {
        return Some(dir);
    }
    let parent = dir.parent()?;
    let mut zips: Vec<PathBuf> = fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| {
                        let lower = n.to_ascii_lowercase();
                        lower.starts_with("cloud-stream-update-") && lower.ends_with(".zip")
                    })
                    .unwrap_or(false)
        })
        .collect();
    zips.sort();
    zips.pop()
}

/// 安装根里现有的 `resources/manifest.json`（可能来自旧部署，没有 files）。
fn load_installed_manifest(root: &Path) -> Option<PackageManifest> {
    let path = root.join(MANIFEST_REL);
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn load_source_manifest(source: &Path) -> Option<PackageManifest> {
    let path = source.join(MANIFEST_REL);
    let text = fs::read_to_string(path).ok()?;
    let manifest: PackageManifest = serde_json::from_str(&text).ok()?;
    if manifest.files.is_empty() {
        None
    } else {
        Some(manifest)
    }
}

/// 每次 apply 之前自动留的那一份的标签。不带 `pre-` 以外的含义，但默认的回滚
/// 目标会跳过 `pre-rollback`，这一份不会被跳过 —— 它正是"更新失败退回去"的
/// 那个落点。
pub const PRE_UPDATE_LABEL: &str = "preupdate";

/// 包里没有比当前更新的版本。
///
/// 单独一个退出码而不是 `0` + 一句"已是最新"：`check` 的调用方（脚本、界面）
/// 要能**不解析文本**就分流。`0` = 有新版可装，`5` = 没有。
pub const EXIT_UPTODATE: i32 = 5;

// ---------------------------------------------------------------------------
// 版本比较
// ---------------------------------------------------------------------------

/// 版本串 → 数字段。取每段开头的数字：`3rc1` → 3，`x` → 0。
fn numeric_parts(version: &str) -> Vec<u64> {
    version
        .trim()
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

/// 比较两个版本号：`a` 比 `b` 新则返回 `Greater`。
///
/// 段数不齐时短的那边补 0（`0.4` == `0.4.0`），这是语义化版本的规定也是人的
/// 直觉。**不建模预发布序号**（`0.4.0-rc1` 会被读成 `0.4.0`）：这个项目的
/// 发布物只有正式版本，为一条不存在的路径写一套排序规则，读代码的人要先怀疑
/// 自己看错了。
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (pa, pb) = (numeric_parts(a), numeric_parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// `available` 是否比 `current` 新。相等**不**算有新版：重装同一个版本是
/// `apply --update-force` 的事，"检查更新"不该在版本没动时天天报有新版。
pub fn is_newer(available: &str, current: &str) -> bool {
    compare_versions(available, current) == Ordering::Greater
}

// ---------------------------------------------------------------------------
// 清单与报告
// ---------------------------------------------------------------------------

/// 问出来的版本信息（来自 `--version json`）。
#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    pub version: String,
    pub commit: String,
    /// 三态：`true` / `false` / `null`（未知）。
    pub dirty: Option<bool>,
    pub built_at: String,
}

/// 一个文件在本次更新里的处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// 目录里没有，新增。
    Add,
    /// 内容不同，覆盖。
    Replace,
    /// 内容一样，不碰。
    Same,
    /// 内容不同，但这台机器的身份文件，跳过。
    Keep,
    /// 旧版 manifest 里列过、新包已经不再包含的受管文件，删除。
    Remove,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Action::Add => "add",
            Action::Replace => "replace",
            Action::Same => "same",
            Action::Keep => "keep",
            Action::Remove => "remove",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanEntry {
    /// 相对运行根，`/` 分隔。
    pub path: String,
    pub action: Action,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub current: String,
    pub current_commit: String,
    pub source: String,
    /// 包里的 exe 报的版本；问不出来时是 `None`，原因在 `probe_error`。
    pub available: Option<Probe>,
    pub probe_error: Option<String>,
    /// 有新版可装。
    pub newer: bool,
    /// 包里**没有** exe（纯前端/DLL 更新）：无法比版本，只能靠 `--update-force`。
    pub exe_missing: bool,
    pub plan: Vec<PlanEntry>,
}

impl CheckReport {
    pub fn add(&self) -> usize {
        self.plan.iter().filter(|e| e.action == Action::Add).count()
    }
    pub fn replace(&self) -> usize {
        self.plan
            .iter()
            .filter(|e| e.action == Action::Replace)
            .count()
    }
    pub fn same(&self) -> usize {
        self.plan.iter().filter(|e| e.action == Action::Same).count()
    }
    pub fn keep(&self) -> usize {
        self.plan.iter().filter(|e| e.action == Action::Keep).count()
    }
    pub fn remove(&self) -> usize {
        self.plan.iter().filter(|e| e.action == Action::Remove).count()
    }
    /// 需要动的文件数。0 表示"已经在目标版本上"。
    pub fn changes(&self) -> usize {
        self.add() + self.replace() + self.remove()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ApplyReport {
    pub source: String,
    pub from_version: String,
    /// 换上去的版本；包里没有 exe 时是 `None`。
    pub to_version: Option<String>,
    /// 覆盖之前自动留的那一份。
    pub snapshot: String,
    pub written: Vec<String>,
    /// 被清理掉的旧版受管文件（新包不再包含的资源）。
    pub removed: Vec<String>,
    /// (路径, 说明)：被占用、改成 `.rollback-old` 之后才拷进去的。
    pub stashed: Vec<(String, String)>,
    pub unchanged: usize,
    pub kept: Vec<String>,
    /// 验版本通过了。（包里没有 exe 时为 `false`：没验过，不是验失败。）
    pub verified: bool,
    /// 本次的验版本口径，一句给人看的话。
    ///
    /// 报告里单独存一份，是为了让"没验过"和"验失败"在屏幕上分得开：只靠
    /// `to_version` 有没有值，会把"包里没有 exe"和"包里有 exe 但问不出版本"
    /// 混成同一句话，而这两种情况的下一步动作完全不同。
    pub expectation: String,
    /// 验版本失败之后自动回滚了。
    pub rolled_back: bool,
    /// 一句话结论；`Some` 即失败（退出码 3）。
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// 问版本
// ---------------------------------------------------------------------------

/// 跑 `<exe> --version json`，把它报的版本拿回来。
///
/// 为什么是"跑一下"而不是读 PE 的 VERSIONINFO：
///
/// * 要回答的问题不只是"这个文件标称几版"，还有"它跑得起来吗"。一个截断的
///   下载、一个缺 DLL 的包，VERSIONINFO 可能还在，但它起不来 —— 而那正是
///   最该在覆盖之前发现的情况。
/// * `--version` 早于配置解析执行，不依赖任何配置、不绑端口、不碰系统状态，
///   所以问一次的成本就是一次进程启动（几十毫秒）。
///
/// 代价是"检查更新"会执行包里那个 exe。对一条本来就要把它装上并运行的路径，
/// 这个代价是零：真正的问题是它跑不跑得起来，而不是问一句会不会太亲密。
pub fn probe(exe: &Path) -> Result<Probe, String> {
    if !exe.is_file() {
        return Err(format!("{}: 文件不存在", exe.display()));
    }
    let output = Command::new(exe).arg("--version").arg("json").output();
    let output = match output {
        Ok(out) => out,
        // 起不来通常是位数不对或缺 CRT：说清楚，别让人以为是版本号读错了。
        Err(err) => return Err(format!("{}: 起不来: {err}", exe.display())),
    };
    if !output.status.success() {
        return Err(format!(
            "{} --version 退出码 {:?}（stderr: {}）",
            exe.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .map_err(|e| format!("{} --version 的输出不是 JSON: {e}（原文 {text:?}）", exe.display()))?;
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("{} --version 的输出里没有 version 字段", exe.display()))?;
    Ok(Probe {
        version: version.to_owned(),
        commit: value
            .get("commit")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned(),
        dirty: value.get("dirty").and_then(|v| v.as_bool()),
        built_at: value
            .get("built_at")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned(),
    })
}

// ---------------------------------------------------------------------------
// 清单
// ---------------------------------------------------------------------------

/// 这个名字是不是"这台机器是谁"。
fn is_identity(rel: &str) -> bool {
    let normalized = rel.replace('\\', "/");
    IDENTITY_FILES
        .iter()
        .any(|name| normalized.eq_ignore_ascii_case(name))
}

/// 比对包与运行目录，得出每个文件该做什么。**只读**，不写任何东西。
pub fn plan(
    source: &Path,
    root: &Path,
    overwrite_identity: bool,
) -> Result<Vec<PlanEntry>, String> {
    let files = ops::collect_skipping(source, PROTECTED_DIRS)?;
    if files.is_empty() {
        return Err(format!("{}: 目录里没有任何文件", source.display()));
    }
    let mut entries = Vec::with_capacity(files.len());
    for rel in files {
        let rel_str = ops::rel_to_string(&rel);
        let src = source.join(&rel);
        let (size, hash) = ops::hash_file(&src)?;
        let dst = root.join(&rel);
        let action = if !dst.is_file() {
            Action::Add
        } else {
            let (dst_size, dst_hash) = ops::hash_file(&dst)?;
            if dst_size == size && dst_hash == hash {
                Action::Same
            } else if !overwrite_identity && is_identity(&rel_str) {
                Action::Keep
            } else {
                Action::Replace
            }
        };
        entries.push(PlanEntry {
            path: rel_str,
            action,
            size,
        });
    }

    // 依据新旧 manifest 清理旧版已删除的受管资源（前端带哈希 chunk 改名后最常见）。
    if let (Some(old), Some(new)) = (load_installed_manifest(root), load_source_manifest(source)) {
        let new_paths: std::collections::HashSet<String> = new
            .files
            .iter()
            .map(|f| f.path.to_ascii_lowercase())
            .chain(std::iter::once(MANIFEST_REL.to_owned()))
            .collect();
        let planned: std::collections::HashSet<String> = entries
            .iter()
            .map(|e| e.path.to_ascii_lowercase())
            .collect();
        for old_file in &old.files {
            let rel = old_file.path.replace('\\', "/");
            let lower = rel.to_ascii_lowercase();
            if !is_removable_stale_path(&rel)
                || !is_managed_path(&rel)
                || new_paths.contains(&lower)
                || planned.contains(&lower)
            {
                continue;
            }
            if root.join(ops::string_to_rel(&rel)).is_file() {
                entries.push(PlanEntry {
                    path: rel,
                    action: Action::Remove,
                    size: 0,
                });
            }
        }
    }

    // 覆盖顺序：exe 最后。半路失败时，正在运行的这份至少还是完整的 —— 一个
    // 停在中间状态的目录（新 DLL + 旧 exe）比"几乎没动"更难救。
    // 删旧资源放在普通文件之后、exe 之前，避免前端半更新时缺文件。
    entries.sort_by(|a, b| {
        let rank = |e: &PlanEntry| {
            if e.path.eq_ignore_ascii_case("stream-server.exe") {
                2u8
            } else if e.action == Action::Remove {
                1u8
            } else {
                0u8
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(entries)
}

// ---------------------------------------------------------------------------
// 检查
// ---------------------------------------------------------------------------

/// 只看不动：包里是哪一版、比现在新不新、会动哪些文件。
pub fn check(
    root: &Path,
    source: &Path,
    overwrite_identity: bool,
) -> Result<CheckReport, String> {
    ensure_distinct(root, source)?;
    let entries = plan(source, root, overwrite_identity)?;
    let candidate = source.join(crate::version::exe_name());
    let exe_missing = !candidate.is_file();
    let (available, probe_error) = if exe_missing {
        (None, Some("包里没有 stream-server.exe，无法判断版本".to_owned()))
    } else {
        match probe(&candidate) {
            Ok(p) => (Some(p), None),
            Err(err) => (None, Some(err)),
        }
    };
    let newer = available
        .as_ref()
        .map(|p| is_newer(&p.version, crate::version::VERSION))
        .unwrap_or(false);
    Ok(CheckReport {
        current: crate::version::VERSION.to_owned(),
        current_commit: crate::version::COMMIT.to_owned(),
        source: source.display().to_string(),
        available,
        probe_error,
        newer,
        exe_missing,
        plan: entries,
    })
}

/// 包目录和运行目录不能是同一个，也不能是运行目录的**上级**。
///
/// 前一种情况是"拿自己覆盖自己"：`plan` 会算出全部 `Same`、看起来一切正常，
/// 一种比报错更糟的成功。后一种情况更危险 —— 包目录是运行目录的上级时，
/// `plan` 会把**整个安装目录连同它自己**当成"新的一包"来枚举，然后把旧的
/// 盖到新的上面，转到几百个文件之后才发现自己在原地打转。
///
/// 反向的包含（包在运行目录**里面**）是允许的：`--update-from` 指到
/// `.\update` 是人的自然做法，而它没有上面那两个问题的任何一个 —— 只是快照
/// 会跟着把那几十兆也备进去。默认位置因此放在 `ProgramData`（见
/// [`default_source_dir`]），但别人这么用不该被拒绝。
fn ensure_distinct(root: &Path, source: &Path) -> Result<(), String> {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (r, s) = (canon(root), canon(source));
    if r == s {
        return Err(format!(
            "更新包目录不能是运行目录本身（{}）",
            r.display()
        ));
    }
    if r.starts_with(&s) {
        return Err(format!(
            "更新包目录不能是运行目录的上级：包 {} 包含着运行目录 {}",
            s.display(),
            r.display()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

/// 拷一个文件进去，被占用就改名让路。
///
/// 让路逻辑借用 [`ops::stash`]，不在这里再写一遍：它已经处理了"目标名字被
/// 占、而且占着它的正是运行中的自己（删不掉）"这种情况 —— 更新器覆盖的
/// 往往就是自己，这条路径一定会走到。
fn copy_one(root: &Path, source: &Path, rel: &Path) -> Result<bool, String> {
    let src = source.join(rel);
    let dst = root.join(rel);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("{}: 建目录失败: {e}", parent.display()))?;
    }
    match fs::copy(&src, &dst) {
        Ok(_) => Ok(false),
        Err(err) if dst.exists() => {
            // 目标存在却拷不进去：几乎总是"正在被占用"（Windows 允许重命名
            // 运行中的 exe，不允许覆盖）。改名让路再拷一次。
            let stash = ops::stash(&dst).map_err(|e2| {
                format!(
                    "{}: 覆盖失败（{err}）；改名让路也失败（{e2}）",
                    dst.display()
                )
            })?;
            fs::copy(&src, &dst).map_err(|e3| {
                format!(
                    "{}: 让路之后仍然拷不进去（{e3}）；原文件在 {}",
                    dst.display(),
                    stash.display()
                )
            })?;
            Ok(true)
        }
        Err(err) => Err(format!("{}: 拷贝失败: {err}", dst.display())),
    }
}

/// 覆盖之后"应该验成什么样"。
///
/// 三态而不是 `Option<&str>`，因为这里有三种**不同**的情况，而把它们折成两态
/// 会造成一个真实的错误：一种是"包里没有 exe"（纯前端更新），合法地不验；
/// 另一种是"包里有 exe 但问不出它的版本"（`--update-force` 才允许走到这里），
/// 这一种**必须照验**，只是不知道期望的具体版本号 —— 至少得证明它能跑起来。
///
/// 折成两态的后果是实测撞到的：一个跑不起来的 exe 被当成"包里没有 exe"，
/// 于是跳过验证、装上、报成功。验证机制在最需要它的那一刻静默失效，比没有
/// 验证更危险，因为它给了一个假的"通过"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// 包里没有 exe：没有可问的对象，不假验。
    NotShipped,
    /// 知道期望版本：跑起来必须报这个版本。
    Version(String),
    /// 包里的 exe 问不出自己的版本（被 `--update-force` 放行）：至少要求它
    /// 跑得起来。跑不起来就回滚。
    Runnable,
}

/// 覆盖并验证。失败时自动回滚，返回的 `ApplyReport.error` 非空。
///
/// `expect` 是"换完之后应该验成什么样"，见 [`Expect`]。
pub fn apply(
    root: &Path,
    source: &Path,
    backups: &Path,
    expect: &Expect,
    overwrite_identity: bool,
) -> Result<ApplyReport, String> {
    ensure_distinct(root, source)?;
    let entries = plan(source, root, overwrite_identity)?;
    let mut report = ApplyReport {
        source: source.display().to_string(),
        from_version: crate::version::VERSION.to_owned(),
        to_version: match expect {
            Expect::Version(v) => Some(v.clone()),
            _ => None,
        },
        expectation: match expect {
            Expect::NotShipped => "包里没有 exe，不验版本".to_owned(),
            Expect::Version(v) => format!("期望 {v}"),
            Expect::Runnable => "包里问不出版本，只要求起得来".to_owned(),
        },
        ..Default::default()
    };

    // 先留底。顺序不能反：留底失败就该在动任何文件之前停下，此时目录还是
    // 原样，报错出去也不会让人怀疑"到底改到一半没有"。
    let snapshot = ops::snapshot(root, backups, PRE_UPDATE_LABEL)?;
    report.snapshot = snapshot.id.clone();

    for entry in &entries {
        match entry.action {
            Action::Same => {
                report.unchanged += 1;
                continue;
            }
            Action::Keep => {
                report.kept.push(entry.path.clone());
                continue;
            }
            Action::Remove => {
                let rel = ops::string_to_rel(&entry.path);
                let target = root.join(&rel);
                match fs::remove_file(&target) {
                    Ok(()) => report.removed.push(entry.path.clone()),
                    Err(err) if !target.exists() => {
                        let _ = err;
                    }
                    Err(err) => {
                        report.error = Some(format!(
                            "{} 删不掉：{err}；已回滚到 {}",
                            entry.path, snapshot.id
                        ));
                        rollback_or_keep(root, backups, &snapshot.id, &mut report);
                        return Ok(report);
                    }
                }
                continue;
            }
            Action::Add | Action::Replace => {}
        }
        let rel = ops::string_to_rel(&entry.path);
        match copy_one(root, source, &rel) {
            Ok(stashed) => {
                if stashed {
                    report
                        .stashed
                        .push((entry.path.clone(), "被占用，原文件已改名为留底".to_owned()));
                }
                report.written.push(entry.path.clone());
            }
            Err(err) => {
                // 半路失败：已经拷进去的那些必须退回去，否则目录停在
                // "新 DLL + 旧 exe"这种谁也不认识的状态。
                report.error = Some(format!(
                    "{} 拷不进去：{err}；已回滚到 {}",
                    entry.path, snapshot.id
                ));
                rollback_or_keep(root, backups, &snapshot.id, &mut report);
                return Ok(report);
            }
        }
    }

    match expect {
        // 没有期望版本号：包里根本没有 exe，没有可问的对象，不假验。
        Expect::NotShipped => {}
        // 包里有 exe 但问不出它的版本（--update-force 放行）：不知道"该是哪
        // 一版"，但仍然要证明它跑得起来。见 Expect::Runnable 的注释。
        Expect::Runnable => verify_runnable(root, backups, &snapshot.id, &mut report),
        // 验版本：问**运行目录里**那份，而不是包里那份。这一步回答的是
        // "装上去的那个东西跑起来说自己是几版"，也顺带证明它跑得起来。
        Expect::Version(expected) => {
            let installed = root.join(crate::version::exe_name());
            match probe(&installed) {
                Ok(actual) if actual.version == *expected => {
                    report.verified = true;
                }
                Ok(actual) => {
                    report.error = Some(format!(
                        "新版报的版本是 {}，期望 {expected}；已回滚到 {}",
                        actual.version, snapshot.id
                    ));
                    rollback_or_keep(root, backups, &snapshot.id, &mut report);
                }
                Err(err) => {
                    report.error =
                        Some(format!("新版起不来：{err}；已回滚到 {}", snapshot.id));
                    rollback_or_keep(root, backups, &snapshot.id, &mut report);
                }
            }
        }
    }
    Ok(report)
}

/// 不知道期望版本时的验证：只要求它跑得起来，并在报告里记下它自报的版本。
fn verify_runnable(root: &Path, backups: &Path, snapshot: &str, report: &mut ApplyReport) {
    let installed = root.join(crate::version::exe_name());
    match probe(&installed) {
        Ok(actual) => {
            report.verified = true;
            report.to_version = Some(actual.version);
        }
        Err(err) => {
            report.error = Some(format!("新版起不来：{err}；已回滚到 {snapshot}"));
            rollback_or_keep(root, backups, snapshot, report);
        }
    }
}

/// 回滚到指定快照，并把结果记进报告。
///
/// 回滚本身失败时**不**把它咽下去：此时机器处在"更新的文件已经写进去、旧版
/// 又没退回来"的状态，报告里必须同时出现两条错误 —— 只报第一条会让人以为
/// 还有救。而"回滚失败"最常见的成因就是留底名字被占（占着它的常常是正在
/// 运行的自己），所以 `ops::stash` 现在会换编号而不是直接报错。
fn rollback_or_keep(root: &Path, backups: &Path, snapshot: &str, report: &mut ApplyReport) {
    match ops::rollback(root, backups, Some(snapshot)) {
        Ok(done) => {
            report.rolled_back = true;
            if !done.failed.is_empty() {
                let detail: Vec<String> = done
                    .failed
                    .iter()
                    .map(|(path, why)| format!("{path}（{why}）"))
                    .collect();
                let tail = format!(
                    "；但回滚有 {} 个文件没成：{}",
                    detail.len(),
                    detail.join(", ")
                );
                report.error = Some(format!("{}{tail}", report.error.take().unwrap_or_default()));
            }
        }
        Err(err) => {
            let head = report.error.take().unwrap_or_default();
            report.error = Some(format!(
                "{head}；**自动回滚也失败了**：{err}。手动跑 `stream-server.exe --ops rollback`，备份在 {}",
                backups.display()
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// 命令行
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// 只看不动。
    Check,
    /// 覆盖 + 验证。
    Apply,
}

impl Verb {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "check" => Some(Self::Check),
            "apply" => Some(Self::Apply),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Request {
    pub verb: Option<Verb>,
    pub from: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    pub json: bool,
    /// 不比版本，直接覆盖（重装同一版、或包里没有 exe 时用）。
    pub force: bool,
    /// 只打印计划，不写文件。
    pub dry_run: bool,
    /// 连"这台机器是谁"的文件也一起覆盖。
    pub overwrite_identity: bool,
}

impl Request {
    /// 从原始命令行（不含程序名）解析。
    ///
    /// 和 `--ops` 一样：返回 `None` = 命令行里没有 `--update`，继续正常启动；
    /// `Some(Err)` = 用法不对，**绝不能**回落到正常启动 —— 那会把一次
    /// "我想更新"变成"悄悄起了个服务"，而更新失败时机器正等着人处理。
    pub fn parse(args: &[String]) -> Option<Result<Self, String>> {
        if !args.iter().any(|a| a == "--update") {
            return None;
        }
        let mut req = Request::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--update" => match iter.next() {
                    Some(value) => match Verb::parse(value) {
                        Some(verb) => req.verb = Some(verb),
                        None => {
                            return Some(Err(format!(
                                "unknown --update verb {value:?} (check, apply)"
                            )))
                        }
                    },
                    None => return Some(Err("--update 后面要跟一个动词".to_owned())),
                },
                "--update-from" => {
                    if let Some(v) = iter.next() {
                        if !v.is_empty() {
                            req.from = Some(PathBuf::from(v));
                        }
                    }
                }
                "--update-dir" => {
                    if let Some(v) = iter.next() {
                        if !v.is_empty() {
                            req.dir = Some(PathBuf::from(v));
                        }
                    }
                }
                "--update-json" => req.json = true,
                "--update-force" => req.force = true,
                "--update-dry-run" => req.dry_run = true,
                "--update-overwrite-config" => req.overwrite_identity = true,
                _ => {}
            }
        }
        match req.verb {
            Some(_) => Some(Ok(req)),
            None => Some(Err("--update 后面要跟一个动词".to_owned())),
        }
    }

    /// 实际用的更新包：`--update-from` 优先（目录或 zip）；否则先看默认目录，
    /// 再找 `%ProgramData%\cloud-stream` 下最新的 `cloud-stream-update-*.zip`。
    fn source(&self, root: &Path) -> PathBuf {
        self.from
            .clone()
            .unwrap_or_else(|| default_source_path(root).unwrap_or_else(|| default_source_dir(root)))
    }
}

fn human_bytes(bytes: u64) -> String {
    ops::human_bytes(bytes)
}

/// 执行一次 `--update` 调用并打印结果，返回值即进程退出码。
///
/// 输出口径与 `--ops` / `--print-config` 一致：**stdout 只有结果**，解释走
/// stderr。`--update-json` 时 stdout 是一个 JSON 对象。
/// 解压到运行根外的 `%ProgramData%\cloud-stream\update-staging\` 临时目录，命令结束即删除。
struct StagingGuard(Option<PathBuf>);
impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

pub fn execute(request: &Request) -> i32 {
    let root = ops::run_root();
    let raw_source = request.source(&root);
    let backups = request
        .dir
        .clone()
        .unwrap_or_else(|| ops::default_backup_dir(&root));
    let verb = match request.verb {
        Some(v) => v,
        None => return ops::EXIT_USAGE,
    };

    if !raw_source.exists() {
        eprintln!(
            "update: 找不到更新包 {}（请提供更新包目录或 cloud-stream-update-<version>.zip，或用 --update-from 指定）",
            raw_source.display()
        );
        return ops::EXIT_MISSING;
    }

    let mut staging = StagingGuard(None);
    let source = if raw_source.is_file() {
        let is_zip = raw_source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("zip"))
            .unwrap_or(false);
        if !is_zip {
            eprintln!("update: {} 不是 zip 更新包", raw_source.display());
            return ops::EXIT_FAILED;
        }
        if let Err(err) = verify_zip_sidecar(&raw_source) {
            eprintln!("update: {err}");
            return ops::EXIT_FAILED;
        }
        match extract_update_zip(&raw_source, &root) {
            Ok((path, manifest)) => {
                if let Some(v) = manifest.version.as_deref() {
                    log::info!("update: 已解压并校验更新包 {v} -> {}", path.display());
                }
                staging.0 = Some(path.clone());
                path
            }
            Err(err) => {
                eprintln!("update: {err}");
                return ops::EXIT_FAILED;
            }
        }
    } else {
        raw_source
    };

    match verb {
        Verb::Check => {
            let report = match check(&root, &source, request.overwrite_identity) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("update: {err}");
                    return ops::EXIT_FAILED;
                }
            };
            if request.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("update: 序列化失败: {err}");
                        return ops::EXIT_FAILED;
                    }
                }
            } else {
                println!("current:   {} ({})", report.current, report.current_commit);
                println!("source:    {}", report.source);
                match (&report.available, &report.probe_error) {
                    (Some(p), _) => println!(
                        "available: {} ({}){}",
                        p.version,
                        p.commit,
                        if report.newer { "  有新版" } else { "  不比当前新" }
                    ),
                    (None, Some(why)) => println!("available: 未知 —— {why}"),
                    (None, None) => println!("available: 未知"),
                }
                println!(
                    "plan:      {} 覆盖 / {} 新增 / {} 删除 / {} 相同 / {} 保留",
                    report.replace(),
                    report.add(),
                    report.remove(),
                    report.same(),
                    report.keep()
                );
                for entry in &report.plan {
                    if matches!(
                        entry.action,
                        Action::Add | Action::Replace | Action::Remove | Action::Keep
                    ) {
                        println!(
                            "  {:<8} {:<40} {}",
                            entry.action.label(),
                            entry.path,
                            human_bytes(entry.size)
                        );
                    }
                }
            }
            if report.newer {
                ops::EXIT_OK
            } else {
                EXIT_UPTODATE
            }
        }
        Verb::Apply => {
            // 比版本这道门在 apply 里也要过一遍，不能只信 check 的结论：
            // check 和 apply 是两次独立调用，中间包可能被换掉。
            let candidate = source.join(crate::version::exe_name());
            let expect = if candidate.is_file() {
                match probe(&candidate) {
                    Ok(p) => Expect::Version(p.version),
                    Err(err) => {
                        eprintln!("update: 包里的 exe 问不出自己的版本：{err}");
                        if !request.force {
                            eprintln!("update: 加 --update-force 可以跳过这道门（风险自负）");
                            return ops::EXIT_FAILED;
                        }
                        // 放行不等于放弃验证：问不出"应该是哪一版"，但仍然
                        // 要求它跑得起来。一个跑不起来的 exe 被装进去，比
                        // 版本号不对严重得多。
                        eprintln!("update: 已按 --update-force 放行，但覆盖后仍会要求它起得来");
                        Expect::Runnable
                    }
                }
            } else {
                Expect::NotShipped
            };

            if let Expect::Version(ref version) = expect {
                if !is_newer(version, crate::version::VERSION) && !request.force {
                    eprintln!(
                        "update: 包里的版本 {version} 不比当前 {} 新；确实要重装同一版或降级，加 --update-force",
                        crate::version::VERSION
                    );
                    return EXIT_UPTODATE;
                }
            }

            if request.dry_run {
                return match check(&root, &source, request.overwrite_identity) {
                    Ok(report) => {
                        if request.json {
                            match serde_json::to_string_pretty(&report) {
                                Ok(text) => println!("{text}"),
                                Err(err) => {
                                    eprintln!("update: 序列化失败: {err}");
                                    return ops::EXIT_FAILED;
                                }
                            }
                        } else {
                            println!("dry-run: 不会写任何文件");
                            println!(
                                "plan:     {} 覆盖 / {} 新增 / {} 删除 / {} 相同 / {} 保留",
                                report.replace(),
                                report.add(),
                                report.remove(),
                                report.same(),
                                report.keep()
                            );
                            for entry in &report.plan {
                                if matches!(
                                    entry.action,
                                    Action::Add | Action::Replace | Action::Remove | Action::Keep
                                ) {
                                    println!(
                                        "  {:<8} {:<40} {}",
                                        entry.action.label(),
                                        entry.path,
                                        human_bytes(entry.size)
                                    );
                                }
                            }
                        }
                        ops::EXIT_OK
                    }
                    Err(err) => {
                        eprintln!("update: {err}");
                        ops::EXIT_FAILED
                    }
                };
            }

            let report = match apply(
                &root,
                &source,
                &backups,
                &expect,
                request.overwrite_identity,
            ) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("update: {err}");
                    return ops::EXIT_FAILED;
                }
            };

            if request.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("update: 序列化失败: {err}");
                        return ops::EXIT_FAILED;
                    }
                }
            } else {
                println!("snapshot:  {}", report.snapshot);
                println!("from:      {}", report.from_version);
                match &report.to_version {
                    Some(v) => println!("to:        {v}"),
                    None => println!("to:        （未改动版本；{}）", report.expectation),
                }
                println!(
                    "written:   {}（{} 相同，{} 保留，{} 删除）",
                    report.written.len(),
                    report.unchanged,
                    report.kept.len(),
                    report.removed.len()
                );
                for path in &report.removed {
                    println!("  removed  {path}  —— 新版已不再包含，已清理");
                }
                for (path, why) in &report.stashed {
                    println!("  stashed  {path}  —— {why}");
                }
                for path in &report.kept {
                    println!("  kept     {path}  —— 这台机器的身份，未覆盖");
                }
                if report.verified {
                    println!("verify:    通过");
                } else if report.error.is_some() {
                    println!("verify:    未通过（见下）");
                } else {
                    println!("verify:    跳过（{}）", report.expectation);
                }
                if report.rolled_back {
                    println!("rollback:  已退回 {}", report.snapshot);
                }
            }

            match &report.error {
                Some(err) => {
                    eprintln!("update: {err}");
                    ops::EXIT_FAILED
                }
                None => {
                    if !report.written.is_empty() {
                        // 更新生效需要重启：写文件的是这个进程，跑的是旧的
                        // 镜像。说清楚下一步，否则人会去点"刷新状态"看版本没变。
                        println!("hint:      重启服务后生效（任务计划 MCStreamSrv，或在控制台点安装/修复）");
                    }
                    ops::EXIT_OK
                }
            }
        }
    }
}

/// 从原始命令行进入，返回退出码。没有 `--update` 时返回 `None`。
pub fn try_run(args: &[String]) -> Option<i32> {
    match Request::parse(args)? {
        Ok(request) => Some(execute(&request)),
        Err(err) => {
            eprintln!("update: {err}");
            Some(ops::EXIT_USAGE)
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    /// 临时目录。`ops` 的测试里有一份同样的：两边各自持有，省掉一个公共测试
    /// 模块（那会把测试辅助代码编进 release）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "cs-update-{}-{tag}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("建临时目录");
            TempDir(path)
        }

        fn write(&self, rel: &str, body: &[u8]) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("建父目录");
            }
            fs::write(&path, body).expect("写文件");
        }

        fn read(&self, rel: &str) -> Vec<u8> {
            fs::read(self.0.join(rel)).expect("读文件")
        }

        fn exists(&self, rel: &str) -> bool {
            self.0.join(rel).exists()
        }

        fn backups(&self) -> PathBuf {
            ops::default_backup_dir(&self.0)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn version_comparison_matches_human_intuition() {
        assert_eq!(compare_versions("0.4.0", "0.3.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.3.0", "0.4.0"), Ordering::Less);
        assert_eq!(compare_versions("0.3.0", "0.3.0"), Ordering::Equal);
        // 段数不齐时短的一边补 0。
        assert_eq!(compare_versions("0.4", "0.3.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "0.99.99"), Ordering::Greater);
        // 0.10 比 0.9 新 —— 字符串比较会给出相反的答案，这是这个函数存在的理由。
        assert_eq!(compare_versions("0.10.0", "0.9.0"), Ordering::Greater);
    }

    #[test]
    fn same_version_is_not_an_update() {
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(is_newer("0.3.1", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
    }

    #[test]
    fn plan_classifies_add_replace_and_same() {
        let root = TempDir::new("root");
        let pkg = TempDir::new("pkg");
        root.write("keep-same.txt", b"same");
        root.write("will-change.txt", b"old");
        pkg.write("keep-same.txt", b"same");
        pkg.write("will-change.txt", b"new");
        pkg.write("brand-new.dll", b"dll");

        let entries = plan(&pkg.0, &root.0, false).expect("比对应当成功");
        let by_path = |p: &str| {
            entries
                .iter()
                .find(|e| e.path == p)
                .unwrap_or_else(|| panic!("{p} 不在清单里"))
                .action
        };
        assert_eq!(by_path("keep-same.txt"), Action::Same);
        assert_eq!(by_path("will-change.txt"), Action::Replace);
        assert_eq!(by_path("brand-new.dll"), Action::Add);
    }

    /// 身份文件不该被包里的模板盖掉 —— 端口、口令、证书都和机器绑定。
    #[test]
    fn identity_files_are_kept_unless_asked() {
        let root = TempDir::new("root-id");
        let pkg = TempDir::new("pkg-id");
        root.write("resources/config/stream-config.toml", b"fps = 15");
        pkg.write("resources/config/stream-config.toml", b"fps = 60");
        pkg.write("resources/config/cert.pem", b"template");

        let entries = plan(&pkg.0, &root.0, false).expect("比对应当成功");
        assert!(entries
            .iter()
            .all(|e| e.path != "resources/config/stream-config.toml" || e.action == Action::Keep));

        let forced = plan(&pkg.0, &root.0, true).expect("比对应当成功");
        assert!(forced
            .iter()
            .all(|e| e.path != "resources/config/stream-config.toml" || e.action == Action::Replace));
    }

    /// 身份文件只认新布局下 config 目录里的固定路径。
    #[test]
    fn identity_detection_is_top_level_only() {
        assert!(is_identity("resources/config/cert.pem"));
        assert!(is_identity("resources/config/stream-config.toml"));
        assert!(!is_identity("resources/web/selkies-web/cert.pem"));
        assert!(!is_identity("cert.pem"));
    }

    #[test]
    fn state_and_logs_never_come_from_the_package() {
        let root = TempDir::new("root-skip");
        let pkg = TempDir::new("pkg-skip");
        pkg.write("resources/state/backups/x/manifest.json", b"{}");
        pkg.write("resources/logs/stream-server.log", b"noise");
        pkg.write("resources/game/minecraft/clients/a.txt", b"data");
        pkg.write("ok.txt", b"ok");
        let entries = plan(&pkg.0, &root.0, false).expect("比对应当成功");
        assert_eq!(entries.len(), 1, "只有 ok.txt 该进清单：{entries:?}");
        assert_eq!(entries[0].path, "ok.txt");
    }

    /// 一个空目录当更新包，是最容易犯的错（路径打错）。它必须报错，而不是
    /// "0 个文件要更新，成功"。
    #[test]
    fn empty_package_is_an_error() {
        let root = TempDir::new("root-empty");
        let pkg = TempDir::new("pkg-empty");
        assert!(plan(&pkg.0, &root.0, false).is_err());
    }

    /// 同一个目录既当包又当目标 = 拿自己覆盖自己。
    #[test]
    fn source_and_root_must_differ() {
        let dir = TempDir::new("same");
        dir.write("a.txt", b"x");
        assert!(ensure_distinct(&dir.0, &dir.0).is_err());
    }

    /// 包在运行目录里面可以（`--update-from .\update` 是人的自然做法）；
    /// 包是运行目录的上级不行 —— 那会让 `plan` 把安装目录自己也枚举进去。
    #[test]
    fn nested_package_is_allowed_but_container_is_not() {
        let root = TempDir::new("nest");
        let inner = root.0.join("update");
        fs::create_dir_all(&inner).expect("建 update 目录");
        assert!(ensure_distinct(&root.0, &inner).is_ok());
        assert!(ensure_distinct(&inner, &root.0).is_err());
    }

    /// 默认包位置必须在运行目录之外，否则每次更新都会把安装包备进快照。
    #[test]
    fn default_package_dir_is_outside_the_run_root() {
        let root = TempDir::new("default-dir");
        let source = default_source_dir(&root.0);
        let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        assert!(
            !canon(&source).starts_with(canon(&root.0)),
            "默认包位置不该落在运行目录里：{}",
            source.display()
        );
    }

    /// 回滚落点：apply 之前那一份必须是一份完整的快照。
    #[test]
    fn apply_snapshots_before_touching_anything() {
        let root = TempDir::new("root-apply");
        let pkg = TempDir::new("pkg-apply");
        root.write("a.txt", b"old");
        pkg.write("a.txt", b"new");

        let report = apply(&root.0, &pkg.0, &root.backups(), &Expect::NotShipped, false)
            .expect("更新应当成功");
        assert_eq!(report.written, vec!["a.txt".to_owned()]);
        assert!(!report.snapshot.is_empty());
        assert_eq!(root.read("a.txt"), b"new");
        // 快照里存的是改之前的内容。
        let snap = root
            .backups()
            .join(&report.snapshot)
            .join("files")
            .join("a.txt");
        assert_eq!(fs::read(snap).expect("快照里应当有 a.txt"), b"old");
    }

    /// 包里没有 exe = 无法验版本。此时 `verified` 必须是 `false`，不能因为
    /// "没验"就报成"验过了"。
    #[test]
    fn apply_without_exe_does_not_claim_verification() {
        let root = TempDir::new("root-noverify");
        let pkg = TempDir::new("pkg-noverify");
        root.write("index.html", b"v1");
        pkg.write("index.html", b"v2");
        let report = apply(&root.0, &pkg.0, &root.backups(), &Expect::NotShipped, false)
            .expect("更新应当成功");
        assert!(!report.verified);
        assert!(report.error.is_none());
        assert_eq!(root.read("index.html"), b"v2");
    }

    /// 验版本失败必须自动回滚 —— 这是整个模块的存在理由。
    ///
    /// 包里没有 exe，所以"跑起来验版本"必然失败；用这个来模拟"新装的东西
    /// 起不来"。断言三件事：文件退回去了、报告说 rolled_back、错误里点了名。
    #[test]
    fn failed_verification_rolls_back_automatically() {
        let root = TempDir::new("root-rb");
        let pkg = TempDir::new("pkg-rb");
        root.write("index.html", b"v1");
        pkg.write("index.html", b"v2");

        // 期望版本给了值，但运行目录里没有 stream-server.exe 可问。
        let report = apply(
            &root.0,
            &pkg.0,
            &root.backups(),
            &Expect::Version("9.9.9".to_owned()),
            false,
        )
            .expect("回滚路径不该返回 Err");
        assert!(report.rolled_back, "验版本失败必须回滚");
        assert!(report.error.is_some(), "失败必须有话说");
        assert_eq!(root.read("index.html"), b"v1", "文件必须退回原样");
    }

    /// 实测撞到过的 bug，一字不差地钉在这里。
    ///
    /// 包里**有** exe、但问不出它的版本（`--update-force` 才放行到这一步）时，
    /// 曾经被当成"包里没有 exe"，于是跳过验证、把跑不起来的 exe 装进去、报成功。
    /// 验证在最需要它的那一刻静默失效，比没有验证更糟 —— 它给了一个假的"通过"。
    #[test]
    fn runnable_expectation_rejects_a_broken_binary() {
        let root = TempDir::new("root-runnable");
        let pkg = TempDir::new("pkg-runnable");
        root.write("stream-server.exe", b"old-binary-bytes");
        root.write("index.html", b"v1");
        pkg.write("stream-server.exe", b"definitely not a PE file");
        pkg.write("index.html", b"v2");

        let report = apply(&root.0, &pkg.0, &root.backups(), &Expect::Runnable, false)
            .expect("回滚路径不该返回 Err");
        assert!(report.rolled_back, "跑不起来的新版必须回滚");
        assert!(report.error.is_some(), "失败必须有话说");
        assert_eq!(
            root.read("stream-server.exe"),
            b"old-binary-bytes",
            "旧 exe 必须回来"
        );
        assert_eq!(root.read("index.html"), b"v1", "别的文件也要一起退回去");
    }

    #[test]
    fn stash_adds_a_suffix_instead_of_replacing_the_extension() {
        let dst = Path::new("D:\\app\\stream-server.exe");
        let stash = ops::stash_name(dst, 0);
        assert_eq!(
            stash.file_name().unwrap().to_string_lossy(),
            "stream-server.exe.rollback-old"
        );
    }

    #[test]
    fn request_parsing_needs_a_known_verb() {
        assert!(Request::parse(&["--ops".into(), "state".into()]).is_none());
        let ok = Request::parse(&[
            "--update".into(),
            "check".into(),
            "--update-from".into(),
            "D:\\pkg".into(),
        ])
        .expect("应当识别出 --update");
        let req = ok.expect("用法正确");
        assert_eq!(req.verb, Some(Verb::Check));
        assert_eq!(req.from, Some(PathBuf::from("D:\\pkg")));

        let bad = Request::parse(&["--update".into(), "appl".into()])
            .expect("应当识别出 --update")
            .expect_err("拼错的动词要报错");
        assert!(bad.contains("check, apply"), "报错要列出可用动词：{bad}");
    }

    /// `--update` 不带动词时不能回落到正常启动。
    #[test]
    fn bare_update_flag_is_usage_error_not_startup() {
        let parsed = Request::parse(&["--update".into()]).expect("应当识别出 --update");
        assert!(parsed.is_err());
    }

    fn build_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let off = out.len() as u32;
            let name_bytes = name.as_bytes();
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0x0800u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&off.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_off = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_update_extracts_verifies_removes_stale_and_preserves_config() {
        let root = TempDir::new("root-zip");
        let work = TempDir::new("work-zip");
        root.write(
            "resources/manifest.json",
            br#"{"files":[{"path":"resources/web/selkies-web/old.js","size":3,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
        );
        root.write("resources/web/selkies-web/old.js", b"old");
        root.write("resources/config/stream-config.toml", b"fps = 30");
        let index = b"<html>new</html>";
        let newjs = b"console.log(1)";
        let manifest = format!(
            r#"{{"version":"9.9.9","files":[{{"path":"resources/web/selkies-web/index.html","size":{},"sha256":"{}"}},{{"path":"resources/web/selkies-web/new.js","size":{},"sha256":"{}"}}]}}"#,
            index.len(),
            sha256_bytes(index),
            newjs.len(),
            sha256_bytes(newjs)
        );
        let zip_bytes = build_stored_zip(&[
            ("resources/manifest.json", manifest.as_bytes()),
            ("resources/web/selkies-web/index.html", index),
            ("resources/web/selkies-web/new.js", newjs),
            ("resources/config/stream-config.toml", b"fps = 60"),
        ]);
        let zip = work.0.join("cloud-stream-update-9.9.9.zip");
        fs::write(&zip, zip_bytes).unwrap();

        let (staging, parsed) = extract_update_zip(&zip, &root.0).expect("zip 应该解压并校验成功");
        assert_eq!(parsed.version.as_deref(), Some("9.9.9"));
        assert!(
            !staging.join("resources/config/stream-config.toml").exists(),
            "配置目录永远不能被解进更新包"
        );
        let entries = plan(&staging, &root.0, false).expect("plan");
        assert!(entries
            .iter()
            .any(|e| e.path == "resources/web/selkies-web/old.js" && e.action == Action::Remove));
        assert!(entries
            .iter()
            .any(|e| e.path == "resources/web/selkies-web/index.html" && e.action == Action::Add));

        let report = apply(&root.0, &staging, &root.backups(), &Expect::NotShipped, false)
            .expect("apply");
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(root.read("resources/config/stream-config.toml"), b"fps = 30");
        assert_eq!(root.read("resources/web/selkies-web/index.html"), index);
        assert!(!root.exists("resources/web/selkies-web/old.js"));
        let _ = fs::remove_dir_all(&staging);
    }

    #[test]
    fn zip_update_rejects_path_traversal_and_bad_hash() {
        let root = TempDir::new("root-zip-bad");
        let work = TempDir::new("work-zip-bad");
        let ok = b"ok";
        let manifest = format!(
            r#"{{"files":[{{"path":"resources/web/ok.js","size":2,"sha256":"{}"}}]}}"#,
            "0".repeat(64)
        );
        let bad_hash_zip = build_stored_zip(&[
            ("resources/manifest.json", manifest.as_bytes()),
            ("resources/web/ok.js", ok),
        ]);
        let p1 = work.0.join("badhash.zip");
        fs::write(&p1, bad_hash_zip).unwrap();
        let err = extract_update_zip(&p1, &root.0).expect_err("哈希不符必须拒绝");
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!root.0.join("resources/web/ok.js").exists());

        let good_manifest = format!(
            r#"{{"files":[{{"path":"resources/web/ok.js","size":2,"sha256":"{}"}}]}}"#,
            sha256_bytes(ok)
        );
        let slip_zip = build_stored_zip(&[
            ("resources/manifest.json", good_manifest.as_bytes()),
            ("../evil.txt", b"x"),
        ]);
        let p2 = work.0.join("slip.zip");
        fs::write(&p2, slip_zip).unwrap();
        let err = extract_update_zip(&p2, &root.0).expect_err("zip-slip 必须拒绝");
        assert!(err.contains("越界") || err.contains("非法"), "{err}");
        assert!(!root.0.join("evil.txt").exists());
        assert!(!root.0.join("../evil.txt").exists());
    }
}
