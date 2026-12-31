//! 本机 TLS 身份。
//!
//! 安装包不再内置某台机器的证书/私钥：那会把“这台机器是谁”写死在分发物里，
//! 新机器装完就拿着上一台机器的身份去握手，WebGame 侧无论怎么配信任库都对不上。
//!
//! 这里在 `--run` 启动前做两件事：
//! 1. 证书/私钥不存在时，在 `resources\config\` 生成一套本机唯一的 ECDSA P-256 自签证书；
//! 2. 已有证书的 SAN 不包含本次上报 IP，或证书已经过期时，重新生成。
//!
//! 私钥只落在本机 `resources\config\key.pem`，随启动上报发给 WebGame 的只有公钥证书和 DER SHA-256
//! 指纹。WebGame 按设备保存这个指纹并只信任这张证书，不再要求管理员往全局 JKS
//! 里导证书。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use rcgen::{CertificateParams, DnType, KeyPair};
use sha2::{Digest, Sha256};
use x509_parser::extensions::GeneralName;
use x509_parser::pem::parse_x509_pem;

pub const CERT_FILE: &str = "cert.pem";
pub const KEY_FILE: &str = "key.pem";

/// 确保 `dir` 下有一套能代表本机当前地址的证书。
///
/// 返回 `Ok(Some(说明))` 表示本次重新生成了证书；`Ok(None)` 表示沿用已有的。
/// `report_url` 是 `mc_report_url`，`report_ip` 是显式配置的上报地址；两者都没有时
/// 只保证主机名/回环可用，等下一次有上报地址再纠正。
pub fn ensure_cert(
    dir: &Path,
    report_url: Option<&str>,
    report_ip: Option<&str>,
) -> Result<Option<String>, String> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    let target = report_ip
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            report_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::report::local_ipv4)
        });
    let host = crate::report::host_name();

    let has_cert = cert_path.is_file();
    let has_key = key_path.is_file();
    if has_cert && has_key {
        if let Ok(pem) = std::fs::read_to_string(&cert_path) {
            let still_usable = match target.as_deref() {
                Some(t) => cert_covers(&pem, t) && cert_is_valid(&pem),
                None => cert_is_valid(&pem),
            };
            if still_usable {
                return Ok(None);
            }
        }
    }

    let mut sans: Vec<String> = Vec::new();
    if let Some(t) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sans.push(t.to_owned());
    }
    if !host.trim().is_empty() {
        sans.push(host.clone());
    }
    if sans.is_empty() {
        sans.push("localhost".to_owned());
    }
    if !sans.iter().any(|s| s == "127.0.0.1") {
        sans.push("127.0.0.1".to_owned());
    }

    let cn = target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(host.as_str());
    let mut params = CertificateParams::new(sans).map_err(|e| format!("证书参数不合法：{e}"))?;
    params
        .distinguished_name
        .push(DnType::CommonName, if cn.is_empty() { "cloud-stream" } else { cn });
    let key_pair = KeyPair::generate().map_err(|e| format!("生成私钥失败：{e}"))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| format!("签发本机证书失败：{e}"))?;

    std::fs::create_dir_all(dir)
        .map_err(|e| format!("建目录 {} 失败：{e}", dir.display()))?;
    std::fs::write(&cert_path, cert.pem())
        .map_err(|e| format!("写 {} 失败：{e}", cert_path.display()))?;
    std::fs::write(&key_path, key_pair.serialize_pem())
        .map_err(|e| format!("写 {} 失败：{e}", key_path.display()))?;

    let fp = sha256_hex(cert.der().as_ref());
    Ok(Some(format!(
        "已生成唯一证书 {}（CN={}，SAN 含 {}，SHA-256 {}）",
        cert_path.display(),
        if cn.is_empty() { "cloud-stream" } else { cn },
        if target.as_deref().unwrap_or("").is_empty() {
            "主机名/回环".to_owned()
        } else {
            target.clone().unwrap()
        },
        fp
    )))
}

/// 首张证书的 DER SHA-256（小写十六进制），用于上报给 WebGame 做 pin。
pub fn cert_fingerprint(pem: &str) -> Option<String> {
    let (_, parsed) = parse_x509_pem(pem.as_bytes()).ok()?;
    Some(sha256_hex(&parsed.contents))
}

/// 只取第一张证书的 PEM。整链文件也只发叶子证书：自签证书没有链，未来换成
/// 私有 CA 时由 WebGame 侧按 CA 校验证书链。
pub fn leaf_pem(pem: &str) -> Option<String> {
    let begin = pem.find("-----BEGIN CERTIFICATE-----")?;
    let end = pem[begin..].find("-----END CERTIFICATE-----")? + begin;
    let tail = "-----END CERTIFICATE-----".len();
    Some(format!(
        "{}\n",
        pem[begin..end + tail].trim()
    ))
}

fn cert_is_valid(pem: &str) -> bool {
    let (_, parsed) = match parse_x509_pem(pem.as_bytes()) {
        Ok(v) => v,
        Err(_) => return false,
    };
    match parsed.parse_x509() {
        Ok(cert) => cert.validity().is_valid(),
        Err(_) => false,
    }
}

fn cert_covers(pem: &str, target: &str) -> bool {
    let (_, parsed) = match parse_x509_pem(pem.as_bytes()) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let cert = match parsed.parse_x509() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let san = match cert.subject_alternative_name() {
        Ok(Some(ext)) => ext,
        _ => return false,
    };
    let want_ip = target.parse::<IpAddr>().ok();
    for name in san.value.general_names.iter() {
        match name {
            GeneralName::IPAddress(bytes) => {
                if let (Some(want), Some(got)) = (want_ip, ip_from_bytes(bytes)) {
                    if want == got {
                        return true;
                    }
                }
            }
            GeneralName::DNSName(dns) => {
                if want_ip.is_none() && dns.eq_ignore_ascii_case(target) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn ip_from_bytes(bytes: &[u8]) -> Option<IpAddr> {
    match bytes.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))),
        16 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(bytes);
            Some(IpAddr::V6(Ipv6Addr::from(a)))
        }
        _ => None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}
