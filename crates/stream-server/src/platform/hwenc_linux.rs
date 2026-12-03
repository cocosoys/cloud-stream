//! Linux 硬件编码探测（空实现）
//!
//! M1 阶段：Linux 侧的**空实现**。API 与 `hwenc_win.rs` 逐项对齐，
//! 调用点零改动（用户拍板：保留 API、返回 Err/空）。M2–M5 逐块替换成真实实现。

//! M1 一律回落到 libvpx。`probe()` 返回空报告，`decide()` 对任何
//! 硬件请求都返回 `Err`，调用点会打一条 warn 然后用软件编码。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
}

impl Vendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Intel => "intel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Amf,
    Qsv,
}

impl Encoder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::Qsv => "qsv",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "nvenc" => Some(Self::Nvenc),
            "amf" => Some(Self::Amf),
            "qsv" => Some(Self::Qsv),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    None,
    Some,
}

impl Support {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Some => "yes",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Adapter {
    pub name: String,
    pub vendor: Vendor,
    pub support: Support,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requested {
    Auto,
    Software,
    Hardware(Encoder),
}

impl Requested {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "software" | "sw" | "vpx" => Some(Self::Software),
            other => Encoder::from_name(other).map(Self::Hardware),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub adapters: Vec<Adapter>,
    pub candidate: Option<(Encoder, String)>,
}

impl Report {
    pub fn summary(&self) -> String {
        "no hardware encoder probe on linux (libvpx only)".to_owned()
    }

    pub fn detail(&self) -> Vec<String> {
        Vec::new()
    }
}

pub fn probe() -> Report {
    Report::default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Software,
    Hardware(Encoder),
}

pub fn decide(requested: Requested, _report: &Report) -> anyhow::Result<(Backend, String)> {
    match requested {
        Requested::Auto | Requested::Software => Ok((
            Backend::Software,
            "linux: libvpx (no hardware encoder in this build)".to_owned(),
        )),
        Requested::Hardware(enc) => Err(anyhow::anyhow!(
            "linux 上不支持硬件编码器 {:?}（本构建只有 libvpx）",
            enc
        )),
    }
}
