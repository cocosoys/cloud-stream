//! 实例自举：把"这台机器该跑哪个客户端"从**目录事实**推导出来，而不是等人手写
//! 一份 `instances\<id>.json`。
//!
//! 为什么必须自动：`game_instance` 指向一个不存在的实例文件时，运行期的表现是
//! "ERP 里点启动没反应"（`/game/*` 全部 400/404），而日志只写一行"实例文件读不到
//! `—— 这一层之前全靠运维 ssh 上去手写 json（真实发生过的操作），这既不可复制，
//! 也让"把客户端丢进目录就能用"这个承诺不成立。
//!
//! 推导只用三个可信事实：
//! 1. 客户端在 `clients\<目录名>\` —— 目录本身就说明了"有哪个客户端"；
//! 2. 版本在 `clients\<目录名>\versions\<版本名>\` —— 1.13 之后一个客户端目录里
//!    通常只有一层版本目录；
//! 3. 存档放 `saves\<实例 id>\` —— 与实例一一对应，不需要推导。
//!
//! 拿不到第 2 条时**不猜版本**：退回目录名（与 agent 的同名约定一致，见
//! `cloud-session-agent.cs` 里那句"版本目录名与客户端目录同名"），并在结果里
//! 说明用了哪条依据。推导出来的文件与手写的一模一样，管理员之后随时可以改它。

use std::path::Path;

use super::{InstanceSpec, Paths};

/// 自举结果。
#[derive(Debug, Clone)]
pub struct Bootstrap {
    /// 写下来的实例。
    pub spec: InstanceSpec,
    /// 文件路径。
    pub path: std::path::PathBuf,
    /// 推导依据（人类可读），写进日志与 HTTP 回包 —— "为什么是这个版本"必须能回答。
    pub derived_from: String,
}

/// 保证 `id` 对应的实例文件存在。已存在就原样读回来，**绝不覆盖**管理员写的东西。
///
/// `preferred_client` 是"ERP 刚下发到这个目录"用的提示：给了就用它，没给就从
/// `clients\` 里挑（只有一个就用那个，多个则拒绝并说明要看哪一个）。
pub fn ensure_instance(
    paths: &Paths,
    id: &str,
    preferred_client: Option<&str>,
) -> Result<(InstanceSpec, Option<Bootstrap>), String> {
    let file = paths.instance_file(id)?;
    if file.is_file() {
        return InstanceSpec::load(paths, id).map(|spec| (spec, None));
    }

    let (client_dir, from_client) = pick_client(paths, preferred_client)?;
    let (version, from_version) = pick_version(&paths.clients().join(&client_dir), &client_dir)?;

    let doc = serde_json::json!({
        "schema": super::SCHEMA,
        "name": id,
        "client_dir": client_dir,
        "saves_dir": format!("saves/{id}"),
        "game": { "version": version },
    });
    // 先按结构体解析再写盘：`InstanceSpec::load` 之后还会 `validate()`，两条门槛
    // 都在写入之前 —— 宁可这一步失败，也不要在 `games\instances\` 里留一份
    // "看起来像实例、读起来不是"的东西。
    let spec: InstanceSpec = serde_json::from_value(doc)
        .map_err(|err| format!("自举实例 {id} 失败（内部结构不符）：{err}"))?;
    spec.validate()?;

    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {} 失败：{e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(&spec)
        .map_err(|e| format!("实例 {id} 序列化失败：{e}"))?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, text + "\n").map_err(|e| format!("写 {} 失败：{e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("替换 {} 失败：{e}", file.display()))?;

    let derived_from = format!("{from_client}；{from_version}");
    log::info!(
        "instance: 已自举 {}（client_dir={}, version={}, 依据：{derived_from}）",
        file.display(),
        spec.client_dir,
        spec.game.version
    );
    Ok((spec.clone(), Some(Bootstrap { spec, path: file, derived_from })))
}

/// 客户端目录名。给了 `preferred` 且它真在 `clients\` 下就用它。
fn pick_client(paths: &Paths, preferred: Option<&str>) -> Result<(String, String), String> {
    let clients = paths.clients();
    if let Some(name) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if clients.join(name).is_dir() {
            return Ok((name.to_owned(), format!("用调用方指定的客户端目录 clients\\{name}")));
        }
        return Err(format!(
            "指定的客户端目录 clients\\{name} 不存在（{}）",
            clients.display()
        ));
    }
    let mut dirs: Vec<String> = std::fs::read_dir(&clients)
        .map_err(|e| format!("读不出客户端目录 {}：{e}", clients.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    dirs.sort();
    match dirs.len() {
        0 => Err(format!(
            "{} 下一个客户端目录都没有：先用 ERP 下发客户端（或把它解压进去）",
            clients.display()
        )),
        1 => Ok((dirs.remove(0), "clients\\ 下只有一个客户端，直接用它".to_owned())),
        _ => Err(format!(
            "clients\\ 下有多个客户端（{}），自举时不知道该用哪个 —— 指定 client_dir 或先清掉不用的",
            dirs.join("、")
        )),
    }
}

/// 版本目录名。`versions\` 下只有一层就用它，否则退回目录名（与 agent 同名约定）。
fn pick_version(client: &Path, client_dir: &str) -> Result<(String, String), String> {
    let versions = client.join("versions");
    if !versions.is_dir() {
        return Ok((
            client_dir.to_owned(),
            format!("{} 没有 versions\\，按目录名当版本", client.display()),
        ));
    }
    let mut dirs: Vec<String> = std::fs::read_dir(&versions)
        .map_err(|e| format!("读不出 {}：{e}", versions.display()))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    dirs.sort();
    match dirs.len() {
        1 => Ok((dirs.remove(0), "versions\\ 下只有一个版本目录".to_owned())),
        0 => Ok((
            client_dir.to_owned(),
            format!("{} 是空的，按目录名当版本", versions.display()),
        )),
        _ => Ok((
            client_dir.to_owned(),
            format!("versions\\ 下有多个版本（{}），按目录名当版本", dirs.join("、")),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let base = std::env::temp_dir().join(format!("cs-prov-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("clients")).unwrap();
        std::fs::create_dir_all(base.join("instances")).unwrap();
        std::fs::create_dir_all(base.join("saves")).unwrap();
        Paths { root: base }
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }

    #[test]
    fn single_client_and_version_bootstraps() {
        let paths = temp_paths("single");
        std::fs::create_dir_all(paths.clients().join("mc-1.20.1").join("versions").join("1.20.1"))
            .unwrap();
        let (spec, boot) = ensure_instance(&paths, "main", None).unwrap();
        assert_eq!(spec.client_dir, "mc-1.20.1");
        assert_eq!(spec.game.version, "1.20.1");
        assert_eq!(spec.saves_dir, "saves/main");
        let boot = boot.expect("应当是自举出来的");
        assert!(boot.path.is_file());
        // 第二次调用必须读回同一份，而不是再写一遍。
        let (again, boot2) = ensure_instance(&paths, "main", None).unwrap();
        assert_eq!(again.client_dir, spec.client_dir);
        assert!(boot2.is_none(), "已存在的实例不该被重写");
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn multiple_clients_is_an_error_not_a_guess() {
        let paths = temp_paths("multi");
        touch(&paths.clients().join("a").join("versions").join("1.12.2").join("1.12.2.json"));
        touch(&paths.clients().join("b").join("versions").join("1.20.1").join("1.20.1.json"));
        let err = ensure_instance(&paths, "main", None).unwrap_err();
        assert!(err.contains("多个客户端"), "{err}");
        // 明确指明就不算歧义。
        let (spec, _) = ensure_instance(&paths, "main", Some("b")).unwrap();
        assert_eq!(spec.game.version, "1.20.1");
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn no_client_means_bootstrap_is_impossible() {
        let paths = temp_paths("empty");
        let err = ensure_instance(&paths, "main", None).unwrap_err();
        assert!(err.contains("一个客户端目录都没有"), "{err}");
        let _ = std::fs::remove_dir_all(&paths.root);
    }
}
