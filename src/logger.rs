//! Acer Predator Core Telemetry Logger Engine
//!
//! Hệ thống ghi log lịch sử telemetry (CSV RFC 4180 gồm 19 cột thân thiện Excel, UTF-8 không BOM, `\n`)
//! chạy trên một OS thread tách biệt (`telemetry-logger`, stack 128 KB), giao tiếp qua bounded channel
//! không chặn (non-blocking `try_send`) để bảo toàn tuyệt đối nhịp 200ms của ThermalGovernor.
//!
//! Đặc tính an toàn vận hành trên Windows:
//! - Kiến trúc RAM Batch Buffer (`16 KB` / `flush_interval_secs`) + Open-Append-Close: không giữ mở
//!   file handle giữa các đợt flush để Microsoft Excel mở đúp không gặp `"File in Use"`.
//! - Mở file với `share_mode(0x7)` (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`).
//! - Xoay vòng kép kiểu Append-and-Roll-Forward theo ngày mới, ngưỡng dung lượng hoặc lệch schema header.
//! - Tự động nhảy sang `_02.csv`, `_03.csv` khi gặp `ERROR_SHARING_VIOLATION` (OS error 32/33) hoặc Header-Mismatch.
//! - Tự động fallback thư mục ghi an toàn 4 tầng để tránh `PermissionDenied` trong `Program Files`.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use crate::config::LoggingConfig;
use crate::telemetry::{TelemetrySample, TelemetrySnapshotMeta};

/// Header CSV chuẩn RFC 4180 gồm 19 cột ASCII (tách `date`, `time` và chuyển `epoch_s` xuống cột cuối).
pub const CSV_HEADER: &str = "date,time,cpu_temp_c,gpu_temp_c,sys_temp_c,cpu_power_w,gpu_power_w,cpu_mhz,gpu_mhz,cpu_fan_pct,gpu_fan_pct,cpu_fan_rpm,gpu_fan_rpm,fan_profile,gov_enabled,gov_phase,gov_cap_mhz,gov_epp,epoch_s";

/// Số file `telemetry_*.csv` tối đa được giữ lại trong thư mục log.
const MAX_TELEMETRY_LOG_FILES: usize = 60;

/// Chu kỳ dọn dẹp log cũ định kỳ trên luồng nền (15 phút).
const CLEANUP_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Ngưỡng kích thước RAM batch buffer (16 KB) kích hoạt flush ngay xuống đĩa.
const RAM_BATCH_FLUSH_BYTES: usize = 16 * 1024;

/// Kích thước bộ đệm ghi đĩa cho thao tác xuất snapshot (8 KB).
const LOG_WRITER_CAPACITY: usize = 8192;

/// Dung lượng hàng đợi bounded channel giữa worker điều khiển và luồng ghi log.
const LOG_CHANNEL_CAPACITY: usize = 256;

/// Thời gian chờ tối đa khi đồng bộ flush / shutdown (ms).
const SYNC_WAIT_TIMEOUT_MS: u64 = 1500;

/// Số byte tối đa đọc từ đầu file để kiểm tra khớp `CSV_HEADER`.
const HEADER_PROBE_BYTES: usize = 512;

/// Hiệu số giây giữa Windows FILETIME epoch (1601-01-01) và Unix epoch (1970-01-01).
const WINDOWS_EPOCH_DIFF_SECS: u64 = 11_644_473_600;

/// Số ticks 100-nanosecond trong 1 giây.
const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;

/// Thư mục log đang hoạt động trên toàn cục để Tray / UI / Backend truy cập nhanh.
static ACTIVE_LOG_DIR: OnceLock<RwLock<PathBuf>> = OnceLock::new();

/// Tham chiếu yếu tới logger đang chạy để `open_log_folder()` xả dữ liệu RAM mới nhất trước khi mở Explorer.
static ACTIVE_LOGGER_FLUSH: OnceLock<Mutex<Option<Weak<ActiveLoggerHandle>>>> = OnceLock::new();

/// Bộ đếm tuần tự đảm bảo tên file probe không xung đột giữa các luồng chạy song song.
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Thời gian địa phương gọn nhẹ sử dụng trực tiếp Win32 `SYSTEMTIME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl LocalDateTime {
    #[inline]
    fn from_system_time(st: &SYSTEMTIME) -> Self {
        Self {
            year: st.wYear,
            month: st.wMonth,
            day: st.wDay,
            hour: st.wHour,
            minute: st.wMinute,
            second: st.wSecond,
        }
    }

    /// Lấy thời gian địa phương hiện tại từ Win32 `GetLocalTime`.
    pub fn now() -> Self {
        let st = unsafe { GetLocalTime() };
        Self::from_system_time(&st)
    }

    /// Quy đổi Unix epoch (giây) sang giờ địa phương thông qua `FILETIME` -> `SYSTEMTIME`.
    pub fn from_epoch_secs(epoch_s: u64) -> Self {
        let total_ticks_u128 =
            (epoch_s as u128 + WINDOWS_EPOCH_DIFF_SECS as u128) * FILETIME_TICKS_PER_SEC as u128;
        let total_ticks = total_ticks_u128.min(i64::MAX as u128) as u64;

        let ft = FILETIME {
            dwLowDateTime: (total_ticks & 0xFFFF_FFFF) as u32,
            dwHighDateTime: (total_ticks >> 32) as u32,
        };

        unsafe {
            let mut utc_st = SYSTEMTIME::default();
            if FileTimeToSystemTime(&ft, &mut utc_st).is_ok() {
                let mut local_st = SYSTEMTIME::default();
                if SystemTimeToTzSpecificLocalTime(None, &utc_st, &mut local_st).is_ok() {
                    return Self::from_system_time(&local_st);
                }
                return Self::from_system_time(&utc_st);
            }
        }

        Self::now()
    }

    /// Định dạng khóa ngày `YYYY-MM-DD`.
    pub fn date_key(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Định dạng chuỗi giờ `HH:MM:SS` (8 ký tự, hiển thị gọn trong cột mặc định Excel).
    pub fn time_str(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }

    /// Định dạng mốc thời gian đầy đủ `YYYY-MM-DD HH:MM:SS`.
    pub fn timestamp_str(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Định dạng hậu tố tên file `YYYY-MM-DD_HHMMSS`.
    pub fn filename_stamp(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Trả về thời gian Unix epoch hiện tại tính bằng giây.
pub fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Định dạng chuỗi timestamp địa phương từ `epoch_s` (fallback về thời điểm hiện tại nếu `epoch_s == 0`).
pub fn format_epoch_or_now(epoch_s: u64) -> String {
    if epoch_s == 0 {
        LocalDateTime::now().timestamp_str()
    } else {
        LocalDateTime::from_epoch_secs(epoch_s).timestamp_str()
    }
}

/// Bản ghi dữ liệu telemetry đầy đủ cho một dòng CSV 19 cột.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryLogRecord {
    pub epoch_s: u64,
    pub cpu_temp: u8,
    pub gpu_temp: u8,
    pub sys_temp: u8,
    pub cpu_power_dw: u16,
    pub gpu_power_dw: u16,
    pub cpu_mhz: u16,
    pub gpu_mhz: u16,
    pub cpu_fan_pct: u8,
    pub gpu_fan_pct: u8,
    pub cpu_fan_rpm: u16,
    pub gpu_fan_rpm: u16,
    pub fan_profile: &'static str,
    pub gov_enabled: bool,
    pub gov_phase: &'static str,
    pub gov_cap_mhz: u32,
    pub gov_epp: u8,
}

impl TelemetryLogRecord {
    fn append_csv_fields(&self, out: &mut String, date_str: &str, time_str: &str) {
        push_csv_field(out, date_str);
        out.push(',');
        push_csv_field(out, time_str);
        let _ = write!(
            out,
            ",{},{},{},{:.1},{:.1},{},{},{},{},{},{},",
            self.cpu_temp,
            self.gpu_temp,
            self.sys_temp,
            self.cpu_power_dw as f32 / 10.0,
            self.gpu_power_dw as f32 / 10.0,
            self.cpu_mhz,
            self.gpu_mhz,
            self.cpu_fan_pct,
            self.gpu_fan_pct,
            self.cpu_fan_rpm,
            self.gpu_fan_rpm,
        );
        push_csv_field(out, self.fan_profile);
        let gov_flag = if self.gov_enabled { 1u8 } else { 0u8 };
        let _ = write!(out, ",{gov_flag},");
        push_csv_field(out, self.gov_phase);
        let _ = write!(
            out,
            ",{},{},{}",
            self.gov_cap_mhz, self.gov_epp, self.epoch_s
        );
    }

    /// Định dạng thành một dòng CSV chuẩn RFC 4180 gồm 19 cột (`date,time,...,epoch_s`, không kèm `\n`).
    pub fn format_csv_fields(&self, date_str: &str, time_str: &str) -> String {
        let mut out = String::with_capacity(144);
        self.append_csv_fields(&mut out, date_str, time_str);
        out
    }

    /// Định dạng dòng CSV 19 cột từ chuỗi timestamp `"YYYY-MM-DD HH:MM:SS"`.
    pub fn format_csv_line(&self, ts_str: &str) -> String {
        let (date_str, time_str) = ts_str.split_once(' ').unwrap_or((ts_str, ""));
        self.format_csv_fields(date_str, time_str)
    }
}

/// Đẩy một trường văn bản vào buffer CSV theo chuẩn RFC 4180 (chỉ bọc dấu ngoặc kép khi cần).
fn push_csv_field(out: &mut String, field: &str) {
    if field.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

/// Kiểm tra thực tế khả năng tạo thư mục và ghi/xóa file probe trong thư mục ứng viên.
fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".write_test_{}_{}", std::process::id(), seq));

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0x7);
    }

    match opts.open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Phân giải thư mục lưu log theo chuỗi fallback an toàn 4 tầng:
/// 1. `configured_dir.trim()` (nếu không rỗng).
/// 2. `<exe_dir>\logs`.
/// 3. `%LOCALAPPDATA%\PredatorFanCtl\logs`.
/// 4. `%TEMP%\PredatorFanCtl\logs`.
pub fn resolve_log_dir(configured_dir: &str) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);

    let trimmed = configured_dir.trim();
    if !trimmed.is_empty() {
        candidates.push(PathBuf::from(trimmed));
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(parent) = exe_path.parent() {
            candidates.push(parent.join("logs"));
        }
    }

    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        if !local_app_data.is_empty() {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("PredatorFanCtl")
                    .join("logs"),
            );
        }
    }

    let temp_fallback = std::env::temp_dir().join("PredatorFanCtl").join("logs");
    candidates.push(temp_fallback.clone());

    for candidate in &candidates {
        if is_dir_writable(candidate) {
            return candidate.clone();
        }
    }

    temp_fallback
}

fn active_dir_lock() -> &'static RwLock<PathBuf> {
    ACTIVE_LOG_DIR.get_or_init(|| RwLock::new(resolve_log_dir("")))
}

fn update_dir_lock(lock: &RwLock<PathBuf>, path: &Path) {
    match lock.write() {
        Ok(mut guard) => *guard = path.to_path_buf(),
        Err(poisoned) => *poisoned.into_inner() = path.to_path_buf(),
    }
}

fn set_global_active_log_dir(path: &Path) {
    if let Some(lock) = ACTIVE_LOG_DIR.get() {
        update_dir_lock(lock, path);
    } else {
        let _ = ACTIVE_LOG_DIR.set(RwLock::new(path.to_path_buf()));
    }
}

/// Trả về đường dẫn thư mục log đang hoạt động trên toàn cục.
pub fn current_log_dir() -> PathBuf {
    let lock = active_dir_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn active_logger_flush_lock() -> &'static Mutex<Option<Weak<ActiveLoggerHandle>>> {
    ACTIVE_LOGGER_FLUSH.get_or_init(|| Mutex::new(None))
}

fn register_active_logger_flush(handle: &Arc<ActiveLoggerHandle>) {
    let lock = active_logger_flush_lock();
    match lock.lock() {
        Ok(mut guard) => *guard = Some(Arc::downgrade(handle)),
        Err(poisoned) => *poisoned.into_inner() = Some(Arc::downgrade(handle)),
    }
}

fn clear_active_logger_flush_if_matches(handle: &Arc<ActiveLoggerHandle>) {
    let lock = active_logger_flush_lock();
    let mut guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard
        .as_ref()
        .and_then(Weak::upgrade)
        .is_some_and(|current| Arc::ptr_eq(&current, handle))
    {
        *guard = None;
    }
}

/// Xả ngay dữ liệu đang nằm trong RAM buffer của logger hoạt động xuống đĩa (nếu có).
pub fn flush_active_logger() {
    let maybe_handle = {
        let lock = active_logger_flush_lock();
        let guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.as_ref().and_then(Weak::upgrade)
    };
    if let Some(handle) = maybe_handle {
        flush_via_handle(&handle);
    }
}

/// Đảm bảo dữ liệu đệm mới nhất được flush xuống đĩa, thư mục log tồn tại và mở trực tiếp bằng `explorer.exe`.
pub fn open_log_folder() -> std::io::Result<PathBuf> {
    flush_active_logger();
    let dir = current_log_dir();
    fs::create_dir_all(&dir)?;
    std::process::Command::new("explorer.exe")
        .arg(&dir)
        .spawn()?;
    Ok(dir)
}

/// Lệnh giao tiếp gửi sang luồng nền `telemetry-logger`.
#[derive(Debug, Clone)]
pub enum LogCommand {
    Record(TelemetryLogRecord),
    FlushNow,
    UpdateConfig(LoggingConfig),
    Shutdown,
}

#[derive(Default)]
struct FlushState {
    requested: u64,
    completed: u64,
}

struct ActiveLoggerHandle {
    tx: SyncSender<LogCommand>,
    worker_alive: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    flush_state: Arc<(Mutex<FlushState>, Condvar)>,
}

fn flush_via_handle(handle: &ActiveLoggerHandle) {
    if !handle.worker_alive.load(Ordering::Acquire)
        || handle.shutdown_requested.load(Ordering::Acquire)
    {
        return;
    }

    let deadline = Instant::now() + Duration::from_millis(SYNC_WAIT_TIMEOUT_MS);
    let target_seq = loop {
        let mut guard = match handle.flush_state.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !handle.worker_alive.load(Ordering::Acquire)
            || handle.shutdown_requested.load(Ordering::Acquire)
        {
            return;
        }
        match handle.tx.try_send(LogCommand::FlushNow) {
            Ok(()) => {
                guard.requested = guard.requested.saturating_add(1);
                break guard.requested;
            }
            Err(TrySendError::Disconnected(_)) => return,
            Err(TrySendError::Full(_)) => {
                drop(guard);
                if Instant::now() >= deadline {
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    };

    let mut guard = match handle.flush_state.0.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    while guard.completed < target_seq && handle.worker_alive.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (next_guard, wait_res) = match handle.flush_state.1.wait_timeout(guard, remaining) {
            Ok(pair) => pair,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard = next_guard;
        if wait_res.timed_out() {
            break;
        }
    }
}

#[inline]
fn is_debug_logging_enabled() -> bool {
    static DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
    *DEBUG_ENABLED.get_or_init(|| {
        std::env::var("PREDATOR_FAN_DEBUG")
            .map(|v| {
                let t = v.trim();
                t == "1" || t.eq_ignore_ascii_case("true")
            })
            .unwrap_or(false)
    })
}

#[inline]
fn remove_file_quiet(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        if is_debug_logging_enabled() {
            eprintln!("[TelemetryLogger] Failed to remove {}: {err}", path.display());
        }
    }
}

#[inline]
fn is_same_filename(a: &OsStr, b: &OsStr) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[inline]
fn telemetry_filename(date_key: &str, roll_index: u32) -> String {
    let idx = roll_index.max(1);
    if idx == 1 {
        format!("telemetry_{date_key}.csv")
    } else {
        format!("telemetry_{date_key}_{idx:02}.csv")
    }
}

/// Dọn dẹp các file `telemetry_*.csv` cũ quá `retention_days` (tính theo thời điểm tạo file) hoặc vượt quá giới hạn 60 file.
///
/// Bảo vệ tuyệt đối file `active_path` đang ghi, bỏ qua lỗi xóa nếu file đang bị khóa
/// và tuyệt đối không chạm tới `snapshot_*.csv` hay `config.toml`.
pub fn cleanup_old_logs(dir: &Path, retention_days: u32, active_path: Option<&Path>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let now = SystemTime::now();
    let max_age = Duration::from_secs(u64::from(retention_days.max(1)).saturating_mul(86_400));
    let active_name = active_path.and_then(|p| p.file_name());
    let mut survivors: Vec<(SystemTime, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }

        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !(name_str.starts_with("telemetry_") && name_str.ends_with(".csv")) {
            continue;
        }

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(created) = meta.created().or_else(|_| meta.modified()) else {
            continue;
        };

        let is_active = active_name.is_some_and(|active| is_same_filename(&file_name, active));
        let age = now.duration_since(created).unwrap_or(Duration::ZERO);
        if !is_active && age >= max_age {
            remove_file_quiet(&entry.path());
        } else {
            survivors.push((created, entry.path()));
        }
    }

    if survivors.len() > MAX_TELEMETRY_LOG_FILES {
        // Giữ lại các file mới nhất; tie-break theo tên giảm dần để đảm bảo tính tất định.
        survivors.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, old_path) in &survivors[MAX_TELEMETRY_LOG_FILES..] {
            if active_name.is_some_and(|active| {
                old_path
                    .file_name()
                    .is_some_and(|name| is_same_filename(name, active))
            }) {
                continue;
            }
            remove_file_quiet(old_path);
        }
    }
}

#[inline]
fn is_sharing_or_lock_violation(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32) | Some(33))
}

fn open_append_shared(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // SYNCHRONIZE (0x0010_0000) | FILE_WRITE_ATTRIBUTES (0x0100) | FILE_READ_ATTRIBUTES (0x0080) | FILE_APPEND_DATA (0x0004)
        opts.access_mode(0x0010_0184).share_mode(0x7);
    }
    opts.open(path)
}

fn reset_new_file_times(file: &File) -> std::io::Result<()> {
    let now = SystemTime::now();
    let mut times = FileTimes::new().set_modified(now);
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTimesExt;
        times = times.set_created(now);
    }
    file.set_times(times)
}

fn file_matches_csv_header(path: &Path) -> std::io::Result<bool> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0x7);
    }

    let mut file = opts.open(path)?;
    let mut buf = [0u8; HEADER_PROBE_BYTES];
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                let prev = total;
                total += n;
                if buf[prev..total].contains(&b'\n') {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let slice = &buf[..total];
    let first_line_bytes = match slice.iter().position(|&b| b == b'\n') {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    let Ok(first_line) = std::str::from_utf8(first_line_bytes) else {
        return Ok(false);
    };
    Ok(first_line.trim_end_matches(&['\r', '\n'][..]) == CSV_HEADER)
}

#[inline]
fn exceeds_roll_limit(
    existing_len: u64,
    batch_len: usize,
    max_bytes: u64,
    header_len: u64,
) -> bool {
    existing_len >= max_bytes
        || (existing_len > header_len && existing_len.saturating_add(batch_len as u64) > max_bytes)
}

/// Ghi một batch CSV trong RAM theo cơ chế Open-Append-Close + Roll-Forward (`telemetry_YYYY-MM-DD.csv`, `_02.csv`...).
fn flush_batch_to_dir(
    dir: &Path,
    date_key: &str,
    start_roll_index: u32,
    max_bytes: u64,
    data: &[u8],
) -> std::io::Result<u32> {
    fs::create_dir_all(dir)?;

    let header_bytes = CSV_HEADER.as_bytes();
    let header_len = header_bytes.len() as u64 + 1;
    let mut last_err = None;

    for idx in start_roll_index.max(1)..=9999u32 {
        let file_name = telemetry_filename(date_key, idx);
        let path = dir.join(file_name);

        let mut existed_before = false;
        if let Ok(meta) = fs::metadata(&path) {
            existed_before = true;
            let existing_len = meta.len();
            if exceeds_roll_limit(existing_len, data.len(), max_bytes, header_len) {
                continue;
            }
            if existing_len > 0 {
                match file_matches_csv_header(&path) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) if is_sharing_or_lock_violation(&e) => {
                        last_err = Some(e);
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        existed_before = false;
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        match open_append_shared(&path) {
            Ok(mut file) => {
                let actual_len = file.metadata()?.len();
                if exceeds_roll_limit(actual_len, data.len(), max_bytes, header_len) {
                    drop(file);
                    continue;
                }
                let is_brand_new = !existed_before || actual_len == 0;
                if actual_len == 0 {
                    file.write_all(header_bytes)?;
                    file.write_all(b"\n")?;
                }
                file.write_all(data)?;
                file.flush()?;
                if is_brand_new {
                    if let Err(err) = reset_new_file_times(&file) {
                        if is_debug_logging_enabled() {
                            eprintln!(
                                "[TelemetryLogger] Failed to reset file times for {}: {err}",
                                path.display()
                            );
                        }
                    }
                }
                drop(file);
                return Ok(idx);
            }
            Err(e) if is_sharing_or_lock_violation(&e) => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "Exceeded maximum daily telemetry log file rotations",
        )
    }))
}

struct WorkerExitGuard {
    worker_alive: Arc<AtomicBool>,
    flush_state: Arc<(Mutex<FlushState>, Condvar)>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.worker_alive.store(false, Ordering::Release);
        self.flush_state.1.notify_all();
    }
}

struct LoggerWorker {
    cfg: LoggingConfig,
    log_dir: PathBuf,
    active_dir: Arc<RwLock<PathBuf>>,
    max_bytes_override: Option<u64>,
    ram_buf: Vec<u8>,
    ram_record_count: usize,
    line_scratch: String,
    active_date: String,
    roll_index: u32,
    last_flush: Instant,
    last_cleanup: Instant,
    last_error_log: Option<Instant>,
    shutdown_requested: Arc<AtomicBool>,
    worker_alive: Arc<AtomicBool>,
    flush_state: Arc<(Mutex<FlushState>, Condvar)>,
}

impl LoggerWorker {
    fn effective_max_bytes(&self) -> u64 {
        self.max_bytes_override
            .unwrap_or_else(|| (self.cfg.max_file_size_mb.max(1) as u64) * 1024 * 1024)
            .max(1)
    }

    fn flush_interval(&self) -> Duration {
        Duration::from_secs(self.cfg.flush_interval_secs)
    }

    fn current_active_path(&self) -> Option<PathBuf> {
        if self.active_date.is_empty() {
            None
        } else {
            Some(
                self.log_dir
                    .join(telemetry_filename(&self.active_date, self.roll_index)),
            )
        }
    }

    fn run_cleanup_now(&mut self) {
        let active = self.current_active_path();
        cleanup_old_logs(&self.log_dir, self.cfg.retention_days, active.as_deref());
        self.last_cleanup = Instant::now();
    }

    fn maybe_run_periodic_cleanup(&mut self) {
        if self.last_cleanup.elapsed() >= CLEANUP_INTERVAL {
            self.run_cleanup_now();
        }
    }

    fn report_io_error(&mut self, context: &str, err: &std::io::Error) {
        let should_log = self
            .last_error_log
            .map(|t| t.elapsed() >= Duration::from_secs(60))
            .unwrap_or(true);
        if should_log {
            eprintln!("[TelemetryLogger] {context}: {err}");
            self.last_error_log = Some(Instant::now());
        }
    }

    fn flush_batch(&mut self) {
        if self.ram_buf.is_empty() {
            self.ram_record_count = 0;
            self.last_flush = Instant::now();
            return;
        }

        let date_key = if self.active_date.is_empty() {
            LocalDateTime::now().date_key()
        } else {
            self.active_date.clone()
        };
        let max_bytes = self.effective_max_bytes();

        match flush_batch_to_dir(
            &self.log_dir,
            &date_key,
            self.roll_index,
            max_bytes,
            &self.ram_buf,
        ) {
            Ok(used_idx) => {
                self.roll_index = used_idx;
            }
            Err(first_err) => {
                let fallback_dir = resolve_log_dir(&self.cfg.directory);
                if fallback_dir != self.log_dir {
                    self.log_dir = fallback_dir.clone();
                    self.roll_index = 1;
                    update_dir_lock(&self.active_dir, &fallback_dir);
                    set_global_active_log_dir(&fallback_dir);
                    match flush_batch_to_dir(
                        &self.log_dir,
                        &date_key,
                        self.roll_index,
                        max_bytes,
                        &self.ram_buf,
                    ) {
                        Ok(used_idx) => {
                            self.roll_index = used_idx;
                        }
                        Err(fallback_err) => {
                            self.report_io_error(
                                "Failed to flush telemetry CSV batch (fallback)",
                                &fallback_err,
                            );
                        }
                    }
                } else {
                    self.report_io_error("Failed to flush telemetry CSV batch", &first_err);
                }
            }
        }

        self.ram_buf.clear();
        self.ram_record_count = 0;
        self.last_flush = Instant::now();
    }

    fn signal_flush_completed(&self) {
        let mut guard = match self.flush_state.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.completed = guard.completed.saturating_add(1);
        self.flush_state.1.notify_all();
    }

    fn handle_record(&mut self, rec: &TelemetryLogRecord) {
        if !self.cfg.enabled {
            return;
        }

        let dt = if rec.epoch_s == 0 {
            LocalDateTime::now()
        } else {
            LocalDateTime::from_epoch_secs(rec.epoch_s)
        };
        let date_key = dt.date_key();
        let time_str = dt.time_str();

        if self.active_date.is_empty() {
            self.active_date = date_key.clone();
            self.roll_index = 1;
        } else if date_key != self.active_date {
            if !self.ram_buf.is_empty() {
                self.flush_batch();
            }
            self.active_date = date_key.clone();
            self.roll_index = 1;
            self.run_cleanup_now();
        }

        self.line_scratch.clear();
        rec.append_csv_fields(&mut self.line_scratch, &date_key, &time_str);
        if self.ram_record_count == 0 {
            self.last_flush = Instant::now();
        }
        self.ram_buf.extend_from_slice(self.line_scratch.as_bytes());
        self.ram_buf.push(b'\n');
        self.ram_record_count = self.ram_record_count.saturating_add(1);

        if self.ram_buf.len() >= RAM_BATCH_FLUSH_BYTES {
            self.flush_batch();
        }
    }

    fn handle_update_config(&mut self, new_cfg: LoggingConfig) {
        let mut should_cleanup = new_cfg.retention_days != self.cfg.retention_days;
        if new_cfg.directory.trim() != self.cfg.directory.trim() {
            let new_dir = resolve_log_dir(&new_cfg.directory);
            if new_dir != self.log_dir {
                self.flush_batch();
                self.log_dir = new_dir.clone();
                self.roll_index = 1;
                update_dir_lock(&self.active_dir, &new_dir);
                set_global_active_log_dir(&new_dir);
                should_cleanup = true;
            }
        }

        if !new_cfg.enabled {
            self.flush_batch();
        }

        self.cfg = new_cfg;

        if should_cleanup {
            self.run_cleanup_now();
        }
    }

    fn drain_remaining_and_flush(&mut self, rx: &mpsc::Receiver<LogCommand>) {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                LogCommand::Record(rec) => self.handle_record(&rec),
                LogCommand::FlushNow => {
                    self.flush_batch();
                    self.signal_flush_completed();
                }
                LogCommand::UpdateConfig(new_cfg) => self.handle_update_config(new_cfg),
                LogCommand::Shutdown => break,
            }
        }
        self.flush_batch();
    }

    fn run(mut self, rx: mpsc::Receiver<LogCommand>) {
        let _exit_guard = WorkerExitGuard {
            worker_alive: self.worker_alive.clone(),
            flush_state: self.flush_state.clone(),
        };

        self.run_cleanup_now();

        loop {
            if !self.ram_buf.is_empty() && self.last_flush.elapsed() >= self.flush_interval() {
                self.flush_batch();
            }
            self.maybe_run_periodic_cleanup();

            if self.shutdown_requested.load(Ordering::Acquire) {
                self.drain_remaining_and_flush(&rx);
                break;
            }

            let cmd = if !self.ram_buf.is_empty() {
                let flush_rem = self
                    .flush_interval()
                    .saturating_sub(self.last_flush.elapsed());
                let cleanup_rem = CLEANUP_INTERVAL.saturating_sub(self.last_cleanup.elapsed());
                match rx.recv_timeout(flush_rem.min(cleanup_rem)) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => {
                        if self.last_flush.elapsed() >= self.flush_interval() {
                            self.flush_batch();
                        }
                        self.maybe_run_periodic_cleanup();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        self.flush_batch();
                        break;
                    }
                }
            } else {
                let cleanup_rem = CLEANUP_INTERVAL.saturating_sub(self.last_cleanup.elapsed());
                match rx.recv_timeout(cleanup_rem) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => {
                        self.maybe_run_periodic_cleanup();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        self.flush_batch();
                        break;
                    }
                }
            };

            match cmd {
                LogCommand::Record(rec) => self.handle_record(&rec),
                LogCommand::FlushNow => {
                    self.flush_batch();
                    self.signal_flush_completed();
                }
                LogCommand::UpdateConfig(new_cfg) => self.handle_update_config(new_cfg),
                LogCommand::Shutdown => {
                    self.drain_remaining_and_flush(&rx);
                    break;
                }
            }
        }
    }
}

/// Handle gọn nhẹ điều khiển bộ ghi log nền `telemetry-logger`.
pub struct TelemetryLogger {
    handle: Arc<ActiveLoggerHandle>,
    active_dir: Arc<RwLock<PathBuf>>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
}

impl TelemetryLogger {
    /// Khởi chạy luồng nền `telemetry-logger` với cấu hình chỉ định.
    pub fn start(cfg: LoggingConfig) -> Self {
        Self::start_with_max_bytes(cfg, None)
    }

    fn start_with_max_bytes(cfg: LoggingConfig, max_bytes_override: Option<u64>) -> Self {
        let log_dir = resolve_log_dir(&cfg.directory);
        set_global_active_log_dir(&log_dir);
        let active_dir = Arc::new(RwLock::new(log_dir.clone()));

        let (tx, rx) = mpsc::sync_channel::<LogCommand>(LOG_CHANNEL_CAPACITY);
        let worker_alive = Arc::new(AtomicBool::new(true));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let flush_state = Arc::new((Mutex::new(FlushState::default()), Condvar::new()));

        let worker = LoggerWorker {
            cfg,
            log_dir,
            active_dir: active_dir.clone(),
            max_bytes_override,
            ram_buf: Vec::with_capacity(RAM_BATCH_FLUSH_BYTES),
            ram_record_count: 0,
            line_scratch: String::with_capacity(160),
            active_date: String::new(),
            roll_index: 1,
            last_flush: Instant::now(),
            last_cleanup: Instant::now(),
            last_error_log: None,
            shutdown_requested: shutdown_requested.clone(),
            worker_alive: worker_alive.clone(),
            flush_state: flush_state.clone(),
        };

        let thread_handle = thread::Builder::new()
            .name("telemetry-logger".to_string())
            .stack_size(128 * 1024)
            .spawn(move || worker.run(rx))
            .ok();

        if thread_handle.is_none() {
            worker_alive.store(false, Ordering::Release);
            eprintln!("[TelemetryLogger] Failed to spawn telemetry-logger thread");
        }

        let handle = Arc::new(ActiveLoggerHandle {
            tx,
            worker_alive,
            shutdown_requested,
            flush_state,
        });
        register_active_logger_flush(&handle);

        Self {
            handle,
            active_dir,
            worker_handle: Mutex::new(thread_handle),
        }
    }

    /// Gửi bản ghi telemetry vào hàng đợi không chặn (O(1), bỏ qua nếu hàng đợi đầy).
    pub fn try_log(&self, rec: TelemetryLogRecord) {
        if self.handle.shutdown_requested.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.handle.tx.try_send(LogCommand::Record(rec));
    }

    /// Cập nhật cấu hình logging nóng (hot-reload).
    pub fn update_config(&self, cfg: LoggingConfig) {
        if self.handle.shutdown_requested.load(Ordering::Relaxed) {
            return;
        }
        let mut pending = LogCommand::UpdateConfig(cfg);
        for _ in 0..10 {
            match self.handle.tx.try_send(pending) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(cmd)) => {
                    pending = cmd;
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    /// Yêu cầu flush ngay dữ liệu trong bộ đệm xuống đĩa và chờ hoàn tất (tối đa 1.5 giây).
    pub fn flush(&self) {
        flush_via_handle(&self.handle);
    }

    /// Trả về thư mục log thực tế mà logger đang sử dụng.
    pub fn active_log_dir(&self) -> PathBuf {
        match self.active_dir.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Dừng luồng ghi log an toàn, xả sạch buffer còn lại xuống đĩa (idempotent).
    pub fn shutdown(&self) {
        self.handle
            .shutdown_requested
            .store(true, Ordering::Release);
        clear_active_logger_flush_if_matches(&self.handle);

        for _ in 0..20 {
            match self.handle.tx.try_send(LogCommand::Shutdown) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                Err(TrySendError::Full(_)) => {
                    if !self.handle.worker_alive.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }

        let deadline = Instant::now() + Duration::from_millis(SYNC_WAIT_TIMEOUT_MS);
        {
            let mut guard = match self.handle.flush_state.0.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            while self.handle.worker_alive.load(Ordering::Acquire) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_res) =
                    match self.handle.flush_state.1.wait_timeout(guard, remaining) {
                        Ok(pair) => pair,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }

        let worker_join = match self.worker_handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(h) = worker_join.filter(|_| !self.handle.worker_alive.load(Ordering::Acquire)) {
            let _ = h.join();
        }
    }

    /// Xuất nhanh ring buffer lịch sử 1 giờ kèm metadata thực tế ra file `snapshot_YYYY-MM-DD_HHMMSS.csv`.
    pub fn export_history_snapshot_with_meta(
        log_dir: &Path,
        entries: &[(TelemetrySample, TelemetrySnapshotMeta)],
    ) -> std::io::Result<PathBuf> {
        fs::create_dir_all(log_dir)?;

        let now_dt = LocalDateTime::now();
        let now_epoch = current_epoch_secs();
        let stamp = now_dt.filename_stamp();

        let mut target_path = log_dir.join(format!("snapshot_{stamp}.csv"));
        if target_path.exists() {
            for idx in 2..=999u32 {
                let candidate = log_dir.join(format!("snapshot_{stamp}_{idx:02}.csv"));
                if !candidate.exists() {
                    target_path = candidate;
                    break;
                }
            }
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0x7);
        }

        let file = opts.open(&target_path)?;
        let mut writer = BufWriter::with_capacity(LOG_WRITER_CAPACITY, file);
        writer.write_all(CSV_HEADER.as_bytes())?;
        writer.write_all(b"\n")?;

        let newest_rel_ts = entries
            .iter()
            .map(|(s, _)| s.timestamp_secs)
            .max()
            .unwrap_or(0);
        let mut line_buf = String::with_capacity(160);
        for (sample, meta) in entries {
            let sample_epoch = if meta.epoch_s > 0 {
                meta.epoch_s as u64
            } else {
                now_epoch.saturating_sub(newest_rel_ts.saturating_sub(sample.timestamp_secs))
            };
            let dt = LocalDateTime::from_epoch_secs(sample_epoch);
            let date_str = dt.date_key();
            let time_str = dt.time_str();

            let rec = TelemetryLogRecord {
                epoch_s: sample_epoch,
                cpu_temp: sample.cpu_temp,
                gpu_temp: sample.gpu_temp,
                sys_temp: sample.system_temp,
                cpu_power_dw: sample.cpu_power_dw,
                gpu_power_dw: sample.gpu_power_dw,
                cpu_mhz: sample.cpu_mhz,
                gpu_mhz: sample.gpu_mhz,
                cpu_fan_pct: sample.cpu_fan_pct,
                gpu_fan_pct: sample.gpu_fan_pct,
                cpu_fan_rpm: meta.cpu_fan_rpm,
                gpu_fan_rpm: meta.gpu_fan_rpm,
                fan_profile: meta.fan_profile_str(),
                gov_enabled: meta.is_gov_enabled(),
                gov_phase: meta.gov_phase_str(),
                gov_cap_mhz: meta.gov_cap_mhz as u32,
                gov_epp: meta.gov_epp,
            };

            line_buf.clear();
            rec.append_csv_fields(&mut line_buf, &date_str, &time_str);
            writer.write_all(line_buf.as_bytes())?;
            writer.write_all(b"\n")?;
        }

        writer.flush()?;
        Ok(target_path)
    }

    /// Xuất nhanh ring buffer lịch sử 1 giờ ra file `snapshot_YYYY-MM-DD_HHMMSS.csv`.
    pub fn export_history_snapshot(
        log_dir: &Path,
        samples: &[TelemetrySample],
    ) -> std::io::Result<PathBuf> {
        let entries: Vec<(TelemetrySample, TelemetrySnapshotMeta)> = samples
            .iter()
            .map(|sample| (*sample, TelemetrySnapshotMeta::default()))
            .collect();
        Self::export_history_snapshot_with_meta(log_dir, &entries)
    }
}

impl Drop for TelemetryLogger {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ACTIVE_LOGGER_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_active_logger_tests() -> std::sync::MutexGuard<'static, ()> {
        ACTIVE_LOGGER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct TestDirGuard {
        path: PathBuf,
    }

    impl TestDirGuard {
        fn new(prefix: &str) -> Self {
            let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "predator_logger_test_{prefix}_{}_{}",
                std::process::id(),
                seq
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create isolated test dir");
            Self { path }
        }
    }

    impl Drop for TestDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn make_config(dir: &Path) -> LoggingConfig {
        LoggingConfig {
            enabled: true,
            interval_secs: 2,
            flush_interval_secs: 10,
            max_file_size_mb: 10,
            retention_days: 1,
            directory: dir.to_string_lossy().into_owned(),
        }
    }

    fn set_test_file_times(file: &File, created: SystemTime, modified: SystemTime) {
        let mut times = FileTimes::new().set_modified(modified);
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTimesExt;
            times = times.set_created(created);
        }
        file.set_times(times).expect("set test file times");
    }

    fn make_sample_record(epoch_s: u64) -> TelemetryLogRecord {
        TelemetryLogRecord {
            epoch_s,
            cpu_temp: 68,
            gpu_temp: 61,
            sys_temp: 44,
            cpu_power_dw: 425,
            gpu_power_dw: 583,
            cpu_mhz: 3950,
            gpu_mhz: 1890,
            cpu_fan_pct: 62,
            gpu_fan_pct: 58,
            cpu_fan_rpm: 3420,
            gpu_fan_rpm: 3280,
            fan_profile: "ActiveCurve",
            gov_enabled: true,
            gov_phase: "NormalUnlocked",
            gov_cap_mhz: 0,
            gov_epp: 25,
        }
    }

    fn open_exclusive(path: &Path) -> std::io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        opts.open(path)
    }

    #[test]
    fn test_telemetry_logger_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TelemetryLogger>();
    }

    #[test]
    fn test_local_datetime_formatting_and_epoch_conversion() {
        let dt = LocalDateTime {
            year: 2026,
            month: 1,
            day: 5,
            hour: 3,
            minute: 4,
            second: 9,
        };
        assert_eq!(dt.date_key(), "2026-01-05");
        assert_eq!(dt.time_str(), "03:04:09");
        assert_eq!(dt.timestamp_str(), "2026-01-05 03:04:09");
        assert_eq!(dt.filename_stamp(), "2026-01-05_030409");

        let now = LocalDateTime::now();
        assert!(now.year >= 2024);
        assert!((1..=12).contains(&now.month));
        assert!((1..=31).contains(&now.day));
        assert!(now.hour < 24);
        assert!(now.minute < 60);
        assert!(now.second < 60);

        let base_epoch = 1_795_804_500u64;
        let dt_base = LocalDateTime::from_epoch_secs(base_epoch);
        let dt_next = LocalDateTime::from_epoch_secs(base_epoch + 1);
        assert_eq!(dt_next.second, (dt_base.second + 1) % 60);
        assert_eq!(dt_base.time_str().len(), 8);
        assert_eq!(dt_base.timestamp_str().len(), 19);
        assert_eq!(format_epoch_or_now(base_epoch), dt_base.timestamp_str());
        assert_eq!(format_epoch_or_now(0).len(), 19);
        assert!(current_epoch_secs() > 1_700_000_000);
    }

    #[test]
    fn test_csv_header_and_19_column_record_formatting() {
        let header_cols: Vec<&str> = CSV_HEADER.split(',').collect();
        assert_eq!(header_cols.len(), 19);
        assert_eq!(header_cols[0], "date");
        assert_eq!(header_cols[1], "time");
        assert_eq!(header_cols[18], "epoch_s");

        let rec = make_sample_record(1_795_804_500);
        let line = rec.format_csv_fields("2026-11-29", "01:35:00");
        assert_eq!(
            line,
            "2026-11-29,01:35:00,68,61,44,42.5,58.3,3950,1890,62,58,3420,3280,ActiveCurve,1,NormalUnlocked,0,25,1795804500"
        );
        assert_eq!(line.split(',').count(), 19);
        assert_eq!(rec.format_csv_line("2026-11-29 01:35:00"), line);

        let mut disabled_rec = rec;
        disabled_rec.gov_enabled = false;
        disabled_rec.cpu_power_dw = 0;
        disabled_rec.gpu_power_dw = 5;
        disabled_rec.gov_phase = "Disabled";
        let disabled_line = disabled_rec.format_csv_fields("2026-11-29", "01:35:02");
        let cols: Vec<&str> = disabled_line.split(',').collect();
        assert_eq!(cols.len(), 19);
        assert_eq!(cols[0], "2026-11-29");
        assert_eq!(cols[1], "01:35:02");
        assert_eq!(cols[5], "0.0");
        assert_eq!(cols[6], "0.5");
        assert_eq!(cols[14], "0");
        assert_eq!(cols[15], "Disabled");
        assert_eq!(cols[18], "1795804500");
    }

    #[test]
    fn test_csv_schema_date_time_first_epoch_last() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("schema_19");
        let epoch = 1_795_893_763u64;
        let dt = LocalDateTime::from_epoch_secs(epoch);
        let expected_date = dt.date_key();
        let expected_time = dt.time_str();

        let logger = TelemetryLogger::start(make_config(&dir_guard.path));
        logger.try_log(make_sample_record(epoch));
        logger.flush();
        logger.shutdown();

        let csv_path = dir_guard
            .path
            .join(format!("telemetry_{expected_date}.csv"));
        let content = fs::read_to_string(&csv_path).expect("read 19-col csv");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);

        let header_cols: Vec<&str> = lines[0].split(',').collect();
        assert_eq!(header_cols.len(), 19);
        assert_eq!(header_cols[0], "date");
        assert_eq!(header_cols[1], "time");
        assert_eq!(header_cols[18], "epoch_s");

        let cols: Vec<&str> = lines[1].split(',').collect();
        assert_eq!(cols.len(), 19);
        assert_eq!(cols[0], expected_date);
        assert_eq!(cols[1], expected_time);
        assert_eq!(cols[0].len(), 10);
        assert_eq!(&cols[0][4..5], "-");
        assert_eq!(&cols[0][7..8], "-");
        assert_eq!(cols[1].len(), 8);
        assert_eq!(&cols[1][2..3], ":");
        assert_eq!(&cols[1][5..6], ":");
        assert!(!cols[0].starts_with("=\""));
        assert!(!cols[1].starts_with("=\""));
        assert_eq!(cols[18], epoch.to_string());
    }

    #[test]
    fn test_resolve_log_dir_writable_and_fallback() {
        let dir_guard = TestDirGuard::new("resolve");
        let custom_dir = dir_guard.path.join("custom_logs");
        let resolved_ok = resolve_log_dir(&custom_dir.to_string_lossy());
        assert_eq!(resolved_ok, custom_dir);
        assert!(resolved_ok.exists());

        // Tạo file thường để đường dẫn con chắc chắn không thể mkdir trên mọi quyền tài khoản Windows
        let blocker_file = dir_guard.path.join("blocker_file.txt");
        fs::write(&blocker_file, b"lock").expect("write blocker file");
        let invalid_dir = blocker_file.join("logs");

        let fallback = resolve_log_dir(&invalid_dir.to_string_lossy());
        assert_ne!(fallback, invalid_dir);
        assert!(fallback.ends_with("logs"));
    }

    #[test]
    fn test_reopen_does_not_duplicate_csv_header() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("reopen");
        let cfg = make_config(&dir_guard.path);
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();

        {
            let logger = TelemetryLogger::start(cfg.clone());
            logger.try_log(make_sample_record(base_epoch));
            logger.try_log(make_sample_record(base_epoch + 1));
            logger.shutdown();
        }

        {
            let logger = TelemetryLogger::start(cfg);
            logger.try_log(make_sample_record(base_epoch + 2));
            logger.try_log(make_sample_record(base_epoch + 3));
            logger.shutdown();
        }

        let log_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));
        let bytes = fs::read(&log_path).expect("read telemetry csv");
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));

        let content = String::from_utf8(bytes).expect("utf-8 csv");
        assert!(!content.contains('\r'));

        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], CSV_HEADER);
        let header_count = lines
            .iter()
            .filter(|line| line.starts_with("date,time,"))
            .count();
        assert_eq!(header_count, 1);
    }

    #[test]
    fn test_size_based_roll_forward() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("roll_size");
        let cfg = make_config(&dir_guard.path);
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();

        let logger = TelemetryLogger::start_with_max_bytes(cfg, Some(250));
        logger.try_log(make_sample_record(base_epoch));
        logger.flush();
        logger.try_log(make_sample_record(base_epoch + 1));
        logger.flush();
        logger.try_log(make_sample_record(base_epoch + 2));
        logger.flush();
        logger.shutdown();

        let file1 = dir_guard.path.join(format!("telemetry_{date_key}.csv"));
        let file2 = dir_guard.path.join(format!("telemetry_{date_key}_02.csv"));
        let file3 = dir_guard.path.join(format!("telemetry_{date_key}_03.csv"));

        assert!(file1.exists());
        assert!(file2.exists());
        assert!(file3.exists());

        for path in [&file1, &file2, &file3] {
            let content = fs::read_to_string(path).expect("read rotated file");
            let lines: Vec<&str> = content.lines().collect();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], CSV_HEADER);
            assert_eq!(lines[1].split(',').count(), 19);
        }
    }

    #[test]
    fn test_sharing_violation_roll_forward_when_locked() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("share_lock");
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();
        let locked_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));

        // Khóa độc quyền file gốc (giả lập Excel khóa ghi độc quyền)
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        let lock_handle = opts.open(&locked_path).expect("lock primary csv");

        let logger = TelemetryLogger::start(make_config(&dir_guard.path));
        logger.try_log(make_sample_record(base_epoch));
        logger.try_log(make_sample_record(base_epoch + 1));
        logger.flush();

        drop(lock_handle);

        // Khóa tiếp file _02 đã có dữ liệu để xác nhận roll-forward sang _03 ngay cả khi file không rỗng
        let fallback_file = dir_guard.path.join(format!("telemetry_{date_key}_02.csv"));
        let lock_handle_2 = open_exclusive(&fallback_file).expect("lock _02 csv");
        logger.try_log(make_sample_record(base_epoch + 2));
        logger.flush();
        logger.shutdown();
        drop(lock_handle_2);

        assert!(fallback_file.exists());
        let content2 = fs::read_to_string(&fallback_file).expect("read _02 csv");
        let lines2: Vec<&str> = content2.lines().collect();
        assert_eq!(lines2.len(), 3);
        assert_eq!(lines2[0], CSV_HEADER);
        assert_eq!(fs::metadata(&locked_path).unwrap().len(), 0);

        let fallback_file_3 = dir_guard.path.join(format!("telemetry_{date_key}_03.csv"));
        assert!(fallback_file_3.exists());
        let content3 = fs::read_to_string(&fallback_file_3).expect("read _03 csv");
        let lines3: Vec<&str> = content3.lines().collect();
        assert_eq!(lines3.len(), 2);
        assert_eq!(lines3[0], CSV_HEADER);
    }

    #[test]
    fn test_open_append_close_no_persistent_handle() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("no_handle_hold");
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();
        let csv_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));

        let logger = TelemetryLogger::start(make_config(&dir_guard.path));
        logger.try_log(make_sample_record(base_epoch));
        logger.try_log(make_sample_record(base_epoch + 1));
        logger.flush();

        // Sau khi flush(), không còn handle nào giữ mở -> mở độc quyền share_mode(0) phải thành công ngay
        let exclusive = open_exclusive(&csv_path).expect("open exclusive after first flush");
        drop(exclusive);

        logger.try_log(make_sample_record(base_epoch + 2));
        logger.flush();

        let exclusive2 = open_exclusive(&csv_path).expect("open exclusive after second flush");
        drop(exclusive2);

        logger.shutdown();

        let content = fs::read_to_string(&csv_path).expect("read csv");
        assert_eq!(content.lines().count(), 4);
    }

    #[test]
    fn test_ram_batch_threshold_and_shutdown_flush() {
        let _guard = lock_active_logger_tests();

        // 1. Khi chưa chạm ngưỡng 16 KB và chưa hết 10s, dữ liệu nằm trong RAM buffer; shutdown() xả sạch 100%
        let dir_guard_1 = TestDirGuard::new("ram_shutdown");
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();
        let csv_path_1 = dir_guard_1.path.join(format!("telemetry_{date_key}.csv"));

        let logger1 = TelemetryLogger::start(make_config(&dir_guard_1.path));
        for i in 0..5u64 {
            logger1.try_log(make_sample_record(base_epoch + i));
        }
        thread::sleep(Duration::from_millis(80));
        assert!(
            !csv_path_1.exists(),
            "small batch below 16 KB and 10s should remain buffered in RAM"
        );

        logger1.shutdown();
        let content1 = fs::read_to_string(&csv_path_1).expect("shutdown must flush RAM buffer");
        let lines1: Vec<&str> = content1.lines().collect();
        assert_eq!(lines1.len(), 6);
        assert_eq!(lines1[0], CSV_HEADER);

        // 2. Khi chạm ngưỡng 16 KB, worker tự động flush dù interval đặt rất dài (60s) và chưa gọi flush()/shutdown()
        let dir_guard_2 = TestDirGuard::new("ram_threshold");
        let mut cfg2 = make_config(&dir_guard_2.path);
        cfg2.flush_interval_secs = 60;
        let csv_path_2 = dir_guard_2.path.join(format!("telemetry_{date_key}.csv"));

        let logger2 = TelemetryLogger::start(cfg2);
        let record_count = 170u64;
        for i in 0..record_count {
            logger2.try_log(make_sample_record(base_epoch + i));
        }

        let mut auto_flushed = false;
        for _ in 0..100 {
            if let Ok(content) = fs::read_to_string(&csv_path_2) {
                if content.lines().count() > 1 {
                    auto_flushed = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            auto_flushed,
            "RAM batch buffer exceeding 16 KB must auto-flush before flush_interval"
        );

        logger2.shutdown();
        let content2 = fs::read_to_string(&csv_path_2).expect("read auto-flushed csv");
        assert_eq!(content2.lines().count(), 1 + record_count as usize);
    }

    #[test]
    fn test_header_mismatch_triggers_roll_forward() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("header_mismatch");
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();

        let v155_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));
        let v155_header = "timestamp,epoch_s,cpu_temp_c,gpu_temp_c,sys_temp_c,cpu_power_w,gpu_power_w,cpu_mhz,gpu_mhz,cpu_fan_pct,gpu_fan_pct,cpu_fan_rpm,gpu_fan_rpm,fan_profile,gov_enabled,gov_phase,gov_cap_mhz,gov_epp";
        let v155_row = "2026-11-29 01:00:00,1795802400,60,55,40,35.0,45.0,3500,1600,50,45,2800,2600,ActiveCurve,1,NormalUnlocked,0,25";
        let v155_content = format!("{v155_header}\n{v155_row}\n");
        fs::write(&v155_path, v155_content.as_bytes()).expect("seed v1.5.5 18-col file");

        let logger = TelemetryLogger::start(make_config(&dir_guard.path));
        logger.try_log(make_sample_record(base_epoch));
        logger.try_log(make_sample_record(base_epoch + 1));
        logger.flush();
        logger.shutdown();

        // File 18 cột cũ phải được giữ nguyên vẹn 100%
        assert_eq!(
            fs::read_to_string(&v155_path).expect("read old v1.5.5 file"),
            v155_content
        );

        // Bản ghi 19 cột mới phải tự động roll-forward sang _02.csv
        let rolled_path = dir_guard.path.join(format!("telemetry_{date_key}_02.csv"));
        assert!(rolled_path.exists());
        let new_content = fs::read_to_string(&rolled_path).expect("read rolled 19-col file");
        let lines: Vec<&str> = new_content.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], CSV_HEADER);
        assert_eq!(lines[1].split(',').count(), 19);
        assert_eq!(lines[2].split(',').count(), 19);
    }

    #[test]
    fn test_flush_active_logger_flushes_ram_batch() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("flush_active");
        let base_epoch = current_epoch_secs();
        let date_key = LocalDateTime::from_epoch_secs(base_epoch).date_key();
        let csv_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));

        let logger = TelemetryLogger::start(make_config(&dir_guard.path));
        logger.try_log(make_sample_record(base_epoch));
        thread::sleep(Duration::from_millis(50));
        assert!(!csv_path.exists());

        flush_active_logger();
        assert!(csv_path.exists());
        let content = fs::read_to_string(&csv_path).expect("read csv flushed via global hook");
        assert_eq!(content.lines().count(), 2);

        logger.shutdown();
    }

    #[test]
    fn test_cleanup_old_logs_retention_and_max_files() {
        let dir_guard = TestDirGuard::new("cleanup");
        let now = SystemTime::now();

        let config_file = dir_guard.path.join("config.toml");
        let snapshot_file = dir_guard.path.join("snapshot_2020-01-01_000000.csv");
        fs::write(&config_file, b"poll_interval_ms = 1000\n").unwrap();
        fs::write(&snapshot_file, CSV_HEADER.as_bytes()).unwrap();
        if let Ok(f) = OpenOptions::new().write(true).open(&snapshot_file) {
            let old_snap = now - Duration::from_secs(30 * 86_400);
            set_test_file_times(&f, old_snap, old_snap);
        }

        let expired_a = dir_guard.path.join("telemetry_2020-01-01.csv");
        let expired_b = dir_guard.path.join("telemetry_2020-01-02.csv");
        for path in [&expired_a, &expired_b] {
            let f = File::create(path).unwrap();
            let old = now - Duration::from_secs(20 * 86_400);
            set_test_file_times(&f, old, old);
        }

        // Tạo 65 file còn hạn với timestamp tăng dần để kiểm tra giữ đúng 60 file mới nhất
        for idx in 0..65u64 {
            let p = dir_guard
                .path
                .join(format!("telemetry_2026-11-28_{idx:02}.csv"));
            let f = File::create(&p).unwrap();
            let age = Duration::from_secs((65 - idx) * 60);
            let ts = now - age;
            set_test_file_times(&f, ts, ts);
        }

        cleanup_old_logs(&dir_guard.path, 14, None);

        assert!(config_file.exists());
        assert!(snapshot_file.exists());
        assert!(!expired_a.exists());
        assert!(!expired_b.exists());

        let mut remaining_telemetry = 0usize;
        for entry in fs::read_dir(&dir_guard.path).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("telemetry_") && name.ends_with(".csv") {
                remaining_telemetry += 1;
            }
        }
        assert_eq!(remaining_telemetry, 60);

        for idx in 0..5u64 {
            assert!(!dir_guard
                .path
                .join(format!("telemetry_2026-11-28_{idx:02}.csv"))
                .exists());
        }
        for idx in 5..65u64 {
            assert!(dir_guard
                .path
                .join(format!("telemetry_2026-11-28_{idx:02}.csv"))
                .exists());
        }
    }

    #[test]
    fn test_cleanup_uses_creation_time_24h() {
        let dir_guard = TestDirGuard::new("cleanup_24h_created");
        let now = SystemTime::now();

        let file_a = dir_guard.path.join("telemetry_2026-11-28.csv");
        let fa = File::create(&file_a).unwrap();
        set_test_file_times(
            &fa,
            now - Duration::from_secs(25 * 3600),
            now - Duration::from_secs(3600),
        );
        drop(fa);

        let file_b = dir_guard.path.join("telemetry_2026-11-29.csv");
        let fb = File::create(&file_b).unwrap();
        let ts_b = now - Duration::from_secs(23 * 3600);
        set_test_file_times(&fb, ts_b, ts_b);
        drop(fb);

        cleanup_old_logs(&dir_guard.path, 1, None);

        assert!(!file_a.exists(), "file created 25h ago must be deleted");
        assert!(file_b.exists(), "file created 23h ago must be kept");
    }

    #[test]
    fn test_cleanup_protects_active_file() {
        let dir_guard = TestDirGuard::new("cleanup_active");
        let now = SystemTime::now();

        let active_path = dir_guard.path.join("telemetry_2026-11-28.csv");
        let f_active = File::create(&active_path).unwrap();
        let old = now - Duration::from_secs(25 * 3600);
        set_test_file_times(&f_active, old, old);
        drop(f_active);

        let other_old = dir_guard.path.join("telemetry_2026-11-27.csv");
        let f_other = File::create(&other_old).unwrap();
        set_test_file_times(&f_other, old, old);
        drop(f_other);

        // Kiểm tra bảo vệ cả khi quét theo tuổi lẫn khi vượt ngưỡng MAX_TELEMETRY_LOG_FILES
        cleanup_old_logs(&dir_guard.path, 1, Some(&active_path));
        assert!(
            active_path.exists(),
            "active file must be protected during age sweep"
        );
        assert!(!other_old.exists(), "inactive old file must be deleted");

        for idx in 1..=65u64 {
            let p = dir_guard
                .path
                .join(format!("telemetry_2026-11-29_{idx:02}.csv"));
            let f = File::create(&p).unwrap();
            let ts = now - Duration::from_secs((70 - idx) * 60);
            set_test_file_times(&f, ts, ts);
        }

        cleanup_old_logs(&dir_guard.path, 1, Some(&active_path));
        assert!(
            active_path.exists(),
            "active file must remain protected during MAX_TELEMETRY_LOG_FILES trim"
        );
    }

    #[test]
    fn test_cleanup_skips_locked_old_file() {
        let dir_guard = TestDirGuard::new("cleanup_locked");
        let now = SystemTime::now();
        let old = now - Duration::from_secs(25 * 3600);

        let file_a = dir_guard.path.join("telemetry_2026-11-27.csv");
        let fa = File::create(&file_a).unwrap();
        set_test_file_times(&fa, old, old);
        drop(fa);

        let file_b = dir_guard.path.join("telemetry_2026-11-28.csv");
        let fb = File::create(&file_b).unwrap();
        set_test_file_times(&fb, old, old);
        drop(fb);

        let lock_a = open_exclusive(&file_a).expect("lock old file_a exclusively");

        cleanup_old_logs(&dir_guard.path, 1, None);

        assert!(file_a.exists(), "locked old file_a should remain on disk");
        assert!(
            !file_b.exists(),
            "unlocked old file_b must be deleted cleanly"
        );

        drop(lock_a);
    }

    #[test]
    fn test_new_file_resets_creation_time_against_tunneling() {
        let dir_guard = TestDirGuard::new("ntfs_tunneling");
        let date_key = "2026-11-29";
        let target_path = dir_guard.path.join(format!("telemetry_{date_key}.csv"));

        let now = SystemTime::now();
        let old_ts = now - Duration::from_secs(48 * 3600);
        let old_file = File::create(&target_path).unwrap();
        set_test_file_times(&old_file, old_ts, old_ts);
        drop(old_file);

        fs::remove_file(&target_path).expect("remove old file before recreate");

        let sample_row = b"2026-11-29,01:00:00,68,61,44,42.5,58.3,3950,1890,62,58,3420,3280,ActiveCurve,1,NormalUnlocked,0,25,1795804500\n";
        let used_idx = flush_batch_to_dir(&dir_guard.path, date_key, 1, 10 * 1024 * 1024, sample_row)
            .expect("flush_batch_to_dir recreate same path");
        assert_eq!(used_idx, 1);

        let meta = fs::metadata(&target_path).expect("metadata of recreated file");
        let created = meta.created().expect("creation time");
        let after = SystemTime::now();
        let delta = after.duration_since(created).unwrap_or_else(|_| {
            created.duration_since(after).unwrap_or(Duration::ZERO)
        });
        assert!(
            delta <= Duration::from_secs(5),
            "created time must be reset to now against NTFS tunneling (delta={delta:?})"
        );
    }

    #[test]
    fn test_export_history_snapshot() {
        let dir_guard = TestDirGuard::new("snapshot");
        let samples = vec![
            TelemetrySample {
                timestamp_secs: 10,
                cpu_temp: 55,
                gpu_temp: 48,
                system_temp: 40,
                cpu_fan_pct: 40,
                gpu_fan_pct: 35,
                cpu_power_dw: 312,
                gpu_power_dw: 185,
                cpu_mhz: 3600,
                gpu_mhz: 1500,
            },
            TelemetrySample {
                timestamp_secs: 12,
                cpu_temp: 64,
                gpu_temp: 56,
                system_temp: 43,
                cpu_fan_pct: 55,
                gpu_fan_pct: 50,
                cpu_power_dw: 458,
                gpu_power_dw: 420,
                cpu_mhz: 4100,
                gpu_mhz: 1920,
            },
            TelemetrySample {
                timestamp_secs: 15,
                cpu_temp: 71,
                gpu_temp: 62,
                system_temp: 46,
                cpu_fan_pct: 68,
                gpu_fan_pct: 64,
                cpu_power_dw: 540,
                gpu_power_dw: 615,
                cpu_mhz: 4350,
                gpu_mhz: 2100,
            },
        ];

        let out_path = TelemetryLogger::export_history_snapshot(&dir_guard.path, &samples)
            .expect("export snapshot");
        let file_name = out_path.file_name().unwrap().to_string_lossy();
        assert!(file_name.starts_with("snapshot_"));
        assert!(file_name.ends_with(".csv"));

        let content = fs::read_to_string(&out_path).expect("read snapshot");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], CSV_HEADER);

        let cols1: Vec<&str> = lines[1].split(',').collect();
        let cols2: Vec<&str> = lines[2].split(',').collect();
        let cols3: Vec<&str> = lines[3].split(',').collect();
        assert_eq!(cols1.len(), 19);
        assert_eq!(cols2.len(), 19);
        assert_eq!(cols3.len(), 19);

        assert_eq!(cols1[0].len(), 10);
        assert_eq!(cols1[1].len(), 8);

        let ep1: u64 = cols1[18].parse().unwrap();
        let ep2: u64 = cols2[18].parse().unwrap();
        let ep3: u64 = cols3[18].parse().unwrap();
        assert_eq!(ep2 - ep1, 2);
        assert_eq!(ep3 - ep2, 3);

        assert_eq!(cols1[5], "31.2");
        assert_eq!(cols1[6], "18.5");
        assert_eq!(cols1[11], "0");
        assert_eq!(cols1[12], "0");
        assert_eq!(cols1[13], "HistorySnapshot");
        assert_eq!(cols1[14], "0");
        assert_eq!(cols1[15], "N/A");
    }

    #[test]
    fn test_export_history_snapshot_with_meta_real_fields() {
        let dir_guard = TestDirGuard::new("snapshot_meta_real");
        let base_sample = TelemetrySample {
            timestamp_secs: 10,
            cpu_temp: 68,
            gpu_temp: 59,
            system_temp: 44,
            cpu_fan_pct: 62,
            gpu_fan_pct: 48,
            cpu_power_dw: 452,
            gpu_power_dw: 315,
            cpu_mhz: 3800,
            gpu_mhz: 1850,
        };
        let entries = vec![
            (
                base_sample,
                TelemetrySnapshotMeta::from_ids(1796057512, 4500, 2800, 1, true, 3, 3800, 65),
            ),
            (
                TelemetrySample {
                    timestamp_secs: 12,
                    cpu_temp: 70,
                    ..base_sample
                },
                TelemetrySnapshotMeta::from_ids(1796057514, 4500, 2800, 1, true, 3, 3800, 65),
            ),
            (
                TelemetrySample {
                    timestamp_secs: 15,
                    cpu_temp: 72,
                    ..base_sample
                },
                TelemetrySnapshotMeta::from_ids(1796057517, 4500, 2800, 1, true, 3, 3800, 65),
            ),
        ];

        let out_path =
            TelemetryLogger::export_history_snapshot_with_meta(&dir_guard.path, &entries)
                .expect("export snapshot with meta");
        let file_name = out_path.file_name().unwrap().to_string_lossy();
        assert!(file_name.starts_with("snapshot_"));
        assert!(file_name.ends_with(".csv"));

        let content = fs::read_to_string(&out_path).expect("read snapshot with meta");
        assert!(!content.contains("HistorySnapshot"));
        assert!(!content.contains("N/A"));

        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], CSV_HEADER);

        let expected_epochs = ["1796057512", "1796057514", "1796057517"];
        for (idx, line) in lines[1..].iter().enumerate() {
            let cols: Vec<&str> = line.split(',').collect();
            assert_eq!(cols.len(), 19);
            assert_eq!(cols[0].len(), 10);
            assert_eq!(cols[1].len(), 8);
            assert_eq!(cols[11], "4500");
            assert_eq!(cols[12], "2800");
            assert_eq!(cols[13], "ActiveCurve");
            assert_eq!(cols[14], "1");
            assert_eq!(cols[15], "CappedCooling");
            assert_eq!(cols[16], "3800");
            assert_eq!(cols[17], "65");
            assert_eq!(cols[18], expected_epochs[idx]);
        }
    }

    #[test]
    fn test_export_history_snapshot_default_meta_compat() {
        let dir_guard = TestDirGuard::new("snapshot_default_compat");
        let samples = vec![
            TelemetrySample {
                timestamp_secs: 100,
                cpu_temp: 50,
                gpu_temp: 45,
                system_temp: 38,
                cpu_fan_pct: 35,
                gpu_fan_pct: 30,
                cpu_power_dw: 250,
                gpu_power_dw: 150,
                cpu_mhz: 3200,
                gpu_mhz: 1200,
            },
            TelemetrySample {
                timestamp_secs: 105,
                cpu_temp: 52,
                gpu_temp: 47,
                system_temp: 39,
                cpu_fan_pct: 38,
                gpu_fan_pct: 32,
                cpu_power_dw: 265,
                gpu_power_dw: 165,
                cpu_mhz: 3400,
                gpu_mhz: 1350,
            },
        ];

        let out_path = TelemetryLogger::export_history_snapshot(&dir_guard.path, &samples)
            .expect("export default compat snapshot");
        let content = fs::read_to_string(&out_path).expect("read default compat snapshot");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], CSV_HEADER);

        for line in &lines[1..] {
            let cols: Vec<&str> = line.split(',').collect();
            assert_eq!(cols.len(), 19);
            assert_eq!(cols[11], "0");
            assert_eq!(cols[12], "0");
            assert_eq!(cols[13], "HistorySnapshot");
            assert_eq!(cols[14], "0");
            assert_eq!(cols[15], "N/A");
            assert_eq!(cols[16], "0");
            assert_eq!(cols[17], "0");
            let epoch: u64 = cols[18].parse().expect("valid fallback epoch");
            assert!(epoch > 0);
        }
    }

    #[test]
    fn test_logger_lifecycle_flush_update_and_daily_rotation() {
        let _guard = lock_active_logger_tests();
        let dir_guard = TestDirGuard::new("lifecycle");
        let cfg = make_config(&dir_guard.path);
        let now_epoch = current_epoch_secs();
        let yesterday_epoch = now_epoch.saturating_sub(86_400);
        let day1 = LocalDateTime::from_epoch_secs(yesterday_epoch).date_key();
        let day2 = LocalDateTime::from_epoch_secs(now_epoch).date_key();

        let logger = TelemetryLogger::start(cfg.clone());
        assert_eq!(logger.active_log_dir(), dir_guard.path);

        logger.try_log(make_sample_record(yesterday_epoch));
        logger.flush();

        let day1_path = dir_guard.path.join(format!("telemetry_{day1}.csv"));
        let day1_content = fs::read_to_string(&day1_path).expect("flushed day1 file");
        assert_eq!(day1_content.lines().count(), 2);

        // Chuyển ngày mới -> tự động xoay vòng sang file ngày hôm nay
        logger.try_log(make_sample_record(now_epoch));
        logger.flush();

        let day2_path = dir_guard.path.join(format!("telemetry_{day2}.csv"));
        if day1 != day2 {
            assert!(day2_path.exists());
            assert_eq!(fs::read_to_string(&day2_path).unwrap().lines().count(), 2);
        }

        // Tắt logging qua hot-reload và kiểm tra không ghi thêm bản ghi
        let mut disabled_cfg = cfg;
        disabled_cfg.enabled = false;
        logger.update_config(disabled_cfg);
        logger.try_log(make_sample_record(now_epoch + 1));
        logger.flush();
        logger.shutdown();
        logger.shutdown(); // idempotent

        let expected_day2_lines = if day1 == day2 { 3 } else { 2 };
        assert_eq!(
            fs::read_to_string(&day2_path).unwrap().lines().count(),
            expected_day2_lines
        );
    }
}
