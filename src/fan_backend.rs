//! Module Hệ thống Điều khiển Quạt Kép (Dual Fan Backend): Acer WMI ACPI & Direct EC Port I/O.
//!
//! Cung cấp trait trừu tượng `FanController` cùng 2 backend phần cứng:
//! 1. `AcerWmiBackend`: Giao tiếp trực tiếp với ACPI-WMI firmware (`root\WMI` -> `AcerGamingFunction` hoặc `AcerGaming_SystemInformation`).
//!    Không cần cài driver bên thứ 3, gọi phương thức `SetGamingFanBehavior` và `SetGamingFanSpeed`.
//! 2. `DirectEcBackend`: Ghi trực tiếp vào thanh ghi Embedded Controller thông qua các cổng I/O 0x62 (Data) và 0x66 (Command/Status),
//!    nạp động driver thông dụng (`inpoutx64.dll` hoặc `WinRing0x64.dll`). Độ trễ < 1ms.

use windows::core::{BSTR, PCSTR, PCWSTR, VARIANT};
use windows::Win32::Foundation::{FreeLibrary, BOOL, HANDLE, HMODULE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Wmi::*;

#[link(name = "kernel32")]
extern "system" {
    fn WaitNamedPipeW(lpNamedPipeName: *const u16, nTimeOut: u32) -> BOOL;
    fn CreateFileW(
        lpFileName: *const u16,
        dwDesiredAccess: u32,
        dwShareMode: u32,
        lpSecurityAttributes: *const std::ffi::c_void,
        dwCreationDisposition: u32,
        dwFlagsAndAttributes: u32,
        hTemplateFile: HANDLE,
    ) -> HANDLE;
    fn ReadFile(
        hFile: HANDLE,
        lpBuffer: *mut std::ffi::c_void,
        nNumberOfBytesToRead: u32,
        lpNumberOfBytesRead: *mut u32,
        lpOverlapped: *mut std::ffi::c_void,
    ) -> BOOL;
    fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const std::ffi::c_void,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *mut std::ffi::c_void,
    ) -> BOOL;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
}

/// Chế độ hiệu năng / tản nhiệt hệ thống Acer Predator (WMI Scenario Mode - Setting 0x000B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScenarioMode {
    Quiet = 0,
    Balanced = 1,
    Performance = 2,
    Turbo = 3,
}

impl ScenarioMode {
    pub const ALL: [ScenarioMode; 4] = [
        ScenarioMode::Quiet,
        ScenarioMode::Balanced,
        ScenarioMode::Performance,
        ScenarioMode::Turbo,
    ];

    pub const ALL_MASK: u8 = 0b0000_1111;

    #[inline]
    pub const fn mask_bit(self) -> u8 {
        1u8 << (self as u8)
    }

    #[inline]
    pub const fn to_wmi_code(self) -> u8 {
        match self {
            ScenarioMode::Quiet => 0x00,
            ScenarioMode::Balanced => 0x01,
            ScenarioMode::Performance => 0x04,
            ScenarioMode::Turbo => 0x05,
        }
    }

    #[inline]
    pub const fn from_wmi_code(code: u8) -> Option<Self> {
        match code {
            0x00 => Some(ScenarioMode::Quiet),
            0x01 => Some(ScenarioMode::Balanced),
            0x04 => Some(ScenarioMode::Performance),
            0x05 => Some(ScenarioMode::Turbo),
            _ => None,
        }
    }

    #[inline]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(val: u8) -> Self {
        match val {
            0 => ScenarioMode::Quiet,
            1 => ScenarioMode::Balanced,
            2 => ScenarioMode::Performance,
            3 => ScenarioMode::Turbo,
            _ => ScenarioMode::Balanced,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            ScenarioMode::Quiet => "quiet",
            ScenarioMode::Balanced => "balanced",
            ScenarioMode::Performance => "performance",
            ScenarioMode::Turbo => "turbo",
        }
    }

    #[inline]
    pub const fn display_name(self) -> &'static str {
        match self {
            ScenarioMode::Quiet => "Quiet",
            ScenarioMode::Balanced => "Balanced",
            ScenarioMode::Performance => "Performance",
            ScenarioMode::Turbo => "Turbo",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "quiet" | "silent" | "0" => ScenarioMode::Quiet,
            "balanced" | "balance" | "normal" | "1" => ScenarioMode::Balanced,
            "performance" | "perf" | "2" => ScenarioMode::Performance,
            "turbo" | "max" | "3" => ScenarioMode::Turbo,
            _ => ScenarioMode::Balanced,
        }
    }
}

/// Kết quả chuyển đổi Scenario Mode qua WMI / phần cứng.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScenarioSwitchResult {
    pub requested: ScenarioMode,
    pub actual: ScenarioMode,
    pub bios_rejected: bool,
    pub fan_reapplied: bool,
}

/// Sub-command `GetGamingMiscSetting`: đọc bitmap các Scenario Mode được BIOS hỗ trợ.
pub const WMI_MISC_SUPPORTED_PROFILES: u8 = 0x0A;
/// Sub-command `GetGamingMiscSetting` / `SetGamingMiscSetting`: đọc / ghi Predator Scenario Mode.
pub const WMI_MISC_PREDATOR_MODE: u8 = 0x0B;

/// Đóng gói tham số `gmInput` 64-bit cho `SetGamingMiscSetting(setting, value)`.
#[inline]
pub fn pack_misc_setting_input(setting: u8, value: u8) -> u64 {
    ((value as u64) << 8) | (setting as u64)
}

/// Giải mã kết quả `gmOutput` từ `GetGamingMiscSetting` / `SetGamingMiscSetting`.
/// Byte thấp (`raw & 0xFF`) là mã trạng thái (`0` = OK); byte kế tiếp (`(raw >> 8) & 0xFF`) là giá trị trả về.
#[inline]
pub fn unpack_misc_setting_output(raw: u64) -> Result<u8, u8> {
    let status = (raw & 0xFF) as u8;
    if status != 0 {
        Err(status)
    } else {
        Ok(((raw >> 8) & 0xFF) as u8)
    }
}

/// Phân tích bitmap chế độ được BIOS hỗ trợ từ `GetGamingMiscSetting(0x000A)`.
/// Ánh xạ các bit WMI (0 = Quiet, 1 = Balanced, 4 = Performance, 5 = Turbo) sang `ScenarioMode::mask_bit()`.
/// Fallback về `ScenarioMode::ALL_MASK` nếu status != 0 hoặc mask kết quả bằng 0.
pub fn parse_supported_profiles_bitmap(raw: u64) -> u8 {
    if (raw & 0xFF) != 0 {
        return ScenarioMode::ALL_MASK;
    }
    let payload = raw >> 8;
    let mut mask = 0u8;
    if (payload & (1 << 0)) != 0 {
        mask |= ScenarioMode::Quiet.mask_bit();
    }
    if (payload & (1 << 1)) != 0 {
        mask |= ScenarioMode::Balanced.mask_bit();
    }
    if (payload & (1 << 4)) != 0 {
        mask |= ScenarioMode::Performance.mask_bit();
    }
    if (payload & (1 << 5)) != 0 {
        mask |= ScenarioMode::Turbo.mask_bit();
    }
    if mask == 0 {
        ScenarioMode::ALL_MASK
    } else {
        mask
    }
}

/// Trait chuẩn cho các backend điều khiển quạt phần cứng.
pub trait FanController: Send {
    /// Chuyển quạt sang chế độ Manual / Custom curve.
    fn set_manual_mode(&mut self) -> bool;

    /// Chuyển quạt về chế độ Tự động mặc định của BIOS / OEM.
    fn set_auto_mode(&mut self) -> bool;

    /// Thiết lập tốc độ quạt (%) cho CPU và GPU (0..100).
    fn set_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool;

    /// Đọc nhiệt độ phần cứng (°C) trực tiếp từ backend nếu hỗ trợ (CPU, GPU).
    fn read_temps(&mut self) -> Option<(u32, u32)>;

    /// Đọc tốc độ vòng quay quạt (RPM) trực tiếp từ cảm biến phần cứng (CPU RPM, GPU RPM).
    fn read_fan_rpms(&mut self) -> Option<(u32, u32)> {
        None
    }

    /// Đọc nhiệt độ bo mạch / hệ thống (°C) nếu backend hoặc OEM hardware service hỗ trợ.
    fn read_system_temp(&mut self) -> Option<u32> {
        None
    }

    /// Truy vấn bitmap các Scenario Mode được phần cứng / BIOS hỗ trợ.
    fn get_supported_scenario_modes(&mut self) -> Result<u8, String> {
        Ok(ScenarioMode::ALL_MASK)
    }

    /// Đọc Scenario Mode hiện tại đang hoạt động trên phần cứng.
    fn get_scenario_mode(&mut self) -> Result<ScenarioMode, String> {
        Err("Unsupported".to_string())
    }

    /// Chuyển đổi Scenario Mode và tùy chọn áp lại đường cong quạt custom nếu đang bật.
    fn set_scenario_mode(
        &mut self,
        _mode: ScenarioMode,
        _keep_custom_fan: bool,
        _last_fan_speeds: Option<(u8, u8)>,
    ) -> Result<ScenarioSwitchResult, String> {
        Err("Unsupported".to_string())
    }

    /// Tên định danh của backend phục vụ logging / hiển thị UI.
    fn name(&self) -> &'static str;
}

// ============================================================================
// 1. BACKEND ACER WMI ACPI (root\WMI -> AcerGamingFunction)
// ============================================================================

/// Kích thước tối đa của `fan_ctl_debug.log` trước khi rotate sang `.old` (1 MB).
const DEBUG_LOG_MAX_BYTES: u64 = 1_048_576;
const DEBUG_LOG_FILE_NAME: &str = "fan_ctl_debug.log";

/// Kiểm tra cờ log chi tiết `PREDATOR_FAN_DEBUG=1` (cache một lần bằng `OnceLock`).
#[inline]
fn is_verbose_debug_enabled() -> bool {
    static VERBOSE_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VERBOSE_DEBUG.get_or_init(|| {
        std::env::var("PREDATOR_FAN_DEBUG")
            .map(|v| {
                let t = v.trim();
                t == "1" || t.eq_ignore_ascii_case("true")
            })
            .unwrap_or(false)
    })
}

/// Xác định đường dẫn tuyệt đối an toàn cho `fan_ctl_debug.log`.
///
/// Luôn ưu tiên `crate::logger::current_log_dir().join("fan_ctl_debug.log")`,
/// đảm bảo thư mục cha tồn tại và fallback về `<exe_dir>\logs\fan_ctl_debug.log`
/// (hoặc `%TEMP%\PredatorFanCtl\logs\fan_ctl_debug.log`) để tuyệt đối không ghi
/// vào CWD như `C:\Windows\System32` khi chạy qua Scheduled Task.
pub fn resolve_debug_log_path() -> std::path::PathBuf {
    let primary_dir = crate::logger::current_log_dir();
    if primary_dir.is_absolute() && std::fs::create_dir_all(&primary_dir).is_ok() {
        return primary_dir.join(DEBUG_LOG_FILE_NAME);
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let fallback_dir = exe_dir.join("logs");
            if std::fs::create_dir_all(&fallback_dir).is_ok() {
                return fallback_dir.join(DEBUG_LOG_FILE_NAME);
            }
        }
    }

    let temp_dir = std::env::temp_dir().join("PredatorFanCtl").join("logs");
    let _ = std::fs::create_dir_all(&temp_dir);
    temp_dir.join(DEBUG_LOG_FILE_NAME)
}

/// Ghi một dòng log vào `path` theo cơ chế Open-Append-Close (`share_mode(0x7)`),
/// tự động xoay vòng sang `.old` nếu kích thước hiện tại >= `max_bytes`.
fn append_debug_log_to_path(path: &std::path::Path, msg: &str, max_bytes: u64) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= max_bytes {
            let old_name = format!(
                "{}.old",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(DEBUG_LOG_FILE_NAME)
            );
            let old_path = path.with_file_name(old_name);
            let _ = std::fs::remove_file(&old_path);
            let _ = std::fs::rename(path, &old_path);
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0x7);
    }

    if let Ok(mut f) = opts.open(path) {
        use std::io::Write;
        let _ = writeln!(f, "[{}] {}", chrono_or_epoch(), msg);
    }
}

/// Hàm ghi log debug ra file để kiểm chứng trạng thái phần cứng thời gian thực
pub fn append_debug_log(msg: &str) {
    let path = resolve_debug_log_path();
    append_debug_log_to_path(&path, msg, DEBUG_LOG_MAX_BYTES);
}

fn chrono_or_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Payload cấu hình chế độ quạt Acer WMI (`SetGamingFanBehavior`):
/// - Bits 0-15: Fan Bitmap (Bit 0 = CPU, Bit 3 = GPU, hoặc kết hợp toàn dải Bits 0..3)
/// - Bits 16-17: Fan 1 Mode (1 = Auto, 2 = Turbo, 3 = Custom)
/// - Bits 18-19: Fan 2 Mode (1 = Auto, 2 = Turbo, 3 = Custom)
/// - Bits 22-23: Fan 3/GPU Mode (1 = Auto, 2 = Turbo, 3 = Custom)
pub const ACER_FAN_BEHAVIOR_AUTO: u64 = 0x55000F;   // Mở Auto cho toàn bộ các kênh quạt
pub const ACER_FAN_BEHAVIOR_TURBO: u64 = 0xAA000F;  // Mở Turbo 100% cho toàn bộ các kênh quạt
pub const ACER_FAN_BEHAVIOR_CUSTOM: u64 = 0xFF000F; // Mở Manual/Custom cho toàn bộ các kênh quạt

/// Payload fallback tương thích BIOS cũ
pub const ACER_FAN_BEHAVIOR_CUSTOM_LEGACY: u64 = 0xC30009; // CPU (Bit 0) + GPU (Bit 3) Custom
pub const ACER_FAN_BEHAVIOR_AUTO_LEGACY: u64 = 0x410009;
pub const ACER_FAN_BEHAVIOR_TURBO_LEGACY: u64 = 0x820009;

/// Mã lệnh WMI / OEM đo nhiệt độ bo mạch / hệ thống
pub const CMD_SYS_TEMP: u32 = 0x0301;

/// Đường dẫn Named Pipe phục vụ đo đạc phần cứng của Acer PredatorSense Service
pub const PIPE_HARDWARE_SERVICE: &str = "\\\\.\\pipe\\systemmonitoring_hardware_service_\0";

/// Backend điều khiển quạt qua giao diện ACPI-WMI của Acer (`AcerGamingFunction`).
pub struct AcerWmiBackend {
    services: IWbemServices,
    instance_relpath: BSTR,
    fan_speed_in_class: Option<IWbemClassObject>,
    fan_behavior_in_class: Option<IWbemClassObject>,
    fan_sys_info_in_class: Option<IWbemClassObject>,
    get_fan_speed_in_class: Option<IWbemClassObject>,
    set_misc_setting_in_class: Option<IWbemClassObject>,
    get_misc_setting_in_class: Option<IWbemClassObject>,
    gpu_fan_index: Option<u8>,
    pipe_fail_count: u32,
    pipe_cooldown_until: Option<std::time::Instant>,
}

unsafe impl Send for AcerWmiBackend {}
unsafe impl Sync for AcerWmiBackend {}

impl AcerWmiBackend {
    /// Khởi tạo backend Acer WMI, kết nối tới namespace `root\WMI` và tìm kiếm instance `AcerGamingFunction`.
    pub fn new() -> Option<Self> {
        unsafe {
            // Khởi tạo COM Apartment (bỏ qua nếu đã được khởi tạo trước đó trên thread)
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            // Tạo COM object WbemLocator
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;

            // Kết nối tới namespace "root\\WMI"
            let ns = BSTR::from("root\\WMI");
            let services: IWbemServices = match locator.ConnectServer(&ns, None, None, None, 0, None, None) {
                Ok(s) => s,
                Err(e) => {
                    append_debug_log(&format!("[WMI INIT ERR] ConnectServer root\\WMI failed: {:?}", e));
                    return None;
                }
            };

            // Cấu hình proxy blanket để có quyền truy cập root\WMI
            let _ = CoSetProxyBlanket(
                &services,
                10, // RPC_C_AUTHN_WINNT
                0,  // RPC_C_AUTHZ_NONE
                None,
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            );

            // 1. Tìm instance qua CreateInstanceEnum (chuẩn native WMI cho ACPI provider)
            let mut relpath: Option<BSTR> = None;
            let class_name = BSTR::from("AcerGamingFunction");

            if let Ok(enumerator) = services.CreateInstanceEnum(
                &class_name,
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            ) {
                let mut objects: [Option<IWbemClassObject>; 1] = [None];
                let mut returned = 0;
                while enumerator.Next(WBEM_INFINITE, &mut objects, &mut returned).is_ok() && returned > 0 {
                    if let Some(obj) = &objects[0] {
                        let prop_name = BSTR::from("__RELPATH");
                        let mut var = VARIANT::default();
                        if obj.Get(&prop_name, 0, &mut var, None, None).is_ok() {
                            if let Ok(bstr_val) = BSTR::try_from(&var) {
                                append_debug_log(&format!("[WMI] CreateInstanceEnum found RELPATH: {}", bstr_val));
                                relpath = Some(bstr_val);
                                break;
                            }
                        }
                    }
                }
            }

            // 2. Thử truy vấn bằng 'SELECT * FROM AcerGamingFunction'
            if relpath.is_none() {
                let query = BSTR::from("SELECT * FROM AcerGamingFunction");
                let lang = BSTR::from("WQL");
                if let Ok(enumerator) = services.ExecQuery(
                    &lang,
                    &query,
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                ) {
                    let mut objects: [Option<IWbemClassObject>; 1] = [None];
                    let mut returned = 0;
                    if enumerator.Next(WBEM_INFINITE, &mut objects, &mut returned).is_ok() && returned > 0 {
                        if let Some(obj) = &objects[0] {
                            let prop_name = BSTR::from("__RELPATH");
                            let mut var = VARIANT::default();
                            if obj.Get(&prop_name, 0, &mut var, None, None).is_ok() {
                                if let Ok(bstr_val) = BSTR::try_from(&var) {
                                    append_debug_log(&format!("[WMI] ExecQuery found RELPATH: {}", bstr_val));
                                    relpath = Some(bstr_val);
                                }
                            }
                        }
                    }
                }
            }

            // 3. Fallback đường dẫn instance mặc định theo chuẩn ACPI PNP0C14 của Acer
            let instance_relpath = relpath.unwrap_or_else(|| {
                append_debug_log("[WMI WARN] Using fallback APGE_0 instance");
                BSTR::from("AcerGamingFunction.InstanceName=\"ACPI\\\\PNP0C14\\\\APGE_0\"")
            });
            append_debug_log(&format!("[WMI INIT] Active instance RELPATH: {}", instance_relpath));

            // Lấy template input class của class AcerGamingFunction để tái sử dụng
            let mut class_obj: Option<IWbemClassObject> = None;
            let _ = services.GetObject(&class_name, WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut class_obj), None);

            let mut fan_speed_in_class = None;
            let mut fan_behavior_in_class = None;
            let mut fan_sys_info_in_class = None;
            let mut get_fan_speed_in_class = None;
            let mut set_misc_setting_in_class = None;
            let mut get_misc_setting_in_class = None;

            if let Some(cls) = class_obj {
                let method_speed = BSTR::from("SetGamingFanSpeed");
                let mut speed_in = None;
                let _ = cls.GetMethod(&method_speed, 0, &mut speed_in, std::ptr::null_mut());
                fan_speed_in_class = speed_in;

                let method_behavior = BSTR::from("SetGamingFanBehavior");
                let mut behavior_in = None;
                let _ = cls.GetMethod(&method_behavior, 0, &mut behavior_in, std::ptr::null_mut());
                fan_behavior_in_class = behavior_in;

                let method_sys_info = BSTR::from("GetGamingSysInfo");
                let mut sys_info_in = None;
                let _ = cls.GetMethod(&method_sys_info, 0, &mut sys_info_in, std::ptr::null_mut());
                fan_sys_info_in_class = sys_info_in;

                let method_get_speed = BSTR::from("GetGamingFanSpeed");
                let mut get_speed_in = None;
                let _ = cls.GetMethod(&method_get_speed, 0, &mut get_speed_in, std::ptr::null_mut());
                get_fan_speed_in_class = get_speed_in;

                let method_set_misc = BSTR::from("SetGamingMiscSetting");
                let mut set_misc_in = None;
                let _ = cls.GetMethod(&method_set_misc, 0, &mut set_misc_in, std::ptr::null_mut());
                set_misc_setting_in_class = set_misc_in;

                let method_get_misc = BSTR::from("GetGamingMiscSetting");
                let mut get_misc_in = None;
                let _ = cls.GetMethod(&method_get_misc, 0, &mut get_misc_in, std::ptr::null_mut());
                get_misc_setting_in_class = get_misc_in;
            }

            append_debug_log(&format!(
                "[WMI INIT] fan_speed_in: {}, fan_behavior_in: {}, fan_sys_info_in: {}, get_fan_speed_in: {}, set_misc_setting_in: {}, get_misc_setting_in: {}",
                fan_speed_in_class.is_some(),
                fan_behavior_in_class.is_some(),
                fan_sys_info_in_class.is_some(),
                get_fan_speed_in_class.is_some(),
                set_misc_setting_in_class.is_some(),
                get_misc_setting_in_class.is_some(),
            ));

            let backend = Self {
                services,
                instance_relpath,
                fan_speed_in_class,
                fan_behavior_in_class,
                fan_sys_info_in_class,
                get_fan_speed_in_class,
                set_misc_setting_in_class,
                get_misc_setting_in_class,
                gpu_fan_index: None,
                pipe_fail_count: 0,
                pipe_cooldown_until: None,
            };

            // Khởi động probe cảm biến quạt một lần duy nhất
            backend.probe_hardware_capabilities();

            Some(backend)
        }
    }

    /// Đóng gói payload 64-bit cho lệnh `SetGamingFanSpeed`:
    /// - Byte 0: Fan Index (1 = CPU fan, 2 = GPU fan)
    /// - Byte 1: Tốc độ quạt (0 - 100%)
    #[inline]
    pub fn encode_fan_speed_arg(fan_index: u8, speed_pct: u8) -> u64 {
        ((speed_pct.min(100) as u64) << 8) | (fan_index as u64)
    }

    /// Thực thi gọi instance method với tham số `gmInput` kiểu UInt64.
    unsafe fn call_wmi_method_u64(&self, method_name: &str, in_class: Option<&IWbemClassObject>, input_val: u64) -> bool {
        let Some(in_cls) = in_class else {
            append_debug_log(&format!("[WMI CALL ERR] method {} in_class is None", method_name));
            return false;
        };
        let Ok(in_instance) = in_cls.SpawnInstance(0) else {
            append_debug_log(&format!("[WMI CALL ERR] method {} SpawnInstance failed", method_name));
            return false;
        };

        let prop_name = BSTR::from("gmInput");

        // WMI COM API cho CIM_UINT64 bắt buộc biểu diễn bằng VT_BSTR (chuỗi số thập phân)
        // do hạn chế tương thích OLE Automation cổ điển; fallback sang VT_UI8 và VT_UI4 nếu cần
        let bstr_val = BSTR::from(input_val.to_string().as_str());
        let var_bstr = VARIANT::from(bstr_val);
        let res_bstr = in_instance.Put(&prop_name, 0, &var_bstr, 0);

        if res_bstr.is_err() {
            let var_u64 = VARIANT::from(input_val);
            let res_u64 = in_instance.Put(&prop_name, 0, &var_u64, 0);
            if res_u64.is_err() {
                let var_u32 = VARIANT::from(input_val as u32);
                let res_u32 = in_instance.Put(&prop_name, 0, &var_u32, 0);
                if res_u32.is_err() {
                    append_debug_log(&format!(
                        "[WMI CALL ERR] method {} Put gmInput failed: BSTR={:?}, UI8={:?}, UI4={:?}",
                        method_name, res_bstr, res_u64, res_u32
                    ));
                    return false;
                }
            }
        }

        let m_name = BSTR::from(method_name);
        let mut out_params = None;

        let res = self.services.ExecMethod(
            &self.instance_relpath,
            &m_name,
            WBEM_GENERIC_FLAG_TYPE(0),
            None,
            Some(&in_instance),
            Some(&mut out_params),
            None,
        );

        let mut gm_output_u32 = 0u32;
        let mut out_var_opt: Option<VARIANT> = None;
        if let Some(ref out) = out_params {
            let mut out_var = VARIANT::default();
            if out.Get(&BSTR::from("gmOutput"), 0, &mut out_var, None, None).is_ok() {
                let s = out_var.to_string();
                if let Ok(v) = s.parse::<u32>() {
                    gm_output_u32 = v;
                }
                out_var_opt = Some(out_var);
            }
        }
        let is_ok = res.is_ok() && gm_output_u32 == 0;
        if !is_ok || is_verbose_debug_enabled() {
            let out_val_str = out_var_opt
                .as_ref()
                .map(|v| format!("{:?}", v))
                .unwrap_or_else(|| String::from("none"));
            append_debug_log(&format!(
                "[WMI CALL] {} on '{}' (input 0x{:X}) -> res: {:?}, output: {} (ok: {})",
                method_name, self.instance_relpath, input_val, res, out_val_str, is_ok
            ));
        }

        is_ok
    }

    /// Thực thi gọi WMI getter method với tham số gmInput kiểu UInt32 và nhận kết quả gmOutput kiểu UInt64
    unsafe fn call_wmi_getter_u32_to_u64(&self, method_name: &str, in_class: Option<&IWbemClassObject>, input_val: u32) -> Option<u64> {
        let in_cls = in_class?;
        let in_instance = in_cls.SpawnInstance(0).ok()?;
        let prop_name = BSTR::from("gmInput");

        let bstr_val = BSTR::from(input_val.to_string().as_str());
        let var_bstr = VARIANT::from(bstr_val);
        if in_instance.Put(&prop_name, 0, &var_bstr, 0).is_err() {
            let var_u32 = VARIANT::from(input_val);
            if in_instance.Put(&prop_name, 0, &var_u32, 0).is_err() {
                let var_u64 = VARIANT::from(input_val as u64);
                let _ = in_instance.Put(&prop_name, 0, &var_u64, 0);
            }
        }

        let m_name = BSTR::from(method_name);
        let mut out_params = None;

        let res = self.services.ExecMethod(
            &self.instance_relpath,
            &m_name,
            WBEM_GENERIC_FLAG_TYPE(0),
            None,
            Some(&in_instance),
            Some(&mut out_params),
            None,
        );

        if res.is_ok() {
            if let Some(ref out) = out_params {
                let mut out_var = VARIANT::default();
                if out.Get(&BSTR::from("gmOutput"), 0, &mut out_var, None, None).is_ok() {
                    let s = out_var.to_string();
                    if let Ok(v) = s.parse::<u64>() {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    /// Gọi `GetGamingMiscSetting` / `SetGamingMiscSetting` và trả về raw `gmOutput` (`u64`) hoặc thông báo lỗi.
    unsafe fn call_wmi_misc_u64(
        &self,
        method_name: &str,
        in_class: Option<&IWbemClassObject>,
        input_val: u64,
    ) -> Result<u64, String> {
        let in_cls = in_class.ok_or_else(|| format!("{} unavailable", method_name))?;
        let in_instance = in_cls
            .SpawnInstance(0)
            .map_err(|e| format!("{} SpawnInstance failed: {:?}", method_name, e))?;
        let prop_name = BSTR::from("gmInput");

        let bstr_val = BSTR::from(input_val.to_string().as_str());
        let var_bstr = VARIANT::from(bstr_val);
        if in_instance.Put(&prop_name, 0, &var_bstr, 0).is_err() {
            let var_u64 = VARIANT::from(input_val);
            if in_instance.Put(&prop_name, 0, &var_u64, 0).is_err() {
                let var_u32 = VARIANT::from(input_val as u32);
                in_instance
                    .Put(&prop_name, 0, &var_u32, 0)
                    .map_err(|e| format!("{} Put gmInput failed: {:?}", method_name, e))?;
            }
        }

        let m_name = BSTR::from(method_name);
        let mut out_params = None;
        self.services
            .ExecMethod(
                &self.instance_relpath,
                &m_name,
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&in_instance),
                Some(&mut out_params),
                None,
            )
            .map_err(|e| format!("{} ExecMethod failed: {:?}", method_name, e))?;

        let out = out_params.ok_or_else(|| format!("{} returned no out_params", method_name))?;
        let mut out_var = VARIANT::default();
        out.Get(&BSTR::from("gmOutput"), 0, &mut out_var, None, None)
            .map_err(|e| format!("{} missing gmOutput: {:?}", method_name, e))?;

        let s = out_var.to_string();
        s.parse::<u64>()
            .map_err(|_| format!("{} invalid gmOutput '{}'", method_name, s))
    }

    /// Thăm dò (Probe) toàn bộ các kênh quạt và sensor phần cứng tại thời điểm khởi động
    pub fn probe_hardware_capabilities(&self) {
        unsafe {
            append_debug_log("[PROBE START] Bắt đầu quét các cảm biến và kênh quạt phần cứng");
            for idx in 0..=8u32 {
                if let Some(val) = self.call_wmi_getter_u32_to_u64("GetGamingFanSpeed", self.get_fan_speed_in_class.as_ref(), idx) {
                    append_debug_log(&format!("[PROBE] GetGamingFanSpeed({}) -> 0x{:X}", idx, val));
                }
            }
            for &subcmd in &[0x0101u32, 0x0201, 0x0601, 0x0A01, 0x0200, 0x0600] {
                if let Some(val) = self.call_wmi_getter_u32_to_u64("GetGamingSysInfo", self.fan_sys_info_in_class.as_ref(), subcmd) {
                    append_debug_log(&format!("[PROBE] GetGamingSysInfo(0x{:X}) -> 0x{:X}", subcmd, val));
                }
            }
            append_debug_log("[PROBE END] Hoàn thành quét phần cứng");
        }
    }

    /// Đọc tốc độ vòng quay (RPM) thời gian thực của quạt CPU và GPU từ firmware BIOS/EC
    pub fn read_rpms(&self) -> (u32, u32) {
        unsafe {
            let mut cpu_rpm = 0u32;
            let mut gpu_rpm = 0u32;

            // 1. Đọc CPU Fan RPM: GetGamingSysInfo với mã metric 2 (thử 0x0201 và 0x0200)
            for &cmd in &[0x0201u32, 0x0200u32] {
                if let Some(out) = self.call_wmi_getter_u32_to_u64("GetGamingSysInfo", self.fan_sys_info_in_class.as_ref(), cmd) {
                    let status = (out & 0xFF) as u8;
                    let r1 = ((out >> 8) & 0xFFFF) as u32;
                    let r2 = ((out >> 24) & 0xFFFF) as u32;
                    if status == 0 {
                        let candidate = if r1 > 0 && r1 < 10000 { r1 } else if r2 > 0 && r2 < 10000 { r2 } else { 0 };
                        if candidate > 0 {
                            cpu_rpm = candidate;
                            break;
                        }
                    }
                }
            }

            // 2. Đọc GPU Fan RPM: GetGamingSysInfo với mã metric 6 (thử 0x0601 và 0x0600)
            for &cmd in &[0x0601u32, 0x0600u32] {
                if let Some(out) = self.call_wmi_getter_u32_to_u64("GetGamingSysInfo", self.fan_sys_info_in_class.as_ref(), cmd) {
                    let status = (out & 0xFF) as u8;
                    let r1 = ((out >> 8) & 0xFFFF) as u32;
                    let r2 = ((out >> 24) & 0xFFFF) as u32;
                    if status == 0 {
                        let candidate = if r1 > 0 && r1 < 10000 { r1 } else if r2 > 0 && r2 < 10000 { r2 } else { 0 };
                        if candidate > 0 {
                            gpu_rpm = candidate;
                            break;
                        }
                    }
                }
            }

            (cpu_rpm, gpu_rpm)
        }
    }

    /// Ghi nhận 1 lần thất bại của Named Pipe và kích hoạt Circuit Breaker nếu vượt ngưỡng 3 lần liên tiếp
    fn record_pipe_failure(&mut self) {
        self.pipe_fail_count = self.pipe_fail_count.saturating_add(1);
        if self.pipe_fail_count >= 3 && self.pipe_cooldown_until.is_none() {
            self.pipe_cooldown_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
            append_debug_log("[PIPE CIRCUIT BREAKER] Named pipe failed 3 consecutive times. Cooldown 30s activated.");
        }
    }

    /// Đọc nhiệt độ qua Named Pipe `\\.\pipe\systemmonitoring_hardware_service_`
    /// Cơ chế non-blocking: Timeout 50ms và Circuit Breaker cooldown 30s
    pub fn read_system_temp_pipe(&mut self) -> Option<u32> {
        let now = std::time::Instant::now();
        if let Some(cooldown) = self.pipe_cooldown_until {
            if now < cooldown {
                return None;
            }
            // Cooldown đã hết, mở lại trạng thái thử nghiệm
            self.pipe_cooldown_until = None;
            self.pipe_fail_count = 0;
        }

        let wide_name: Vec<u16> = PIPE_HARDWARE_SERVICE.encode_utf16().collect();
        unsafe {
            // Kiểm tra sự tồn tại và khả năng đáp ứng của pipe với timeout tối đa 50ms
            if WaitNamedPipeW(wide_name.as_ptr(), 50).0 == 0 {
                self.record_pipe_failure();
                return None;
            }

            let handle = CreateFileW(
                wide_name.as_ptr(),
                0x80000000 | 0x40000000, // GENERIC_READ | GENERIC_WRITE
                0,
                std::ptr::null(),
                3, // OPEN_EXISTING
                0,
                HANDLE(std::ptr::null_mut()),
            );

            if handle.is_invalid() || handle.0.is_null() {
                self.record_pipe_failure();
                return None;
            }

            // Gói tin nhị phân chuẩn 11 bytes:
            // cmd_id = 7 (u16), num_args = 1 (u8), arg_len = 4 (u32), subcmd = 0x0301 (u32)
            let mut req = [0u8; 11];
            req[0..2].copy_from_slice(&7u16.to_le_bytes());
            req[2] = 1u8;
            req[3..7].copy_from_slice(&4u32.to_le_bytes());
            req[7..11].copy_from_slice(&CMD_SYS_TEMP.to_le_bytes());

            let mut written = 0u32;
            let write_ok = WriteFile(
                handle,
                req.as_ptr() as *const std::ffi::c_void,
                req.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            );

            if write_ok.0 == 0 || written != 11 {
                let _ = CloseHandle(handle);
                self.record_pipe_failure();
                return None;
            }

            let mut resp = [0u8; 64];
            let mut read_bytes = 0u32;
            let read_ok = ReadFile(
                handle,
                resp.as_mut_ptr() as *mut std::ffi::c_void,
                resp.len() as u32,
                &mut read_bytes,
                std::ptr::null_mut(),
            );
            let _ = CloseHandle(handle);

            if read_ok.0 == 0 || read_bytes < 7 {
                self.record_pipe_failure();
                return None;
            }

            // Byte 6 chứa giá trị nhiệt độ Celsius
            let temp = resp[6] as u32;
            if (15..=115).contains(&temp) {
                self.pipe_fail_count = 0;
                self.pipe_cooldown_until = None;
                Some(temp)
            } else {
                self.record_pipe_failure();
                None
            }
        }
    }

    /// Đọc nhiệt độ Mainboard/System (°C):
    /// - Primary: WMI GetGamingSysInfo(0x0301)
    /// - Fallback: Named Pipe `\\.\pipe\systemmonitoring_hardware_service_`
    /// - Lọc dải nhiệt độ hợp lệ: 15..=115
    pub fn read_system_temp(&mut self) -> Option<u32> {
        // 1. Ưu tiên WMI GetGamingSysInfo(0x0301)
        unsafe {
            if let Some(val) = self.call_wmi_getter_u32_to_u64("GetGamingSysInfo", self.fan_sys_info_in_class.as_ref(), CMD_SYS_TEMP) {
                let b0 = (val & 0xFF) as u32;
                let b1 = ((val >> 8) & 0xFF) as u32;
                let candidate = if (15..=115).contains(&b0) {
                    Some(b0)
                } else if (15..=115).contains(&b1) {
                    Some(b1)
                } else {
                    None
                };

                if let Some(t) = candidate {
                    return Some(t);
                }
            }
        }

        // 2. Fallback sang Named Pipe với Circuit Breaker & Timeout 50ms
        self.read_system_temp_pipe()
    }
}

trait ScenarioTransport {
    fn write_misc_scenario(&mut self, wmi_code: u8) -> Result<u8, String>;
    fn read_misc_scenario(&mut self) -> Result<ScenarioMode, String>;
    fn reapply_manual_fan(&mut self) -> bool;
    fn reapply_fan_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool;
}

/// Điều phối chuyển đổi Scenario Mode, chờ 120ms, đọc xác nhận từ BIOS và tùy chọn áp lại custom fan.
fn set_scenario_mode_with<T, F>(
    transport: &mut T,
    mode: ScenarioMode,
    keep_custom_fan: bool,
    last_fan_speeds: Option<(u8, u8)>,
    sleep_fn: F,
) -> Result<ScenarioSwitchResult, String>
where
    T: ScenarioTransport,
    F: FnOnce(std::time::Duration),
{
    let status = transport.write_misc_scenario(mode.to_wmi_code())?;
    sleep_fn(std::time::Duration::from_millis(120));

    let actual = transport.read_misc_scenario()?;
    let bios_rejected = status != 0 || actual != mode;

    let mut fan_reapplied = false;
    if keep_custom_fan {
        if let Some((cpu_pct, gpu_pct)) = last_fan_speeds {
            let manual_ok = transport.reapply_manual_fan();
            let speeds_ok = transport.reapply_fan_speeds(cpu_pct, gpu_pct);
            fan_reapplied = manual_ok && speeds_ok;
        }
    }

    Ok(ScenarioSwitchResult {
        requested: mode,
        actual,
        bios_rejected,
        fan_reapplied,
    })
}

impl ScenarioTransport for AcerWmiBackend {
    fn write_misc_scenario(&mut self, wmi_code: u8) -> Result<u8, String> {
        let input = pack_misc_setting_input(WMI_MISC_PREDATOR_MODE, wmi_code);
        let raw = unsafe {
            self.call_wmi_misc_u64(
                "SetGamingMiscSetting",
                self.set_misc_setting_in_class.as_ref(),
                input,
            )
        }?;
        Ok((raw & 0xFF) as u8)
    }

    fn read_misc_scenario(&mut self) -> Result<ScenarioMode, String> {
        self.get_scenario_mode()
    }

    fn reapply_manual_fan(&mut self) -> bool {
        self.set_manual_mode()
    }

    fn reapply_fan_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool {
        self.set_speeds(cpu_pct, gpu_pct)
    }
}

impl FanController for AcerWmiBackend {
    fn set_manual_mode(&mut self) -> bool {
        unsafe {
            // Gửi cả định dạng full-mask (0xFF000F) và legacy (0xC30009) để đảm bảo mở khóa mọi kênh
            let ok_custom = self.call_wmi_method_u64(
                "SetGamingFanBehavior",
                self.fan_behavior_in_class.as_ref(),
                ACER_FAN_BEHAVIOR_CUSTOM,
            );
            let ok_legacy = self.call_wmi_method_u64(
                "SetGamingFanBehavior",
                self.fan_behavior_in_class.as_ref(),
                ACER_FAN_BEHAVIOR_CUSTOM_LEGACY,
            );
            ok_custom || ok_legacy
        }
    }

    fn set_auto_mode(&mut self) -> bool {
        unsafe {
            let ok_auto = self.call_wmi_method_u64(
                "SetGamingFanBehavior",
                self.fan_behavior_in_class.as_ref(),
                ACER_FAN_BEHAVIOR_AUTO,
            );
            let ok_legacy = self.call_wmi_method_u64(
                "SetGamingFanBehavior",
                self.fan_behavior_in_class.as_ref(),
                ACER_FAN_BEHAVIOR_AUTO_LEGACY,
            );
            ok_auto || ok_legacy
        }
    }

    fn set_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool {
        // Chỉ gọi SetGamingFanBehavior (TURBO/CUSTOM) + SetGamingFanSpeed để giữ nguyên Scenario Mode hiện hành
        if cpu_pct >= 98 && gpu_pct >= 98 {
            unsafe {
                let _ = self.call_wmi_method_u64(
                    "SetGamingFanBehavior",
                    self.fan_behavior_in_class.as_ref(),
                    ACER_FAN_BEHAVIOR_TURBO,
                );
                let _ = self.call_wmi_method_u64(
                    "SetGamingFanBehavior",
                    self.fan_behavior_in_class.as_ref(),
                    ACER_FAN_BEHAVIOR_TURBO_LEGACY,
                );
            }
        } else {
            unsafe {
                let _ = self.call_wmi_method_u64(
                    "SetGamingFanBehavior",
                    self.fan_behavior_in_class.as_ref(),
                    ACER_FAN_BEHAVIOR_CUSTOM,
                );
                let _ = self.call_wmi_method_u64(
                    "SetGamingFanBehavior",
                    self.fan_behavior_in_class.as_ref(),
                    ACER_FAN_BEHAVIOR_CUSTOM_LEGACY,
                );
            }
        }

        let cpu_arg = Self::encode_fan_speed_arg(1, cpu_pct);
        let ok_cpu = unsafe {
            self.call_wmi_method_u64(
                "SetGamingFanSpeed",
                self.fan_speed_in_class.as_ref(),
                cpu_arg,
            )
        };

        let mut ok_gpu = false;
        // Nếu đã xác định được GPU fan index trước đó, dùng luôn
        if let Some(cached_idx) = self.gpu_fan_index {
            let gpu_arg = Self::encode_fan_speed_arg(cached_idx, gpu_pct);
            ok_gpu = unsafe {
                self.call_wmi_method_u64(
                    "SetGamingFanSpeed",
                    self.fan_speed_in_class.as_ref(),
                    gpu_arg,
                )
            };
        }

        // Nếu chưa hoặc gọi thất bại, thử các candidate index [2, 3, 4, 8, 0]
        if !ok_gpu {
            for &gpu_idx in &[2u8, 3, 4, 8, 0] {
                let gpu_arg = Self::encode_fan_speed_arg(gpu_idx, gpu_pct);
                let ok = unsafe {
                    self.call_wmi_method_u64(
                        "SetGamingFanSpeed",
                        self.fan_speed_in_class.as_ref(),
                        gpu_arg,
                    )
                };
                if ok {
                    self.gpu_fan_index = Some(gpu_idx);
                    append_debug_log(&format!("[WMI] Đã xác định GPU fan index thành công: {}", gpu_idx));
                    ok_gpu = true;
                    break;
                }
            }
        }

        ok_cpu || ok_gpu
    }

    fn read_fan_rpms(&mut self) -> Option<(u32, u32)> {
        let (cpu, gpu) = self.read_rpms();
        if cpu > 0 || gpu > 0 {
            Some((cpu, gpu))
        } else {
            None
        }
    }

    fn read_system_temp(&mut self) -> Option<u32> {
        self.read_system_temp()
    }

    fn read_temps(&mut self) -> Option<(u32, u32)> {
        // AcerGamingFunction hỗ trợ GetGamingSysInfo, nhưng trả về qua custom bitmask tuỳ đời máy.
        // Trả về None để hệ thống ưu tiên sử dụng sensor.rs (NVML + ACPI WMI chuẩn).
        None
    }

    fn get_supported_scenario_modes(&mut self) -> Result<u8, String> {
        let res = unsafe {
            self.call_wmi_misc_u64(
                "GetGamingMiscSetting",
                self.get_misc_setting_in_class.as_ref(),
                WMI_MISC_SUPPORTED_PROFILES as u64,
            )
        };
        match res {
            Ok(raw) => Ok(parse_supported_profiles_bitmap(raw)),
            Err(e) => {
                append_debug_log(&format!("[SCENARIO ERR] get_supported_scenario_modes: {}", e));
                Err(e)
            }
        }
    }

    fn get_scenario_mode(&mut self) -> Result<ScenarioMode, String> {
        let raw = unsafe {
            self.call_wmi_misc_u64(
                "GetGamingMiscSetting",
                self.get_misc_setting_in_class.as_ref(),
                WMI_MISC_PREDATOR_MODE as u64,
            )
        };
        let raw = match raw {
            Ok(v) => v,
            Err(e) => {
                append_debug_log(&format!("[SCENARIO ERR] get_scenario_mode: {}", e));
                return Err(e);
            }
        };
        let code = match unpack_misc_setting_output(raw) {
            Ok(c) => c,
            Err(status) => {
                let msg = format!("GetGamingMiscSetting(0x0B) status=0x{:02X}", status);
                append_debug_log(&format!("[SCENARIO ERR] {}", msg));
                return Err(msg);
            }
        };
        ScenarioMode::from_wmi_code(code).ok_or_else(|| {
            let msg = format!("Unknown scenario WMI code: 0x{:02X}", code);
            append_debug_log(&format!("[SCENARIO ERR] {}", msg));
            msg
        })
    }

    fn set_scenario_mode(
        &mut self,
        mode: ScenarioMode,
        keep_custom_fan: bool,
        last_fan_speeds: Option<(u8, u8)>,
    ) -> Result<ScenarioSwitchResult, String> {
        let res = set_scenario_mode_with(
            self,
            mode,
            keep_custom_fan,
            last_fan_speeds,
            std::thread::sleep,
        );
        match &res {
            Ok(r) => append_debug_log(&format!(
                "[SCENARIO] req={} actual={} rejected={} fan_reapplied={}",
                r.requested.display_name(),
                r.actual.display_name(),
                r.bios_rejected,
                r.fan_reapplied
            )),
            Err(e) => append_debug_log(&format!(
                "[SCENARIO ERR] req={} err={}",
                mode.display_name(),
                e
            )),
        }
        res
    }

    fn name(&self) -> &'static str {
        "Acer WMI ACPI (AcerGamingFunction)"
    }
}

// ============================================================================
// 2. BACKEND DIRECT EC PORT I/O (Ports 0x62 Data, 0x66 Command/Status)
// ============================================================================

type Out32Fn = unsafe extern "system" fn(port: u16, data: u16);
type Inp32Fn = unsafe extern "system" fn(port: u16) -> u16;

type WinRing0InitFn = unsafe extern "system" fn() -> i32;
type WinRing0DeinitFn = unsafe extern "system" fn();
type WinRing0WriteIoFn = unsafe extern "system" fn(port: u16, val: u8);
type WinRing0ReadIoFn = unsafe extern "system" fn(port: u16) -> u8;

enum EcDriverBackend {
    InpOut {
        module: HMODULE,
        out32: Out32Fn,
        inp32: Inp32Fn,
    },
    WinRing0 {
        module: HMODULE,
        deinit: WinRing0DeinitFn,
        write_io: WinRing0WriteIoFn,
        read_io: WinRing0ReadIoFn,
    },
}

/// Cấu hình địa chỉ thanh ghi EC (Embedded Controller) cho dòng máy Acer Predator.
#[derive(Debug, Clone, Copy)]
pub struct EcRegisterMap {
    pub cpu_fan_mode_reg: u8,   // Mặc định 0x21 (0 = Auto, 1 = Manual)
    pub cpu_fan_speed_reg: u8,  // Mặc định 0x37 (Tốc độ % hoặc raw)
    pub gpu_fan_mode_reg: u8,   // Mặc định 0x22 (0 = Auto, 1 = Manual)
    pub gpu_fan_speed_reg: u8,  // Mặc định 0x3A (Tốc độ % hoặc raw)
    pub cpu_temp_reg: u8,       // Mặc định 0xB0 (°C)
    pub gpu_temp_reg: u8,       // Mặc định 0xB1 (°C)
}

impl Default for EcRegisterMap {
    fn default() -> Self {
        Self {
            cpu_fan_mode_reg: 0x21,
            cpu_fan_speed_reg: 0x37,
            gpu_fan_mode_reg: 0x22,
            gpu_fan_speed_reg: 0x3A,
            cpu_temp_reg: 0xB0,
            gpu_temp_reg: 0xB1,
        }
    }
}

/// Backend điều khiển quạt ghi trực tiếp vào thanh ghi EC qua Port 0x62/0x66.
pub struct DirectEcBackend {
    driver: EcDriverBackend,
    regs: EcRegisterMap,
}

unsafe impl Send for DirectEcBackend {}
unsafe impl Sync for DirectEcBackend {}

/// Xây dựng danh sách đường dẫn ứng viên theo thứ tự ưu tiên:
/// 1. DLL nằm cùng thư mục với file `.exe` hiện tại (`<exe_dir>\<dll>`).
/// 2. Tên DLL mặc định theo Windows DLL search path.
/// 3. Đường dẫn tuyệt đối bổ sung (ví dụ `C:\Windows\System32\inpoutx64.dll`).
fn build_dll_search_list(
    exe_dir: Option<&std::path::Path>,
    file_names: &[&str],
    extra_full_paths: &[&str],
) -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::with_capacity(file_names.len() * 2 + extra_full_paths.len());
    if let Some(dir) = exe_dir {
        for name in file_names {
            candidates.push(dir.join(name));
        }
    }
    for name in file_names {
        candidates.push(std::path::PathBuf::from(name));
    }
    for full in extra_full_paths {
        candidates.push(std::path::PathBuf::from(full));
    }
    candidates
}

#[inline]
fn to_wide_null_terminated(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide
}

impl DirectEcBackend {
    /// Khởi tạo Direct EC Backend bằng cách nạp động `inpoutx64.dll` hoặc `WinRing0x64.dll`.
    pub fn new(regs: EcRegisterMap) -> Option<Self> {
        let exe_path = std::env::current_exe().ok();
        let exe_dir = exe_path.as_deref().and_then(|p| p.parent());

        unsafe {
            // 1. Thử nạp inpoutx64.dll (ưu tiên nằm cùng thư mục .exe trước)
            let inpout_candidates = build_dll_search_list(
                exe_dir,
                &["inpoutx64.dll"],
                &["C:\\Windows\\System32\\inpoutx64.dll"],
            );
            for path in inpout_candidates {
                let name_wide = to_wide_null_terminated(&path);
                if let Ok(module) = LoadLibraryW(PCWSTR(name_wide.as_ptr())) {
                    let out_sym = GetProcAddress(module, PCSTR(b"Out32\0".as_ptr()));
                    let inp_sym = GetProcAddress(module, PCSTR(b"Inp32\0".as_ptr()));
                    if let (Some(o), Some(i)) = (out_sym, inp_sym) {
                        return Some(Self {
                            driver: EcDriverBackend::InpOut {
                                module,
                                out32: std::mem::transmute(o),
                                inp32: std::mem::transmute(i),
                            },
                            regs,
                        });
                    }
                    let _ = FreeLibrary(module);
                }
            }

            // 2. Thử nạp WinRing0x64.dll (ưu tiên nằm cùng thư mục .exe trước)
            let winring_candidates = build_dll_search_list(
                exe_dir,
                &["WinRing0x64.dll", "WinRing0.dll"],
                &[],
            );
            for path in winring_candidates {
                let name_wide = to_wide_null_terminated(&path);
                if let Ok(module) = LoadLibraryW(PCWSTR(name_wide.as_ptr())) {
                    let init_sym = GetProcAddress(module, PCSTR(b"InitializeOls\0".as_ptr()));
                    let deinit_sym = GetProcAddress(module, PCSTR(b"DeinitializeOls\0".as_ptr()));
                    let write_sym = GetProcAddress(module, PCSTR(b"WriteIoPortByte\0".as_ptr()));
                    let read_sym = GetProcAddress(module, PCSTR(b"ReadIoPortByte\0".as_ptr()));

                    if let (Some(init), Some(deinit), Some(wr), Some(rd)) = (init_sym, deinit_sym, write_sym, read_sym) {
                        let init_fn: WinRing0InitFn = std::mem::transmute(init);
                        if init_fn() != 0 {
                            return Some(Self {
                                driver: EcDriverBackend::WinRing0 {
                                    module,
                                    deinit: std::mem::transmute(deinit),
                                    write_io: std::mem::transmute(wr),
                                    read_io: std::mem::transmute(rd),
                                },
                                regs,
                            });
                        }
                    }
                    let _ = FreeLibrary(module);
                }
            }

            None
        }
    }

    #[inline]
    unsafe fn write_port_byte(&self, port: u16, val: u8) {
        match &self.driver {
            EcDriverBackend::InpOut { out32, .. } => (out32)(port, val as u16),
            EcDriverBackend::WinRing0 { write_io, .. } => (write_io)(port, val),
        }
    }

    #[inline]
    unsafe fn read_port_byte(&self, port: u16) -> u8 {
        match &self.driver {
            EcDriverBackend::InpOut { inp32, .. } => (inp32)(port) as u8,
            EcDriverBackend::WinRing0 { read_io, .. } => (read_io)(port),
        }
    }

    /// Chờ cờ Input Buffer Full (IBF - Bit 1 trên port 0x66) về 0.
    unsafe fn wait_ec_ibf_clear(&self) -> bool {
        for _ in 0..2000 {
            if (self.read_port_byte(0x66) & 0x02) == 0 {
                return true;
            }
            std::hint::spin_loop();
        }
        false
    }

    /// Chờ cờ Output Buffer Full (OBF - Bit 0 trên port 0x66) lên 1.
    unsafe fn wait_ec_obf_set(&self) -> bool {
        for _ in 0..2000 {
            if (self.read_port_byte(0x66) & 0x01) != 0 {
                return true;
            }
            std::hint::spin_loop();
        }
        false
    }

    /// Ghi 1 byte vào thanh ghi EC qua giao thức chuẩn ACPI (0x81).
    pub fn write_ec_byte(&self, reg: u8, val: u8) -> bool {
        unsafe {
            if !self.wait_ec_ibf_clear() { return false; }
            self.write_port_byte(0x66, 0x81); // 0x81 = Write EC Command
            if !self.wait_ec_ibf_clear() { return false; }
            self.write_port_byte(0x62, reg);
            if !self.wait_ec_ibf_clear() { return false; }
            self.write_port_byte(0x62, val);
            true
        }
    }

    /// Đọc 1 byte từ thanh ghi EC qua giao thức chuẩn ACPI (0x80).
    pub fn read_ec_byte(&self, reg: u8) -> Option<u8> {
        unsafe {
            if !self.wait_ec_ibf_clear() { return None; }
            self.write_port_byte(0x66, 0x80); // 0x80 = Read EC Command
            if !self.wait_ec_ibf_clear() { return None; }
            self.write_port_byte(0x62, reg);
            if !self.wait_ec_obf_set() { return None; }
            Some(self.read_port_byte(0x62))
        }
    }
}

impl Drop for DirectEcBackend {
    fn drop(&mut self) {
        unsafe {
            match &self.driver {
                EcDriverBackend::InpOut { module, .. } => {
                    let _ = FreeLibrary(*module);
                }
                EcDriverBackend::WinRing0 { module, deinit, .. } => {
                    (deinit)();
                    let _ = FreeLibrary(*module);
                }
            }
        }
    }
}

impl FanController for DirectEcBackend {
    fn set_manual_mode(&mut self) -> bool {
        let cpu_ok = self.write_ec_byte(self.regs.cpu_fan_mode_reg, 1);
        let gpu_ok = self.write_ec_byte(self.regs.gpu_fan_mode_reg, 1);
        cpu_ok && gpu_ok
    }

    fn set_auto_mode(&mut self) -> bool {
        let cpu_ok = self.write_ec_byte(self.regs.cpu_fan_mode_reg, 0);
        let gpu_ok = self.write_ec_byte(self.regs.gpu_fan_mode_reg, 0);
        cpu_ok && gpu_ok
    }

    fn set_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool {
        let cpu_ok = self.write_ec_byte(self.regs.cpu_fan_speed_reg, cpu_pct.min(100));
        let gpu_ok = self.write_ec_byte(self.regs.gpu_fan_speed_reg, gpu_pct.min(100));
        cpu_ok && gpu_ok
    }

    fn read_temps(&mut self) -> Option<(u32, u32)> {
        let cpu_t = self.read_ec_byte(self.regs.cpu_temp_reg)? as u32;
        let gpu_t = self.read_ec_byte(self.regs.gpu_temp_reg)? as u32;

        if cpu_t > 20 && cpu_t < 115 && gpu_t > 20 && gpu_t < 115 {
            Some((cpu_t, gpu_t))
        } else {
            None
        }
    }

    fn get_supported_scenario_modes(&mut self) -> Result<u8, String> {
        Err("Unsupported on DirectEC".to_string())
    }

    fn get_scenario_mode(&mut self) -> Result<ScenarioMode, String> {
        Err("Unsupported on DirectEC".to_string())
    }

    fn set_scenario_mode(
        &mut self,
        _mode: ScenarioMode,
        _keep_custom_fan: bool,
        _last_fan_speeds: Option<(u8, u8)>,
    ) -> Result<ScenarioSwitchResult, String> {
        Err("Unsupported on DirectEC".to_string())
    }

    fn name(&self) -> &'static str {
        "Direct EC Port I/O (0x62/0x66)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_fan_speed_arg() {
        // Fan 1 (CPU), 0% speed
        assert_eq!(AcerWmiBackend::encode_fan_speed_arg(1, 0), 0x0001);
        // Fan 1 (CPU), 50% speed (50 = 0x32 -> 0x3201)
        assert_eq!(AcerWmiBackend::encode_fan_speed_arg(1, 50), 0x3201);
        // Fan 2 (GPU), 100% speed (100 = 0x64 -> 0x6402)
        assert_eq!(AcerWmiBackend::encode_fan_speed_arg(2, 100), 0x6402);
        // Clamping tốc độ vượt quá 100% về 100%
        assert_eq!(AcerWmiBackend::encode_fan_speed_arg(1, 150), 0x6401);
    }

    #[test]
    fn test_ec_register_map_default() {
        let regs = EcRegisterMap::default();
        assert_eq!(regs.cpu_fan_mode_reg, 0x21);
        assert_eq!(regs.cpu_fan_speed_reg, 0x37);
        assert_eq!(regs.gpu_fan_mode_reg, 0x22);
        assert_eq!(regs.gpu_fan_speed_reg, 0x3A);
        assert_eq!(regs.cpu_temp_reg, 0xB0);
        assert_eq!(regs.gpu_temp_reg, 0xB1);
    }

    #[test]
    fn test_direct_ec_backend_missing_dll_graceful() {
        // Khi không có driver inpoutx64 / WinRing0, backend trả về None an toàn tuyệt đối
        let regs = EcRegisterMap::default();
        let _ec = DirectEcBackend::new(regs);
    }

    #[test]
    fn test_named_pipe_request_packet_format() {
        let mut req = [0u8; 11];
        req[0..2].copy_from_slice(&7u16.to_le_bytes());
        req[2] = 1u8;
        req[3..7].copy_from_slice(&4u32.to_le_bytes());
        req[7..11].copy_from_slice(&CMD_SYS_TEMP.to_le_bytes());

        assert_eq!(req.len(), 11);
        // cmd_id = 7 (u16 little-endian: 0x07, 0x00)
        assert_eq!(&req[0..2], &[0x07, 0x00]);
        // num_args = 1
        assert_eq!(req[2], 0x01);
        // arg_len = 4 (u32 little-endian: 0x04, 0x00, 0x00, 0x00)
        assert_eq!(&req[3..7], &[0x04, 0x00, 0x00, 0x00]);
        // subcmd = 0x0301 (u32 little-endian: 0x01, 0x03, 0x00, 0x00)
        assert_eq!(&req[7..11], &[0x01, 0x03, 0x00, 0x00]);
    }

    #[test]
    fn test_named_pipe_response_temperature_parsing() {
        // Mô phỏng payload trả về thực tế từ Acer Service: 13 bytes
        let mut resp = [0u8; 13];
        resp[0] = 0x01;
        resp[1] = 0x08;
        resp[6] = 58; // 58°C

        let temp = resp[6] as u32;
        assert!((15..=115).contains(&temp));
        assert_eq!(temp, 58);

        // Kiểm tra lọc giá trị bất thường / rác firmware EC (0°C, 255°C, 120°C)
        assert!(!(15..=115).contains(&0u32));
        assert!(!(15..=115).contains(&255u32));
        assert!(!(15..=115).contains(&120u32));
        assert!((15..=115).contains(&15u32));
        assert!((15..=115).contains(&115u32));
    }

    #[test]
    fn test_debug_log_path_is_absolute_and_named() {
        let path = resolve_debug_log_path();
        assert!(path.is_absolute(), "Debug log path must be absolute: {:?}", path);
        assert_ne!(path, std::path::Path::new(DEBUG_LOG_FILE_NAME));
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some(DEBUG_LOG_FILE_NAME)
        );
        assert!(
            path.parent().is_some_and(|p| p.exists()),
            "Debug log parent directory should exist: {:?}",
            path
        );
    }

    #[test]
    fn test_debug_log_rotation_creates_old_file() {
        let test_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_fan_backend_rot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_dir);
        std::fs::create_dir_all(&test_dir).expect("create test dir");

        let log_path = test_dir.join(DEBUG_LOG_FILE_NAME);
        let old_path = test_dir.join("fan_ctl_debug.log.old");

        // Ghi dòng đầu tiên vượt ngưỡng 64 bytes để lần ghi kế tiếp kích hoạt xoay vòng
        let first_msg = "FIRST_LINE_EXCEEDING_ROTATE_LIMIT_0123456789_ABCDEFGHIJKLMNOP";
        append_debug_log_to_path(&log_path, first_msg, 64);
        assert!(log_path.exists());
        assert!(!old_path.exists());
        assert!(std::fs::metadata(&log_path).unwrap().len() >= 64);

        // Lần ghi thứ hai phải xoay file cũ sang .old và tạo file mới
        append_debug_log_to_path(&log_path, "SECOND_LINE", 64);
        assert!(old_path.exists(), "Rotated .old file must exist");
        assert!(log_path.exists(), "New active debug log file must exist");

        let old_content = std::fs::read_to_string(&old_path).expect("read .old");
        let new_content = std::fs::read_to_string(&log_path).expect("read active");
        assert!(old_content.contains(first_msg));
        assert!(new_content.contains("SECOND_LINE"));
        assert!(!new_content.contains(first_msg));

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_dll_search_order_prioritizes_exe_dir() {
        let exe_dir = std::path::Path::new(r"C:\Program Files\PredatorFanCtl");
        let list = build_dll_search_list(
            Some(exe_dir),
            &["inpoutx64.dll"],
            &["C:\\Windows\\System32\\inpoutx64.dll"],
        );
        assert_eq!(
            list,
            vec![
                exe_dir.join("inpoutx64.dll"),
                std::path::PathBuf::from("inpoutx64.dll"),
                std::path::PathBuf::from("C:\\Windows\\System32\\inpoutx64.dll"),
            ]
        );
    }

    struct MockScenarioBackend {
        write_status: u8,
        readback_mode: ScenarioMode,
        manual_called: bool,
        applied_speeds: Option<(u8, u8)>,
        last_written_code: Option<u8>,
    }

    impl MockScenarioBackend {
        fn new(write_status: u8, readback_mode: ScenarioMode) -> Self {
            Self {
                write_status,
                readback_mode,
                manual_called: false,
                applied_speeds: None,
                last_written_code: None,
            }
        }
    }

    impl ScenarioTransport for MockScenarioBackend {
        fn write_misc_scenario(&mut self, wmi_code: u8) -> Result<u8, String> {
            self.last_written_code = Some(wmi_code);
            Ok(self.write_status)
        }

        fn read_misc_scenario(&mut self) -> Result<ScenarioMode, String> {
            Ok(self.readback_mode)
        }

        fn reapply_manual_fan(&mut self) -> bool {
            self.manual_called = true;
            true
        }

        fn reapply_fan_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool {
            self.applied_speeds = Some((cpu_pct, gpu_pct));
            true
        }
    }

    impl FanController for MockScenarioBackend {
        fn set_manual_mode(&mut self) -> bool {
            self.reapply_manual_fan()
        }

        fn set_auto_mode(&mut self) -> bool {
            true
        }

        fn set_speeds(&mut self, cpu_pct: u8, gpu_pct: u8) -> bool {
            self.reapply_fan_speeds(cpu_pct, gpu_pct)
        }

        fn read_temps(&mut self) -> Option<(u32, u32)> {
            None
        }

        fn set_scenario_mode(
            &mut self,
            mode: ScenarioMode,
            keep_custom_fan: bool,
            last_fan_speeds: Option<(u8, u8)>,
        ) -> Result<ScenarioSwitchResult, String> {
            set_scenario_mode_with(self, mode, keep_custom_fan, last_fan_speeds, |_| {})
        }

        fn name(&self) -> &'static str {
            "MockScenarioBackend"
        }
    }

    #[test]
    fn test_scenario_mode_wmi_bit_packing() {
        assert_eq!(
            pack_misc_setting_input(WMI_MISC_PREDATOR_MODE, ScenarioMode::Quiet.to_wmi_code()),
            0x000B
        );
        assert_eq!(
            pack_misc_setting_input(WMI_MISC_PREDATOR_MODE, ScenarioMode::Balanced.to_wmi_code()),
            0x010B
        );
        assert_eq!(
            pack_misc_setting_input(WMI_MISC_PREDATOR_MODE, ScenarioMode::Performance.to_wmi_code()),
            0x040B
        );
        assert_eq!(
            pack_misc_setting_input(WMI_MISC_PREDATOR_MODE, ScenarioMode::Turbo.to_wmi_code()),
            0x050B
        );

        assert_eq!(unpack_misc_setting_output(0x0500), Ok(0x05));
        assert_eq!(unpack_misc_setting_output(0x0000), Ok(0x00));
        assert_eq!(unpack_misc_setting_output(0x0001), Err(0x01));

        assert_eq!(parse_supported_profiles_bitmap(0x7300), ScenarioMode::ALL_MASK);
        assert_eq!(
            parse_supported_profiles_bitmap(0x0300),
            ScenarioMode::Quiet.mask_bit() | ScenarioMode::Balanced.mask_bit()
        );
        assert_eq!(parse_supported_profiles_bitmap(0x0001), ScenarioMode::ALL_MASK);

        assert_eq!(ScenarioMode::from_wmi_code(0x00), Some(ScenarioMode::Quiet));
        assert_eq!(ScenarioMode::from_wmi_code(0x01), Some(ScenarioMode::Balanced));
        assert_eq!(ScenarioMode::from_wmi_code(0x04), Some(ScenarioMode::Performance));
        assert_eq!(ScenarioMode::from_wmi_code(0x05), Some(ScenarioMode::Turbo));
        assert_eq!(ScenarioMode::from_wmi_code(0x02), None);

        for mode in ScenarioMode::ALL {
            assert_eq!(ScenarioMode::from_u8(mode.to_u8()), mode);
            assert_eq!(ScenarioMode::from_str_lossy(mode.as_str()), mode);
            assert_eq!(ScenarioMode::from_str_lossy(mode.display_name()), mode);
        }
    }

    #[test]
    fn test_scenario_switch_reapplies_custom_fan_curve() {
        let mut mock_keep = MockScenarioBackend::new(0x00, ScenarioMode::Performance);
        let mut slept = None;
        let res_keep = set_scenario_mode_with(
            &mut mock_keep,
            ScenarioMode::Performance,
            true,
            Some((65, 78)),
            |d| slept = Some(d),
        )
        .expect("switch should succeed");

        assert_eq!(slept, Some(std::time::Duration::from_millis(120)));
        assert_eq!(mock_keep.last_written_code, Some(0x04));
        assert_eq!(
            res_keep,
            ScenarioSwitchResult {
                requested: ScenarioMode::Performance,
                actual: ScenarioMode::Performance,
                bios_rejected: false,
                fan_reapplied: true,
            }
        );
        assert!(mock_keep.manual_called);
        assert_eq!(mock_keep.applied_speeds, Some((65, 78)));

        let mut mock_no_keep = MockScenarioBackend::new(0x00, ScenarioMode::Quiet);
        let res_no_keep = mock_no_keep
            .set_scenario_mode(ScenarioMode::Quiet, false, Some((65, 78)))
            .expect("switch without keep_custom_fan should succeed");
        assert_eq!(
            res_no_keep,
            ScenarioSwitchResult {
                requested: ScenarioMode::Quiet,
                actual: ScenarioMode::Quiet,
                bios_rejected: false,
                fan_reapplied: false,
            }
        );
        assert!(!mock_no_keep.manual_called);
        assert_eq!(mock_no_keep.applied_speeds, None);
    }

    #[test]
    fn test_scenario_switch_detects_bios_rejection() {
        let mut mock = MockScenarioBackend::new(0x01, ScenarioMode::Balanced);
        let res = mock
            .set_scenario_mode(ScenarioMode::Turbo, false, None)
            .expect("readback succeeds even when BIOS rejects");
        assert_eq!(mock.last_written_code, Some(0x05));
        assert_eq!(res.requested, ScenarioMode::Turbo);
        assert_eq!(res.actual, ScenarioMode::Balanced);
        assert!(res.bios_rejected);
        assert!(!res.fan_reapplied);

        // Also test when WMI status returns 0 but BIOS reverts/keeps Balanced instead of Turbo
        let mut mock_silent_reject = MockScenarioBackend::new(0x00, ScenarioMode::Balanced);
        let res_silent = mock_silent_reject
            .set_scenario_mode(ScenarioMode::Turbo, false, None)
            .expect("readback succeeds");
        assert!(res_silent.bios_rejected);
        assert_eq!(res_silent.actual, ScenarioMode::Balanced);
    }
}
