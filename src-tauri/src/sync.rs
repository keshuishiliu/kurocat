//! 数据同步 —— 把本机的输入统计经 WebDAV 网盘与另一台（或 N 台）KuroCat 互相合并。
//!
//! # 总体架构
//!
//! 每台机器继续写自己的本地库（events.db / meta.db / trail.db），同步只做两件事：
//!
//! 1. **导出**：把「上次导出之后的新数据」打成一个 JSON 合并包，PUT 到网盘上
//!    自己名下（`KuroCatSync/<machine_id>/`）；
//! 2. **导入**：列出网盘上其它机器名下的合并包，凡是没导入过的下载回来，
//!    按主键累加合并进本地库，然后登记包名——同一个包绝不二次导入。
//!
//! 两台机器**不需要同时在线**：包放在网盘上等对端来取。也不需要桌面云盘客户端，
//! 应用直接说 WebDAV 协议（坚果云在「安全选项 → 第三方应用管理」生成应用密码）。
//!
//! # 触发时机（除手动外，全部要求「自动同步」开关打开）
//!
//! - 应用启动后立即一次；正常退出前再尝试一次（失败不阻塞退出，下次启动补上）；
//! - 之后按设置里的周期（15/30/60 分钟）定时执行；
//! - 统计窗口「立即同步」按钮随时手动触发（只要求配置完整）。
//!
//! # 幂等与防重复计数（三层）
//!
//! 1. `imported_packs` 登记表：同一个（来源机器，包名）只导入一次；
//! 2. 导入水位线：事件/轨迹按 `ts > 水位线` 过滤，与来源包的 `export_ts` 对齐；
//! 3. `merge_state` 差值合并：汇总表每次只应用「本次值 − 上次值」的差，
//!    就算登记表整个丢了、同一个包被重放，计数也不会翻倍。
//!
//! # 回声抑制（src 列）
//!
//! 导入进来的行如果被本机再导出，就会在两台机器之间无限反弹。所以明细表
//! （events 月表与 trail）带一个 `src` 列：本机记录的行 `src` 为 NULL，
//! 导入的行 `src` = 来源机器 id。导出只带 `src IS NULL` 的行。
//! `src` 列由本模块按需 `ALTER TABLE` 补齐，recorder 的 INSERT 不写它，
//! 默认就是 NULL，两边的写入互不干扰。
//!
//! # 应用身份与分类
//!
//! 数据库里只有进程名（`chrome.exe`），没有路径——路径对另一台机器无意义，
//! 而且后装的软件天然能接上历史数据（按 process 匹配同一行）。合并包带对方的
//! `apps` 表，导入时按进程名映射成本机 `app_id`；本机没有的进程新建一行。
//!
//! 分类随包同步，合并规则（用户钦定）：**本机已有的映射一律不动，本机未分类
//! 的进程采用对方的映射**；映射指向的分类本机没有时自动补进分类列表。
//! 自定义显示名（app_display_names）与忽略名单（app_ignored）走同一套规则。
//! 纯并集合并，天然幂等。
//!
//! # 线程纪律
//!
//! 单个 worker 线程贯穿应用生命周期；所有 SQLite 连接**按次开关**（每次同步
//! 现开现关），绝不长持句柄——「清空全部记录」删目录时不会被卡住。手动同步、
//! 定时同步、退出同步共用一把互斥锁，绝不并发写库。

use crate::config::{normalize_app_categories, normalize_categories, AppSettings, SyncSettings};
use crate::recorder;
use chrono::NaiveDate;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// WebDAV 上的根目录名。所有机器共用，子目录按 machine_id 隔离。
pub(crate) const DAV_ROOT: &str = "KuroCatSync";
/// 合并包格式版本。结构不兼容时递增，旧包导入时按 format 拒绝。
/// 合并包格式版本。
///
/// v1 → v2（v4.15.3）：v1 的汇总表导出**没有剔除导入贡献**（回声 bug），
/// 甲导入乙的数据后导出时会连乙的一起发回去，乙再导入就翻倍滚雪球。
/// v2 导出时按 merge_state.applied 剔除；导入侧拒收 v1 包并直接登记跳过。
const PACK_FORMAT: u32 = 2;
/// 单包事件明细上限。超出部分留给下一个包（水位线按实际导出的最大 ts 推进）。
const PACK_MAX_EVENTS: usize = 200_000;
/// 单包轨迹采样点上限。
const PACK_MAX_TRAIL: usize = 400_000;
// 云端旧包保留天数不再用常量：取设置 sync.retain_days（默认 15 天）。
/// 退出前最后一次同步最多等这么久，超时不阻塞退出（下次启动自动补传）。
const SHUTDOWN_WAIT: Duration = Duration::from_secs(12);
/// 手动同步的最大等待（命令在阻塞线程里跑，前端要等结果）。
const MANUAL_WAIT: Duration = Duration::from_secs(60);
/// worker 在「未启用 / 仅手动」状态下的巡检间隔：每分钟醒来看一眼配置变没变。
const IDLE_POLL: u64 = 60;
/// 清空日志目录后递增，运行中的同步发现代际变了就立刻收手，避免把刚删掉的库又建出来。
static GENERATION: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 合并包
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackApp {
    id: i64,
    process: String,
    /// 导出方解析出的应用图标（48×48 ICO 的 base64 data URL）。
    /// v5.5.1 起随包携带；旧包无此字段 → None。解析失败的也不带。
    #[serde(default)]
    icon: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackEvent {
    ts: i64,
    kind: i32,
    code: i32,
    flags: i32,
    x: Option<i32>,
    y: Option<i32>,
    app_id: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackTrail {
    ts: i64,
    x: i32,
    y: i32,
    /// 采样时前台应用所属的分类 id（v5.3.0 起随包携带；旧包无此字段 → None）。
    /// 分类配置随包合并（id 两机一致），导入后回放即可按对方当时的分类着色。
    #[serde(default)]
    cat: Option<String>,
}

/// daily_stats 一行：按键/点击按天计数。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackRowStats {
    day: String,
    kind: i32,
    code: i32,
    n: i64,
}

/// daily_hours 一行：按小时分桶。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackRowHours {
    day: String,
    hour: i32,
    kd: i64,
    md: i64,
}

/// daily_apps 一行。app 维度直接用进程名——对方库里的 app_id 在本机毫无意义。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackRowApps {
    day: String,
    process: String,
    kind: i32,
    n: i64,
    secs: i64,
}

/// monthly_app_keys 一行。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackRowKeys {
    month: String,
    process: String,
    code: i32,
    n: i64,
}

/// daily_app_focus 一行：前台占据时长。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct PackRowFocus {
    day: String,
    hour: i32,
    process: String,
    secs: i64,
}

/// 一个合并包 = 导出时刻的全量分类配置 + 水位线之后的增量数据。
///
/// 汇总表带的是**全量值**而不是差值：差值在导入侧按 `merge_state` 现算。
/// 这样丢包可以自愈——任何更新的包都携带完整现状，不依赖「每个包依次到达」。
///
/// `app_display_names` / `app_ignored` / 轨迹的 `cat` / 应用的 `icon` 是后加的字段
/// （`serde(default)`）：旧版本收到新包会忽略未知字段，新版本收到旧包用空值，
/// 双向兼容，不递增 PACK_FORMAT。
#[derive(Serialize, Deserialize, Clone, Debug)]
struct MergePack {
    format: u32,
    machine_id: String,
    /// 本机在设置里起的显示名（sync.machine_label）。旧包没有此字段 → None，
    /// 导入侧跳过名字登记，双向兼容，不递增 PACK_FORMAT。
    #[serde(default)]
    machine_label: Option<String>,
    exported_at: i64,
    /// 本包承诺：events 里 ts ≤ export_ts 的行已全部送达（含更早的包）。
    export_ts: i64,
    /// 轨迹单独一个水位线（采样独立开关，两库推进不同步）。
    export_trail_ts: i64,
    categories: Vec<Json>,
    app_categories: Vec<(String, String)>,
    /// 进程名 → 自定义显示名（与 app_categories 同一套合并规则：本机已有的一律不动）。
    #[serde(default)]
    app_display_names: Vec<(String, String)>,
    /// 进程名 → 忽略标记（只带 true 的条目）。口径意图必须跨机器一致，
    /// 否则 A 机忽略、B 机照记并把这个程序的数据持续合并回 A。
    #[serde(default)]
    app_ignored: Vec<(String, bool)>,
    /// v-next：图标走独立目录时，本包的 `apps[].icon` 全为 None。旧客户端读到
    /// 未知字段会忽略，仍按原来的「本机已有优先」处理，不影响明细合并。
    #[serde(default)]
    icons_separate: bool,
    apps: Vec<PackApp>,
    events: Vec<PackEvent>,
    trail: Vec<PackTrail>,
    stats: Vec<PackRowStats>,
    hours: Vec<PackRowHours>,
    app_days: Vec<PackRowApps>,
    app_keys: Vec<PackRowKeys>,
    focus: Vec<PackRowFocus>,
}

impl MergePack {
    fn empty(machine_id: &str) -> Self {
        Self {
            format: PACK_FORMAT,
            machine_id: machine_id.to_string(),
            machine_label: None,
            exported_at: 0,
            export_ts: 0,
            export_trail_ts: 0,
            categories: Vec::new(),
            app_categories: Vec::new(),
            app_display_names: Vec::new(),
            app_ignored: Vec::new(),
            icons_separate: false,
            apps: Vec::new(),
            events: Vec::new(),
            trail: Vec::new(),
            stats: Vec::new(),
            hours: Vec::new(),
            app_days: Vec::new(),
            app_keys: Vec::new(),
            focus: Vec::new(),
        }
    }
}

/// 合并包文件名：`<导出时刻13位>_<序号6位>_<machine_id>_f<格式>.json`。
/// 前缀时间戳让「清理超期旧包」不用下载内容就能判断；尾部格式后缀让
/// 清理时能识别并删除**旧格式的遗留包**（v1 包带回声，必须清除，
/// 见 [`PACK_FORMAT`] 的版本说明）。
fn pack_name(exported_at: i64, seq: i64, machine_id: &str) -> String {
    format!(
        "{:013}_{:06}_{}_f{}.json",
        exported_at, seq, machine_id, PACK_FORMAT
    )
}

/// 合并结果，给前端 toast 用。
#[derive(Serialize, Clone, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub uploaded: usize,
    pub imported: usize,
    pub skipped: usize,
    pub categories_merged: bool,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// sync_state / merge_state 小助手（全部经由 meta.db）
// ---------------------------------------------------------------------------

pub(crate) fn get_state(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM sync_state WHERE key = ?1",
        params![key],
        |r| r.get(0),
    )
    .ok()
}

pub(crate) fn set_state(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO sync_state(key, value) VALUES(?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn get_state_i64(conn: &Connection, key: &str) -> i64 {
    get_state(conn, key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// 机器身份：16 位十六进制，存 sync_state，全库只有这一份。
/// 用进程内随机种子（RandomState 每次构造都换新种子）混时间戳生成，
/// 不引随机数依赖；对两三台机器而言碰撞概率可忽略。
fn ensure_machine_id(conn: &Connection) -> String {
    if let Some(id) = get_state(conn, "machine_id") {
        if !id.is_empty() {
            return id;
        }
    }
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(16);
    let mut counter = 0u64;
    while out.len() < 16 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(now_ms() as u64);
        h.write_u64(std::process::id() as u64);
        h.write_u64(counter);
        counter += 1;
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(16);
    let _ = set_state(conn, "machine_id", &out);
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 当前机器的 machine_id（meta.db 的 sync_state）。备份模块用。
/// meta.db 不存在说明从未有过数据，返回 None（也就没有可备份的东西）。
pub(crate) fn current_machine_id() -> Result<Option<String>, String> {
    let path = recorder::log_dir().join("meta.db");
    if !path.exists() {
        return Ok(None);
    }
    let conn = crate::crypto::open_log_db(&path, "meta.db")?;
    Ok(Some(ensure_machine_id(&conn)))
}

// ---------------------------------------------------------------------------
// 设备名单（meta.db machines 表）
// ---------------------------------------------------------------------------

/// 已知设备行。`label` 是设备自己在包里携带的名字；`custom_label` 是本机
/// 用户手动改的名字，永远不被包覆盖。展示优先级：custom_label > label > 短 id。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MachineInfo {
    pub machine_id: String,
    pub label: Option<String>,
    pub custom_label: Option<String>,
    /// 本机用户手动配置的轨迹颜色（#rrggbb）。None = 自动分配。
    /// 与 custom_label 一样是查看方的本地偏好，包带来的内容不覆盖。
    pub color: Option<String>,
    /// 该机器最后一次导出合并包的时刻（= 包的 exported_at）。
    pub last_seen: i64,
}

fn ensure_machines_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS machines (
             machine_id   TEXT PRIMARY KEY,
             label        TEXT,
             custom_label TEXT,
             custom_color TEXT,
             last_seen    INTEGER NOT NULL DEFAULT 0
         ) WITHOUT ROWID;",
    )
    .map_err(|e| format!("建 machines 表失败: {e}"))?;
    // v5.6.2 及之前建的表没有 custom_color 列，补上（已存在时报错忽略）。
    let _ = conn.execute_batch("ALTER TABLE machines ADD COLUMN custom_color TEXT;");
    Ok(())
}

/// 导入包时登记来源机器：记住它的名字、刷新最后活动时间。
/// 本机的 custom_label 绝不动；包里没带名字（旧版包）就保留已有值。
fn register_machine(conn: &Connection, machine_id: &str, label: Option<&str>, seen_at: i64) {
    if ensure_machines_table(conn).is_err() {
        return;
    }
    let _ = conn.execute(
        "INSERT INTO machines(machine_id, label, last_seen) VALUES(?1, ?2, ?3)
         ON CONFLICT(machine_id) DO UPDATE SET
           label = COALESCE(excluded.label, machines.label),
           last_seen = CASE WHEN excluded.last_seen > machines.last_seen
                            THEN excluded.last_seen ELSE machines.last_seen END",
        params![machine_id, label, seen_at],
    );
}

/// 已知设备名单（不含本机；meta.db 不存在或没登记过就返回空）。
pub fn machines_list() -> Result<Vec<MachineInfo>, String> {
    let Some(conn) = open_meta_existing() else {
        return Ok(Vec::new());
    };
    ensure_machines_table(&conn)?;
    let mut stmt = conn
        .prepare("SELECT machine_id, label, custom_label, custom_color, last_seen FROM machines ORDER BY last_seen DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(MachineInfo {
                machine_id: r.get(0)?,
                label: r.get(1)?,
                custom_label: r.get(2)?,
                color: r.get(3)?,
                last_seen: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

/// 手动改某台远端设备的显示名与轨迹颜色。custom / color 传 None / 空串表示
/// 清除，分别回退包名与自动配色。
pub fn machine_set_custom_label(
    machine_id: &str,
    custom: Option<String>,
    color: Option<String>,
) -> Result<(), String> {
    let conn = open_meta()?;
    ensure_machines_table(&conn)?;
    let custom = custom
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let color = color
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let changed = conn
        .execute(
            "UPDATE machines SET custom_label = ?1, custom_color = ?2 WHERE machine_id = ?3",
            params![custom, color, machine_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        // 还没同步到这台机器的数据也想先起名：插一行占位，包来了照常合并
        conn.execute(
            "INSERT INTO machines(machine_id, custom_label, custom_color, last_seen) VALUES(?1, ?2, ?3, 0)
             ON CONFLICT(machine_id) DO NOTHING",
            params![machine_id, custom, color],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// "YYYY-MM-DD" 的前一天。解析失败原样返回（宁可多导一天，不能漏）。
fn day_before(day: &str) -> String {
    match NaiveDate::parse_from_str(day, "%Y-%m-%d") {
        Ok(d) => (d - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string(),
        Err(_) => day.to_string(),
    }
}

// 事件月表月份统一走 recorder::month_of（6 位纯数字 "202611"）。
// recorder 侧的 month_of 格式 bug 已修复，两边的表名天然一致（events_YYYYMM）。

// ---------------------------------------------------------------------------
// 本地连接（按次开关，绝不长持）
// ---------------------------------------------------------------------------

fn open_meta() -> Result<Connection, String> {
    // SQLCipher 加密打开（新库直接加密，明文旧库自动迁移）
    let conn = crate::crypto::open_log_db(&recorder::log_dir().join("meta.db"), "meta.db")?;
    conn.busy_timeout(Duration::from_millis(3000))
        .map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .map_err(|e| format!("配置 meta.db 失败: {e}"))?;
    // 建齐所有表（含 sync 三张表）。记录功能从没开过也能用同步。
    conn.execute_batch(recorder::META_SCHEMA)
        .map_err(|e| format!("建表失败: {e}"))?;
    migrate_merge_state_applied(&conn)?;
    Ok(conn)
}

/// merge_state 老库迁移：补 applied 列，并把存量行的 applied 初始化为 last_n。
///
/// 初始化依据：导入是单调差值累加（首次导入 applied 整包值，此后只加增量），
/// 只要来源值不回落，Σ 增量 = last_n。值回落时会低估一点贡献，残留少量
/// 回声，但回落只在来源清库时发生，量级可忽略。用 sync_state 一次性标记
/// 防止重复执行（新写入的行 applied 与 last_n 是独立演化的）。
fn migrate_merge_state_applied(conn: &Connection) -> Result<(), String> {
    let has: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('merge_state') WHERE name = 'applied'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if has == 0 {
        conn.execute_batch(
            "ALTER TABLE merge_state ADD COLUMN applied INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| format!("merge_state 加 applied 列失败: {e}"))?;
    }
    if get_state(conn, "ms_applied_migrated").is_none() {
        conn.execute("UPDATE merge_state SET applied = last_n", [])
            .map_err(|e| e.to_string())?;
        let _ = set_state(conn, "ms_applied_migrated", "1");
    }
    Ok(())
}

/// 只读打开 meta.db（不存在不创建）。状态查询用。
fn open_meta_existing() -> Option<Connection> {
    let path = recorder::log_dir().join("meta.db");
    if !path.exists() {
        return None;
    }
    let conn = crate::crypto::open_log_db(&path, "meta.db").ok()?;
    conn.busy_timeout(Duration::from_millis(2000)).ok()?;
    Some(conn)
}

fn open_events_read() -> Option<Connection> {
    let path = recorder::log_dir().join("events.db");
    if !path.exists() {
        return None;
    }
    let conn = crate::crypto::open_log_db(&path, "events.db").ok()?;
    conn.busy_timeout(Duration::from_millis(3000)).ok()?;
    Some(conn)
}

fn open_events_write() -> Result<Connection, String> {
    let conn = crate::crypto::open_log_db(&recorder::log_dir().join("events.db"), "events.db")?;
    conn.busy_timeout(Duration::from_millis(3000))
        .map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .map_err(|e| format!("配置 events.db 失败: {e}"))?;
    Ok(conn)
}

fn open_trail_read() -> Option<Connection> {
    let path = recorder::log_dir().join("trail.db");
    if !path.exists() {
        return None;
    }
    let conn = crate::crypto::open_log_db(&path, "trail.db").ok()?;
    conn.busy_timeout(Duration::from_millis(3000)).ok()?;
    Some(conn)
}

/// 打开（必要时创建）trail.db。只有导入轨迹时才调用。
fn open_trail_write() -> Result<Connection, String> {
    let conn = crate::crypto::open_log_db(&recorder::log_dir().join("trail.db"), "trail.db")?;
    conn.busy_timeout(Duration::from_millis(3000))
        .map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS trail (
             ts  INTEGER NOT NULL,
             x   INTEGER NOT NULL,
             y   INTEGER NOT NULL,
             cat TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_trail_ts ON trail(ts);",
    )
    .map_err(|e| format!("初始化 trail.db 失败: {e}"))?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// src 列：回声抑制的物理基础
// ---------------------------------------------------------------------------

/// 给表补一列（已存在则跳过）。老库升级的通用路径。
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<(), String> {
    let has_col: bool = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .and_then(|mut stmt| {
            stmt.query_map([], |r| r.get::<_, String>(1))
                .map(|rows| rows.flatten().any(|name| name.eq_ignore_ascii_case(column)))
        })
        .map_err(|e| format!("检查 {table} 表结构失败: {e}"))?;
    if !has_col {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))
            .map_err(|e| format!("{table} 补 {column} 列失败: {e}"))?;
    }
    Ok(())
}

/// 给表补 `src TEXT` 列（已存在则跳过）。老库升级第一条路径。
fn ensure_src_column(conn: &Connection, table: &str) -> Result<(), String> {
    ensure_column(conn, table, "src", "TEXT")
}

// ---------------------------------------------------------------------------
// WebDAV 客户端
// ---------------------------------------------------------------------------

pub(crate) struct DavEntry {
    /// 解码后的名字（目录不带尾斜杠）。
    pub(crate) name: String,
    pub(crate) is_dir: bool,
}

pub(crate) struct Dav {
    client: reqwest::blocking::Client,
    /// 无尾斜杠的 WebDAV 基址，例如 `https://dav.jianguoyun.com/dav`。
    base: String,
    account: String,
    password: String,
}

impl Dav {
    pub(crate) fn new(cfg: &SyncSettings) -> Result<Dav, String> {
        let base = cfg.server.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err("服务器地址为空".to_string());
        }
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;
        Ok(Dav {
            client,
            base,
            account: cfg.account.trim().to_string(),
            password: cfg.password.clone(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        self.client
            .request(method, self.url(path))
            .basic_auth(&self.account, Some(&self.password))
    }

    /// MKCOL 建目录。405（已存在）视为成功。
    pub(crate) fn ensure_dir(&self, path: &str) -> Result<(), String> {
        let method = reqwest::Method::from_bytes(b"MKCOL").map_err(|e| e.to_string())?;
        let resp = self.req(method, path).send().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status == 201 || status == 405 {
            Ok(())
        } else {
            Err(format!(
                "创建目录 {path} 失败（HTTP {status}），请检查应用密码与权限"
            ))
        }
    }

    pub(crate) fn put(&self, path: &str, body: Vec<u8>) -> Result<(), String> {
        let resp = self
            .req(reqwest::Method::PUT, path)
            .body(body)
            .send()
            .map_err(|e| e.to_string())?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "上传 {path} 失败（HTTP {}）",
                resp.status().as_u16()
            ))
        }
    }

    pub(crate) fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let resp = self
            .req(reqwest::Method::GET, path)
            .send()
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(format!("{path} 不存在（404）"));
        }
        if !resp.status().is_success() {
            return Err(format!("下载 {path} 失败（HTTP {status}）"));
        }
        resp.bytes()
            .map(|b| b.to_vec())
            .map_err(|e| format!("读取 {path} 失败: {e}"))
    }

    pub(crate) fn delete(&self, path: &str) -> Result<(), String> {
        let resp = self
            .req(reqwest::Method::DELETE, path)
            .send()
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status == 404 || resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("删除 {path} 失败（HTTP {status}）"))
        }
    }

    /// PROPFIND Depth:1 列目录。404（还没建）返回空列表。
    pub(crate) fn list(&self, path: &str) -> Result<Vec<DavEntry>, String> {
        let propfind = reqwest::Method::from_bytes(b"PROPFIND").map_err(|e| e.to_string())?;
        let resp = self
            .req(propfind, path)
            .header("Depth", "1")
            .header("Content-Type", "application/xml")
            .body(
                r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#,
            )
            .send()
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() && status != 207 {
            return Err(format!("列出 {path} 失败（HTTP {status}）"));
        }
        let text = resp.text().map_err(|e| e.to_string())?;
        // 排除被列目录自身那一行：坚果云对目录也回 response，basename 与请求路径相同
        let self_name = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        Ok(parse_propfind_entries(&text)
            .into_iter()
            .filter_map(|(href, is_dir)| {
                let decoded = percent_decode(&href);
                let name = decoded.trim_end_matches('/');
                let name = name.rsplit('/').next()?.to_string();
                if name.is_empty() || name == self_name {
                    return None; // 空名或被列目录本身
                }
                Some(DavEntry { name, is_dir })
            })
            .collect())
    }
}

/// 把 multistatus 按 `<…:response>` 块切分，逐块给出 (href, is_dir)。
///
/// 坚果云的目录 href **不带尾部斜杠**（Apache/mod_dav 这类标准实现才带），
/// 靠斜杠判断目录会把对方机器目录全判成文件——同步导入因此整段静默跳过过。
/// 目录的可靠判据是块内 `<d:collection/>`（命名空间前缀任意）；斜杠启发仍保留兜底。
fn parse_propfind_entries(body: &str) -> Vec<(String, bool)> {
    let lower = body.to_lowercase();
    const NEEDLE: &str = ":response>";
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(rel) = lower[i..].find(NEEDLE) {
        let open = i + rel;
        // 排除闭合标签：":response>" 前第二个字符是 '/' 即 `</d:response>`
        if open >= 2 && body.as_bytes()[open - 2] == b'/' {
            i = open + NEEDLE.len();
            continue;
        }
        let content_start = open + NEEDLE.len();
        // 块终点：下一个闭合标签的位置；没有就当作到文档末尾
        let close = lower[content_start..]
            .match_indices(NEEDLE)
            .find(|(p, _)| {
                let abs = content_start + p;
                abs >= 2 && body.as_bytes()[abs - 2] == b'/'
            })
            .map(|(p, _)| content_start + p)
            .unwrap_or(lower.len());
        let block = &body[content_start..close];
        let block_lower = &lower[content_start..close];
        if let Some(href) = first_href_value(block, block_lower) {
            let is_dir = block_lower.contains(":collection") || href.ends_with('/');
            out.push((href, is_dir));
        }
        i = close;
    }
    out
}

/// 片段内第一个**开标签** href 的值。闭合标签 `</d:href>` 同样含 ":href"，
/// 靠前一个字符是不是 '/' 排除（与块的切分逻辑同一套路）。
fn first_href_value(block: &str, block_lower: &str) -> Option<String> {
    const NEEDLE: &str = ":href";
    let mut pos = 0usize;
    while let Some(rel) = block_lower[pos..].find(NEEDLE) {
        let start = pos + rel;
        if start >= 2 && block.as_bytes()[start - 2] == b'/' {
            pos = start + NEEDLE.len();
            continue;
        }
        let Some(gt_rel) = block[start..].find('>') else {
            return None;
        };
        let val_start = start + gt_rel + 1;
        let Some(lt_rel) = block[val_start..].find('<') else {
            return None;
        };
        return Some(block[val_start..val_start + lt_rel].to_string());
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // 至少还剩两个字符才可能是 %XX
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------------------
// 导出
// ---------------------------------------------------------------------------

/// 生成一个合并包。`settings` 用于带走当前的分类配置。
fn build_pack(
    settings: &Arc<Mutex<AppSettings>>,
    machine_id: &str,
    meta: &Connection,
) -> Result<MergePack, String> {
    // 两个开关在导出末尾生效（图标/配置先从包里摘掉），避免改动前面的取数逻辑。
    let (icon_delta, config_per_machine) = {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        (s.sync.icon_delta, s.sync.config_per_machine)
    };
    let mut pack = MergePack::empty(machine_id);
    pack.icons_separate = icon_delta;
    pack.exported_at = now_ms();
    // 带上本机显示名（设置 → 数据同步 → 本机显示名）。别的机器导入这个包时
    // 把它登记进 machines 表，图例里就能显示「铭凡 V3」而不是「设备 104ba1」。
    {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        let label = s.sync.machine_label.trim().to_string();
        if !label.is_empty() {
            pack.machine_label = Some(label);
        }
    }

    let ev_wm = get_state_i64(meta, "export_ts");
    let tr_wm = get_state_i64(meta, "export_trail_ts");
    let export_day = get_state(meta, "export_day");
    let export_month = get_state(meta, "export_month");
    // 汇总表带「水位线前一天」的重叠窗口：跨天落盘的延迟写入（23:59 的键
    // 00:01 才提交）必须被下一个包覆盖到，多导一天由导入侧差值消化。
    let overlap_day = export_day
        .as_deref()
        .map(day_before)
        .unwrap_or_else(|| "0000-00-00".to_string());
    let overlap_month = export_month
        .clone()
        .unwrap_or_else(|| "0000-00".to_string());

    // ---- 分类与应用标注（全量快照，导入侧做并集合并） ----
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
        // 只带 true 的条目：false 与缺失等价
        pack.app_ignored = s
            .app_ignored
            .iter()
            .filter(|(_, v)| **v)
            .map(|(k, _)| (k.clone(), true))
            .collect();
    }

    // ---- 事件明细（只带本机记录的行：src IS NULL；按月表逐个捞，封顶） ----
    if let Some(conn) = open_events_read() {
        let months = recorder::list_event_months(&conn)?;
        let mut remaining = PACK_MAX_EVENTS;
        for month in months {
            if remaining == 0 {
                break;
            }
            ensure_src_column(&conn, &recorder::month_table_name(&month))?;
            let table = recorder::month_table_name(&month);
            let sql = format!(
                "SELECT ts, kind, code, flags, x, y, app_id FROM {table} \
                 WHERE ts > ?1 AND src IS NULL ORDER BY ts LIMIT ?2"
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![ev_wm, remaining as i64], |r| {
                    Ok(PackEvent {
                        ts: r.get(0)?,
                        kind: r.get(1)?,
                        code: r.get(2)?,
                        flags: r.get(3)?,
                        x: r.get(4)?,
                        y: r.get(5)?,
                        app_id: r.get(6)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                remaining -= 1;
                pack.events.push(row);
            }
        }
    }
    pack.export_ts = pack.events.iter().map(|e| e.ts).fold(ev_wm, i64::max);

    // ---- 轨迹采样（同样只带本机记录的行；v5.3.0 起随包携带分类 id） ----
    if let Some(conn) = open_trail_read() {
        ensure_src_column(&conn, "trail")?;
        // 老库可能还没有 cat 列（trail.rs 打开时才补），导出前先补上
        ensure_column(&conn, "trail", "cat", "TEXT")?;
        let mut stmt = conn
            .prepare("SELECT ts, x, y, cat FROM trail WHERE ts > ?1 AND src IS NULL ORDER BY ts LIMIT ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![tr_wm, PACK_MAX_TRAIL as i64], |r| {
                Ok(PackTrail {
                    ts: r.get(0)?,
                    x: r.get(1)?,
                    y: r.get(2)?,
                    cat: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            pack.trail.push(row);
        }
        pack.export_trail_ts = pack.trail.iter().map(|t| t.ts).fold(tr_wm, i64::max);
    }

    // ---- apps 表全量（导入侧按 process 映射）；v5.5.1 起随包携带本机解析出的图标 ----
    {
        let mut stmt = meta
            .prepare("SELECT id, process FROM apps ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PackApp {
                    id: r.get(0)?,
                    process: r.get(1)?,
                    icon: None,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.apps = rows.flatten().collect();
        // 图标现查：进程枚举 + 注册表 + 资源抽取，最贵一步。同步本来就在阻塞线程里
        // 跑，且 resolve_many 有进程内缓存，只有首次导出真正抽取。解析失败的
        // 不带——对方自己现查 / 用它本地的缓存兜底。macOS/Linux 侧 resolve
        // 全空，照旧不带，包体积零增长。
        let processes: Vec<String> = pack.apps.iter().map(|a| a.process.clone()).collect();
        let icon_by_process: HashMap<String, String> = crate::appmeta::resolve_many(processes)
            .into_iter()
            .filter_map(|m| m.icon.map(|i| (m.process, i)))
            .collect();
        for app in &mut pack.apps {
            app.icon = icon_by_process.get(&app.process).cloned();
        }
    }

    // ---- 汇总表（重叠窗口内全量值） ----
    {
        let mut stmt = meta
            .prepare("SELECT day, kind, code, n FROM daily_stats WHERE day >= ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![overlap_day], |r| {
                Ok(PackRowStats {
                    day: r.get(0)?,
                    kind: r.get(1)?,
                    code: r.get(2)?,
                    n: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.stats = rows.flatten().collect();
    }
    {
        let mut stmt = meta
            .prepare("SELECT day, hour, keydown, mousedown FROM daily_hours WHERE day >= ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![overlap_day], |r| {
                Ok(PackRowHours {
                    day: r.get(0)?,
                    hour: r.get(1)?,
                    kd: r.get(2)?,
                    md: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.hours = rows.flatten().collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT d.day, a.process, d.kind, d.n, d.active_seconds \
                 FROM daily_apps d JOIN apps a ON a.id = d.app_id WHERE d.day >= ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![overlap_day], |r| {
                Ok(PackRowApps {
                    day: r.get(0)?,
                    process: r.get(1)?,
                    kind: r.get(2)?,
                    n: r.get(3)?,
                    secs: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.app_days = rows.flatten().collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT k.month, a.process, k.code, k.n \
                 FROM monthly_app_keys k JOIN apps a ON a.id = k.app_id WHERE k.month >= ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![overlap_month], |r| {
                Ok(PackRowKeys {
                    month: r.get(0)?,
                    process: r.get(1)?,
                    code: r.get(2)?,
                    n: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.app_keys = rows.flatten().collect();
    }
    {
        let mut stmt = meta
            .prepare(
                "SELECT f.day, f.hour, a.process, f.seconds \
                 FROM daily_app_focus f JOIN apps a ON a.id = f.app_id WHERE f.day >= ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![overlap_day], |r| {
                Ok(PackRowFocus {
                    day: r.get(0)?,
                    hour: r.get(1)?,
                    process: r.get(2)?,
                    secs: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        pack.focus = rows.flatten().collect();
    }

    // ---- 防回声：汇总值里的导入贡献不能带出去（v1 的致命缺陷） ----
    // 事件/轨迹靠 src 列过滤，汇总表没有来源列，用 merge_state.applied 反推。
    strip_imported_contrib(meta, &mut pack);

    // 开关打开时，图标/配置由独立目录承载，包里不再重复携带。
    if icon_delta {
        for app in &mut pack.apps {
            app.icon = None;
        }
    }
    if config_per_machine {
        pack.categories.clear();
        pack.app_categories.clear();
        pack.app_display_names.clear();
        pack.app_ignored.clear();
    }

    Ok(pack)
}

// ---------------------------------------------------------------------------
// 导入
// ---------------------------------------------------------------------------

/// 导入端：对汇总行做差值计算。返回要累加的增量（≤ 0 一律 0）。
fn agg_delta(last: i64, value: i64) -> i64 {
    (value - last).max(0)
}

fn merge_state_get(conn: &Connection, src: &str, gkey: &str) -> i64 {
    conn.query_row(
        "SELECT last_n FROM merge_state WHERE source_id = ?1 AND gkey = ?2",
        params![src, gkey],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 更新 last_n 并**累加**本次实际入账的增量到 applied。
/// applied 是「从该来源累计已写进本机汇总表的量」，导出侧靠它剔除回声。
fn merge_state_apply(
    conn: &Connection,
    src: &str,
    gkey: &str,
    value: i64,
    applied_delta: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO merge_state(source_id, gkey, last_n, applied) VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(source_id, gkey) DO UPDATE SET \
         last_n = excluded.last_n, applied = applied + excluded.applied",
        params![src, gkey, value, applied_delta.max(0)],
    )?;
    Ok(())
}

/// 某个统计键上，所有来源**累计已导入进本机**的量。
/// 导出时「表值 − 该值」= 纯本机贡献，是防回声的核心。
fn imported_contrib(conn: &Connection, gkey: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(SUM(applied), 0) FROM merge_state WHERE gkey = ?1",
        params![gkey],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// 从打包完成的汇总行里剔除导入贡献（防回声）。
///
/// 表里的汇总值 = 本机自记 + 从各来源导入的累计；导出只能带前者。
/// 单独抽成函数：build_pack 末尾调用，测试也直接用它（不碰真实 events 库）。
/// 剔除后 ≤ 0 的行直接丢弃——本机贡献为零的键没有发送的意义，
/// 且丢弃后对端的 last_n 停在旧值，将来本机贡献恢复增长时差值照样正确。
fn strip_imported_contrib(meta: &Connection, pack: &mut MergePack) {
    pack.stats.retain_mut(|r| {
        let gkey = format!("ds|{}|{}|{}", r.day, r.kind, r.code);
        r.n -= imported_contrib(meta, &gkey);
        r.n > 0
    });
    pack.hours.retain_mut(|r| {
        let mut keep = false;
        for (tag, val) in [("kd", &mut r.kd), ("md", &mut r.md)] {
            let gkey = format!("dh|{}|{}|{}", r.day, r.hour, tag);
            *val -= imported_contrib(meta, &gkey);
            keep |= *val > 0;
        }
        keep
    });
    pack.app_days.retain_mut(|r| {
        let mut keep = false;
        for (tag, val) in [("n", &mut r.n), ("as", &mut r.secs)] {
            let gkey = format!("da|{}|{}|{}|{}", r.day, r.process, r.kind, tag);
            *val -= imported_contrib(meta, &gkey);
            keep |= *val > 0;
        }
        keep
    });
    pack.app_keys.retain_mut(|r| {
        let gkey = format!("mk|{}|{}|{}", r.month, r.process, r.code);
        r.n -= imported_contrib(meta, &gkey);
        r.n > 0
    });
    pack.focus.retain_mut(|r| {
        let gkey = format!("df|{}|{}|{}", r.day, r.hour, r.process);
        r.secs -= imported_contrib(meta, &gkey);
        r.secs > 0
    });
}

fn local_app_id(conn: &Connection, process: &str) -> Option<i64> {
    conn.query_row(
        "SELECT id FROM apps WHERE process = ?1",
        params![process],
        |r| r.get(0),
    )
    .ok()
}

fn mark_imported(meta: &Connection, src: &str, name: &str) -> Result<(), String> {
    meta.execute(
        "INSERT OR IGNORE INTO imported_packs(source_id, pack_name, imported_at) \
         VALUES(?1, ?2, ?3)",
        params![src, name, now_ms()],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// 分类并集合并：本机已有的 id / 映射一律不动；缺的补进来；未映射的进程
/// 且对方分类存在时才填。自定义显示名与忽略名单走同一套规则（本机优先，
/// 纯并集，天然幂等）。返回是否发生了变化（变化时由调用方保存并广播）。
fn merge_categories(pack: &MergePack, settings: &Arc<Mutex<AppSettings>>) -> Result<bool, String> {
    let pack_cats: Vec<crate::config::CategoryDef> = pack
        .categories
        .iter()
        .map(|v| serde_json::from_value(v.clone()).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;

    let mut s = settings.lock().unwrap_or_else(|e| e.into_inner());
    let before = serde_json::to_string(&(
        &s.categories,
        &s.app_categories,
        &s.app_display_names,
        &s.app_ignored,
    ))
    .unwrap_or_default();

    for cat in pack_cats {
        if !s.categories.iter().any(|c| c.id == cat.id) {
            s.categories.push(cat);
        }
    }
    for (process, cid) in &pack.app_categories {
        if !s.app_categories.contains_key(process) && s.categories.iter().any(|c| &c.id == cid) {
            s.app_categories.insert(process.clone(), cid.clone());
        }
    }
    for (process, name) in &pack.app_display_names {
        if !s.app_display_names.contains_key(process) && !name.trim().is_empty() {
            s.app_display_names.insert(process.clone(), name.clone());
        }
    }
    for (process, ignored) in &pack.app_ignored {
        if *ignored && !s.app_ignored.contains_key(process) {
            s.app_ignored.insert(process.clone(), true);
        }
    }
    s.categories = normalize_categories(&s.categories);
    s.app_categories = normalize_app_categories(&s.app_categories, &s.categories);
    s.app_display_names = crate::config::normalize_app_display_names(&s.app_display_names);
    s.app_ignored = crate::config::normalize_app_ignored(&s.app_ignored);

    let after = serde_json::to_string(&(
        &s.categories,
        &s.app_categories,
        &s.app_display_names,
        &s.app_ignored,
    ))
    .unwrap_or_default();
    // 只改内存里的共享设置，落盘由调用方决定——测试用的内存状态不该碰真实 settings.json
    Ok(before != after)
}

/// 给 `sync_delta` 用的配置合并入口：复用同一套「本机已有优先」规则，
/// 但不暴露内部 MergePack 类型。
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_config_parts(
    categories: Vec<Json>,
    app_categories: Vec<(String, String)>,
    app_display_names: Vec<(String, String)>,
    app_ignored: Vec<(String, bool)>,
    settings: &Arc<Mutex<AppSettings>>,
) -> Result<bool, String> {
    let mut pack = MergePack::empty("");
    pack.categories = categories;
    pack.app_categories = app_categories;
    pack.app_display_names = app_display_names;
    pack.app_ignored = app_ignored;
    merge_categories(&pack, settings)
}

/// 导入一个包。events / trail 连接由调用方注入（便于测试用内存库），trail 允许为空。
/// 返回 (导入成功, 是否合并了分类)。
fn import_pack(
    pack: &MergePack,
    src: &str,
    name: &str,
    meta: &Connection,
    events: Option<&Connection>,
    trail: Option<&Connection>,
    settings: &Arc<Mutex<AppSettings>>,
) -> Result<bool, String> {
    if pack.format != PACK_FORMAT {
        // 格式不认识的包：登记成已处理，避免每个周期都重试报错。
        mark_imported(meta, src, name)?;
        return Err(format!("包格式版本不支持（{}）", pack.format));
    }
    if pack.machine_id != src {
        mark_imported(meta, src, name)?;
        return Err("包内 machine_id 与目录名不一致，已跳过".to_string());
    }

    // ---- 0. 设备登记：来源机器的名字与最后活动时间 ----
    register_machine(
        meta,
        &pack.machine_id,
        pack.machine_label.as_deref(),
        pack.exported_at,
    );

    // ---- 1. apps 映射：对方 app_id → 本机 app_id ----
    let mut app_map: HashMap<i64, Option<i64>> = HashMap::new();
    {
        let mut known: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = meta
                .prepare("SELECT id, process FROM apps")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(0)?)))
                .map_err(|e| e.to_string())?;
            for (process, id) in rows.flatten() {
                known.insert(process, id);
            }
        }
        for app in &pack.apps {
            if let Some(&id) = known.get(&app.process) {
                app_map.insert(app.id, Some(id));
            } else {
                meta.execute("INSERT INTO apps(process) VALUES(?1)", params![app.process])
                    .map_err(|e| e.to_string())?;
                let id = meta.last_insert_rowid();
                known.insert(app.process.clone(), id);
                app_map.insert(app.id, Some(id));
            }
        }
    }

    // ---- 1.5 图标缓存：只补缺，本机已有的一律不动 ----
    //
    // 本机已有的图标要么来自自己的现查（最准），要么是更早导入的；对方的
    // 图标只用来填「本机没装这个软件」的空。appmeta 现查成功会整行刷新，
    // 所以这里绝不覆盖——不然对方软件升了级，会把本机的新图标顶成旧的。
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

    // ---- 2. 事件明细（ts > 水位线，按月表落库，打上 src 标记） ----
    {
        let wm = get_state_i64(meta, &format!("import_ev_ts|{src}"));
        let fresh: Vec<&PackEvent> = pack.events.iter().filter(|e| e.ts > wm).collect();
        if !fresh.is_empty() {
            let events = events.ok_or("事件库未就绪")?;
            let tx = events.unchecked_transaction().map_err(|e| e.to_string())?;
            let mut by_month: HashMap<String, Vec<&PackEvent>> = HashMap::new();
            for e in &fresh {
                by_month
                    .entry(recorder::month_of(e.ts))
                    .or_default()
                    .push(e);
            }
            for (month, rows) in by_month {
                recorder::ensure_month_table(&tx, &month).map_err(|e| e.to_string())?;
                ensure_src_column(&tx, &recorder::month_table_name(&month))?;
                let table = recorder::month_table_name(&month);
                let sql = format!(
                    "INSERT INTO {table} (ts, kind, code, flags, x, y, app_id, src) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                );
                let mut stmt = tx.prepare(&sql).map_err(|e| e.to_string())?;
                for e in rows {
                    let local = e.app_id.and_then(|id| app_map.get(&id).copied().flatten());
                    stmt.execute(params![e.ts, e.kind, e.code, e.flags, e.x, e.y, local, src])
                        .map_err(|e| e.to_string())?;
                }
            }
            tx.commit().map_err(|e| e.to_string())?;
            // 连接随作用域关闭，绝不长持
        }
        // 水位线推进到包的 export_ts（哪怕一行都没插——来源方承诺 ≤ 该值的都送过）。
        set_state(
            meta,
            &format!("import_ev_ts|{src}"),
            &pack.export_ts.to_string(),
        )?;
    }

    // ---- 3. 轨迹采样 ----
    if !pack.trail.is_empty() {
        let trail = trail.ok_or("轨迹库未就绪")?;
        ensure_src_column(trail, "trail")?;
        ensure_column(trail, "trail", "cat", "TEXT")?;
        let wm = get_state_i64(meta, &format!("import_tr_ts|{src}"));
        let fresh: Vec<&PackTrail> = pack.trail.iter().filter(|t| t.ts > wm).collect();
        if !fresh.is_empty() {
            let tx = trail.unchecked_transaction().map_err(|e| e.to_string())?;
            {
                let mut stmt = tx
                    .prepare("INSERT INTO trail(ts, x, y, cat, src) VALUES(?1, ?2, ?3, ?4, ?5)")
                    .map_err(|e| e.to_string())?;
                for t in fresh {
                    stmt.execute(params![t.ts, t.x, t.y, t.cat, src])
                        .map_err(|e| e.to_string())?;
                }
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        set_state(
            meta,
            &format!("import_tr_ts|{src}"),
            &pack.export_trail_ts.to_string(),
        )?;
    }

    // ---- 4. 汇总表：merge_state 差值合并 ----
    {
        let tx = meta.unchecked_transaction().map_err(|e| e.to_string())?;
        for r in &pack.stats {
            let gkey = format!("ds|{}|{}|{}", r.day, r.kind, r.code);
            let last = merge_state_get(&tx, src, &gkey);
            let delta = agg_delta(last, r.n);
            if delta > 0 {
                tx.execute(
                    "INSERT INTO daily_stats(day, kind, code, n) VALUES(?1, ?2, ?3, ?4) \
                     ON CONFLICT(day, kind, code) DO UPDATE SET n = n + excluded.n",
                    params![r.day, r.kind, r.code, delta],
                )
                .map_err(|e| e.to_string())?;
            }
            merge_state_apply(&tx, src, &gkey, r.n, delta).map_err(|e| e.to_string())?;
        }
        for r in &pack.hours {
            for (tag, val, col) in [("kd", r.kd, "keydown"), ("md", r.md, "mousedown")] {
                let gkey = format!("dh|{}|{}|{}", r.day, r.hour, tag);
                let last = merge_state_get(&tx, src, &gkey);
                let delta = agg_delta(last, val);
                if delta > 0 {
                    tx.execute(
                        &format!(
                            "INSERT INTO daily_hours(day, hour, {col}) VALUES(?1, ?2, ?3) \
                             ON CONFLICT(day, hour) DO UPDATE SET {col} = {col} + excluded.{col}"
                        ),
                        params![r.day, r.hour, delta],
                    )
                    .map_err(|e| e.to_string())?;
                }
                merge_state_apply(&tx, src, &gkey, val, delta).map_err(|e| e.to_string())?;
            }
        }
        for r in &pack.app_days {
            // n（输入次数）与 active_seconds（活跃时长）分开记账
            for (tag, val, is_n) in [("n", r.n, true), ("as", r.secs, false)] {
                let gkey = format!("da|{}|{}|{}|{}", r.day, r.process, r.kind, tag);
                let last = merge_state_get(&tx, src, &gkey);
                let delta = agg_delta(last, val);
                if delta > 0 {
                    if let Some(local_id) = local_app_id(&tx, &r.process) {
                        if is_n {
                            tx.execute(
                                "INSERT INTO daily_apps(day, app_id, kind, n, active_seconds) \
                                 VALUES(?1, ?2, ?3, ?4, 0) \
                                 ON CONFLICT(day, app_id, kind) DO UPDATE SET n = n + excluded.n",
                                params![r.day, local_id, r.kind, delta],
                            )
                            .map_err(|e| e.to_string())?;
                        } else {
                            tx.execute(
                                "INSERT INTO daily_apps(day, app_id, kind, n, active_seconds) \
                                 VALUES(?1, ?2, ?3, 0, ?4) \
                                 ON CONFLICT(day, app_id, kind) DO UPDATE SET \
                                 active_seconds = active_seconds + excluded.active_seconds",
                                params![r.day, local_id, r.kind, delta],
                            )
                            .map_err(|e| e.to_string())?;
                        }
                    }
                }
                // 即使本机暂时没有这个进程（映射不上），差值进度也要推进，
                // 否则每次包都带着同一笔积压增量，将来一映射就重复入账。
                merge_state_apply(&tx, src, &gkey, val, delta).map_err(|e| e.to_string())?;
            }
        }
        for r in &pack.app_keys {
            let gkey = format!("mk|{}|{}|{}", r.month, r.process, r.code);
            let last = merge_state_get(&tx, src, &gkey);
            let delta = agg_delta(last, r.n);
            if delta > 0 {
                if let Some(local_id) = local_app_id(&tx, &r.process) {
                    tx.execute(
                        "INSERT INTO monthly_app_keys(month, app_id, code, n) \
                         VALUES(?1, ?2, ?3, ?4) \
                         ON CONFLICT(month, app_id, code) DO UPDATE SET n = n + excluded.n",
                        params![r.month, local_id, r.code, delta],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            merge_state_apply(&tx, src, &gkey, r.n, delta).map_err(|e| e.to_string())?;
        }
        for r in &pack.focus {
            let gkey = format!("df|{}|{}|{}", r.day, r.hour, r.process);
            let last = merge_state_get(&tx, src, &gkey);
            let delta = agg_delta(last, r.secs);
            if delta > 0 {
                if let Some(local_id) = local_app_id(&tx, &r.process) {
                    tx.execute(
                        "INSERT INTO daily_app_focus(day, hour, app_id, seconds) \
                         VALUES(?1, ?2, ?3, ?4) \
                         ON CONFLICT(day, hour, app_id) DO UPDATE SET \
                         seconds = seconds + excluded.seconds",
                        params![r.day, r.hour, local_id, delta],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            merge_state_apply(&tx, src, &gkey, r.secs, delta).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }

    // ---- 5. 分类并集合并 ----
    let cats_merged = merge_categories(pack, settings)?;

    // ---- 6. 登记包名（最后一步：前面任何一步失败都不登记，下次重试） ----
    mark_imported(meta, src, name)?;

    Ok(cats_merged)
}

// ---------------------------------------------------------------------------
// 一次完整同步
// ---------------------------------------------------------------------------

/// 互斥锁：手动 / 定时 / 退出三种同步互斥，绝不并发写库。
static SYNC_BUSY: Mutex<()> = Mutex::new(());

fn check_generation(start_gen: u64) -> Result<(), String> {
    if GENERATION.load(Ordering::SeqCst) != start_gen {
        return Err("数据刚被清空，本次同步中止".to_string());
    }
    Ok(())
}

fn current_cfg() -> SyncSettings {
    CFG.get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default()
}

fn settings_arc() -> Option<Arc<Mutex<AppSettings>>> {
    SETTINGS.get().cloned()
}

fn deadline_exceeded(deadline: Option<Instant>) -> bool {
    deadline.map(|d| Instant::now() >= d).unwrap_or(false)
}

/// 执行一次完整同步（导出 + 导入）。调用方保证持有 SYNC_BUSY 或已串行化。
fn run_sync_once(
    cfg: &SyncSettings,
    settings: &Arc<Mutex<AppSettings>>,
    deadline: Option<Instant>,
) -> Result<SyncOutcome, String> {
    let gen = GENERATION.load(Ordering::SeqCst);
    let _busy = SYNC_BUSY.lock().unwrap_or_else(|e| e.into_inner());
    check_generation(gen)?;

    let dav = Dav::new(cfg)?;
    let mut meta = open_meta()?;
    let machine_id = ensure_machine_id(&meta);
    let mut out = SyncOutcome::default();
    let mut warnings: Vec<String> = Vec::new();

    // ---------------- 导出 ----------------
    if deadline_exceeded(deadline) {
        warnings.push("时间窗口已到，本次只完成了部分同步".to_string());
    } else {
        match export_once(&dav, settings, &machine_id, &mut meta) {
            Ok(n) => out.uploaded = n,
            Err(e) => warnings.push(format!("导出失败: {e}")),
        }
    }
    check_generation(gen)?;

    // ---------------- 导入 ----------------
    let entries = match dav.list(DAV_ROOT) {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!("列目录失败: {e}"));
            finish(&mut meta, &mut out, warnings);
            return Ok(out);
        }
    };
    let has_others = entries.iter().any(|d| d.is_dir && d.name != machine_id);
    // 连接按需打开：没有要导入的东西就不动 events.db（避免给纯展示用户造空库）
    let events_conn: Option<Connection> = if has_others {
        Some(open_events_write()?)
    } else {
        None
    };
    let mut trail_conn: Option<Connection> = None;
    for dir in &entries {
        if !dir.is_dir || dir.name == machine_id {
            continue;
        }
        if deadline_exceeded(deadline) {
            warnings.push("时间窗口已到，剩余数据下次同步".to_string());
            break;
        }
        let src = dir.name.clone();
        let sub = format!("{DAV_ROOT}/{src}");
        let files = match dav.list(&sub) {
            Ok(v) => v,
            Err(e) => {
                warnings.push(format!("列出 {sub} 失败: {e}"));
                continue;
            }
        };
        for file in files {
            if file.is_dir || !file.name.ends_with(".json") {
                continue;
            }
            if deadline_exceeded(deadline) {
                warnings.push("时间窗口已到，剩余数据下次同步".to_string());
                break;
            }
            // 已登记过 → 跳过
            let seen: i64 = meta
                .query_row(
                    "SELECT COUNT(*) FROM imported_packs WHERE source_id = ?1 AND pack_name = ?2",
                    params![src, file.name],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            if seen > 0 {
                out.skipped += 1;
                continue;
            }
            let bytes = match dav.get(&format!("{sub}/{}", file.name)) {
                Ok(b) => b,
                Err(e) => {
                    warnings.push(format!("下载 {} 失败: {e}", file.name));
                    continue;
                }
            };
            // 新版加密包 → 解密；旧版明文包（无信封头）→ 原样使用。
            // 解密失败不登记 imported_packs：修好密码后下一轮还能重新导入。
            let plain = {
                let dav_password = settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .sync
                    .password
                    .clone();
                match crate::crypto::try_decrypt_pack(&bytes, &dav_password) {
                    Ok(Some(p)) => p,
                    Ok(None) => bytes,
                    Err(e) => {
                        warnings.push(format!("解密 {} 失败: {e}", file.name));
                        continue;
                    }
                }
            };
            let pack: MergePack = match serde_json::from_slice(&plain) {
                Ok(p) => p,
                Err(e) => {
                    // 解析失败的包登记成已处理：网盘传输是原子的，解析失败
                    // 意味着内容本身坏了，重试也不会好。汇总数据可由后续包自愈。
                    let _ = mark_imported(&meta, &src, &file.name);
                    warnings.push(format!("解析 {} 失败: {e}", file.name));
                    continue;
                }
            };
            // 轨迹连接懒打开：只有真的有轨迹要导才碰 trail.db
            if !pack.trail.is_empty() && trail_conn.is_none() {
                trail_conn = Some(open_trail_write()?);
            }
            // 独立目录：配置 hash 变了才拉、图标取更新的那一份
            let mut delta_config_merged = false;
            {
                let s = settings.lock().unwrap_or_else(|e| e.into_inner());
                if s.sync.config_per_machine {
                    match crate::sync_delta::download_config_if_changed(
                        &dav,
                        settings,
                        &src,
                        &s.sync.password,
                        &meta,
                    ) {
                        Ok(v) => delta_config_merged = v,
                        Err(e) => warnings.push(format!("拉取 {src} 配置失败: {e}")),
                    }
                }
            }
            if settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sync
                .icon_delta
            {
                let processes: Vec<String> = pack.apps.iter().map(|a| a.process.clone()).collect();
                let password = settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .sync
                    .password
                    .clone();
                if let Err(e) =
                    crate::sync_delta::download_newer_icons(&dav, &meta, &password, &processes)
                {
                    warnings.push(format!("拉取 {src} 图标失败: {e}"));
                }
            }
            match import_pack(
                &pack,
                &src,
                &file.name,
                &meta,
                events_conn.as_ref(),
                trail_conn.as_ref(),
                settings,
            ) {
                Ok(cats_merged) => {
                    out.imported += 1;
                    if cats_merged || delta_config_merged {
                        out.categories_merged = true;
                        // 分类变了立刻落盘，别等整轮导入结束——中途崩溃也不丢
                        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
                        crate::config::save_settings(&s);
                    }
                }
                Err(e) => {
                    warnings.push(format!("导入 {} 失败: {e}", file.name));
                }
            }
            check_generation(gen)?;
        }
    }

    if out.categories_merged {
        if let (Some(app), Some(arc)) = (APP.get(), settings_arc()) {
            let snapshot = arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let _ = app.emit("kuro-settings", snapshot);
        }
    }

    finish(&mut meta, &mut out, warnings);
    Ok(out)
}

/// 导出并推进水位线。上传成功才算数——中途任何失败都不动水位线，
/// 下次自动重发（重复上传一个内容相同的包没有副作用）。
fn export_once(
    dav: &Dav,
    settings: &Arc<Mutex<AppSettings>>,
    machine_id: &str,
    meta: &mut Connection,
) -> Result<usize, String> {
    let pack = build_pack(settings, machine_id, meta)?;
    let seq = get_state_i64(meta, "export_seq") + 1;
    let name = pack_name(pack.exported_at, seq, machine_id);
    let json = serde_json::to_vec(&pack).map_err(|e| format!("序列化合并包失败: {e}"))?;
    // 同步包整包加密：密钥 = PBKDF2(WebDAV 密码)。两台机器同账户 ⇒ 同密码 ⇒ 互解。
    // 输入历史由此不再以明文离开本机。
    let (dav_password, compress, icon_delta, config_per_machine) = {
        let s = settings.lock().unwrap_or_else(|e| e.into_inner());
        (
            s.sync.password.clone(),
            s.sync.compress_packs,
            s.sync.icon_delta,
            s.sync.config_per_machine,
        )
    };
    // 独立目录：只有内容确实变了才 PUT，未变化零请求体上传。
    if config_per_machine {
        // 配置上传成功才算数，失败不阻塞明细同步（下一轮会因为 hash 未更新而重试）
        if let Err(e) = crate::sync_delta::upload_config_if_changed(
            dav,
            settings,
            machine_id,
            &dav_password,
            meta,
        ) {
            // 记录到同步状态里，前端 warnings 由 finish 汇总；这里不中断导出
            let _ = set_state(meta, "config_upload_error", &e);
        }
    }
    if icon_delta {
        let processes: Vec<String> = pack.apps.iter().map(|a| a.process.clone()).collect();
        if let Err(e) = crate::sync_delta::upload_changed_icons(
            dav,
            meta,
            machine_id,
            &dav_password,
            &processes,
        ) {
            let _ = set_state(meta, "icon_upload_error", &e);
        }
    }
    // 开关打开才压缩；默认关闭，避免旧客户端把压缩包装登记成已导入。
    let payload =
        crate::crypto::encrypt_envelope(&json, &dav_password, crate::crypto::PACK_MAGIC, compress)?;

    dav.ensure_dir(DAV_ROOT)?;
    let own = format!("{DAV_ROOT}/{machine_id}");
    dav.ensure_dir(&own)?;
    dav.put(&format!("{own}/{name}"), payload)?;

    // 上传成功，推进全部水位线
    let today = recorder::day_hour_local(now_ms()).0;
    let month = today[..7].to_string();
    set_state(meta, "export_ts", &pack.export_ts.to_string())?;
    set_state(meta, "export_trail_ts", &pack.export_trail_ts.to_string())?;
    set_state(meta, "export_seq", &seq.to_string())?;
    set_state(meta, "export_day", &today)?;
    set_state(meta, "export_month", &month)?;

    // 清理自己名下的旧包（只删自己的；保留天数在设置里配，默认 15 天。
    // 注意别设太小：对端没来得及导入的包删掉就真没了）。
    // 另外无条件删除**非当前格式**的遗留包：v1 包带回声（见 PACK_FORMAT），
    // 对端升级后误导入会翻倍，宁可重传也不能让它留在云端。
    if let Ok(entries) = dav.list(&own) {
        let retain = settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync
            .retain_days as i64;
        let cutoff = now_ms() - retain.max(1) * 86_400_000;
        let cur_suffix = format!("_f{PACK_FORMAT}.json");
        for e in entries {
            if e.is_dir || !e.name.ends_with(".json") {
                continue;
            }
            let legacy = !e.name.ends_with(&cur_suffix);
            let expired = e
                .name
                .chars()
                .take(13)
                .all(|c| c.is_ascii_digit())
                .then(|| e.name[..13].parse::<i64>().ok())
                .flatten()
                .is_some_and(|ts| ts < cutoff);
            if legacy || expired {
                let _ = dav.delete(&format!("{own}/{}", e.name));
            }
        }
    }
    Ok(1)
}

/// 写入「上次同步」状态。
fn finish(meta: &mut Connection, out: &mut SyncOutcome, warnings: Vec<String>) {
    let ok = warnings.is_empty();
    let _ = set_state(meta, "last_sync_at", &now_ms().to_string());
    let _ = set_state(meta, "last_sync_ok", if ok { "1" } else { "0" });
    let _ = set_state(
        meta,
        "last_sync_err",
        warnings.first().unwrap_or(&String::new()),
    );
    out.warnings = warnings;
}

// ---------------------------------------------------------------------------
// worker 线程与对外入口
// ---------------------------------------------------------------------------

enum SyncMsg {
    Run {
        reply: Sender<Result<SyncOutcome, String>>,
        deadline: Option<Instant>,
    },
    SettingsChanged,
}

static TX: OnceLock<Sender<SyncMsg>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static CFG: OnceLock<Mutex<SyncSettings>> = OnceLock::new();
static SETTINGS: OnceLock<Arc<Mutex<AppSettings>>> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();

/// 应用启动时调用一次。worker 立即尝试一次启动同步（仅当开关打开且配置完整）。
pub fn init(app: AppHandle, settings: Arc<Mutex<AppSettings>>, cfg: SyncSettings) {
    let _ = APP.set(app);
    let _ = SETTINGS.set(settings);
    let _ = CFG.set(Mutex::new(cfg));
    start_worker();
}

fn start_worker() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<SyncMsg>();
    let _ = TX.set(tx);
    let spawned = std::thread::Builder::new()
        .name("kuro-sync".to_string())
        .spawn(move || worker(rx));
    if spawned.is_err() {
        STARTED.store(false, Ordering::SeqCst);
        eprintln!("[sync] 无法创建同步线程");
    }
}

fn worker(rx: Receiver<SyncMsg>) {
    // 启动同步：开关打开才做。失败无所谓，定时周期会再试。
    {
        let cfg = current_cfg();
        if cfg.enabled && cfg.configured() {
            if let Some(settings) = settings_arc() {
                let _ = run_sync_once(&cfg, &settings, None);
            }
        }
    }
    loop {
        let cfg = current_cfg();
        let auto = cfg.enabled && cfg.configured() && cfg.interval_minutes > 0;
        let wait = if auto {
            Duration::from_secs(cfg.interval_minutes as u64 * 60)
        } else {
            Duration::from_secs(IDLE_POLL)
        };
        match rx.recv_timeout(wait) {
            Ok(SyncMsg::Run { reply, deadline }) => {
                let result = match settings_arc() {
                    Some(settings) => run_sync_once(&cfg, &settings, deadline),
                    None => Err("同步未初始化".to_string()),
                };
                let _ = reply.send(result);
            }
            Ok(SyncMsg::SettingsChanged) => continue,
            Err(RecvTimeoutError::Timeout) => {
                if auto {
                    if let Some(settings) = settings_arc() {
                        let _ = run_sync_once(&cfg, &settings, None);
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 统计窗口保存同步设置后调用：刷新 worker 的配置视图；新开启时立刻同步一次。
pub fn apply_settings(cfg: SyncSettings) {
    if let Some(m) = CFG.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
    }
    if cfg.enabled && cfg.configured() {
        if let Some(tx) = TX.get() {
            let (rtx, _) = mpsc::channel();
            let _ = tx.send(SyncMsg::Run {
                reply: rtx,
                deadline: Some(Instant::now() + MANUAL_WAIT),
            });
        }
    } else if let Some(tx) = TX.get() {
        let _ = tx.send(SyncMsg::SettingsChanged);
    }
}

/// 「立即同步」。配置不完整直接报错；走 worker 串行执行，等结果。
pub fn sync_now() -> Result<SyncOutcome, String> {
    let cfg = current_cfg();
    if !cfg.configured() {
        return Err("请先填写服务器地址、账号和应用密码".to_string());
    }
    if STARTED.load(Ordering::SeqCst) {
        if let Some(tx) = TX.get() {
            let (rtx, rrx) = mpsc::channel();
            if tx
                .send(SyncMsg::Run {
                    reply: rtx,
                    deadline: Some(Instant::now() + MANUAL_WAIT),
                })
                .is_ok()
            {
                return match rrx.recv_timeout(MANUAL_WAIT + Duration::from_secs(5)) {
                    Ok(result) => result,
                    Err(_) => Err("同步超时，请稍后查看状态".to_string()),
                };
            }
        }
    }
    // worker 未启动（init 之前）时兜底：当前线程直接跑
    let settings = settings_arc().ok_or("同步未初始化")?;
    run_sync_once(&cfg, &settings, Some(Instant::now() + MANUAL_WAIT))
}

/// 正常退出前调用（RunEvent::Exit）。最多等 12 秒；失败不阻塞退出，
/// 未推进的水位线下次启动自动补传。
pub fn shutdown_sync() {
    if !STARTED.load(Ordering::SeqCst) {
        return;
    }
    let cfg = current_cfg();
    if !cfg.enabled || !cfg.configured() {
        return;
    }
    if let Some(tx) = TX.get() {
        let (rtx, rrx) = mpsc::channel();
        if tx
            .send(SyncMsg::Run {
                reply: rtx,
                deadline: Some(Instant::now() + SHUTDOWN_WAIT - Duration::from_secs(2)),
            })
            .is_ok()
        {
            let _ = rrx.recv_timeout(SHUTDOWN_WAIT);
        }
    }
}

/// 「清空全部记录」删掉了整个 input-log 目录后调用：作废运行中的同步，
/// 下次同步从全新状态开始（对端的 merge_state 会防止历史数据重复入账）。
pub fn on_log_wiped() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// 状态查询（统计窗口）
// ---------------------------------------------------------------------------

/// 同步状态快照。machine_id 未生成时为 "—"。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub enabled: bool,
    pub configured: bool,
    pub interval_minutes: u32,
    pub machine_id: String,
    pub last_sync_at: Option<i64>,
    pub last_sync_ok: Option<bool>,
    pub last_sync_error: Option<String>,
}

pub fn status() -> SyncStatus {
    let cfg = current_cfg();
    let mut st = SyncStatus {
        enabled: cfg.enabled,
        configured: cfg.configured(),
        interval_minutes: cfg.interval_minutes,
        machine_id: "—".to_string(),
        last_sync_at: None,
        last_sync_ok: None,
        last_sync_error: None,
    };
    if let Some(conn) = open_meta_existing() {
        if let Some(id) = get_state(&conn, "machine_id") {
            st.machine_id = id;
        }
        st.last_sync_at = get_state(&conn, "last_sync_at").and_then(|v| v.parse().ok());
        st.last_sync_ok = get_state(&conn, "last_sync_ok").map(|v| v == "1");
        st.last_sync_error = get_state(&conn, "last_sync_err").filter(|v| !v.is_empty());
    }
    st
}

/// 「测试连接」：建目录 + 传一个探针文件再删掉。
pub fn test_connection(cfg: &SyncSettings) -> Result<String, String> {
    if !cfg.configured() {
        return Err("请先填写服务器地址、账号和应用密码".to_string());
    }
    let dav = Dav::new(cfg)?;
    dav.ensure_dir(DAV_ROOT)?;
    let probe = format!("{DAV_ROOT}/.kurocat-probe-{}.txt", std::process::id());
    dav.put(&probe, b"kurocat".to_vec())?;
    let _ = dav.delete(&probe);
    Ok(format!("连接成功：{}", cfg.server))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CategoryDef;

    fn mem_meta() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(recorder::META_SCHEMA).unwrap();
        conn
    }

    fn sample_pack(machine_id: &str) -> MergePack {
        let mut p = MergePack::empty(machine_id);
        // 生产环境的包由 build_pack 填 export_ts；测试里手动对齐事件的最大 ts
        p.export_ts = 1_700_000_000_000;
        p.apps = vec![PackApp {
            id: 5,
            process: "game.exe".to_string(),
            icon: None,
        }];
        p.events = vec![PackEvent {
            ts: 1_700_000_000_000,
            kind: recorder::KIND_KEY_DOWN,
            code: 65,
            flags: 0,
            x: None,
            y: None,
            app_id: Some(5),
        }];
        p.stats = vec![PackRowStats {
            day: "2026-11-25".to_string(),
            kind: recorder::KIND_KEY_DOWN,
            code: 65,
            n: 100,
        }];
        p
    }

    /// 带一个轨迹点（含分类 id）的包，轨迹用例专用。
    fn sample_pack_with_trail(machine_id: &str) -> MergePack {
        let mut p = sample_pack(machine_id);
        p.trail = vec![PackTrail {
            ts: 1_700_000_000_000,
            x: 100,
            y: 200,
            cat: Some("work".to_string()),
        }];
        // 生产环境的包由 build_pack 填轨迹水位线；测试里对齐轨迹点的最大 ts
        p.export_trail_ts = 1_700_000_000_000;
        p
    }

    #[test]
    fn pack_json_roundtrip() {
        let p = sample_pack_with_trail("abc123");
        let bytes = serde_json::to_vec(&p).unwrap();
        let back: MergePack = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.machine_id, "abc123");
        assert_eq!(back.events.len(), 1);
        assert_eq!(back.apps[0].process, "game.exe");
        assert_eq!(back.trail[0].cat.as_deref(), Some("work"));
    }

    /// 旧版本（v5.2.x）的包里 trail 没有 cat 字段，反序列化必须落到 None。
    #[test]
    fn old_pack_trail_without_cat_deserializes() {
        let json = br#"{
            "format": 3, "machine_id": "old", "exported_at": 0,
            "export_ts": 0, "export_trail_ts": 0,
            "categories": [], "app_categories": [],
            "apps": [{"id": 1, "process": "foo.exe"}],
            "events": [], "trail": [{"ts": 100, "x": 1, "y": 2}],
            "stats": [], "hours": [], "app_days": [], "app_keys": [], "focus": []
        }"#;
        let pack: MergePack = serde_json::from_slice(json).unwrap();
        assert_eq!(pack.trail.len(), 1);
        assert_eq!(pack.trail[0].cat, None);
        assert_eq!(pack.apps.len(), 1);
        assert_eq!(pack.apps[0].icon, None);
    }

    /// 导入的轨迹点必须带上包里的分类 id（回放着色的数据来源），且带 src 标记。
    /// 用内存库模拟 open_trail_write 建出的表（含 cat 列）。
    #[test]
    fn trail_import_keeps_category() {
        let meta = mem_meta();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let trail = Connection::open_in_memory().unwrap();
        trail
            .execute_batch(
                "CREATE TABLE trail (
                     ts  INTEGER NOT NULL,
                     x   INTEGER NOT NULL,
                     y   INTEGER NOT NULL,
                     cat TEXT
                 );",
            )
            .unwrap();

        let pack = sample_pack_with_trail("src1");
        let events = Connection::open_in_memory().unwrap();
        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            Some(&trail),
            &settings,
        )
        .unwrap();

        let (cat, src): (Option<String>, Option<String>) = trail
            .query_row("SELECT cat, src FROM trail", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(cat.as_deref(), Some("work"));
        assert_eq!(src.as_deref(), Some("src1"));

        // 同一个包重导：幂等，不产生第二行
        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            Some(&trail),
            &settings,
        )
        .unwrap();
        let n: i64 = trail
            .query_row("SELECT COUNT(*) FROM trail", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    /// 导入的图标只补缺：本机没有的进程采纳对方的；本机已有的绝不被覆盖。
    #[test]
    fn app_icon_import_fills_only_missing() {
        let meta = mem_meta();
        let settings = Arc::new(Mutex::new(AppSettings::default()));

        let mut pack = sample_pack("src1");
        pack.apps[0].icon = Some("data:image/x-icon;base64,OLD".to_string());
        let events = Connection::open_in_memory().unwrap();
        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();

        let icon: String = meta
            .query_row(
                "SELECT icon FROM app_icons WHERE process = 'game.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            icon, "data:image/x-icon;base64,OLD",
            "本机没有 → 采纳对方的"
        );

        // 对方软件升级换了图标：本机已有的一律不动
        let mut pack2 = sample_pack("src1");
        pack2.apps[0].icon = Some("data:image/x-icon;base64,NEW".to_string());
        import_pack(
            &pack2,
            "src1",
            "p2.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let icon: String = meta
            .query_row(
                "SELECT icon FROM app_icons WHERE process = 'game.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(icon, "data:image/x-icon;base64,OLD", "本机已有的不能被覆盖");

        // 全空 icon 的包不该建表报错，也不该动已有数据
        let mut pack3 = sample_pack("src1");
        pack3.apps[0].icon = None;
        import_pack(
            &pack3,
            "src1",
            "p3.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let icon: String = meta
            .query_row(
                "SELECT icon FROM app_icons WHERE process = 'game.exe'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(icon, "data:image/x-icon;base64,OLD");
    }

    #[test]
    fn import_is_idempotent() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let pack = sample_pack("src1");

        let merged1 = import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let merged2 = import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        // 示例包不带分类，两次导入都不应产生分类变化
        assert!(!merged1 && !merged2);

        let n: i64 = meta
            .query_row("SELECT n FROM daily_stats", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 100, "同一个包导两次，计数不能翻倍");

        let table = recorder::month_table_name(&recorder::month_of(1_700_000_000_000));
        let cnt: i64 = events
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1, "事件明细只应插入一次");
    }

    #[test]
    fn app_mapping_and_later_local_record_join() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let pack = sample_pack("src1");
        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();

        // 本机 apps 里应出现按进程名新建的行
        let local_id = local_app_id(&meta, "game.exe").expect("应已建 game.exe");
        // 事件明细挂到了本机 app_id 上，且带 src 标记
        let table = recorder::month_table_name(&recorder::month_of(1_700_000_000_000));
        let (row_app, row_src): (Option<i64>, Option<String>) = events
            .query_row(&format!("SELECT app_id, src FROM {table}"), [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row_app, Some(local_id));
        assert_eq!(row_src.as_deref(), Some("src1"));

        // 模拟「后来装了这个软件」：recorder 按 process upsert，必然命中同一行
        let again = local_app_id(&meta, "game.exe").unwrap();
        assert_eq!(again, local_id, "后装软件后按进程名应命中同一行");
    }

    #[test]
    fn grow_delta_applies_only_difference() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let mut pack = sample_pack("src1");
        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();

        // 对方机器当天又敲了 50 次：n 从 100 涨到 150
        pack.stats[0].n = 150;
        import_pack(
            &pack,
            "src1",
            "p2.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let n: i64 = meta
            .query_row("SELECT n FROM daily_stats", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 150, "第二次只应累加差值 50");

        // 登记表应该有两条
        let cnt: i64 = meta
            .query_row("SELECT COUNT(*) FROM imported_packs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 2);
    }

    #[test]
    fn categories_union_merge_respects_local() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let mut pack = sample_pack("src1");

        // 对方带一个分类与一条映射
        let game = CategoryDef {
            id: "game".into(),
            name: "对手游戏".into(),
            icon: "🎮".into(),
            color: "#ff0000".into(),
            parent_id: None,
            builtin: false,
        };
        pack.categories = serde_json::to_value(vec![game])
            .unwrap()
            .as_array()
            .cloned()
            .unwrap();
        pack.app_categories = vec![("game.exe".to_string(), "game".to_string())];

        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        {
            let s = settings.lock().unwrap();
            assert!(s.categories.iter().any(|c| c.id == "game"));
            assert_eq!(
                s.app_categories.get("game.exe").map(String::as_str),
                Some("game")
            );
        }

        // 本机后来把 game.exe 归到了别的分类：对方的旧映射不得覆盖。
        // 注意 id 不能撞默认分类（work/game 等已存在），否则 normalize 去重
        // 会被误判成「分类有变化」。
        {
            let mut s = settings.lock().unwrap();
            s.categories.push(CategoryDef {
                id: "study".into(),
                name: "学习".into(),
                icon: "📚".into(),
                color: "#0000ff".into(),
                parent_id: None,
                builtin: false,
            });
            s.app_categories.insert("game.exe".into(), "study".into());
        }
        let merged = import_pack(
            &pack,
            "src1",
            "p2.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let s = settings.lock().unwrap();
        assert_eq!(
            s.app_categories.get("game.exe").map(String::as_str),
            Some("study")
        );
        assert!(!merged, "本机优先时再次导入不应再产生分类变化");
    }

    #[test]
    fn app_overrides_union_merge_respects_local() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let settings = Arc::new(Mutex::new(AppSettings::default()));
        let mut pack = sample_pack("src1");
        pack.app_display_names = vec![("chrome.exe".to_string(), "谷歌浏览器".to_string())];
        pack.app_ignored = vec![("spotify.exe".to_string(), true)];

        import_pack(
            &pack,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        {
            let s = settings.lock().unwrap();
            assert_eq!(
                s.app_display_names.get("chrome.exe").map(String::as_str),
                Some("谷歌浏览器")
            );
            assert_eq!(s.app_ignored.get("spotify.exe"), Some(&true));
        }

        // 本机已改过显示名：对方的旧名不得覆盖，且再次导入不应再报「有变化」
        {
            let mut s = settings.lock().unwrap();
            s.app_display_names
                .insert("chrome.exe".to_string(), "我的浏览器".to_string());
        }
        let merged = import_pack(
            &pack,
            "src1",
            "p2.json",
            &meta,
            Some(&events),
            None,
            &settings,
        )
        .unwrap();
        let s = settings.lock().unwrap();
        assert_eq!(
            s.app_display_names.get("chrome.exe").map(String::as_str),
            Some("我的浏览器")
        );
        assert!(!merged, "本机优先时再次导入不应再产生标注变化");
    }

    #[test]
    fn propfind_parse_handles_namespaces_and_closing_tags() {
        let xml = r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:">
  <D:response><D:href>/dav/KuroCatSync/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
  <D:response><D:href>/dav/KuroCatSync/abcd1234/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
  <D:response><D:href>/dav/KuroCatSync/abcd1234/0001234567890_000001_abcd1234.json</D:href><D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat></D:response>
</D:multistatus>"#;
        let entries = parse_propfind_entries(xml);
        assert_eq!(entries.len(), 3, "闭合标签不应被当成值：{:?}", entries);
        assert!(entries[0].1, "带尾斜杠 + collection 应判为目录");
        assert!(entries[1].1);
        assert!(!entries[2].1, "文件不应判为目录");
    }

    /// 回归：坚果云的目录 href 不带尾部斜杠，只有块内 <d:collection/>
    /// 能证明它是目录。曾因只看斜杠把对方机器目录全判成文件，
    /// 导入整段静默跳过。
    #[test]
    fn propfind_parse_jianguoyun_dirs_without_trailing_slash() {
        let xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>"#,
            r#"<d:multistatus xmlns:d="DAV:" xmlns:s="http://ns.jianguoyun.com">"#,
            r#"<d:response><d:href>/dav/KuroCatSync/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getlastmodified>Wed, 25 Nov 2026 05:52:24 GMT</d:getlastmodified></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
            r#"<d:response><d:href>/dav/KuroCatSync/104ba10907eda975</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
            r#"<d:response><d:href>/dav/KuroCatSync/104ba10907eda975/1795585699413_000001_104ba10907eda975.json</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>703052</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
            r#"</d:multistatus>"#,
        );
        let entries = parse_propfind_entries(xml);
        let got: Vec<(String, bool)> = entries;
        assert_eq!(got.len(), 3, "{got:?}");
        // 坚果云式无尾斜杠目录：必须靠 collection 标签判出 is_dir
        assert_eq!(got[1].0, "/dav/KuroCatSync/104ba10907eda975");
        assert!(got[1].1, "坚果云目录（无尾斜杠）必须判为目录");
        assert!(!got[2].1, "json 包是文件");
    }

    #[test]
    fn percent_decode_works() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%E7%8C%AB"), "猫");
        assert_eq!(percent_decode("plain.json"), "plain.json");
        assert_eq!(percent_decode("bad%2"), "bad%2");
    }

    #[test]
    fn day_before_rolls_over() {
        assert_eq!(day_before("2026-11-01"), "2026-10-31");
        assert_eq!(day_before("2026-03-01"), "2026-02-28");
        assert_eq!(day_before("garbage"), "garbage");
    }

    #[test]
    fn pack_name_is_sortable_and_parseable() {
        let name = pack_name(1_700_000_000_000, 42, "abcd1234abcd1234");
        assert_eq!(name, "1700000000000_000042_abcd1234abcd1234_f2.json");
        let ts: i64 = name[..13].parse().unwrap();
        assert_eq!(ts, 1_700_000_000_000);
    }

    /// 防回声核心：导出前剔除汇总值里已导入的贡献。
    #[test]
    fn export_strips_imported_contrib() {
        let meta = mem_meta();
        let events = Connection::open_in_memory().unwrap();
        let pack_in = sample_pack("src1");
        // 模拟 v4.15.2 时代的导入：对方的 stats=100、focus=97 进入本机表
        let mut pack_in = pack_in;
        pack_in.focus = vec![PackRowFocus {
            day: "2026-11-25".into(),
            hour: 9,
            process: "game.exe".into(),
            secs: 97,
        }];
        import_pack(
            &pack_in,
            "src1",
            "p1.json",
            &meta,
            Some(&events),
            None,
            &Arc::new(Mutex::new(AppSettings::default())),
        )
        .unwrap();

        // 本机又自己记了 50：表值 = 150（100 导入 + 50 自记）
        meta.execute("UPDATE daily_stats SET n = n + 50", [])
            .unwrap();

        let mut out = sample_pack("self");
        out.stats = vec![PackRowStats {
            day: "2026-11-25".into(),
            kind: recorder::KIND_KEY_DOWN,
            code: 65,
            n: 150, // 表值
        }];
        out.focus = vec![PackRowFocus {
            day: "2026-11-25".into(),
            hour: 9,
            process: "game.exe".into(),
            secs: 97, // 全是导入的
        }];
        strip_imported_contrib(&meta, &mut out);

        assert_eq!(out.stats.len(), 1);
        assert_eq!(out.stats[0].n, 50, "导出值必须剔除导入贡献 100");
        assert!(out.focus.is_empty(), "纯导入的行应整行丢弃");
    }

    /// 导入侧推进 applied：同一来源值增长时 applied 只加增量，
    /// 且 drop 后（值回落）applied 不减。
    #[test]
    fn merge_state_applied_accumulates_deltas() {
        let meta = mem_meta();
        merge_state_apply(&meta, "src1", "ds|d|0|65", 100, 100).unwrap();
        merge_state_apply(&meta, "src1", "ds|d|0|65", 150, 50).unwrap();
        merge_state_apply(&meta, "src1", "ds|d|0|65", 120, 0).unwrap(); // 回落
        let (last, applied): (i64, i64) = meta
            .query_row(
                "SELECT last_n, applied FROM merge_state WHERE source_id='src1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(last, 120);
        assert_eq!(applied, 150, "applied = 累计实际入账量");
    }

    #[test]
    fn ensure_src_column_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (ts INTEGER NOT NULL);")
            .unwrap();
        ensure_src_column(&conn, "t").unwrap();
        ensure_src_column(&conn, "t").unwrap();
        conn.execute("INSERT INTO t(ts, src) VALUES(1, 'x')", [])
            .unwrap();
    }
}
