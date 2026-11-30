#![windows_subsystem = "windows"]

//! Acer Predator Ultra-Light Fan Controller (Rust Pure Win32 Native)
//!
//! Entry point & Orchestration layer:
//! - Tích hợp toàn diện các module: `scm`, `sensor`, `fan_backend`, `curve`, `config`, `tray`.
//! - Tự động gắn kết Console nếu chạy từ PowerShell/CMD (AttachConsole) và chạy ngầm 100% không hiện console nếu click chạy trực tiếp.
//! - Cơ chế Graceful Shutdown đa tầng (SetConsoleCtrlHandler, WM_CLOSE, WM_DESTROY, Tray Exit).
//! - Hardware Fail-Safe: Luôn khôi phục quạt về chế độ Tự động (BIOS Auto) và trả lại PredatorSenseService trước khi thoát.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM,
    WIN32_ERROR, WPARAM,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{AttachConsole, SetConsoleCtrlHandler, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SetForegroundWindow, WM_CLOSE, WM_COMMAND,
};

use predator_fan_ctl::config::Config;
use predator_fan_ctl::curve::evaluate_curve;
use predator_fan_ctl::fan_backend::{
    AcerWmiBackend, DirectEcBackend, EcRegisterMap, FanController, ScenarioMode,
    ScenarioSwitchResult,
};
use predator_fan_ctl::governor::{ThermalCapPhase, ThermalGovernor};
use predator_fan_ctl::logger::{current_epoch_secs, TelemetryLogRecord, TelemetryLogger};
use predator_fan_ctl::scm::ServiceGuard;
use predator_fan_ctl::sensor::SystemTelemetryReader;
use predator_fan_ctl::telemetry::{
    TelemetrySample, TelemetrySnapshotMeta, FAN_PROFILE_ACTIVE_CURVE, FAN_PROFILE_SILENT,
    FAN_PROFILE_TURBO_MAX, GOV_PHASE_CAPPED_COOLING, GOV_PHASE_DISABLED,
    GOV_PHASE_NORMAL_UNLOCKED,
};
use predator_fan_ctl::tray::{FanProfile, TrayCommand, TrayHandle, TrayManager};

/// Cờ báo hiệu yêu cầu dừng toàn hệ thống
static GLOBAL_RUNNING: AtomicBool = AtomicBool::new(true);

/// Lưu trữ HWND của cửa sổ khay hệ thống để nhận tín hiệu ngắt từ Console Handler
static GLOBAL_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

/// Bộ ghi log telemetry toàn cục phục vụ flush khẩn cấp trong panic hook
static GLOBAL_LOGGER: Mutex<Option<Arc<TelemetryLogger>>> = Mutex::new(None);

/// Đóng gói dữ liệu telemetry & trạng thái Governor thành bản ghi CSV 18 cột thuần túy.
#[allow(clippy::too_many_arguments)]
fn build_telemetry_log_record(
    epoch_s: u64,
    cpu_temp: u32,
    gpu_temp: u32,
    sys_temp: u32,
    cpu_power_dw: u16,
    gpu_power_dw: u16,
    cpu_mhz: u16,
    gpu_mhz: u16,
    cpu_fan_pct: u8,
    gpu_fan_pct: u8,
    cpu_fan_rpm: u32,
    gpu_fan_rpm: u32,
    profile: FanProfile,
    gov_enabled: bool,
    phase: ThermalCapPhase,
    current_cap_mhz: u32,
    current_epp: u32,
) -> TelemetryLogRecord {
    let fan_profile = match profile {
        FanProfile::ActiveCurve => "ActiveCurve",
        FanProfile::Turbo => "TurboMax",
        FanProfile::Silent => "Silent",
    };

    let (gov_phase, gov_cap_mhz) = if !gov_enabled {
        ("Disabled", 0)
    } else {
        match phase {
            ThermalCapPhase::CappedCooling => ("CappedCooling", current_cap_mhz),
            ThermalCapPhase::NormalUnlocked => ("NormalUnlocked", 0),
        }
    };

    TelemetryLogRecord {
        epoch_s,
        cpu_temp: cpu_temp.min(u8::MAX as u32) as u8,
        gpu_temp: gpu_temp.min(u8::MAX as u32) as u8,
        sys_temp: sys_temp.min(u8::MAX as u32) as u8,
        cpu_power_dw,
        gpu_power_dw,
        cpu_mhz,
        gpu_mhz,
        cpu_fan_pct,
        gpu_fan_pct,
        cpu_fan_rpm: cpu_fan_rpm.min(u16::MAX as u32) as u16,
        gpu_fan_rpm: gpu_fan_rpm.min(u16::MAX as u32) as u16,
        fan_profile,
        gov_enabled,
        gov_phase,
        gov_cap_mhz,
        gov_epp: current_epp.min(255) as u8,
    }
}

/// Đóng gói số đo cảm biến thô thành `TelemetrySample` với kẹp ngưỡng an toàn.
#[allow(clippy::too_many_arguments)]
fn build_telemetry_sample(
    timestamp_secs: u64,
    cpu_temp: u32,
    gpu_temp: u32,
    sys_temp: u32,
    cpu_fan_pct: u8,
    gpu_fan_pct: u8,
    cpu_power_dw: u16,
    gpu_power_dw: u16,
    cpu_mhz: u16,
    gpu_mhz: u16,
) -> TelemetrySample {
    TelemetrySample {
        timestamp_secs,
        cpu_temp: cpu_temp.min(u8::MAX as u32) as u8,
        gpu_temp: gpu_temp.min(u8::MAX as u32) as u8,
        system_temp: sys_temp.min(u8::MAX as u32) as u8,
        cpu_fan_pct,
        gpu_fan_pct,
        cpu_power_dw,
        gpu_power_dw,
        cpu_mhz,
        gpu_mhz,
    }
}

/// Đóng gói trạng thái Fan Profile & Thermal Governor thành `TelemetrySnapshotMeta` (16 bytes).
#[allow(clippy::too_many_arguments)]
fn build_snapshot_meta(
    epoch_s: u64,
    cpu_rpm: u32,
    gpu_rpm: u32,
    profile: FanProfile,
    gov_enabled: bool,
    phase: ThermalCapPhase,
    current_cap_mhz: u32,
    current_epp: u32,
) -> TelemetrySnapshotMeta {
    let fan_profile_id = match profile {
        FanProfile::ActiveCurve => FAN_PROFILE_ACTIVE_CURVE,
        FanProfile::Turbo => FAN_PROFILE_TURBO_MAX,
        FanProfile::Silent => FAN_PROFILE_SILENT,
    };

    let (gov_phase_id, gov_cap_mhz) = if !gov_enabled {
        (GOV_PHASE_DISABLED, 0)
    } else {
        match phase {
            ThermalCapPhase::CappedCooling => (GOV_PHASE_CAPPED_COOLING, current_cap_mhz),
            ThermalCapPhase::NormalUnlocked => (GOV_PHASE_NORMAL_UNLOCKED, 0),
        }
    };

    TelemetrySnapshotMeta::from_ids(
        epoch_s,
        cpu_rpm,
        gpu_rpm,
        fan_profile_id,
        gov_enabled,
        gov_phase_id,
        gov_cap_mhz,
        current_epp,
    )
}

/// Áp dụng chuyển đổi Scenario Mode qua backend, đồng bộ trạng thái UI & thông báo BIOS từ chối (nếu có).
fn apply_scenario_mode_change(
    backend: &mut dyn FanController,
    tray_handle: &TrayHandle,
    mode: ScenarioMode,
    keep_custom_fan: bool,
    last_cpu_speed: u8,
    last_gpu_speed: u8,
) -> Option<ScenarioSwitchResult> {
    let valid_last_speeds = if last_cpu_speed <= 100 && last_gpu_speed <= 100 {
        Some((last_cpu_speed, last_gpu_speed))
    } else {
        None
    };

    match backend.set_scenario_mode(mode, keep_custom_fan, valid_last_speeds) {
        Ok(res) => {
            tray_handle.set_scenario_mode(res.actual);
            if res.bios_rejected {
                tray_handle.set_scenario_notice(Some(format!(
                    "BIOS giữ {} (cần cắm sạc AC)",
                    res.actual.display_name()
                )));
                println!(
                    "[SCENARIO] Requested {} but BIOS kept {} (AC power required)",
                    res.requested.display_name(),
                    res.actual.display_name()
                );
            } else {
                tray_handle.set_scenario_notice(None);
                println!(
                    "[SCENARIO] Switched to {} (fan_reapplied: {})",
                    res.actual.display_name(),
                    res.fan_reapplied
                );
            }
            Some(res)
        }
        Err(e) => {
            eprintln!(
                "[SCENARIO WARN] Could not set scenario mode {}: {}",
                mode.display_name(),
                e
            );
            None
        }
    }
}

/// Fallback Dummy Backend khi chạy trên môi trường không có phần cứng Acer hoặc chưa có driver EC
struct FallbackBackend;

impl FanController for FallbackBackend {
    fn set_manual_mode(&mut self) -> bool {
        true
    }

    fn set_auto_mode(&mut self) -> bool {
        true
    }

    fn set_speeds(&mut self, _cpu_pct: u8, _gpu_pct: u8) -> bool {
        true
    }

    fn read_temps(&mut self) -> Option<(u32, u32)> {
        None
    }

    fn name(&self) -> &'static str {
        "Fallback Backend (Simulation / Safe Default)"
    }
}

/// Handler xử lý tín hiệu ngắt Console (Ctrl+C, Ctrl+Break, Đóng cửa sổ CMD)
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        0..=2 /* CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT */ => {
            println!("\n[SHUTDOWN] Received console interrupt signal ({ctrl_type}). Triggering graceful shutdown...");
            GLOBAL_RUNNING.store(false, Ordering::SeqCst);
            let raw_hwnd = GLOBAL_TRAY_HWND.load(Ordering::Relaxed);
            if raw_hwnd != 0 {
                let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

/// Khởi tạo backend điều khiển quạt phần cứng thích hợp dựa theo cấu hình
fn init_fan_backend(config: &Config) -> Box<dyn FanController> {
    if config.backend.eq_ignore_ascii_case("ec") {
        let regs = EcRegisterMap {
            cpu_fan_mode_reg: config.ec_registers.cpu_fan_mode_reg,
            cpu_fan_speed_reg: config.ec_registers.cpu_fan_speed_reg,
            gpu_fan_mode_reg: config.ec_registers.gpu_fan_mode_reg,
            gpu_fan_speed_reg: config.ec_registers.gpu_fan_speed_reg,
            cpu_temp_reg: 0xB0,
            gpu_temp_reg: 0xB1,
        };
        if let Some(ec) = DirectEcBackend::new(regs) {
            println!("[BACKEND] Initialized Direct EC Backend (Port 0x62/0x66)");
            return Box::new(ec);
        }
        eprintln!("[BACKEND WARN] Direct EC init failed (missing driver). Falling back to Acer WMI...");
    }

    if let Some(wmi) = AcerWmiBackend::new() {
        println!("[BACKEND] Initialized Acer WMI Backend (root\\WMI -> AcerGamingFunction)");
        return Box::new(wmi);
    }

    // Dự phòng Direct EC nếu WMI không khả dụng
    let regs = EcRegisterMap {
        cpu_fan_mode_reg: config.ec_registers.cpu_fan_mode_reg,
        cpu_fan_speed_reg: config.ec_registers.cpu_fan_speed_reg,
        gpu_fan_mode_reg: config.ec_registers.gpu_fan_mode_reg,
        gpu_fan_speed_reg: config.ec_registers.gpu_fan_speed_reg,
        cpu_temp_reg: 0xB0,
        gpu_temp_reg: 0xB1,
    };
    if let Some(ec) = DirectEcBackend::new(regs) {
        println!("[BACKEND] Initialized Direct EC Backend as fallback");
        return Box::new(ec);
    }

    eprintln!("[BACKEND WARN] No hardware fan controller available. Operating in Fallback Safe Mode.");
    Box::new(FallbackBackend)
}

/// Bộ kiểm soát đơn phiên bản (Single-Instance Guard) bằng Win32 Named Mutex
pub struct SingleInstanceGuard {
    handle: HANDLE,
    already_running: bool,
}

impl SingleInstanceGuard {
    pub fn acquire(name: &str) -> windows::core::Result<Self> {
        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let (handle, already_running) = unsafe {
            SetLastError(WIN32_ERROR(0));
            match CreateMutexW(None, true, PCWSTR(wide_name.as_ptr())) {
                Ok(h) => {
                    let exists = GetLastError() == ERROR_ALREADY_EXISTS;
                    (h, exists)
                }
                Err(_) => {
                    let last_err = GetLastError();
                    // ERROR_ACCESS_DENIED (5) chứng minh Mutex Global đã tồn tại do tiến trình quyền cao tạo
                    if last_err.0 == 5 {
                        (HANDLE::default(), true)
                    } else {
                        let local_name = format!("Local\\{}", name.strip_prefix("Global\\").unwrap_or(name));
                        let wide_local: Vec<u16> = local_name.encode_utf16().chain(std::iter::once(0)).collect();
                        SetLastError(WIN32_ERROR(0));
                        match CreateMutexW(None, true, PCWSTR(wide_local.as_ptr())) {
                            Ok(h) => {
                                let exists = GetLastError() == ERROR_ALREADY_EXISTS;
                                (h, exists)
                            }
                            Err(_) => (HANDLE::default(), GetLastError().0 == 5),
                        }
                    }
                }
            }
        };

        Ok(Self {
            handle,
            already_running,
        })
    }

    #[inline]
    pub fn is_already_running(&self) -> bool {
        self.already_running
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn main() {
    // 0. Kích hoạt Per-Monitor DPI Awareness v2 để chống mờ nhòe font chữ trên Windows
    unsafe {
        use windows::Win32::UI::HiDpi::*;
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // Đăng ký panic hook để đảm bảo khôi phục thiết lập nguồn hệ điều hành nếu có lỗi bất ngờ
    let default_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        eprintln!("[PANIC FAIL-SAFE] An unhandled panic occurred! Restoring CPU power parameters...");
        let mut emergency_gov = ThermalGovernor::new(predator_fan_ctl::governor::ThermalGovernorConfig {
            enabled: false,
            ..Default::default()
        });
        emergency_gov.reset_to_maximum();
        if let Ok(guard) = GLOBAL_LOGGER.try_lock() {
            if let Some(logger) = guard.as_ref().cloned() {
                drop(guard);
                logger.flush();
            }
        }
        default_panic_hook(panic_info);
    }));

    // 1. Tự động kết nối tới Console của tiến trình cha (nếu được khởi chạy từ PowerShell/CMD)
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }

    if std::env::args().any(|a| a == "--curve-standalone") {
        let _ = predator_fan_ctl::curve_dialog::show_dialog_standalone();
        return;
    }

    println!("==================================================================");
    println!("  Acer Predator Ultra-Light Fan Controller (Rust Win32 Native)   ");
    println!("==================================================================");

    // 2. Kiểm tra đơn phiên bản (Single-Instance Check)
    // Ngăn chặn hoàn toàn việc chạy 2 hoặc nhiều app cùng lúc làm lặp tray icon và tranh chấp thanh ghi
    let find_tray = || -> Option<HWND> {
        unsafe {
            if let Ok(h) = FindWindowW(w!("PredatorFanTrayWindowClass"), w!("PredatorFanTray")) {
                if !h.0.is_null() {
                    return Some(h);
                }
            }
            if let Ok(h) = FindWindowW(PCWSTR::null(), w!("PredatorFanTray")) {
                if !h.0.is_null() {
                    return Some(h);
                }
            }
        }
        None
    };

    let cmd = if std::env::args().any(|a| a == "--chart" || a == "-c") {
        predator_fan_ctl::tray::IDM_SHOW_TEMP_CHART
    } else if std::env::args().any(|a| a == "--curve") {
        predator_fan_ctl::tray::IDM_CUSTOMIZE_CURVE
    } else {
        predator_fan_ctl::tray::IDM_OPEN_DASHBOARD
    };

    let _single_instance_guard = match SingleInstanceGuard::acquire("Global\\AcerPredatorFanControlMutex") {
        Ok(guard) => {
            if guard.is_already_running() {
                println!("[SINGLE-INSTANCE] Một phiên bản khác của Acer Predator Fan Control đã đang chạy!");
                for _ in 0..10 {
                    if let Some(hwnd) = find_tray() {
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_COMMAND, WPARAM(cmd), LPARAM(0));
                            let _ = SetForegroundWindow(hwnd);
                        }
                        println!("[SINGLE-INSTANCE] Đã gửi lệnh kích hoạt giao diện (cmd: {cmd}) tới app đang chạy.");
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                println!("[SINGLE-INSTANCE] Không tìm thấy cửa sổ khay để chuyển giao lệnh.");
                return;
            }
            guard
        }
        Err(e) => {
            eprintln!("[WARN] Không thể tạo mutex đơn phiên bản ({e}). Tiếp tục khởi động...");
            SingleInstanceGuard {
                handle: HANDLE::default(),
                already_running: false,
            }
        }
    };

    // 3. Đăng ký Win32 Console Control Handler để xử lý Ctrl+C an toàn
    unsafe {
        if SetConsoleCtrlHandler(Some(console_ctrl_handler), true).is_err() {
            eprintln!("[WARN] Failed to register console control handler");
        }
    }

    // 4. Nạp cấu hình từ config.toml (hoặc tự tạo cấu hình mặc định an toàn)
    let config_path = predator_fan_ctl::config::get_config_path();
    let config = Config::load_or_default(&config_path);
    println!("[CONFIG] Polling interval: {}ms, Backend: '{}', Path: '{}'",
        config.poll_interval_ms, config.backend, config_path.display());

    // 4b. Khởi tạo Telemetry CSV Logger chạy nền (non-blocking bounded channel)
    let telemetry_logger = Arc::new(TelemetryLogger::start(config.logging.clone()));
    if let Ok(mut g) = GLOBAL_LOGGER.lock() {
        *g = Some(telemetry_logger.clone());
    }
    println!(
        "[LOGGER] Telemetry CSV logger ready at '{}' (enabled: {}, interval: {}s)",
        telemetry_logger.active_log_dir().display(),
        config.logging.enabled,
        config.logging.interval_secs
    );

    // 5. Quản lý Windows Service OEM qua Win32 SCM API (tương thích đa thế hệ PredatorSense 3.0 - 5.0)
    let candidate_services = [
        config.service_name.as_str(),
        "AASSvc",               // Acer Agent Service (PredatorSense 5.0)
        "ASMSvc",               // Acer System Monitor Service
        "PredatorSenseService", // Acer PredatorSense 3.0/4.0
    ];
    let service_guard = ServiceGuard::acquire_many(&candidate_services, config.manage_predator_service);
    let stopped = service_guard.stopped_services();
    if !stopped.is_empty() {
        println!("[SCM] Đã tạm dừng các service OEM để chiếm quyền độc quyền EC: {}", stopped.join(", "));
    } else if service_guard.is_managed() {
        println!("[SCM] Không phát hiện service OEM đang chạy nền xung đột.");
    }

    // 5. Khởi tạo bộ đệm Telemetry (Lưu trữ 1 giờ lịch sử nhiệt độ & tốc độ quạt)
    let telemetry = Arc::new(Mutex::new(predator_fan_ctl::telemetry::TelemetryHistory::new()));

    // 6. Khởi tạo Win32 Native System Tray Icon
    let (tray_manager, tray_handle, cmd_receiver) = match TrayManager::create(telemetry.clone()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[FATAL] Failed to create System Tray Icon: {e}");
            telemetry_logger.shutdown();
            if let Ok(mut g) = GLOBAL_LOGGER.lock() {
                *g = None;
            }
            service_guard.restore();
            return;
        }
    };

    // Lưu HWND vào AtomicIsize để Console Handler có thể kích hoạt WM_CLOSE
    GLOBAL_TRAY_HWND.store(tray_manager.hwnd().0 as isize, Ordering::SeqCst);
    println!("[TRAY] System tray icon registered successfully. Running in background.");

    // 7. Khởi chạy luồng Worker điều khiển quạt chu kỳ (Controller Thread)
    let worker_running = Arc::new(AtomicBool::new(true));
    let worker_running_clone = worker_running.clone();
    let worker_tray_handle = tray_handle.clone();
    let worker_telemetry = telemetry.clone();
    let worker_logger = telemetry_logger.clone();
    let mut worker_config = config.clone();

    let worker_handle = thread::spawn(move || {
        // Khởi tạo COM Apartment cho riêng Worker Thread
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let worker_start = Instant::now();

        // Khởi tạo Backend phần cứng bên trong Worker Thread
        let mut backend = init_fan_backend(&worker_config);
        println!("[CONTROLLER] Active Backend: {}", backend.name());
        backend.set_manual_mode();

        let supported_mask = backend
            .get_supported_scenario_modes()
            .unwrap_or(ScenarioMode::ALL_MASK);
        worker_tray_handle.set_supported_scenario_mask(supported_mask);

        // Khởi tạo Trình đọc telemetry toàn diện (NVML FFI cho GPU, ACPI cho CPU Temp, PowrProf cho CPU Clock, PDH cho CPU Power, WMI/Pipe cho Sys Temp)
        let mut telemetry_reader = SystemTelemetryReader::new();
        let (init_cpu_t, init_gpu_t, init_sys_t, init_cpu_power, init_gpu_power, init_cpu_mhz, init_gpu_mhz) =
            telemetry_reader.poll(Some(&mut *backend));
        println!("[SENSOR] Initial telemetry - CPU: {}°C ({:.1}W, {}MHz), GPU: {}°C ({:.1}W, {}MHz), Sys: {}°C (NVML GPU sensor active: {})",
            init_cpu_t, init_cpu_power as f32 / 10.0, init_cpu_mhz,
            init_gpu_t, init_gpu_power as f32 / 10.0, init_gpu_mhz,
            init_sys_t,
            telemetry_reader.has_gpu_sensor());

        let mut last_cpu_speed = evaluate_curve(&worker_config.cpu_curve, init_cpu_t);
        let mut last_gpu_speed = evaluate_curve(&worker_config.gpu_curve, init_gpu_t);
        backend.set_speeds(last_cpu_speed, last_gpu_speed);

        let desired_mode = ScenarioMode::from_str_lossy(&worker_config.scenario_mode);
        let _ = apply_scenario_mode_change(
            &mut *backend,
            &worker_tray_handle,
            desired_mode,
            true,
            last_cpu_speed,
            last_gpu_speed,
        );

        let (init_cpu_rpm, init_gpu_rpm) = backend.read_fan_rpms().unwrap_or((0, 0));
        worker_tray_handle.update_full_status(
            init_cpu_t, last_cpu_speed, init_gpu_t, last_gpu_speed, init_cpu_rpm, init_gpu_rpm,
            init_cpu_power, init_gpu_power, init_cpu_mhz, init_gpu_mhz,
        );
        worker_tray_handle.update_system_temp(init_sys_t);
        worker_tray_handle.update_status_tooltip();

        // Khởi tạo 2-Phase Dynamic Thermal Governor trước khi ghi mẫu #0 để snapshot đầu tiên có đủ siêu dữ liệu Governor
        let mut governor = ThermalGovernor::new((&worker_config.thermal_governor).into());
        worker_tray_handle.update_governor_status(
            governor.config.enabled,
            governor.config.target_temp,
            governor.is_capped(),
            governor.resolve_cap_mhz(),
        );
        println!("[GOVERNOR] Initialized 2-Phase Dynamic Thermal Governor (Target: {}°C, Cap: {} MHz, Enabled: {})",
            governor.config.target_temp, governor.resolve_cap_mhz(), governor.config.enabled);

        let init_epoch_s = current_epoch_secs();
        let init_profile = worker_tray_handle.get_profile();
        if let Ok(mut hist) = worker_telemetry.try_lock() {
            let init_sample = build_telemetry_sample(
                worker_start.elapsed().as_secs(),
                init_cpu_t,
                init_gpu_t,
                init_sys_t,
                last_cpu_speed,
                last_gpu_speed,
                init_cpu_power,
                init_gpu_power,
                init_cpu_mhz,
                init_gpu_mhz,
            );
            let init_meta = build_snapshot_meta(
                init_epoch_s,
                init_cpu_rpm,
                init_gpu_rpm,
                init_profile,
                governor.config.enabled,
                governor.current_phase(),
                governor.current_cap_mhz,
                governor.current_epp,
            );
            hist.push_with_meta(init_sample, init_meta);
        }

        let mut last_watchdog_refresh = Instant::now();
        let mut last_scenario_sync = Instant::now();
        let mut tick_count: u64 = 0;
        let mut log_tick_counter: u64 = 0;

        if worker_config.logging.enabled {
            let init_rec = build_telemetry_log_record(
                init_epoch_s,
                init_cpu_t,
                init_gpu_t,
                init_sys_t,
                init_cpu_power,
                init_gpu_power,
                init_cpu_mhz,
                init_gpu_mhz,
                last_cpu_speed,
                last_gpu_speed,
                init_cpu_rpm,
                init_gpu_rpm,
                init_profile,
                governor.config.enabled,
                governor.current_phase(),
                governor.current_cap_mhz,
                governor.current_epp,
            );
            worker_logger.try_log(init_rec);
            log_tick_counter = 1;
        }

        while worker_running_clone.load(Ordering::Relaxed) && GLOBAL_RUNNING.load(Ordering::Relaxed) {
            // Xử lý các lệnh từ menu khay hệ thống (non-blocking, phản hồi tức thời trong 200ms)
            while let Ok(cmd) = cmd_receiver.try_recv() {
                match cmd {
                    TrayCommand::SetProfile(profile) => {
                        worker_tray_handle.set_profile(profile);
                        match profile {
                            FanProfile::ActiveCurve => {
                                backend.set_manual_mode();
                                last_cpu_speed = 255; // Ép cập nhật lại theo đường cong
                                last_gpu_speed = 255;
                                println!("[MODE] Switched to Active Fan Curve");
                            }
                            FanProfile::Turbo => {
                                backend.set_manual_mode();
                                backend.set_speeds(100, 100);
                                last_cpu_speed = 100;
                                last_gpu_speed = 100;
                                println!("[MODE] Switched to Turbo Mode (100% Speed)");
                            }
                            FanProfile::Silent => {
                                backend.set_manual_mode();
                                backend.set_speeds(25, 25);
                                last_cpu_speed = 25;
                                last_gpu_speed = 25;
                                println!("[MODE] Switched to Silent Mode (25% Speed)");
                            }
                        }
                    }
                    TrayCommand::SetScenarioMode(mode) => {
                        if let Some(res) = apply_scenario_mode_change(
                            &mut *backend,
                            &worker_tray_handle,
                            mode,
                            true,
                            last_cpu_speed,
                            last_gpu_speed,
                        ) {
                            if !res.bios_rejected {
                                worker_config.scenario_mode = res.actual.as_str().to_string();
                                let _ = worker_config
                                    .save_to(&predator_fan_ctl::config::get_config_path());
                            }
                        }
                        worker_tray_handle.update_status_tooltip();
                    }
                    TrayCommand::ReloadConfig => {
                        let config_path = predator_fan_ctl::config::get_config_path();
                        let reloaded = Config::load_or_default(&config_path);
                        println!("[CONFIG] Hot-reloaded configuration from '{}' successfully (poll: {}ms)",
                            config_path.display(), reloaded.poll_interval_ms);
                        governor.set_config(reloaded.thermal_governor.enabled, reloaded.thermal_governor.target_cpu_temp);
                        worker_tray_handle.update_governor_status(
                            governor.config.enabled,
                            governor.config.target_temp,
                            governor.is_capped(),
                            governor.resolve_cap_mhz(),
                        );
                        worker_logger.update_config(reloaded.logging.clone());
                        log_tick_counter = 0;
                        println!(
                            "[LOGGER] Updated logging config (enabled: {}, interval: {}s, dir: '{}')",
                            reloaded.logging.enabled,
                            reloaded.logging.interval_secs,
                            worker_logger.active_log_dir().display()
                        );
                        if ScenarioMode::from_str_lossy(&reloaded.scenario_mode)
                            != ScenarioMode::from_str_lossy(&worker_config.scenario_mode)
                        {
                            let desired_mode =
                                ScenarioMode::from_str_lossy(&reloaded.scenario_mode);
                            let _ = apply_scenario_mode_change(
                                &mut *backend,
                                &worker_tray_handle,
                                desired_mode,
                                true,
                                last_cpu_speed,
                                last_gpu_speed,
                            );
                            worker_tray_handle.update_status_tooltip();
                        }
                        worker_config = reloaded;
                        last_cpu_speed = 255;
                        last_gpu_speed = 255;
                    }
                    TrayCommand::OpenCurveDialog => {
                        // Cửa sổ cấu hình được mở độc lập trên UI/Worker thread
                    }
                    TrayCommand::ShowTempChart => {
                        // Cửa sổ biểu đồ được mở độc lập trên UI thread
                    }
                    TrayCommand::ToggleGovernor => {
                        let new_enabled = !governor.config.enabled;
                        governor.set_config(new_enabled, governor.config.target_temp);
                        if !new_enabled {
                            governor.reset_to_maximum();
                        }
                        worker_tray_handle.update_governor_status(
                            governor.config.enabled,
                            governor.config.target_temp,
                            governor.is_capped(),
                            governor.resolve_cap_mhz(),
                        );
                        println!("[GOVERNOR] 2-Phase Dynamic Thermal Governor toggled to: {}", if governor.config.enabled { "ENABLED" } else { "DISABLED" });
                    }
                    TrayCommand::Exit => {
                        println!("[COMMAND] Exit requested from System Tray menu.");
                        worker_running_clone.store(false, Ordering::SeqCst);
                        GLOBAL_RUNNING.store(false, Ordering::SeqCst);
                        let raw_hwnd = GLOBAL_TRAY_HWND.load(Ordering::Relaxed);
                        if raw_hwnd != 0 {
                            unsafe {
                                let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
                            }
                        }
                        break;
                    }
                }
            }

            if !worker_running_clone.load(Ordering::Relaxed) || !GLOBAL_RUNNING.load(Ordering::Relaxed) {
                break;
            }

            // ========================================================================
            // FAST TICK (200ms - 5 Hz): Đọc nhanh nhiệt độ CPU & Chạy Thermal Governor
            // ========================================================================
            // Đọc trực tiếp qua WMI ACPI ThermalZone không phân bổ bộ nhớ (0 allocation)
            let fast_cpu_temp = telemetry_reader.read_cpu_temp().unwrap_or(telemetry_reader.last_cpu_temp());
            let _phase = governor.evaluate(fast_cpu_temp as f32);
            worker_tray_handle.update_governor_status(
                governor.config.enabled,
                governor.config.target_temp,
                governor.is_capped(),
                governor.resolve_cap_mhz(),
            );

            // ========================================================================
            // SLOW TELEMETRY & FAN TICK (1000ms - mỗi 5 ticks):
            // ========================================================================
            tick_count = tick_count.wrapping_add(1);
            if tick_count.is_multiple_of(5) {
                // Đọc toàn bộ thông số cảm biến thời gian thực (bao gồm cả system_temp)
                let (cpu_temp, gpu_temp, system_temp, cpu_power, gpu_power, cpu_mhz, gpu_mhz) =
                    telemetry_reader.poll(Some(&mut *backend));

                // Tính toán tốc độ quạt mục tiêu dựa theo Profile
                let active_profile = worker_tray_handle.get_profile();
                let (target_cpu_speed, target_gpu_speed) = match active_profile {
                    FanProfile::ActiveCurve => {
                        let cs = evaluate_curve(&worker_config.cpu_curve, cpu_temp);
                        let gs = evaluate_curve(&worker_config.gpu_curve, gpu_temp);
                        (cs, gs)
                    }
                    FanProfile::Turbo => (100, 100),
                    FanProfile::Silent => (25, 25),
                };

                // Cơ chế Fail-Safe & Tối ưu: Chỉ ghi bus phần cứng khi tốc độ thay đổi
                // hoặc làm mới định kỳ mỗi 10 giây để chống Watchdog BIOS tự reset
                let need_hw_write = target_cpu_speed != last_cpu_speed
                    || target_gpu_speed != last_gpu_speed
                    || last_watchdog_refresh.elapsed() >= Duration::from_secs(10);

                if need_hw_write {
                    backend.set_speeds(target_cpu_speed, target_gpu_speed);
                    last_cpu_speed = target_cpu_speed;
                    last_gpu_speed = target_gpu_speed;
                    last_watchdog_refresh = Instant::now();
                }

                // Đọc RPM thời gian thực từ cảm biến phần cứng
                let (cpu_rpm, gpu_rpm) = backend.read_fan_rpms().unwrap_or((0, 0));

                // Cập nhật trạng thái System Tray (bao gồm cả công suất, xung nhịp và nhiệt độ hệ thống)
                worker_tray_handle.update_full_status(
                    cpu_temp, target_cpu_speed, gpu_temp, target_gpu_speed, cpu_rpm, gpu_rpm,
                    cpu_power, gpu_power, cpu_mhz, gpu_mhz,
                );
                worker_tray_handle.update_system_temp(system_temp);

                // Cập nhật bộ đệm lịch sử Telemetry (Zero-Allocation micro-lock)
                let epoch_s = current_epoch_secs();
                if let Ok(mut hist) = worker_telemetry.try_lock() {
                    let sample = build_telemetry_sample(
                        worker_start.elapsed().as_secs(),
                        cpu_temp,
                        gpu_temp,
                        system_temp,
                        target_cpu_speed,
                        target_gpu_speed,
                        cpu_power,
                        gpu_power,
                        cpu_mhz,
                        gpu_mhz,
                    );
                    let meta = build_snapshot_meta(
                        epoch_s,
                        cpu_rpm,
                        gpu_rpm,
                        active_profile,
                        governor.config.enabled,
                        governor.current_phase(),
                        governor.current_cap_mhz,
                        governor.current_epp,
                    );
                    hist.push_with_meta(sample, meta);
                }

                // Cập nhật tooltip khay hệ thống hiển thị: "[Mode] CPU: XX°C XX.XW X.XXGHz | GPU: XX°C XX.XW X.XXGHz (| Sys: ZZ°C)"
                worker_tray_handle.update_status_tooltip();

                if worker_config.logging.enabled {
                    let interval = worker_config.logging.interval_secs.max(1);
                    if log_tick_counter.is_multiple_of(interval) {
                        let rec = build_telemetry_log_record(
                            epoch_s,
                            cpu_temp,
                            gpu_temp,
                            system_temp,
                            cpu_power,
                            gpu_power,
                            cpu_mhz,
                            gpu_mhz,
                            target_cpu_speed,
                            target_gpu_speed,
                            cpu_rpm,
                            gpu_rpm,
                            active_profile,
                            governor.config.enabled,
                            governor.current_phase(),
                            governor.current_cap_mhz,
                            governor.current_epp,
                        );
                        worker_logger.try_log(rec);
                    }
                    log_tick_counter = log_tick_counter.wrapping_add(1);
                }
            }

            // Đồng bộ định kỳ mỗi ~5 giây với phím cứng Mode trên bàn phím
            if last_scenario_sync.elapsed() >= Duration::from_secs(5) {
                last_scenario_sync = Instant::now();
                if let Ok(hw_mode) = backend.get_scenario_mode() {
                    if hw_mode != worker_tray_handle.get_scenario_mode() {
                        worker_tray_handle.set_scenario_mode(hw_mode);
                        last_cpu_speed = 255;
                        last_gpu_speed = 255;
                        worker_tray_handle.update_status_tooltip();
                        println!(
                            "[SCENARIO] Hardware mode key synced to {} (forcing fan refresh)",
                            hw_mode.display_name()
                        );
                    }
                }
            }

            // Ngủ chu kỳ nhịp Fast Tick 200ms (5 Hz)
            // Chia thành 4 lát nhỏ 50ms để đáp ứng lệnh dừng/thoát tức thì (dưới 50ms)
            for _ in 0..4 {
                if !worker_running_clone.load(Ordering::Relaxed) || !GLOBAL_RUNNING.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        // 7. Hardware Fail-Safe: Khôi phục quạt về chế độ Tự động (BIOS Auto) và phục hồi PROCFREQMAX = 0 (Full 4.90 GHz), EPP = 25, PROCTHROTTLEMAX = 100% trước khi thoát luồng
        println!("[FAIL-SAFE] Reverting Thermal Governor: PROCFREQMAX = 0 (Full 4.90 GHz), EPP = 25, PROCTHROTTLEMAX = 100%...");
        governor.reset_to_maximum();
        println!("[FAIL-SAFE] Setting hardware fan controller to BIOS Auto mode...");
        backend.set_auto_mode();
        println!("[FAIL-SAFE] Fans successfully reverted to BIOS default.");
    });

    // 8. Nếu được gọi với cờ --chart hoặc --dashboard
    if std::env::args().any(|a| a == "--chart" || a == "-c") {
        predator_fan_ctl::chart_window::show_or_focus_chart_window(telemetry.clone());
    } else if std::env::args().any(|a| a == "--dashboard" || a == "-d") {
        predator_fan_ctl::dashboard_window::show_or_focus_dashboard(
            tray_manager.state(),
            tray_manager.cmd_sender(),
            telemetry.clone(),
        );
    }

    // 9. Chạy Win32 Native Message Loop trên Main Thread (GetMessageW - 0% CPU khi không tương tác)
    let _ = tray_manager.run_message_loop();

    // 9. Dọn dẹp an toàn khi vòng lặp thông điệp kết thúc
    GLOBAL_RUNNING.store(false, Ordering::SeqCst);
    worker_running.store(false, Ordering::SeqCst);

    if let Err(e) = worker_handle.join() {
        eprintln!("[WARN] Worker thread join error: {:?}", e);
    }

    println!("[LOGGER] Flushing and shutting down telemetry logger...");
    telemetry_logger.shutdown();
    if let Ok(mut g) = GLOBAL_LOGGER.lock() {
        *g = None;
    }

    // 10. Khôi phục dịch vụ OEM Windows (PredatorSenseService)
    drop(service_guard);
    println!("[CLEANUP] OEM Service restored. Shutdown complete.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_instance_guard_lifecycle() {
        let test_mutex_name = "Local\\PredatorFanTestUniqueMutex_12345";
        let guard1 = SingleInstanceGuard::acquire(test_mutex_name)
            .expect("First mutex acquire must succeed");
        assert!(!guard1.is_already_running(), "First instance must report not already running");

        // Khi thử tạo instance thứ 2 với cùng tên mutex
        let guard2 = SingleInstanceGuard::acquire(test_mutex_name)
            .expect("Second mutex acquire must return handle");
        assert!(guard2.is_already_running(), "Second instance MUST detect running instance");

        // Sau khi thả instance 2, instance 1 vẫn đang giữ
        drop(guard2);

        // Thả instance 1
        drop(guard1);

        // Instance mới sau khi instance cũ đã thoát sẽ không bị coi là already running
        let guard3 = SingleInstanceGuard::acquire(test_mutex_name)
            .expect("Third mutex acquire must succeed");
        assert!(!guard3.is_already_running(), "New instance after release must not report already running");
    }

    #[test]
    fn test_decoupled_cadence_tick_ratio() {
        // Kiểm tra logic phân tách chu kỳ: Fast Tick (5 Hz) so với Slow Telemetry Tick (1 Hz)
        let total_fast_ticks = 25; // 25 ticks tương đương 5 giây
        let mut slow_tick_count = 0;

        for tick in 1..=total_fast_ticks {
            if tick % 5 == 0 {
                slow_tick_count += 1;
            }
        }

        assert_eq!(slow_tick_count, 5, "Trong 5 giây (25 Fast Ticks), phải có đúng 5 Slow Ticks (1000ms/tick)");
    }

    #[test]
    fn test_build_telemetry_log_record_profiles_and_governor_phases() {
        let unlocked = build_telemetry_log_record(
            1_795_804_500,
            68,
            61,
            44,
            425,
            583,
            3950,
            1890,
            62,
            58,
            3420,
            3280,
            FanProfile::ActiveCurve,
            true,
            ThermalCapPhase::NormalUnlocked,
            3800,
            25,
        );
        assert_eq!(unlocked.epoch_s, 1_795_804_500);
        assert_eq!(unlocked.cpu_temp, 68);
        assert_eq!(unlocked.gpu_temp, 61);
        assert_eq!(unlocked.sys_temp, 44);
        assert_eq!(unlocked.cpu_power_dw, 425);
        assert_eq!(unlocked.gpu_power_dw, 583);
        assert_eq!(unlocked.cpu_mhz, 3950);
        assert_eq!(unlocked.gpu_mhz, 1890);
        assert_eq!(unlocked.cpu_fan_pct, 62);
        assert_eq!(unlocked.gpu_fan_pct, 58);
        assert_eq!(unlocked.cpu_fan_rpm, 3420);
        assert_eq!(unlocked.gpu_fan_rpm, 3280);
        assert_eq!(unlocked.fan_profile, "ActiveCurve");
        assert!(unlocked.gov_enabled);
        assert_eq!(unlocked.gov_phase, "NormalUnlocked");
        assert_eq!(unlocked.gov_cap_mhz, 0);
        assert_eq!(unlocked.gov_epp, 25);

        let capped = build_telemetry_log_record(
            1_795_804_502,
            87,
            74,
            52,
            612,
            950,
            3800,
            2100,
            100,
            100,
            5400,
            5200,
            FanProfile::Turbo,
            true,
            ThermalCapPhase::CappedCooling,
            3800,
            65,
        );
        assert_eq!(capped.fan_profile, "TurboMax");
        assert!(capped.gov_enabled);
        assert_eq!(capped.gov_phase, "CappedCooling");
        assert_eq!(capped.gov_cap_mhz, 3800);
        assert_eq!(capped.gov_epp, 65);

        let disabled = build_telemetry_log_record(
            1_795_804_504,
            52,
            45,
            39,
            180,
            120,
            3200,
            1200,
            25,
            25,
            1800,
            1750,
            FanProfile::Silent,
            false,
            ThermalCapPhase::CappedCooling,
            3600,
            25,
        );
        assert_eq!(disabled.fan_profile, "Silent");
        assert!(!disabled.gov_enabled);
        assert_eq!(disabled.gov_phase, "Disabled");
        assert_eq!(disabled.gov_cap_mhz, 0);
        assert_eq!(disabled.gov_epp, 25);
    }

    #[test]
    fn test_build_telemetry_log_record_clamps_out_of_range_values() {
        let clamped = build_telemetry_log_record(
            1_795_804_506,
            300,
            260,
            999,
            400,
            500,
            4100,
            1950,
            80,
            75,
            70_000,
            80_000,
            FanProfile::ActiveCurve,
            true,
            ThermalCapPhase::NormalUnlocked,
            4100,
            300,
        );
        assert_eq!(clamped.cpu_temp, 255);
        assert_eq!(clamped.gpu_temp, 255);
        assert_eq!(clamped.sys_temp, 255);
        assert_eq!(clamped.cpu_fan_rpm, u16::MAX);
        assert_eq!(clamped.gpu_fan_rpm, u16::MAX);
        assert_eq!(clamped.gov_epp, 255);
    }

    #[test]
    fn test_build_snapshot_meta_profiles_phases_and_clamping() {
        let unlocked = build_snapshot_meta(
            1_795_804_500,
            3420,
            3280,
            FanProfile::ActiveCurve,
            true,
            ThermalCapPhase::NormalUnlocked,
            3800,
            25,
        );
        assert_eq!(unlocked.epoch_s, 1_795_804_500);
        assert_eq!(unlocked.cpu_fan_rpm, 3420);
        assert_eq!(unlocked.gpu_fan_rpm, 3280);
        assert_eq!(unlocked.fan_profile_id, FAN_PROFILE_ACTIVE_CURVE);
        assert!(unlocked.is_gov_enabled());
        assert_eq!(unlocked.gov_phase_id, GOV_PHASE_NORMAL_UNLOCKED);
        assert_eq!(unlocked.gov_cap_mhz, 0);
        assert_eq!(unlocked.gov_epp, 25);

        let capped = build_snapshot_meta(
            1_795_804_502,
            5400,
            5200,
            FanProfile::Turbo,
            true,
            ThermalCapPhase::CappedCooling,
            3800,
            65,
        );
        assert_eq!(capped.fan_profile_id, FAN_PROFILE_TURBO_MAX);
        assert!(capped.is_gov_enabled());
        assert_eq!(capped.gov_phase_id, GOV_PHASE_CAPPED_COOLING);
        assert_eq!(capped.gov_cap_mhz, 3800);
        assert_eq!(capped.gov_epp, 65);

        let disabled = build_snapshot_meta(
            u64::MAX,
            70_000,
            80_000,
            FanProfile::Silent,
            false,
            ThermalCapPhase::CappedCooling,
            3600,
            300,
        );
        assert_eq!(disabled.epoch_s, u32::MAX);
        assert_eq!(disabled.cpu_fan_rpm, u16::MAX);
        assert_eq!(disabled.gpu_fan_rpm, u16::MAX);
        assert_eq!(disabled.fan_profile_id, FAN_PROFILE_SILENT);
        assert!(!disabled.is_gov_enabled());
        assert_eq!(disabled.gov_phase_id, GOV_PHASE_DISABLED);
        assert_eq!(disabled.gov_cap_mhz, 0);
        assert_eq!(disabled.gov_epp, 255);
    }
}
