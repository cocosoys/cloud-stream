//! 配置的**读**与**分级写**：给 ERP 用的那一面。
//!
//! 背景（这就是它存在的理由）：四十多个配置键以前只有"改文件 + 重启任务"一条路，
//! 而 ERP 侧既读不到生效值、也不知道某个键改了要不要重启。于是真实操作变成
//! "ssh 上去用记事本改"，改完还得记得重启 —— 忘了重启就得到处找"为什么没生效"。
//!
//! 三档写权限，按"写下去能不能靠重启收口"划分，而不是按重要性：
//!
//! - [`Tier::Restart`]：写文件后**重启服务**即生效。绝大多数键在这里。
//! - [`Tier::Bootstrap`]：写文件不够 —— 路径/证书一改，安装布局就得跟着动
//!   （`dist`、`tls_*`、`game_root`）。走这条路只会让人以为改好了而服务起不来，
//!   所以直接拒绝，并说明该动哪里。
//! - [`Tier::Derived`]：**服务器自己维护**的键（`mc_report_url` 由绑定派生）。
//!   手写进去会在下一次绑定时被覆盖，写它就是制造"我改了但它又变回去了"。
//!
//! 读的那一面直接把"生效配置"交给 `configfile::render_json` —— 那是
//! `--print-config json` 用的同一份序列化，因此 ERP 看到的和 `--print-config`
//! 打出来的**逐键相同**。再抄一遍字段就是第二套真相。

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::configedit;

/// 不能回显明文的键。口令与上报密钥是同一类东西：读得到就等于拿到了钥匙。
const SECRETS: [&str; 2] = ["auth_token", "mc_report_key"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 写文件 + 重启服务生效。
    Restart,
    /// 需要动安装布局，HTTP 写入拒绝。
    Bootstrap,
    /// 服务器派生，不接受手写。
    Derived,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Restart => "restart",
            Tier::Bootstrap => "bootstrap",
            Tier::Derived => "derived",
        }
    }
}

/// 哪些键属于哪一档。**显式列全**：新增一个键时编译器不会提醒你，但
/// `every_key_has_a_tier` 这条用例会（它拿 `configedit::KEYS` 逐个对）。
pub fn tier(name: &str) -> Tier {
    match name {
        // 一改就要挪目录 / 换证书 / 重新布线，不是"重启一下"能收口的。
        "dist" | "tls_cert" | "tls_key" | "game_root" => Tier::Bootstrap,
        // 绑定时由服务器基址派生（见 binding::apply_server_defaults）。
        "mc_report_url" => Tier::Derived,
        _ => Tier::Restart,
    }
}

/// 配置文件路径：优先启动时用的那一份，其次运行根下的 `stream-config.toml`。
pub fn target(cfg: &Config) -> Option<PathBuf> {
    if let Some(path) = cfg.config_source.clone() {
        return Some(path);
    }
    let root = crate::run::root()?;
    crate::configfile::resolve(Some(root.as_path()))
        .or_else(|| {
            let candidate = root.join("stream-config.toml");
            candidate.exists().then_some(candidate)
        })
}

/// 读：生效值 + 每个键的来源/档位。
pub fn describe(cfg: &Config) -> Value {
    let mut effective: Value = crate::configfile::render_json(cfg)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    // `effective` 是整份生效配置（与 `--print-config json` 逐键相同），所以口令
    // 在这里也会以明文出现。**同一份数据有两处出口时，两处都要脱敏** —— 只在
    // `keys[]` 里遮住、`effective` 里漏出去，等于没遮。这也正是那条回归用例
    // （`secrets_are_never_returned_in_clear`）能抓到的唯一形态。
    for name in SECRETS {
        let masked = json!(if effective
            .get(name)
            .and_then(Value::as_str)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            "已设置"
        } else {
            "未设置"
        });
        if let Some(slot) = effective.get_mut(name) {
            *slot = masked;
        }
    }

    let path = target(cfg);
    let doc = path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();

    let mut keys = Vec::with_capacity(configedit::KEYS.len());
    for key in configedit::KEYS {
        let raw = configedit::raw_value(&doc, key.name);
        // 口令/密钥只回答"有没有配"，不回明文。读接口是给 ERP 面板用的，
        // 一个能读到别人口令的只读接口等于把口令发到了每一块屏幕上；
        // 诊断"口令对不对"从来不需要看到它。
        let secret = SECRETS.contains(&key.name);
        let value = if secret {
            let in_use = effective
                .get(key.name)
                .and_then(Value::as_str)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
            json!(if in_use { "已设置" } else { "未设置" })
        } else {
            effective.get(key.name).cloned().unwrap_or(Value::Null)
        };
        keys.push(json!({
            "name": key.name,
            "brief": key.brief,
            "value": value,
            // file = 文件里写了（哪怕写的是默认值）；default = 跑的是默认值。
            // 这两个必须分开：运维要能看出"这台机器和别人不一样的地方"。
            "source": if raw.is_some() { "file" } else { "default" },
            "raw": if secret { raw.as_ref().map(|_| "***".to_owned()) } else { raw },
            "secret": secret,
            "tier": tier(key.name).as_str(),
            "writable": tier(key.name) == Tier::Restart,
        }));
    }

    json!({
        "source": path.map(|p| p.display().to_string()),
        "keys": keys,
        "effective": effective,
        // 改了配置但还没重启：绑定状态里那个时间戳是"最近一次写配置"，
        // 与进程启动时间比即可（`binding::restart_required` 同一个判据）。
        "restart_required": crate::binding::snapshot().restart_required(),
    })
}

/// 写一个键。返回回包正文（`{"ok":true,...}`），错误走 `Err(message)`。
///
/// 整个过程是"读全量 → 改一行 → 整份校验 → 原子替换"，与 `--ops config-set`
/// 完全同一条路（见 `ops.rs`）：两条写路径必须共用一套校验，否则"命令行能写、
/// 网页不能写"这种分叉迟早出现。
pub fn write(cfg: &Config, key: &str, value: &str) -> Result<Value, (u16, String)> {
    let Some(spec) = configedit::find(key) else {
        return Err((400, format!("{key} 不是可编辑的配置键（见 configedit::KEYS）")));
    };
    match tier(spec.name) {
        Tier::Derived => {            return Err((
                409,
                format!(
                    "{} 由服务器派生（绑定时按服务器基址自动写入），手写会被下一次绑定覆盖；\
                     要换上报地址请重新绑定",
                    spec.name
                ),
            ));
        }
        Tier::Bootstrap => {
            return Err((
                409,
                format!(
                    "{} 改了要动安装布局（目录/证书），不能只写配置：请改文件后重新安装或手工调整",
                    spec.name
                ),
            ));
        }
        Tier::Restart => {}
    }

    // 脱敏占位符不是口令。
    //
    // 读接口把密钥回成 `***`（见 describe），浏览器/脚本读到后原样写回是很自然的一步
    // —— 尤其界面上把它当"当前值"预填时。一旦写进去，这台机器就再也不接受原来的口令，
    // 只能上机改文件。这一行是那道最后防线，命令行与网页共用。
    if SECRETS.contains(&spec.name) && value.trim() == "***" {
        return Err((
            400,
            format!(
                "{} 是密钥类：*** 只是脱敏占位符，不是口令。要换口令请用绑定流程或 --ops 命令行",
                spec.name
            ),
        ));
    }

    let text_value = configedit::format_value(spec, value).map_err(|e| (400, e))?;
    let path = target(cfg).ok_or((409, "找不到配置文件（这台机器没有 config_source）".to_owned()))?;
    let doc = std::fs::read_to_string(&path)
        .map_err(|e| (500, format!("读不出 {}：{e}", path.display())))?;

    let before = configedit::raw_value(&doc, spec.name);
    let next = configedit::set(&doc, spec.name, &text_value);
    if next == doc {
        return Ok(json!({
            "ok": true,
            "key": spec.name,
            "value": text_value,
            "changed": false,
            "restart_required": false,
            "note": "值没有变化，未写盘",
        }));
    }
    // 整份校验：半份合法的文件比旧文件危险得多（同一个理由在 pull_profile 里）。
    configedit::validate(&next).map_err(|e| (400, format!("写 {key} 会让配置不合法：{e}")))?;
    configedit::write_atomic(&path, &next).map_err(|e| (500, e))?;

    log::info!(
        "config: 键 {} 已改为 {}（原值 {}），重启服务后生效",
        spec.name,
        text_value,
        before.unwrap_or_else(|| "未写".to_owned())
    );
    Ok(json!({
        "ok": true,
        "key": spec.name,
        "value": text_value,
        "changed": true,
        // 没有热应用通道：这些值在 `Config` 里读一次就散进各子系统了，
        // 假装能热改就是"控制成功了、世界没变"。重启是唯一诚实的答案。
        "restart_required": true,
        "file": path.display().to_string(),
    }))
}

/// 路径存在性快检，给自检与 `describe` 的附加说明用。
pub fn exists(path: &Path) -> bool {
    path.exists()
}

/// 把 `keys` 按档位分组，ERP 侧一眼能看出"哪些能点"。
pub fn groups(keys: &[Value]) -> Map<String, Value> {
    let mut out = Map::new();
    for tier_name in ["restart", "bootstrap", "derived"] {
        let names: Vec<Value> = keys
            .iter()
            .filter(|k| k.get("tier").and_then(Value::as_str) == Some(tier_name))
            .filter_map(|k| k.get("name").cloned())
            .collect();
        out.insert(tier_name.to_owned(), Value::Array(names));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_a_tier() {
        // 新增配置键时最容易忘的就是这里：忘了就会默认落进 `restart`，
        // 于是一个"必须改文件"的键被网页写进去，重启后起不来。
        for key in configedit::KEYS {
            let tier = tier(key.name);
            assert!(
                matches!(tier, Tier::Restart | Tier::Bootstrap | Tier::Derived),
                "{} 没有分档",
                key.name
            );
        }
        assert_eq!(tier("dist"), Tier::Bootstrap);
        assert_eq!(tier("mc_report_url"), Tier::Derived);
        assert_eq!(tier("fps"), Tier::Restart);
    }

    #[test]
    fn derived_and_bootstrap_keys_are_rejected() {
        let cfg = crate::config::Config::default();
        let (status, msg) = write(&cfg, "mc_report_url", "http://x/y").unwrap_err();
        assert_eq!(status, 409);
        assert!(msg.contains("派生"), "{msg}");

        let (status, msg) = write(&cfg, "dist", "web").unwrap_err();
        assert_eq!(status, 409);
        assert!(msg.contains("安装布局"), "{msg}");
    }

    #[test]
    fn unknown_key_is_400() {
        let cfg = crate::config::Config::default();
        let (status, _) = write(&cfg, "no_such_key", "1").unwrap_err();
        assert_eq!(status, 400);
    }

    #[test]
    fn secrets_are_never_returned_in_clear() {
        // 读接口一旦把口令原样吐出来，它就成了一条"不需要口令的口令查询"。
        let mut cfg = crate::config::Config::default();
        cfg.auth_token = Some("super-secret-token".to_owned());
        cfg.mc_report_key = Some("report-key".to_owned());
        let described = describe(&cfg);
        let text = described.to_string();
        assert!(!text.contains("super-secret-token"), "口令出现在读接口里：{text}");
        assert!(!text.contains("report-key"), "上报密钥出现在读接口里：{text}");
        let keys = described.get("keys").and_then(Value::as_array).cloned().unwrap();
        let auth = keys.iter().find(|k| k["name"] == "auth_token").unwrap();
        assert_eq!(auth["value"], json!("已设置"));
        assert_eq!(auth["secret"], json!(true));
    }

    #[test]
    fn mask_placeholder_is_never_written_as_a_secret() {
        // 读接口把口令回成 ***，界面预填后原样保存是极易发生的一步。
        // 写进去就等于把这台机器的口令改成三个星号 —— 只能上机救。
        let cfg = crate::config::Config::default();
        let (status, msg) = write(&cfg, "auth_token", "***").unwrap_err();
        assert_eq!(status, 400, "{msg}");
        assert!(msg.contains("占位符"), "{msg}");
        let (status, _) = write(&cfg, "mc_report_key", "***").unwrap_err();
        assert_eq!(status, 400);
    }
}
