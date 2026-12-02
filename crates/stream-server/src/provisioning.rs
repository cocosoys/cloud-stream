//! 供给来源（provisioning）：设备从哪里知道自己该连哪个平台、用什么凭据、归属哪台服。
//!
//! 现在只有一种实现：读 `stream-config.toml` + 命令行（[`ConfigProvisioning`]），
//! 与改造前逐字段等价。把它抽成 trait 的原因不是抽象癖，而是商业环境下这三件事
//! 都会换来源：平台地址可能来自环境变量/元数据服务，凭据可能来自一次性认领码，
//! 归属可能由控制面在运行期下发。换来源时只加一个实现，`report` 不用改。

use crate::config::Config;

/// 设备的归属（当前恒为 `None`，契约先固定下来）。
#[derive(Debug, Clone, Default)]
pub struct Assignment {
    pub device_id: String,
    pub tenant: String,
    pub pool: String,
    /// 允许进入的游戏服（host 或 host:port）；空 = 不限制。
    pub allowed_servers: Vec<String>,
}

/// 供给来源：回答三个问题，不关心怎么用。
pub trait ProvisioningSource {
    /// 平台上报端点（完整 URL）；`None` = 没配置，调用方应跳过上报。
    fn platform_url(&self) -> Option<String>;

    /// 上报凭据（`X-Cloud-Key`）；`None` = 没有可用凭据。
    fn credential(&self) -> Option<String>;

    /// 运行期归属；当前配置来源没有这个概念。
    fn assignment(&self) -> Option<Assignment>;
}

/// 默认实现：完全来自 [`Config`]（toml + 环境变量 + 命令行合并后的结果）。
///
/// 字段取值与改造前 `report::spawn` 里的两段 `match` 一致：
/// - URL 去空白后为空 → `None`
/// - 凭据优先 `mc_report_key`，回退 `auth_token`，再空 → `None`
pub struct ConfigProvisioning<'a> {
    cfg: &'a Config,
}

impl<'a> ConfigProvisioning<'a> {
    pub fn new(cfg: &'a Config) -> Self {
        Self { cfg }
    }
}

impl<'a> ProvisioningSource for ConfigProvisioning<'a> {
    fn platform_url(&self) -> Option<String> {
        self.cfg
            .mc_report_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
    }

    fn credential(&self) -> Option<String> {
        let key = self
            .cfg
            .mc_report_key
            .clone()
            .or_else(|| self.cfg.auth_token.clone())
            .unwrap_or_default();
        if key.trim().is_empty() {
            None
        } else {
            Some(key)
        }
    }

    fn assignment(&self) -> Option<Assignment> {
        None
    }
}
