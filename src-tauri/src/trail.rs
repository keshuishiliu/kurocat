//! 鼠标轨迹采样 —— 「轨迹」页的数据来源。
//!
//! # 为什么单独一个模块
//!
//! 输入明细（`recorder.rs`）记的是「按下」，鼠标移动是「连续量」：
//! 采样率、体积、清理策略都不一样，混进 `events.db` 会把键位统计和 CSV 导出一起污染。
//! 所以这里另开一个 `trail.db`，只存三列 `(ts, x, y)`。
//!
//! # 隐私边界
//!
//! - 只存 **时间戳 + 屏幕坐标 + 分类 id**（可选）。不存画面、窗口标题、进程名、
//!   任何内容。分类 id 是用户自己在设置里划分的组（如「工作」「游戏」），
//!   用于回放时给轨迹上色；进程名本身绝不落盘，映射成分类在内存里完成。
//! - **默认关闭**。没打开开关时一个字节都不落盘，`push()` 里第一行就返回。
//! - 密码框激活期间不采样（由 `input_hook` 在调用点判断）。
//! - 与 `recorder` 共用 `input-log` 目录，清空 / 保留期清理会一起处理。
//!
//! # 线程纪律
//!
//! `push()` 在 hook dispatcher 线程被调用，只做节流 + 一次 `mpsc::send`，
//! 所有 SQLite IO 都在 `kuro-input-trail` 线程里，绝不反压到输入链路。

use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 采样最短间隔：约 10 Hz。
const SAMPLE_MIN_MS: i64 = 100;
/// 位移小于这个像素数不记，静止时几乎不产生数据。
const SAMPLE_MIN_PX: i64 = 2;
const FLUSH_INTERVAL: Duration = Duration::from_millis(1000);
const FLUSH_BATCH: usize = 1000;
/// 单次查询返回上限（安全网）。查询范围由前端限定为单日（00:00~23:59），
/// 正常一天最多几万个点，远达不到这个值；设大只为防异常范围拉爆 webview。
const MAX_POINTS: usize = 200_000;

static TX: OnceLock<Sender<Msg>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static LAST_TS: AtomicI64 = AtomicI64::new(0);
static LAST_X: AtomicI64 = AtomicI64::new(0);
static LAST_Y: AtomicI64 = AtomicI64::new(0);

/// 进程名 → 分类 id 映射（settings 的 `app_categories` 快照）。
/// `lib.rs` 在启动和 `categories_save` 时整表替换，读取方只拿 Arc，无锁竞争热点。
static CAT_BY_PROCESS: OnceLock<RwLock<Arc<HashMap<String, String>>>> = OnceLock::new();
/// recorder 每 2 秒发布的「当前前台进程所属分类」。None = 锁屏 / 隐私 / 未归类，
/// 轨迹点落 NULL，回放时显示灰色。
static CURRENT_CAT: RwLock<Option<Arc<str>>> = RwLock::new(None);

/// 更新进程名 → 分类映射。settings 保存 / 启动时调用。
pub fn set_category_map(map: HashMap<String, String>) {
    let cell = CAT_BY_PROCESS.get_or_init(|| RwLock::new(Arc::new(HashMap::new())));
    if let Ok(mut guard) = cell.write() {
        *guard = Arc::new(map);
    }
}

/// recorder 前台采样器每轮调用：把「当前前台进程」映射成分类快照。
/// `None` 或未归类都会清空快照——轨迹点落 NULL，隐私窗口/锁屏/未归类语义一致。
pub fn publish_focus_process(process: Option<&str>) {
    let cat = process.and_then(|name| {
        CAT_BY_PROCESS
            .get_or_init(|| RwLock::new(Arc::new(HashMap::new())))
            .read()
            .ok()
            .and_then(|m| m.get(name).cloned())
            .map(|c| -> Arc<str> { Arc::from(c.as_str()) })
    });
    if let Ok(mut guard) = CURRENT_CAT.write() {
        *guard = cat;
    }
}

#[derive(Clone)]
struct Row {
    ts: i64,
    x: i32,
    y: i32,
    cat: Option<Arc<str>>,
}

enum Msg {
    Sample(Row),
    Flush { reply: Option<Sender<()>> },
    Wipe { reply: Sender<()> },
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn db_path() -> PathBuf {
    // 目录硬编码在 recorder 那边，绝不从配置里读
    crate::recorder::log_dir().join("trail.db")
}

// ---------------------------------------------------------------------------
// 对外入口
// ---------------------------------------------------------------------------

/// 投递一个移动采样点。**只允许在 dispatcher 线程调用。**
pub fn push(x: i32, y: i32) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let ts = now_ms();
    let last_ts = LAST_TS.load(Ordering::Relaxed);
    // last_ts == 0 表示这轮还没采过，第一个点直接收
    if last_ts != 0 && ts - last_ts < SAMPLE_MIN_MS {
        return;
    }
    if last_ts != 0 {
        let lx = LAST_X.load(Ordering::Relaxed);
        let ly = LAST_Y.load(Ordering::Relaxed);
        if (x as i64 - lx).abs() < SAMPLE_MIN_PX && (y as i64 - ly).abs() < SAMPLE_MIN_PX {
            return;
        }
    }
    LAST_TS.store(ts, Ordering::Relaxed);
    LAST_X.store(x as i64, Ordering::Relaxed);
    LAST_Y.store(y as i64, Ordering::Relaxed);
    // 前台分类快照：recorder 每 2 秒发布，这里只读。读锁短暂且写者极少
    // （前台切换 / 分类保存），不会反压 hook dispatcher 线程。
    let cat = CURRENT_CAT.read().ok().and_then(|c| c.clone());
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Sample(Row { ts, x, y, cat }));
    }
}

/// 启动时调用。`enabled` 必须是「总开关 && 未暂停 && 轨迹开关」三者与完的结果。
pub fn init(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        start_thread();
    }
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        start_thread();
    } else {
        // 关掉时把缓冲里的点落盘，别让用户以为「关了还写着」
        flush_now();
    }
}

fn flush_now() {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Flush { reply: None });
    }
}

fn start_thread() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<Msg>();
    let _ = TX.set(tx);
    let dir = crate::recorder::log_dir();
    let spawned = std::thread::Builder::new()
        .name("kuro-input-trail".to_string())
        .spawn(move || TrailRecorder::new(dir).run(rx));
    if spawned.is_err() {
        eprintln!("[trail] 无法创建轨迹线程");
    }
}

/// 正常退出前调用：带超时等待写盘完成，避免退出过快丢失尾部采样。
pub fn shutdown() {
    ENABLED.store(false, Ordering::SeqCst);
    if let Some(tx) = TX.get() {
        let (rtx, rrx) = mpsc::channel();
        if tx.send(Msg::Flush { reply: Some(rtx) }).is_ok() {
            let _ = rrx.recv_timeout(Duration::from_millis(1000));
        }
    }
}

/// 清空日志目录之前调用：先关连接、删 trail.db，否则 Windows 上目录删不掉。
pub fn wipe() {
    if let Some(tx) = TX.get() {
        let (rtx, rrx) = mpsc::channel::<()>();
        if tx.send(Msg::Wipe { reply: rtx }).is_ok() {
            let _ = rrx.recv_timeout(Duration::from_secs(5));
        }
    }
    remove_db_files();
}

fn remove_db_files() {
    let path = db_path();
    let base = path.to_string_lossy().to_string();
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{base}{suffix}"));
    }
}

/// 保留期清理：删掉 `cutoff_ts` 之前的采样点。失败只打日志，不影响明细清理。
pub fn prune_before(cutoff_ts: i64) {
    let path = db_path();
    if !path.exists() {
        return;
    }
    match crate::crypto::open_log_db(&path, "trail.db") {
        Ok(conn) => {
            let _ = conn.busy_timeout(Duration::from_millis(2000));
            if let Err(e) = conn.execute("DELETE FROM trail WHERE ts < ?1", params![cutoff_ts]) {
                eprintln!("[trail] 清理旧采样失败: {e}");
            }
        }
        Err(e) => eprintln!("[trail] 打开 trail.db 失败，跳过清理: {e}"),
    }
}

// ---------------------------------------------------------------------------
// 写入线程
// ---------------------------------------------------------------------------

struct TrailRecorder {
    dir: PathBuf,
    conn: Option<Connection>,
    buf: Vec<Row>,
}

impl TrailRecorder {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            conn: None,
            buf: Vec::with_capacity(FLUSH_BATCH),
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        let mut last_flush = Instant::now();
        loop {
            let wait = FLUSH_INTERVAL.saturating_sub(last_flush.elapsed());
            match rx.recv_timeout(wait) {
                Ok(Msg::Sample(row)) => {
                    self.buf.push(row);
                    if self.buf.len() >= FLUSH_BATCH {
                        self.flush();
                        last_flush = Instant::now();
                    }
                }
                Ok(Msg::Flush { reply }) => {
                    self.flush();
                    last_flush = Instant::now();
                    if let Some(tx) = reply {
                        let _ = tx.send(());
                    }
                }
                Ok(Msg::Wipe { reply }) => {
                    self.conn = None;
                    self.buf.clear();
                    remove_db_files();
                    let _ = reply.send(());
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.flush();
                    last_flush = Instant::now();
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.flush();
                    break;
                }
            }
        }
    }

    fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        match self.write() {
            Ok(()) => self.buf.clear(),
            Err(e) => {
                eprintln!("[trail] 写入失败，保留缓冲待重试: {e}");
                if self.buf.len() > FLUSH_BATCH * 8 {
                    let drop_n = self.buf.len() / 2;
                    // 丢掉最老的一半，别让一条坏库把内存吃光
                    let _: Vec<Row> = self.buf.drain(0..drop_n).collect();
                }
            }
        }
    }

    fn write(&mut self) -> Result<(), String> {
        if self.conn.is_none() {
            self.open_conn()?;
        }
        let Some(conn) = self.conn.as_mut() else {
            return Err("轨迹库未就绪".to_string());
        };
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare("INSERT INTO trail(ts, x, y, cat) VALUES(?1, ?2, ?3, ?4)")
                .map_err(|e| e.to_string())?;
            for row in &self.buf {
                stmt.execute(params![
                    row.ts,
                    row.x,
                    row.y,
                    row.cat.as_ref().map(|c| c.as_ref())
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    fn open_conn(&mut self) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
        let conn = crate::crypto::open_log_db(&self.dir.join("trail.db"), "trail.db")?;
        conn.busy_timeout(Duration::from_millis(3000))
            .map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA wal_autocheckpoint = 64;
             CREATE TABLE IF NOT EXISTS trail (
                 ts  INTEGER NOT NULL,
                 x   INTEGER NOT NULL,
                 y   INTEGER NOT NULL,
                 cat TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_trail_ts ON trail(ts);",
        )
        .map_err(|e| format!("初始化 trail.db 失败: {e}"))?;
        // 老库升级：v5.2.1 之前建的 trail 表没有 cat 列。加列失败多半是
        // 「列已存在」，容忍即可；其他错误照常报。
        if let Err(e) = conn.execute("ALTER TABLE trail ADD COLUMN cat TEXT", []) {
            let msg = e.to_string();
            if !msg.contains("duplicate column name") {
                eprintln!("[trail] trail 表加 cat 列失败: {msg}");
            }
        }
        self.conn = Some(conn);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 查询（UI 线程，独立只写连接之外的读写连接）
// ---------------------------------------------------------------------------

fn open_read() -> Result<Connection, String> {
    let path = db_path();
    if !path.exists() {
        return Err("尚无轨迹记录".to_string());
    }
    let conn = crate::crypto::open_log_db(&path, "trail.db")?;
    conn.busy_timeout(Duration::from_millis(2000))
        .map_err(|e| e.to_string())?;
    // 老库可能还没有 src 列（同步模块只在导出/导入时补）：查询要带 src，先补上。
    // 已存在时报 duplicate column name，容忍即可。
    if let Err(e) = conn.execute("ALTER TABLE trail ADD COLUMN src TEXT", []) {
        let msg = e.to_string();
        if !msg.contains("duplicate column name") {
            eprintln!("[trail] trail 表补 src 列失败: {msg}");
        }
    }
    Ok(conn)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrailRange {
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub points: i64,
}

pub fn range() -> TrailRange {
    let mut out = TrailRange {
        first_ts: None,
        last_ts: None,
        points: 0,
    };
    let Ok(conn) = open_read() else {
        return out;
    };
    if let Ok((min, max, n)) = conn.query_row(
        "SELECT MIN(ts), MAX(ts), COUNT(*) FROM trail",
        [],
        |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    ) {
        out.first_ts = min;
        out.last_ts = max;
        out.points = n;
    }
    out
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrailPoint {
    pub t: i64,
    pub x: i32,
    pub y: i32,
    /// 采样时前台进程所属的分类 id。None = 锁屏/隐私窗口/未归类/老数据。
    pub cat: Option<String>,
    /// 采样点来源机器的 machine_id。None = 本机采样；Some = 同步导入的远端点。
    /// 回放时相邻两点来源不同必须断线，否则两台机器同时使用会画出
    /// 横穿屏幕的假轨迹。老库没有 src 列，open_read 会先补上，全部落 None。
    pub src: Option<String>,
}

/// 取 `[from_ts, to_ts]` 区间内的**全部**采样点，不抽稀。
///
/// 前端把范围限定为单日（00:00~23:59），一天最多几万个点，全量返回即可；
/// 抽稀逻辑已随「近 7 天」视图一起移除。
pub fn points(from_ts: i64, to_ts: i64, max_points: usize) -> Result<Vec<TrailPoint>, String> {
    if to_ts <= from_ts {
        return Ok(Vec::new());
    }
    let path = db_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_read()?;
    let max = max_points.clamp(500, MAX_POINTS);
    let mut stmt = conn
        .prepare(
            "SELECT ts, x, y, cat, src FROM trail \
             WHERE ts >= ?1 AND ts <= ?2 ORDER BY ts LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![from_ts, to_ts, max as i64], |r| {
            Ok(TrailPoint {
                t: r.get(0)?,
                x: r.get(1)?,
                y: r.get(2)?,
                cat: r.get(3).unwrap_or(None),
                src: r.get(4).unwrap_or(None),
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}
