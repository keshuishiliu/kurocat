//! 应用元信息：exe 完整路径、显示名（多为软件自带中文名）、版本号、真实图标。
//!
//! 输入记录里只存进程名（`chrome.exe`），数据库既没有路径也没有图标。这里按需现查：
//!
//! 1. 枚举运行中的进程，建立「exe 名 → 完整路径」映射（最准，正在跑的程序一定能拿到）；
//! 2. 没在跑的程序走注册表 `App Paths`，已安装软件基本都会登记；
//! 3. 拿到路径后读 exe 的版本资源取 `FileDescription` / `ProductName` / 文件版本；
//! 4. 用 `PrivateExtractIconsW` 抽出 48×48 图标，转成 ICO 字节再 base64 成 data URL。
//!
//! 结果按进程名缓存在进程内：切页、重进统计窗口都不重复解析（图标提取要加载资源，最贵）。
//! 查不到的字段一律 `None`，由前端降级成首字母占位，不报错。

use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 图标取多大。前端按 40px 显示，48 在 2x 屏上也不糊。
#[cfg(windows)]
const ICON_PX: i32 = 48;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppMeta {
    /// 进程名，和 `settings.json` 里 `app_categories` 的 key 完全一致，前端拿它做映射。
    pub process: String,
    /// 优先 exe 版本资源里的文件说明（微信 → 「微信」），没有则退回产品名。
    pub display_name: Option<String>,
    /// 文件版本，形如 `4.18.1`。
    pub version: Option<String>,
    /// exe 完整路径。
    pub exe_path: Option<String>,
    /// `data:image/x-icon;base64,...`
    pub icon: Option<String>,
}

fn cache() -> &'static Mutex<HashMap<String, AppMeta>> {
    static CACHE: OnceLock<Mutex<HashMap<String, AppMeta>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// ⑤ 图标本地缓存（meta.db 的 app_icons 表）
//
// 图标本来只活在进程内存里，重启就没了；而且对方机器同步来的数据在本机
// 现查不到（软件没装），只能永远占位符。这里给图标加一层落盘缓存：
// 现查成功 → 整行刷新（程序在跑时路径最准，天然就是「打开程序时更新」）；
// 现查失败 → 回查缓存兜底（「否则就用旧图标」，含同步带来的）。
// ---------------------------------------------------------------------------

fn icon_db_path() -> PathBuf {
    crate::recorder::log_dir().join("meta.db")
}

/// 打开 meta.db 并确保 app_icons 表存在。库不存在返回 None——图标缓存只是
/// 展示性数据，绝不为了它把 meta.db 先建出来（那是 recorder 的地盘）。
fn open_icon_db() -> Option<Connection> {
    let path = icon_db_path();
    if !path.exists() {
        return None;
    }
    let conn = crate::crypto::open_log_db(&path, "meta.db").ok()?;
    conn.busy_timeout(Duration::from_millis(2000)).ok()?;
    if conn
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS app_icons (
                 process TEXT PRIMARY KEY,
                 icon    TEXT NOT NULL
             ) WITHOUT ROWID;",
        )
        .is_err()
    {
        return None;
    }
    Some(conn)
}

/// 图标指纹 + 版本时间。同步模块靠它判断「哪个新用哪个」：
/// 只有图标内容真的变了才推进 `updated_at`，否则重复导出不会反复上传。
pub(crate) fn icon_hash(icon: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(icon.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn ensure_icon_state_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS icon_state (
             process    TEXT PRIMARY KEY,
             hash       TEXT NOT NULL,
             updated_at INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )
    .map_err(|e| format!("建 icon_state 表失败: {e}"))
}

/// 读取本机缓存的图标（供同步模块比较/上传用）。
pub(crate) fn cached_icon(conn: &Connection, process: &str) -> Option<String> {
    conn.query_row(
        "SELECT icon FROM app_icons WHERE process = ?1",
        params![process],
        |r| r.get(0),
    )
    .ok()
}

/// 该机器 id 是否为当前机器（图标同时间戳时的决胜规则：非本机才覆盖）。
pub(crate) fn is_local_machine(machine_id: &str) -> bool {
    match crate::sync::current_machine_id() {
        Ok(Some(id)) => id == machine_id,
        _ => false,
    }
}

/// 本机图标的版本：(hash, updated_at)。没有记录时 updated_at = 0。
pub(crate) fn icon_state(conn: &Connection, process: &str) -> Option<(String, i64)> {
    conn.query_row(
        "SELECT hash, updated_at FROM icon_state WHERE process = ?1",
        params![process],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )
    .ok()
}

/// 写入图标及其版本。`now` 由调用方给（同步导入时用云端时间戳，本机现查用当前时间）。
pub(crate) fn set_icon_with_state(
    conn: &Connection,
    process: &str,
    icon: &str,
    now: i64,
) -> Result<(), String> {
    ensure_icon_state_table(conn)?;
    let hash = icon_hash(icon);
    conn.execute(
        "INSERT INTO app_icons(process, icon) VALUES(?1, ?2)
         ON CONFLICT(process) DO UPDATE SET icon = excluded.icon",
        params![process, icon],
    )
    .map_err(|e| format!("写图标缓存失败: {e}"))?;
    conn.execute(
        "INSERT INTO icon_state(process, hash, updated_at) VALUES(?1, ?2, ?3)
         ON CONFLICT(process) DO UPDATE SET hash = excluded.hash, updated_at = excluded.updated_at",
        params![process, hash, now],
    )
    .map_err(|e| format!("写图标版本失败: {e}"))?;
    Ok(())
}

/// 现查成功的图标写进本地缓存。失败静默：图标缓存坏了不能影响统计展示。
/// 内容没变化时不推进 `updated_at`，避免每轮同步都误判为「有更新」而重复上传。
fn persist_icons(metas: &[AppMeta]) {
    let fresh: Vec<(&str, &str)> = metas
        .iter()
        .filter_map(|m| m.icon.as_deref().map(|i| (m.process.as_str(), i)))
        .collect();
    if fresh.is_empty() {
        return;
    }
    let Some(conn) = open_icon_db() else {
        return;
    };
    if ensure_icon_state_table(&conn).is_err() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    for (process, icon) in fresh {
        let changed = match icon_state(&conn, process) {
            Some((old_hash, _)) => old_hash != icon_hash(icon),
            None => true,
        };
        if changed {
            let _ = set_icon_with_state(&conn, process, icon, now);
        }
    }
}

/// 现查不到图标的进程，回查本地缓存兜底。缓存里也没有就维持 None，
/// 前端照旧降级成首字母占位。
fn fill_icons_from_cache(metas: &mut [AppMeta]) {
    let missing: Vec<&str> = metas
        .iter()
        .filter(|m| m.icon.is_none())
        .map(|m| m.process.as_str())
        .collect();
    if missing.is_empty() {
        return;
    }
    let Some(conn) = open_icon_db() else {
        return;
    };
    for m in metas.iter_mut() {
        if m.icon.is_some() {
            continue;
        }
        if let Ok(icon) = conn.query_row(
            "SELECT icon FROM app_icons WHERE process = ?1",
            params![m.process],
            |r| r.get::<_, String>(0),
        ) {
            m.icon = Some(icon);
        }
    }
}

/// 批量解析。同步实现，调用方负责放到阻塞线程池里跑。
pub fn resolve_many(processes: Vec<String>) -> Vec<AppMeta> {
    #[cfg(windows)]
    {
        return resolve_many_windows(processes);
    }
    #[cfg(not(windows))]
    {
        let mut out: Vec<AppMeta> = processes
            .into_iter()
            .map(|p| AppMeta {
                process: p,
                display_name: None,
                version: None,
                exe_path: None,
                icon: None,
            })
            .collect();
        // 本机解析不了（无 NSWorkspace / .desktop 实现），但同步带来的缓存图标可用
        fill_icons_from_cache(&mut out);
        out
    }
}

#[cfg(windows)]
fn resolve_many_windows(processes: Vec<String>) -> Vec<AppMeta> {
    let running = running_process_paths();
    let mut out: Vec<AppMeta> = Vec::with_capacity(processes.len());
    for raw in processes {
        let key = raw.to_ascii_lowercase();
        {
            let hit = cache().lock().unwrap().get(&key).cloned();
            if let Some(meta) = hit {
                out.push(meta);
                continue;
            }
        }
        let meta = resolve_one(&raw, &running);
        // 「什么都没解析到」的结果不进缓存：软件可能是刚装的，下一次查询
        // 就该拿到图标和路径了。缓存住 miss 反而把「后装软件」冻在占位符上。
        if meta.exe_path.is_some() {
            cache().lock().unwrap().insert(key, meta.clone());
        }
        out.push(meta);
    }
    // 打开程序时更新图标：现查成功的整行刷新进本地缓存
    persist_icons(&out);
    // 现查失败的（本机没装的软件、抽图标失败的）用缓存里的旧图标兜底
    fill_icons_from_cache(&mut out);
    out
}

#[cfg(windows)]
fn resolve_one(process: &str, running: &HashMap<String, String>) -> AppMeta {
    let mut meta = AppMeta {
        process: process.to_string(),
        display_name: None,
        version: None,
        exe_path: None,
        icon: None,
    };

    let path = running
        .get(&process.to_ascii_lowercase())
        .cloned()
        .or_else(|| lookup_app_path(process));

    if let Some(exe) = path {
        let info = exe_version_info(&exe);
        meta.display_name = info.description.or(info.product);
        meta.version = info.version;
        meta.icon = icon_data_url(&exe);
        meta.exe_path = Some(exe);
    }

    meta
}

// ---------------------------------------------------------------------------
// ① 运行中的进程
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn running_process_paths() -> HashMap<String, String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut map: HashMap<String, String> = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return map;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name = wide_buf_to_string(&entry.szExeFile);
                if !name.is_empty() {
                    let key = name.to_ascii_lowercase();
                    // 同名进程可能有多个实例，保留第一个能读到路径的即可
                    if !map.contains_key(&key) {
                        if let Some(path) = process_image_path(entry.th32ProcessID) {
                            map.insert(key, path);
                        }
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        windows_sys::Win32::Foundation::CloseHandle(snap);
    }
    map
}

#[cfg(windows)]
fn process_image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

// ---------------------------------------------------------------------------
// ② 注册表 App Paths
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn lookup_app_path(process: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let sub = format!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{}",
        process
    );
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(raw) = read_default_string(root, &sub) {
            if let Some(path) = normalize_exe_path(&raw) {
                if std::path::Path::new(&path).is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}

/// 读某个注册表键的默认值（REG_SZ / REG_EXPAND_SZ）。
#[cfg(windows)]
fn read_default_string(
    root: windows_sys::Win32::System::Registry::HKEY,
    sub: &str,
) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, KEY_READ, REG_EXPAND_SZ, REG_SZ,
    };

    unsafe {
        let wsub = to_wide(sub);
        let mut key: windows_sys::Win32::System::Registry::HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wsub.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let mut kind = 0u32;
        let rc = RegQueryValueExW(
            key,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        );
        RegCloseKey(key);
        if rc != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
            return None;
        }
        let units = (len as usize / 2).min(buf.len());
        let text = wide_buf_to_string(&buf[..units]);
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

/// 注册表里的可执行路径可能带引号、尾随 `,0` 或环境变量，统一收拾成纯路径。
#[cfg(windows)]
fn normalize_exe_path(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    if s.starts_with('"') {
        if let Some(end) = s[1..].find('"') {
            s = s[1..=end].to_string();
        }
    } else if let Some(pos) = s.to_ascii_lowercase().rfind(",0") {
        // `C:\path\app.exe,0` 这种图标索引写法
        if s[pos..].trim() == ",0" {
            s.truncate(pos);
        }
    }
    let s = s.trim().trim_matches('"').trim().to_string();
    if s.is_empty() || !s.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }
    Some(s)
}

// ---------------------------------------------------------------------------
// ③ exe 版本资源
// ---------------------------------------------------------------------------

#[cfg(windows)]
struct VersionInfo {
    description: Option<String>,
    product: Option<String>,
    version: Option<String>,
}

#[cfg(windows)]
fn exe_version_info(path: &str) -> VersionInfo {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };

    let mut out = VersionInfo {
        description: None,
        product: None,
        version: None,
    };

    unsafe {
        let wpath = to_wide(path);
        let size = GetFileVersionInfoSizeW(wpath.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return out;
        }
        let mut block = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            wpath.as_ptr(),
            0,
            size,
            block.as_mut_ptr() as *mut core::ffi::c_void,
        ) == 0
        {
            return out;
        }

        // 固定版本信息：major.minor.build[.revision]
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        let root = to_wide("\\");
        if VerQueryValueW(
            block.as_ptr() as *const core::ffi::c_void,
            root.as_ptr(),
            &mut ptr,
            &mut len,
        ) != 0
            && !ptr.is_null()
            && len as usize >= std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            let fixed = &*(ptr as *const VS_FIXEDFILEINFO);
            if fixed.dwSignature == 0xFEEF04BD {
                let ms = fixed.dwFileVersionMS;
                let ls = fixed.dwFileVersionLS;
                let (major, minor) = (ms >> 16, ms & 0xFFFF);
                let (build, revision) = (ls >> 16, ls & 0xFFFF);
                out.version = Some(if revision == 0 {
                    format!("{}.{}.{}", major, minor, build)
                } else {
                    format!("{}.{}.{}.{}", major, minor, build, revision)
                });
            }
        }

        // 字符串表：先取第一个语言/代码页，再读 FileDescription / ProductName
        let mut lang_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut lang_len: u32 = 0;
        let var = to_wide("\\VarFileInfo\\Translation");
        let mut lang_id: u32 = 0x0409; // 兜底：英文(美国)
        let mut code_page: u32 = 0x04B0; // 兜底：Unicode
        if VerQueryValueW(
            block.as_ptr() as *const core::ffi::c_void,
            var.as_ptr(),
            &mut lang_ptr,
            &mut lang_len,
        ) != 0
            && !lang_ptr.is_null()
            && lang_len >= 4
        {
            let pair = lang_ptr as *const u16;
            lang_id = *pair as u32;
            code_page = *pair.add(1) as u32;
        }

        let read_string = |field: &str| -> Option<String> {
            let sub = to_wide(&format!(
                "\\StringFileInfo\\{:04x}{:04x}\\{}",
                lang_id, code_page, field
            ));
            let mut value_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut value_len: u32 = 0;
            let rc = VerQueryValueW(
                block.as_ptr() as *const core::ffi::c_void,
                sub.as_ptr(),
                &mut value_ptr,
                &mut value_len,
            );
            if rc == 0 || value_ptr.is_null() || value_len == 0 {
                return None;
            }
            // VerQueryValueW 对字符串值返回的长度是「WCHAR 个数（含结尾 null）」，
            // 不是字节数——按字节数 /2 会把显示名砍掉一半（「Microsoft Edge」→「Microso」）。
            // 这里直接按第一个 null 截断，语义与 wide_buf_to_string 一致。
            let chars = std::slice::from_raw_parts(value_ptr as *const u16, value_len as usize);
            let end = chars.iter().position(|c| *c == 0).unwrap_or(chars.len());
            let text = String::from_utf16_lossy(&chars[..end]);
            let text = text.trim().to_string();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        };

        out.description = read_string("FileDescription");
        out.product = read_string("ProductName");
    }

    out
}

// ---------------------------------------------------------------------------
// ④ 图标 → ICO data URL
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn icon_data_url(path: &str) -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, PrivateExtractIconsW, LR_DEFAULTCOLOR,
    };

    unsafe {
        let wpath = to_wide(path);
        let mut hicon: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        let count = PrivateExtractIconsW(
            wpath.as_ptr(),
            0,
            ICON_PX,
            ICON_PX,
            &mut hicon,
            std::ptr::null_mut(),
            1,
            LR_DEFAULTCOLOR,
        );
        if count == 0 || hicon.is_null() {
            return None;
        }
        let bytes = hicon_to_ico(hicon);
        DestroyIcon(hicon);
        bytes.map(|b| format!("data:image/x-icon;base64,{}", base64(&b)))
    }
}

/// HICON → 单张 32bpp ICO。前端 `<img>` 直接吃这个格式，不用引第三方编码库。
#[cfg(windows)]
unsafe fn hicon_to_ico(hicon: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetIconInfo, ICONINFO};

    let mut info: ICONINFO = std::mem::zeroed();
    if GetIconInfo(hicon, &mut info) == 0 {
        return None;
    }

    let mut bmp: BITMAP = std::mem::zeroed();
    let got_object = GetObjectW(
        info.hbmColor,
        std::mem::size_of::<BITMAP>() as i32,
        &mut bmp as *mut _ as *mut core::ffi::c_void,
    );
    if got_object == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        DeleteObject(info.hbmColor);
        DeleteObject(info.hbmMask);
        return None;
    }

    let w = bmp.bmWidth;
    let h = bmp.bmHeight;

    let dc = GetDC(std::ptr::null_mut());
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w;
    // 正高度 = bottom-up。ICO 里的像素同样是自下而上，省一次翻转。
    bi.bmiHeader.biHeight = h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;

    let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
    let scanlines = GetDIBits(
        dc,
        info.hbmColor,
        0,
        h as u32,
        pixels.as_mut_ptr() as *mut core::ffi::c_void,
        &mut bi,
        DIB_RGB_COLORS,
    );
    ReleaseDC(std::ptr::null_mut(), dc);
    DeleteObject(info.hbmColor);
    DeleteObject(info.hbmMask);

    if scanlines == 0 {
        return None;
    }

    // 老图标没有 alpha 通道（全靠 AND mask 表示透明），这种一律按不透明处理。
    if !pixels.chunks_exact(4).any(|px| px[3] != 0) {
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    // AND mask：每行按 32 位对齐，1 表示透明。
    let mask_stride = (((w + 31) / 32) * 4) as usize;
    let mut mask = vec![0u8; mask_stride * h as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            if pixels[(y * w as usize + x) * 4 + 3] == 0 {
                mask[y * mask_stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }

    let image_size = 40 + pixels.len() + mask.len();
    let mut ico = Vec::with_capacity(22 + image_size);
    // ICONDIR
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    // ICONDIRENTRY（256 要写 0）
    ico.push(if w >= 256 { 0 } else { w as u8 });
    ico.push(if h >= 256 { 0 } else { h as u8 });
    ico.push(0);
    ico.push(0);
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&(image_size as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    // BITMAPINFOHEADER：高度写两倍，因为后面还有 AND mask
    ico.extend_from_slice(&40u32.to_le_bytes());
    ico.extend_from_slice(&w.to_le_bytes());
    ico.extend_from_slice(&(h * 2).to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes());
    ico.extend_from_slice(&((pixels.len() + mask.len()) as u32).to_le_bytes());
    ico.extend_from_slice(&[0u8; 16]);
    ico.extend_from_slice(&pixels);
    ico.extend_from_slice(&mask);
    Some(ico)
}

#[cfg(windows)]
fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn wide_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn normalize_handles_registry_quirks() {
        assert_eq!(
            normalize_exe_path("\"C:\\Program Files\\App\\app.exe\",0").as_deref(),
            Some("C:\\Program Files\\App\\app.exe")
        );
        assert_eq!(
            normalize_exe_path("D:\\tools\\npp.exe,0").as_deref(),
            Some("D:\\tools\\npp.exe")
        );
        assert_eq!(
            normalize_exe_path("C:\\a\\b.exe").as_deref(),
            Some("C:\\a\\b.exe")
        );
        assert_eq!(normalize_exe_path("C:\\a\\b.dll"), None);
        assert_eq!(normalize_exe_path("   "), None);
    }

    #[test]
    fn resolves_current_exe_with_icon() {
        // 自身一定在运行，路径必然能查到；图标按 Windows 构建应该有。
        let meta = resolve_many(vec![std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "KuroCat.exe".to_string())]);
        assert_eq!(meta.len(), 1);
        assert!(meta[0].exe_path.is_some(), "运行中的进程必须解析出路径");
    }

    #[test]
    fn unknown_process_does_not_panic() {
        let meta = resolve_many(vec!["definitely-not-a-real-app.exe".to_string()]);
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].process, "definitely-not-a-real-app.exe");
    }
}
