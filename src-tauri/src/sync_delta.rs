//! 同步优化（开关化，默认全关）：
//!
//! 1. **图标独立目录**：`KuroCatSync/Icons/<hash>.bin`，按 hash 判断新增/变更才上传；
//!    收端按 `(updated_at, machine_id)` 取更新的那个（"哪个新用哪个"）。
//! 2. **按机器配置**：`KuroCatSync/<machine_id>/config.json`，配置 hash 没变就不上传；
//!    收端只在 hash 变了才合并，避免每个包重复带全量分类/标注。
//!
//! 两项都必须两端都升级到支持本模块的版本后才打开开关——旧客户端不认识
//! 独立目录，会把「不带图标/配置的包」照单全收，但不会因此丢明细数据。

use crate::config::AppSettings;
use crate::sync::Dav;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

const ICONS_DIR: &str = "Icons";
const CONFIG_FILE: &str = "config.json";

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_file_name_is_stable_and_sanitized() {
        let a = icon_file_name("chrome.exe");
        let b = icon_file_name("chrome.exe");
        assert_eq!(a, b);
        assert!(a.ends_with(".json"));
        let stem = a.trim_end_matches(".json");
        assert_eq!(stem.len(), 12);
        assert!(stem.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, icon_file_name("firefox.exe"));
    }

    #[test]
    fn config_hash_is_stable_and_content_sensitive() {
        let mut s = AppSettings::default();
        let a = config_from_settings(&s).unwrap();
        let b = config_from_settings(&s).unwrap();
        assert_eq!(a.hash, b.hash);
        s.app_categories
            .insert("a.exe".to_string(), "game".to_string());
        let c = config_from_settings(&s).unwrap();
        assert_ne!(a.hash, c.hash);
    }

    #[test]
    fn icon_file_envelope_roundtrip() {
        let f = IconFile {
            process: "chrome.exe".to_string(),
            icon: "data:image/x-icon;base64,AAAA".to_string(),
            updated_at: 1234,
            machine_id: "m1".to_string(),
        };
        let json = serde_json::to_vec(&f).unwrap();
        let payload =
            crate::crypto::encrypt_envelope(&json, "pw", crate::crypto::PACK_MAGIC, true).unwrap();
        let plain = crate::crypto::try_decrypt_envelope(&payload, "pw", crate::crypto::PACK_MAGIC)
            .unwrap()
            .unwrap();
        let restored: IconFile = serde_json::from_slice(&plain).unwrap();
        assert_eq!(restored.process, "chrome.exe");
        assert_eq!(restored.updated_at, 1234);
    }
}

// ---------------------------------------------------------------------------
// 图标独立目录
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
struct IconFile {
    process: String,
    /// `data:image/...;base64,...`
    icon: String,
    /// 该图标在本机的最后变更时刻（ms）。
    updated_at: i64,
    /// 最后改动它的机器，用于同时间戳时决胜。
    machine_id: String,
}

/// 文件名取进程名 sha256 前 12 位，避免路径里的非法字符。
fn icon_file_name(process: &str) -> String {
    use sha2::Digest as _;
    let d = sha2::Sha256::digest(process.as_bytes());
    format!(
        "{}.json",
        d.iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

/// 上传发生变化的图标。返回 (新增/修改数, 跳过数)。
///
/// 判据：本机 `icon_state.updated_at` 大于云端文件的 `updated_at`，或云端不存在。
/// 用云端文件里的 process 名确认没有 hash 碰撞。
pub fn upload_changed_icons(
    dav: &Dav,
    meta: &Connection,
    machine_id: &str,
    password: &str,
    processes: &[String],
) -> Result<(usize, usize), String> {
    if processes.is_empty() {
        return Ok((0, 0));
    }
    dav.ensure_dir(&format!("{}/{}", crate::sync::DAV_ROOT, ICONS_DIR))?;
    let base = format!("{}/{}", crate::sync::DAV_ROOT, ICONS_DIR);
    let mut added = 0;
    let mut skipped = 0;

    for process in processes {
        // 本机没有版本记录（图标现查失败）就不上传——云端可能已有更好的
        let Some((local_hash, local_ts)) = crate::appmeta::icon_state(meta, process) else {
            skipped += 1;
            continue;
        };
        let Some(icon) = crate::appmeta::cached_icon(meta, process) else {
            skipped += 1;
            continue;
        };
        // 本机 hash 变了但 timestamp 还没更新，说明内容对不上，以 hash 为准
        if crate::appmeta::icon_hash(&icon) != local_hash {
            skipped += 1;
            continue;
        }

        let path = format!("{}/{}", base, icon_file_name(process));
        let remote: Option<IconFile> = match dav.get(&path) {
            Ok(bytes) => match crate::crypto::try_decrypt_envelope(
                &bytes,
                password,
                crate::crypto::PACK_MAGIC,
            ) {
                Ok(Some(plain)) => serde_json::from_slice(&plain).ok(),
                _ => None,
            },
            Err(_) => None,
        };
        let should_upload = match &remote {
            None => true,
            Some(r) => {
                r.process == *process
                    && (local_ts > r.updated_at
                        || (local_ts == r.updated_at && machine_id > r.machine_id.as_str()))
            }
        };
        if !should_upload {
            skipped += 1;
            continue;
        }
        let file = IconFile {
            process: process.clone(),
            icon,
            updated_at: local_ts,
            machine_id: machine_id.to_string(),
        };
        let json = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
        // 图标 base64 压缩收益极高，这里固定压缩；旧客户端根本不读这个目录。
        let payload =
            crate::crypto::encrypt_envelope(&json, password, crate::crypto::PACK_MAGIC, true)?;
        dav.put(&path, payload)?;
        added += 1;
    }
    Ok((added, skipped))
}

/// 从云端图标目录拉取「更新」的图标。返回 (更新数, 跳过数)。
pub fn download_newer_icons(
    dav: &Dav,
    meta: &Connection,
    password: &str,
    processes: &[String],
) -> Result<(usize, usize), String> {
    if processes.is_empty() {
        return Ok((0, 0));
    }
    let base = format!("{}/{}", crate::sync::DAV_ROOT, ICONS_DIR);
    let entries = match dav.list(&base) {
        Ok(v) => v,
        Err(_) => return Ok((0, 0)), // 目录不存在 = 对端还没升级，正常
    };
    let mut updated = 0;
    let mut skipped = 0;
    for e in entries {
        if e.is_dir || !e.name.ends_with(".json") {
            continue;
        }
        let bytes = match dav.get(&format!("{base}/{}", e.name)) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let plain = match crate::crypto::try_decrypt_envelope(
            &bytes,
            password,
            crate::crypto::PACK_MAGIC,
        ) {
            Ok(Some(p)) => p,
            _ => continue,
        };
        let file: IconFile = match serde_json::from_slice(&plain) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if !processes.iter().any(|p| p == &file.process) {
            skipped += 1;
            continue;
        }
        // 文件名必须是该进程对应的 hash 名，防伪造/碰撞
        if icon_file_name(&file.process) != e.name {
            continue;
        }
        let take = match crate::appmeta::icon_state(meta, &file.process) {
            None => true,
            Some((_, local_ts)) => {
                file.updated_at > local_ts
                    || (file.updated_at == local_ts
                        && !crate::appmeta::is_local_machine(&file.machine_id))
            }
        };
        if !take {
            skipped += 1;
            continue;
        }
        crate::appmeta::set_icon_with_state(meta, &file.process, &file.icon, file.updated_at)?;
        updated += 1;
    }
    Ok((updated, skipped))
}

// ---------------------------------------------------------------------------
// 按机器配置
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
struct ConfigFile {
    hash: String,
    categories: Vec<serde_json::Value>,
    app_categories: Vec<(String, String)>,
    app_display_names: Vec<(String, String)>,
    app_ignored: Vec<(String, bool)>,
}

fn config_from_settings(s: &AppSettings) -> Result<ConfigFile, String> {
    let categories = serde_json::to_value(&s.categories)
        .map_err(|e| e.to_string())?
        .as_array()
        .cloned()
        .unwrap_or_default();
    let content = serde_json::json!({
        "categories": categories,
        "appCategories": s.app_categories,
        "appDisplayNames": s.app_display_names,
        "appIgnored": s.app_ignored,
    });
    let raw = serde_json::to_vec(&content).map_err(|e| e.to_string())?;
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(&raw);
    Ok(ConfigFile {
        hash: digest.iter().map(|b| format!("{b:02x}")).collect(),
        categories,
        app_categories: s
            .app_categories
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        app_display_names: s
            .app_display_names
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        app_ignored: s
            .app_ignored
            .iter()
            .filter(|(_, v)| **v)
            .map(|(k, _)| (k.clone(), true))
            .collect(),
    })
}

/// 配置没变化就不上传。返回 true = 已上传。
pub fn upload_config_if_changed(
    dav: &Dav,
    settings: &Arc<Mutex<AppSettings>>,
    machine_id: &str,
    password: &str,
    meta: &Connection,
) -> Result<bool, String> {
    let cfg = {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        config_from_settings(&s)?
    };
    let key = "config_hash";
    let last = crate::sync::get_state(meta, key).unwrap_or_default();
    if last == cfg.hash {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(&cfg).map_err(|e| e.to_string())?;
    let payload =
        crate::crypto::encrypt_envelope(&bytes, password, crate::crypto::PACK_MAGIC, true)?;
    dav.ensure_dir(&format!("{}/{}", crate::sync::DAV_ROOT, machine_id))?;
    dav.put(
        &format!("{}/{}/{CONFIG_FILE}", crate::sync::DAV_ROOT, machine_id),
        payload,
    )?;
    crate::sync::set_state(meta, key, &cfg.hash)?;
    Ok(true)
}

/// 对端配置 hash 变了才拉取并合并。返回是否合并了配置。
pub fn download_config_if_changed(
    dav: &Dav,
    settings: &Arc<Mutex<AppSettings>>,
    src: &str,
    password: &str,
    meta: &Connection,
) -> Result<bool, String> {
    let path = format!("{}/{}/{CONFIG_FILE}", crate::sync::DAV_ROOT, src);
    let bytes = match dav.get(&path) {
        Ok(b) => b,
        Err(_) => return Ok(false), // 对端没开这个开关，正常
    };
    let plain =
        match crate::crypto::try_decrypt_envelope(&bytes, password, crate::crypto::PACK_MAGIC) {
            Ok(Some(p)) => p,
            _ => return Ok(false),
        };
    let cfg: ConfigFile = match serde_json::from_slice(&plain) {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    let key = format!("config_hash|{src}");
    if crate::sync::get_state(meta, &key).unwrap_or_default() == cfg.hash {
        return Ok(false);
    }
    // 复用现有合并逻辑（本机已有优先）
    let merged = crate::sync::merge_config_parts(
        cfg.categories,
        cfg.app_categories,
        cfg.app_display_names,
        cfg.app_ignored,
        settings,
    )?;
    crate::sync::set_state(meta, &key, &cfg.hash)?;
    Ok(merged)
}
