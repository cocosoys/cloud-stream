//! 安装目录布局的唯一真相。
//!
//! 根目录只保留程序本体、必要 DLL、卸载程序与 README；所有运行资源统一收在
//! `resources\` 下。这里的相对路径全部以安装根为基准；`--run` 和运行时默认值
//! 都通过本模块拼接，避免同一路径在多处各写一遍后漂移。

use std::path::{Path, PathBuf};

pub const RESOURCES_DIR: &str = "resources";

pub const CONFIG_DIR: &str = "resources/config";
pub const CONFIG_FILE: &str = "resources/config/stream-config.toml";
pub const CERT_FILE: &str = "resources/config/cert.pem";
pub const KEY_FILE: &str = "resources/config/key.pem";

pub const WEB_DIR: &str = "resources/web";
pub const WEB_DIST_DIR: &str = "resources/web/selkies-web";

pub const AGENT_DIR: &str = "resources/agent";

pub const GAME_DIR: &str = "resources/game/minecraft";
pub const GAME_CLIENTS_DIR: &str = "resources/game/minecraft/clients";
pub const GAME_INSTANCES_DIR: &str = "resources/game/minecraft/instances";
pub const GAME_RUNTIME_DIR: &str = "resources/game/minecraft/runtime";
pub const GAME_SAVES_DIR: &str = "resources/game/minecraft/saves";

pub const JAVA_DIR: &str = "resources/game/minecraft/java";

pub const STATE_DIR: &str = "resources/state";
pub const BINDING_FILE: &str = "resources/state/binding.json";
pub const BACKUP_DIR: &str = "resources/state/backups";
pub const UPGRADE_DIR: &str = "resources/state/upgrade";
pub const SCRIPTS_DIR: &str = "resources/state/scripts";

pub const LOGS_DIR: &str = "resources/logs";
pub const AGENT_LOG: &str = "resources/logs/agent.log";
pub const SERVER_LOG: &str = "resources/logs/stream-server.log";
pub const WATCHDOG_LOG: &str = "resources/logs/watchdog.log";
pub const CRASH_LOG: &str = "resources/logs/crash.log";

pub const DIAGNOSTICS_DIR: &str = "resources/diagnostics";
pub const FACTS_FILE: &str = "resources/diagnostics/cloud-stream-facts.txt";

pub const MANIFEST_FILE: &str = "resources/manifest.json";

/// 把布局相对路径拼到安装根下。传入的字符串统一使用 `/`，Windows 上
/// `Path::join` 会按当前平台规则继续向下拼接。
pub fn at(root: &Path, relative: &str) -> PathBuf {
    root.join(relative)
}
