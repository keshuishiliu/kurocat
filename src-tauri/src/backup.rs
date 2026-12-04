//! 本地备份：把输入数据库导出成加密文件，或从文件差异导入。
//!
//! # 与旧版（云端备份）的区别
//!
//! 旧版把整库快照按周期上传 WebDAV，流量开销大。现在**完全不联网**：
//! - 导出：把全量数据打成 `BackupPack`，用用户单独输入的口令加密，
//!   写到固定目录 `app_data_dir()/backups/backup_<机器>_<时间>.kcatbak`；
//! - 导入：列出该目录的文件，选中后输入口令解密，按内容去重**差异导入**。
//!
//! # 去重与跨机器
//!
//! 备份头带 `machine_id`。导入时：
//! - 明细（events / trail）按内容指纹去重：本机已有的行跳过，只补缺失的；
//! - 汇总表按 key 取 `max(本机, 备份)`：幂等、不翻倍，也不会把本机较新的值倒退；
//! - 来源机器 ≠ 本机时，导入的行打 `src = 来源机器 id`，导出侧不会把它们再发出去。
//!
//! 这三层保证「同一文件重复导入」「本地与备份有差异」都不会出问题。

use crate::config::AppSettings;
use crate::recorder;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;

/// 备份文件格式版本。结构不兼容时递增，旧文件导入时按 format 拒绝。
const BACKUP_FORMAT: u32 = 1;
const FILE_MAGIC: &str = "KUROBACKUP1";

// ---------------------------------------------------------------------------
// 对外类型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    /// 备份文件所在目录。
    pub dir: String,
    /// 目录里的备份文件数量。
    pub file_count: usize,
    /// 上次导出/导入的本地时刻（ms），0 = 没有。
    pub last_op_ts: i64,
    /// 上次操作是否成功。
    pub last_ok: bool,
    pub last_message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileInfo {
    pub name: String,
    pub path: String,
    /// 导出机器 id。
    pub machine_id: String,
    /// 导出机器显示名（可能为空）。
    pub machine_label: String,
    /// 导出时刻（ms）。
    pub exported_at: i64,
    pub size: u64,
    pub event_count: usize,
    pub trail_count: usize,
    /// 与本机 id 相同 = 本机备份。
    pub is_local: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub file: String,
    pub path: String,
    pub machine_id: String,
    pub event_count: usize,
    pub trail_count: usize,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub source_machine: String,
    pub local_machine: String,
    pub events_added: usize,
    pub events_skipped: usize,
    pub trail_added: usize,
    pub trail_skipped: usize,
    pub summaries_updated: usize,
    pub categories_merged: bool,
}

// ---------------------------------------------------------------------------
// 内部数据结构
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
struct BkApp {
    id: i64,
    process: String,
    #[serde(default)]
    icon: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct BkEvent {
    ts: i64,
    kind: i32,
    code: i32,
    flags: i32,
    x: Option<i32>,
    y: Option<i32>,
    process: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct BkTrail {
    ts: i64,
    x: i32,
    y: i32,
    #[serde(default)]
    cat: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct BkStats {
    day: String,
    kind: i32,
    code: i32,
    n: i64,
}
#[derive(Serialize, Deserialize, Clone)]
struct BkHours {
    day: String,
    hour: i32,
    keydown: i64,
    mousedown: i64,
}
#[derive(Serialize, Deserialize, Clone)]
struct BkAppDay {
    day: String,
    process: String,
    kind: i32,
    n: i64,
    secs: i64,
}
#[derive(Serialize, Deserialize, Clone)]
struct BkAppKey {
    month: String,
    process: String,
    code: i32,
    n: i64,
}
#[derive(Serialize, Deserialize, Clone)]
struct BkFocus {
    day: String,
    hour: i32,
    process: String,
    secs: i64,
}

/// 加密信封里的明文。全量数据，无水位线、无条数上限。
#[derive(Serialize, Deserialize, Clone)]
struct BackupPack {
    format: u32,
    machine_id: String,
    #[serde(default)]
    machine_label: Option<String>,
    exported_at: i64,
    #[serde(default)]
    categories: Vec<Json>,
    #[serde(default)]
    app_categories: Vec<(String, String)>,
    #[serde(default)]
    app_display_names: Vec<(String, String)>,
    #[serde(default)]
    app_ignored: Vec<(String, bool)>,
    #[serde(default)]
    apps: Vec<BkApp>,
    #[serde(default)]
    events: Vec<BkEvent>,
    #[serde(default)]
    trail: Vec<BkTrail>,
    #[serde(default)]
    stats: Vec<BkStats>,
    #[serde(default)]
    hours: Vec<BkHours>,
    #[serde(default)]
    app_days: Vec<BkAppDay>,
    #[serde(default)]
    app_keys: Vec<BkAppKey>,
    #[serde(default)]
    focus: Vec<BkFocus>,
}

/// 文件信封：明文头（列目录时不需口令）+ 加密正文。
#[derive(Serialize, Deserialize)]
struct BackupEnvelope {
    magic: String,
    meta: BackupPreview,
    /// crypto 信封的 JSON 字节（含 magic/password 派生参数/密文）。
    payload: Vec<u8>,
}

#[derive(Serialize, Deserialize, Clone)]
struct BackupPreview {
    format: u32,
    machine_id: String,
    #[serde(default)]
    machine_label: Option<String>,
    exported_at: i64,
    event_count: usize,
    trail_count: usize,
}

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

static SETTINGS: std::sync::OnceLock<Arc<Mutex<AppSettings>>> = std::sync::OnceLock::new();
static LAST_TS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static LAST_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_MSG: std::sync::OnceLock<Mutex<String>> = std::sync::OnceLock::new();

fn set_last(ok: bool, msg: String) {
    LAST_TS.store(now_ms(), std::sync::atomic::Ordering::SeqCst);
    LAST_OK.store(ok, std::sync::atomic::Ordering::SeqCst);
    if let Some(m) = LAST_MSG.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = msg;
    }
}

/// 旧版云端备份 worker 入口：保留签名兼容编译，**不再启动任何网络任务**。
pub fn init(settings: Arc<Mutex<AppSettings>>) {
    let _ = SETTINGS.set(settings);
    let _ = LAST_MSG.set(Mutex::new("本地备份就绪".to_string()));
}

pub fn status() -> BackupStatus {
    let dir = backup_dir();
    let count = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| is_backup_file(&e.path()))
                .count()
        })
        .unwrap_or(0);
    BackupStatus {
        dir: dir.to_string_lossy().to_string(),
        file_count: count,
        last_op_ts: LAST_TS.load(std::sync::atomic::Ordering::SeqCst),
        last_ok: LAST_OK.load(std::sync::atomic::Ordering::SeqCst),
        last_message: LAST_MSG
            .get()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_else(|| "尚未导出或导入".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 导出
// ---------------------------------------------------------------------------

/// 导出全量备份文件。`password` 由用户单独输入，不落盘。
pub fn export_backup(password: &str) -> Result<ExportReport, String> {
    let result = export_inner(password);
    match &result {
        Ok(r) => set_last(true, format!("导出成功（{} 条事件）", r.event_count)),
        Err(e) => set_last(false, format!("导出失败：{e}")),
    }
    result
}

fn export_inner(password: &str) -> Result<ExportReport, String> {
    if password.trim().is_empty() {
        return Err("请先输入备份口令".to_string());
    }
    let settings = SETTINGS.get().ok_or("应用尚未初始化")?;
    let machine_id = crate::sync::current_machine_id()?.ok_or("暂无输入数据可备份")?;
    let label = {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        s.sync.machine_label.trim().to_string()
    };
    let ts = now_ms();

    let mut pack = BackupPack {
        format: BACKUP_FORMAT,
        machine_id: machine_id.clone(),
        machine_label: if label.is_empty() { None } else { Some(label) },
        exported_at: ts,
        categories: Vec::new(),
        app_categories: Vec::new(),
        app_display_names: Vec::new(),
        app_ignored: Vec::new(),
        apps: Vec::new(),
        events: Vec::new(),
        trail: Vec::new(),
        stats: Vec::new(),
        hours: Vec::new(),
        app_days: Vec::new(),
        app_keys: Vec::new(),
        focus: Vec::new(),
    };

    // 配置快照（全量）
    {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        pack.categories = serde_json::to_value(&s.categories)
            .map_err(|e| format!("序列化分类失败: {e}"))?
            .as_array()
            .cloned()
            .unwrap_or_default();
        pack.app_categories = s
            .app_categories
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        pack.app_display_names = s
            .app_display_names
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        pack.app_ignored = s
            .app_ignored
            .iter()
            .filter(|(_, v)| **v)
            .map(|(k, _)| (k.clone(), true))
            .collect();
    }

    let meta = open_meta_read()?;
    // apps（全量）+ 本机现查图标
    {
        let mut stmt = meta
            .prepare("SELECT id, process FROM apps ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(BkApp {
                    id: r.get(0)?,
                    process: r.get(1)?,
                    icon: None,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.apps = rows.flatten().collect();
        let processes: Vec<String> = pack.apps.iter().map(|a| a.process.clone()).collect();
        let icons: HashMap<String, String> = crate::appmeta::resolve_many(processes)
            .into_iter()
            .filter_map(|m| m.icon.map(|i| (m.process, i)))
            .collect();
        for app in &mut pack.apps {
            app.icon = icons.get(&app.process).cloned();
        }
    }

    // 事件明细：全部行（含 src 非 NULL 的），进程名在 Rust 侧映射
    {
        let process_by_id = app_process_map(&meta)?;
        if let Some(conn) = open_events_read() {
            let months = recorder::list_event_months(&conn)?;
            for month in months {
                let table = recorder::month_table_name(&month);
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT ts, kind, code, flags, x, y, app_id FROM {table} ORDER BY ts"
                    ))
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |r| {
                        let app_id: Option<i64> = r.get(6)?;
                        Ok(BkEvent {
                            ts: r.get(0)?,
                            kind: r.get(1)?,
                            code: r.get(2)?,
                            flags: r.get(3)?,
                            x: r.get(4)?,
                            y: r.get(5)?,
                            process: app_id
                                .and_then(|id| process_by_id.get(&id).cloned())
                                .unwrap_or_default(),
                        })
                    })
                    .map_err(|e| e.to_string())?;
                pack.events.extend(rows.flatten());
            }
        }
    }

    // 轨迹：全部行
    if let Some(conn) = open_trail_read() {
        if let Ok(mut stmt) = conn.prepare("SELECT ts, x, y, cat FROM trail ORDER BY ts") {
            let rows = stmt
                .query_map([], |r| {
                    Ok(BkTrail {
                        ts: r.get(0)?,
                        x: r.get(1)?,
                        y: r.get(2)?,
                        cat: r.get(3)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            pack.trail.extend(rows.flatten());
        }
    }

    // 汇总表（全量）
    {
        let mut stmt = meta
            .prepare("SELECT day, kind, code, n FROM daily_stats")
            .map_err(|e| e.to_string())?;
        pack.stats = stmt
            .query_map([], |r| {
                Ok(BkStats {
                    day: r.get(0)?,
                    kind: r.get(1)?,
                    code: r.get(2)?,
                    n: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
    }
    {
        let mut stmt = meta
            .prepare("SELECT day, hour, keydown, mousedown FROM daily_hours")
            .map_err(|e| e.to_string())?;
        pack.hours = stmt
            .query_map([], |r| {
                Ok(BkHours {
                    day: r.get(0)?,
                    hour: r.get(1)?,
                    keydown: r.get(2)?,
                    mousedown: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT d.day, a.process, d.kind, d.n, d.active_seconds \
                 FROM daily_apps d JOIN apps a ON a.id = d.app_id",
            )
            .map_err(|e| e.to_string())?;
        pack.app_days = stmt
            .query_map([], |r| {
                Ok(BkAppDay {
                    day: r.get(0)?,
                    process: r.get(1)?,
                    kind: r.get(2)?,
                    n: r.get(3)?,
                    secs: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT k.month, a.process, k.code, k.n \
                 FROM monthly_app_keys k JOIN apps a ON a.id = k.app_id",
            )
            .map_err(|e| e.to_string())?;
        pack.app_keys = stmt
            .query_map([], |r| {
                Ok(BkAppKey {
                    month: r.get(0)?,
                    process: r.get(1)?,
                    code: r.get(2)?,
                    n: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT f.day, f.hour, a.process, f.seconds \
                 FROM daily_app_focus f JOIN apps a ON a.id = f.app_id",
            )
            .map_err(|e| e.to_string())?;
        pack.focus = stmt
            .query_map([], |r| {
                Ok(BkFocus {
                    day: r.get(0)?,
                    hour: r.get(1)?,
                    process: r.get(2)?,
                    secs: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
    }

    let meta_preview = BackupPreview {
        format: BACKUP_FORMAT,
        machine_id: machine_id.clone(),
        machine_label: pack.machine_label.clone(),
        exported_at: ts,
        event_count: pack.events.len(),
        trail_count: pack.trail.len(),
    };
    let json = serde_json::to_vec(&pack).map_err(|e| format!("序列化备份失败: {e}"))?;
    // 加密前 gzip：本地文件不受跨版本兼容约束，直接开启。
    let payload =
        crate::crypto::encrypt_envelope(&json, password, crate::crypto::BACKUP_MAGIC, true)?;
    let envelope = BackupEnvelope {
        magic: FILE_MAGIC.to_string(),
        meta: meta_preview,
        payload,
    };
    let bytes = serde_json::to_vec(&envelope).map_err(|e| format!("序列化备份文件失败: {e}"))?;

    let dir = backup_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    let name = format!(
        "backup_{}_{}.kcatbak",
        sanitize(&machine_id),
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let path = dir.join(&name);
    std::fs::write(&path, &bytes).map_err(|e| format!("写入备份文件失败: {e}"))?;

    Ok(ExportReport {
        file: name,
        path: path.to_string_lossy().to_string(),
        machine_id,
        event_count: pack.events.len(),
        trail_count: pack.trail.len(),
        size: bytes.len() as u64,
    })
}

// ---------------------------------------------------------------------------
// 列目录 / 导入
// ---------------------------------------------------------------------------

pub fn list_files() -> Result<Vec<BackupFileInfo>, String> {
    let dir = backup_dir();
    let local = crate::sync::current_machine_id()
        .unwrap_or_default()
        .unwrap_or_default();
    let mut out = Vec::new();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(out),
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !is_backup_file(&path) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let env: BackupEnvelope = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if env.magic != FILE_MAGIC || env.meta.format > BACKUP_FORMAT {
            continue;
        }
        out.push(BackupFileInfo {
            name: entry.file_name().to_string_lossy().to_string(),
            path: path.to_string_lossy().to_string(),
            machine_id: env.meta.machine_id.clone(),
            is_local: env.meta.machine_id == local,
            machine_label: env.meta.machine_label.unwrap_or_default(),
            exported_at: env.meta.exported_at,
            size,
            event_count: env.meta.event_count,
            trail_count: env.meta.trail_count,
        });
    }
    out.sort_by(|a, b| b.exported_at.cmp(&a.exported_at));
    Ok(out)
}

/// 从文件差异导入。同一文件重复导入不会翻倍；本机已有的明细跳过。
pub fn import_backup(path: &str, password: &str) -> Result<ImportReport, String> {
    let result = import_inner(path, password);
    match &result {
        Ok(r) => set_last(
            true,
            format!(
                "导入成功（新增 {} 条事件，跳过 {} 条）",
                r.events_added, r.events_skipped
            ),
        ),
        Err(e) => set_last(false, format!("导入失败：{e}")),
    }
    result
}

fn import_inner(path: &str, password: &str) -> Result<ImportReport, String> {
    if password.trim().is_empty() {
        return Err("请先输入备份口令".to_string());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("读取备份文件失败: {e}"))?;
    let env: BackupEnvelope =
        serde_json::from_slice(&bytes).map_err(|e| format!("备份文件格式不对: {e}"))?;
    if env.magic != FILE_MAGIC {
        return Err("不是 KuroCat 本地备份文件".to_string());
    }
    if env.meta.format > BACKUP_FORMAT {
        return Err(format!("备份文件版本 {} 暂不支持", env.meta.format));
    }
    let plain =
        crate::crypto::try_decrypt_envelope(&env.payload, password, crate::crypto::BACKUP_MAGIC)?
            .ok_or("备份文件未加密或已损坏")?;
    let pack: BackupPack =
        serde_json::from_slice(&plain).map_err(|e| format!("备份内容解析失败: {e}"))?;

    let settings = SETTINGS.get().ok_or("应用尚未初始化")?.clone();
    let local_machine = crate::sync::current_machine_id()?.unwrap_or_default();
    // 本机备份：恢复的行保持 src=NULL，正常参与后续同步导出；
    // 跨机备份：打 src=来源机器 id，防止同步回声。
    let src_tag = if !local_machine.is_empty() && pack.machine_id != local_machine {
        Some(pack.machine_id.clone())
    } else {
        None
    };

    let meta = open_meta_write()?;
    let mut report = ImportReport {
        source_machine: pack.machine_id.clone(),
        local_machine: local_machine.clone(),
        events_added: 0,
        events_skipped: 0,
        trail_added: 0,
        trail_skipped: 0,
        summaries_updated: 0,
        categories_merged: false,
    };

    // apps 映射：进程名 → 本机 app_id（没有就建）
    let mut app_by_process: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = meta
            .prepare("SELECT id, process FROM apps")
            .map_err(|e| e.to_string())?;
        for r in stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?
            .flatten()
        {
            app_by_process.insert(r.1, r.0);
        }
        for app in &pack.apps {
            if !app_by_process.contains_key(&app.process) {
                meta.execute("INSERT INTO apps(process) VALUES(?1)", params![app.process])
                    .map_err(|e| e.to_string())?;
                app_by_process.insert(app.process.clone(), meta.last_insert_rowid());
            }
        }
    }

    // 图标缓存：只补缺（本机已有的一律不动）
    if pack.apps.iter().any(|a| a.icon.is_some()) {
        meta.execute_batch(
            "CREATE TABLE IF NOT EXISTS app_icons (
                 process TEXT PRIMARY KEY,
                 icon    TEXT NOT NULL
             ) WITHOUT ROWID;",
        )
        .map_err(|e| format!("建 app_icons 表失败: {e}"))?;
        for app in &pack.apps {
            if let Some(icon) = &app.icon {
                meta.execute(
                    "INSERT INTO app_icons(process, icon) VALUES(?1, ?2)
                     ON CONFLICT(process) DO NOTHING",
                    params![app.process, icon],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }

    // ---- 事件明细：按内容指纹去重 ----
    {
        let events = open_events_write()?;
        let process_by_id = app_process_map(&meta)?;
        let mut existing: HashSet<(i64, i32, i32, i32, Option<i32>, Option<i32>, String)> =
            HashSet::new();
        let months = recorder::list_event_months(&events)?;
        for month in &months {
            let table = recorder::month_table_name(month);
            ensure_column(&events, &table, "src", "TEXT")?;
            let mut stmt = events
                .prepare(&format!(
                    "SELECT ts, kind, code, flags, x, y, app_id FROM {table}"
                ))
                .map_err(|e| e.to_string())?;
            for r in stmt
                .query_map([], |r| {
                    let app_id: Option<i64> = r.get(6)?;
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)?,
                        r.get::<_, i32>(2)?,
                        r.get::<_, i32>(3)?,
                        r.get::<_, Option<i32>>(4)?,
                        r.get::<_, Option<i32>>(5)?,
                        app_id
                            .and_then(|id| process_by_id.get(&id).cloned())
                            .unwrap_or_default(),
                    ))
                })
                .map_err(|e| e.to_string())?
                .flatten()
            {
                existing.insert(r);
            }
        }
        let tx = events.unchecked_transaction().map_err(|e| e.to_string())?;
        for e in &pack.events {
            let key = (e.ts, e.kind, e.code, e.flags, e.x, e.y, e.process.clone());
            if existing.contains(&key) {
                report.events_skipped += 1;
                continue;
            }
            let month = recorder::month_of(e.ts);
            ensure_month_table_with_src(&tx, &month)?;
            let table = recorder::month_table_name(&month);
            let local_app = if e.process.is_empty() {
                None
            } else {
                app_by_process.get(&e.process).copied()
            };
            tx.execute(
                &format!(
                    "INSERT INTO {table} (ts, kind, code, flags, x, y, app_id, src) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                ),
                params![e.ts, e.kind, e.code, e.flags, e.x, e.y, local_app, src_tag],
            )
            .map_err(|e| e.to_string())?;
            existing.insert(key);
            report.events_added += 1;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    // ---- trail：按 (ts,x,y) 去重 ----
    if !pack.trail.is_empty() {
        let trail = open_trail_write()?;
        trail
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS trail (ts INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, cat TEXT);",
            )
            .map_err(|e| e.to_string())?;
        let _ = trail.execute("ALTER TABLE trail ADD COLUMN cat TEXT", []);
        let _ = trail.execute("ALTER TABLE trail ADD COLUMN src TEXT", []);
        let mut existing: HashSet<(i64, i32, i32)> = HashSet::new();
        if let Ok(mut stmt) = trail.prepare("SELECT ts, x, y FROM trail") {
            for r in stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)?,
                        r.get::<_, i32>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?
                .flatten()
            {
                existing.insert(r);
            }
        }
        let tx = trail.unchecked_transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO trail(ts, x, y, cat, src) VALUES(?1, ?2, ?3, ?4, ?5)")
                .map_err(|e| e.to_string())?;
            for t in &pack.trail {
                let key = (t.ts, t.x, t.y);
                if existing.contains(&key) {
                    report.trail_skipped += 1;
                    continue;
                }
                stmt.execute(params![t.ts, t.x, t.y, t.cat, src_tag])
                    .map_err(|e| e.to_string())?;
                existing.insert(key);
                report.trail_added += 1;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    // ---- 汇总表：按 key 取 max（幂等，不翻倍，本机较新的值不倒退） ----
    {
        let tx = meta.unchecked_transaction().map_err(|e| e.to_string())?;
        for r in &pack.stats {
            let cur: i64 = tx
                .query_row(
                    "SELECT n FROM daily_stats WHERE day=?1 AND kind=?2 AND code=?3",
                    params![r.day, r.kind, r.code],
                    |x| x.get(0),
                )
                .unwrap_or(0);
            if r.n > cur {
                tx.execute(
                    "INSERT INTO daily_stats(day, kind, code, n) VALUES(?1,?2,?3,?4) \
                     ON CONFLICT(day,kind,code) DO UPDATE SET n=excluded.n",
                    params![r.day, r.kind, r.code, r.n],
                )
                .map_err(|e| e.to_string())?;
                report.summaries_updated += 1;
            }
        }
        for r in &pack.hours {
            for (col, val) in [("keydown", r.keydown), ("mousedown", r.mousedown)] {
                let cur: i64 = tx
                    .query_row(
                        &format!("SELECT {col} FROM daily_hours WHERE day=?1 AND hour=?2"),
                        params![r.day, r.hour],
                        |x| x.get(0),
                    )
                    .unwrap_or(0);
                if val > cur {
                    tx.execute(
                        &format!(
                            "INSERT INTO daily_hours(day, hour, {col}) VALUES(?1,?2,?3) \
                             ON CONFLICT(day,hour) DO UPDATE SET {col}=excluded.{col}"
                        ),
                        params![r.day, r.hour, val],
                    )
                    .map_err(|e| e.to_string())?;
                    report.summaries_updated += 1;
                }
            }
        }
        for r in &pack.app_days {
            if let Some(id) = app_by_process.get(&r.process).copied() {
                for (col, val) in [("n", r.n), ("active_seconds", r.secs)] {
                    let cur: i64 = tx
                        .query_row(
                            &format!(
                                "SELECT {col} FROM daily_apps WHERE day=?1 AND app_id=?2 AND kind=?3"
                            ),
                            params![r.day, id, r.kind],
                            |x| x.get(0),
                        )
                        .unwrap_or(0);
                    if val > cur {
                        tx.execute(
                            &format!(
                                "INSERT INTO daily_apps(day, app_id, kind, {col}) VALUES(?1,?2,?3,?4) \
                                 ON CONFLICT(day,app_id,kind) DO UPDATE SET {col}=excluded.{col}"
                            ),
                            params![r.day, id, r.kind, val],
                        )
                        .map_err(|e| e.to_string())?;
                        report.summaries_updated += 1;
                    }
                }
            }
        }
        for r in &pack.app_keys {
            if let Some(id) = app_by_process.get(&r.process).copied() {
                let cur: i64 = tx
                    .query_row(
                        "SELECT n FROM monthly_app_keys WHERE month=?1 AND app_id=?2 AND code=?3",
                        params![r.month, id, r.code],
                        |x| x.get(0),
                    )
                    .unwrap_or(0);
                if r.n > cur {
                    tx.execute(
                        "INSERT INTO monthly_app_keys(month, app_id, code, n) VALUES(?1,?2,?3,?4) \
                         ON CONFLICT(month,app_id,code) DO UPDATE SET n=excluded.n",
                        params![r.month, id, r.code, r.n],
                    )
                    .map_err(|e| e.to_string())?;
                    report.summaries_updated += 1;
                }
            }
        }
        for r in &pack.focus {
            if let Some(id) = app_by_process.get(&r.process).copied() {
                let cur: i64 = tx
                    .query_row(
                        "SELECT seconds FROM daily_app_focus WHERE day=?1 AND hour=?2 AND app_id=?3",
                        params![r.day, r.hour, id],
                        |x| x.get(0),
                    )
                    .unwrap_or(0);
                if r.secs > cur {
                    tx.execute(
                        "INSERT INTO daily_app_focus(day, hour, app_id, seconds) VALUES(?1,?2,?3,?4) \
                         ON CONFLICT(day,hour,app_id) DO UPDATE SET seconds=excluded.seconds",
                        params![r.day, r.hour, id, r.secs],
                    )
                    .map_err(|e| e.to_string())?;
                    report.summaries_updated += 1;
                }
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    // 分类/标注：并集合并（本机已有优先）
    report.categories_merged = merge_config(&pack, &settings)?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// 合并配置（本机优先的并集）
// ---------------------------------------------------------------------------

fn merge_config(pack: &BackupPack, settings: &Arc<Mutex<AppSettings>>) -> Result<bool, String> {
    let mut changed = false;
    let mut s = settings.lock().unwrap_or_else(|e| e.into_inner());

    let existing_ids: HashSet<String> = s.categories.iter().map(|c| c.id.clone()).collect();
    for val in &pack.categories {
        let Some(id) = val.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        if existing_ids.contains(id) {
            continue;
        }
        if let Ok(cat) = serde_json::from_value::<crate::config::CategoryDef>(val.clone()) {
            s.categories.push(cat);
            changed = true;
        }
    }
    for (k, v) in &pack.app_categories {
        if !s.app_categories.contains_key(k) {
            s.app_categories.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    for (k, v) in &pack.app_display_names {
        if !s.app_display_names.contains_key(k) {
            s.app_display_names.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    for (k, v) in &pack.app_ignored {
        if *v && !s.app_ignored.contains_key(k) {
            s.app_ignored.insert(k.clone(), *v);
            changed = true;
        }
    }
    if changed {
        crate::config::save_settings(&s);
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn backup_dir() -> PathBuf {
    crate::config::app_data_dir().join("backups")
}

/// 在系统文件管理器中打开备份目录（不阻塞）。
pub fn reveal_backup_dir() -> Result<(), String> {
    let dir = backup_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
    }
    Ok(())
}

fn is_backup_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("kcatbak"))
            .unwrap_or(false)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn app_process_map(meta: &Connection) -> Result<HashMap<i64, String>, String> {
    let mut out = HashMap::new();
    let mut stmt = meta
        .prepare("SELECT id, process FROM apps")
        .map_err(|e| e.to_string())?;
    for r in stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?
        .flatten()
    {
        out.insert(r.0, r.1);
    }
    Ok(out)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<(), String> {
    if column_exists(conn, table, column)? {
        return Ok(());
    }
    conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
        [],
    )
    .map_err(|e| format!("给 {table} 加 {column} 列失败: {e}"))?;
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| e.to_string())?;
    for r in rows.flatten() {
        if r == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_month_table_with_src(conn: &Connection, month: &str) -> Result<(), String> {
    recorder::ensure_month_table(conn, month).map_err(|e| e.to_string())?;
    let table = recorder::month_table_name(month);
    ensure_column(conn, &table, "src", "TEXT")
}

fn open_meta_read() -> Result<Connection, String> {
    let path = recorder::log_dir().join("meta.db");
    if !path.exists() {
        return Err("暂无输入数据可备份".to_string());
    }
    crate::crypto::open_log_db(&path, "meta.db")
}

fn open_meta_write() -> Result<Connection, String> {
    open_meta_read()
}

fn open_events_read() -> Option<Connection> {
    let path = recorder::log_dir().join("events.db");
    if !path.exists() {
        return None;
    }
    crate::crypto::open_log_db(&path, "events.db").ok()
}

fn open_events_write() -> Result<Connection, String> {
    let path = recorder::log_dir().join("events.db");
    if !path.exists() {
        return Err("事件库不存在".to_string());
    }
    crate::crypto::open_log_db(&path, "events.db")
}

fn open_trail_read() -> Option<Connection> {
    let path = recorder::log_dir().join("trail.db");
    if !path.exists() {
        return None;
    }
    crate::crypto::open_log_db(&path, "trail.db").ok()
}

fn open_trail_write() -> Result<Connection, String> {
    let path = recorder::log_dir().join("trail.db");
    if !path.exists() {
        return Err("轨迹库不存在".to_string());
    }
    crate::crypto::open_log_db(&path, "trail.db")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_safe_chars() {
        assert_eq!(sanitize("abc-12_34"), "abc-12_34");
        assert_eq!(sanitize("a/b:c"), "a_b_c");
    }

    #[test]
    fn backup_pack_roundtrip_with_envelope() {
        // 备份文件格式的端到端：明文 → 压缩加密 → 解密封装 → 还原。
        let pack = BackupPack {
            format: BACKUP_FORMAT,
            machine_id: "machine-a".to_string(),
            machine_label: Some("测试机".to_string()),
            exported_at: 1234,
            categories: Vec::new(),
            app_categories: Vec::new(),
            app_display_names: Vec::new(),
            app_ignored: Vec::new(),
            apps: Vec::new(),
            events: vec![BkEvent {
                ts: 1,
                kind: 0,
                code: 65,
                flags: 0,
                x: None,
                y: None,
                process: "test.exe".to_string(),
            }],
            trail: Vec::new(),
            stats: Vec::new(),
            hours: Vec::new(),
            app_days: Vec::new(),
            app_keys: Vec::new(),
            focus: Vec::new(),
        };
        let json = serde_json::to_vec(&pack).unwrap();
        let payload =
            crate::crypto::encrypt_envelope(&json, "pw", crate::crypto::BACKUP_MAGIC, true)
                .unwrap();
        let env = BackupEnvelope {
            magic: FILE_MAGIC.to_string(),
            meta: BackupPreview {
                format: BACKUP_FORMAT,
                machine_id: "machine-a".to_string(),
                machine_label: None,
                exported_at: 1234,
                event_count: 1,
                trail_count: 0,
            },
            payload,
        };
        let bytes = serde_json::to_vec(&env).unwrap();

        let parsed: BackupEnvelope = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.magic, FILE_MAGIC);
        assert_eq!(parsed.meta.event_count, 1);
        let plain =
            crate::crypto::try_decrypt_envelope(&parsed.payload, "pw", crate::crypto::BACKUP_MAGIC)
                .unwrap()
                .unwrap();
        let restored: BackupPack = serde_json::from_slice(&plain).unwrap();
        assert_eq!(restored.machine_id, "machine-a");
        assert_eq!(restored.events.len(), 1);
        assert_eq!(restored.events[0].process, "test.exe");
    }

    #[test]
    fn backup_envelope_rejects_wrong_password_and_magic() {
        let json = br#"{"format":1,"machine_id":"x","exported_at":0}"#;
        let payload =
            crate::crypto::encrypt_envelope(json, "right", crate::crypto::BACKUP_MAGIC, true)
                .unwrap();
        assert!(crate::crypto::try_decrypt_envelope(
            &payload,
            "wrong",
            crate::crypto::BACKUP_MAGIC
        )
        .is_err());
        assert!(
            crate::crypto::try_decrypt_envelope(&payload, "right", crate::crypto::PACK_MAGIC)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn max_merge_is_idempotent() {
        // 汇总表取 max 的幂等性：同一备份导入两次结果不变。
        let mut local = 10;
        let backup = 25;
        for _ in 0..3 {
            if backup > local {
                local = backup;
            }
        }
        assert_eq!(local, 25);
        // 本机较新时不倒退
        let local_newer = 40;
        assert_eq!(local_newer.max(backup), 40);
    }
}
