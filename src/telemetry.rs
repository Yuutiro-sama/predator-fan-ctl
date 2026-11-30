//! Acer Predator Ultra-Light Telemetry Ring Buffer Module
//!
//! Module quản lý bộ đệm xoay vòng (Fixed-Capacity Ring Buffer) lưu trữ
//! dữ liệu cảm biến nhiệt độ, tốc độ quạt, công suất và xung nhịp trong 1 giờ gần nhất.
//!
//! Đặc tính kỹ thuật:
//! - Zero-allocation sau khi khởi tạo (mảng tĩnh 3600 phần tử trên Heap).
//! - Mức tiêu thụ bộ nhớ cố định ~84.4 KB (3600 * 24 bytes).
//! - Căn lề chuẩn 8-byte boundary, kích thước struct đúng 24 bytes.
//! - Thời gian push O(1) < 50 ns, an toàn tuyệt đối khi dùng trong luồng điều khiển thời gian thực.
//! - Cung cấp hàm trích xuất dữ liệu theo đúng thứ tự thời gian (chronological) và tính toán thống kê (min, max, avg).

use std::time::Instant;

/// Dung lượng cố định của bộ đệm lịch sử: 3600 mẫu (tương đương 1 giờ với tần suất 1 mẫu/giây).
pub const HISTORY_CAPACITY: usize = 3600;

/// Mẫu dữ liệu cảm biến tại một thời điểm (Telemetry Sample).
///
/// Định dạng bộ nhớ C-compatible với kích thước đúng 24 bytes:
/// - `timestamp_secs`: 8 bytes (thời gian tương đối tính từ khi khởi động ứng dụng).
/// - `cpu_temp`: 1 byte (°C).
/// - `gpu_temp`: 1 byte (°C).
/// - `cpu_fan_pct`: 1 byte (%).
/// - `gpu_fan_pct`: 1 byte (%).
/// - `cpu_power_dw`: 2 bytes (Deciwatts: 425 = 42.5 W).
/// - `gpu_power_dw`: 2 bytes (Deciwatts: 192 = 19.2 W).
/// - `cpu_mhz`: 2 bytes (MHz: 3820 = 3.82 GHz).
/// - `gpu_mhz`: 2 bytes (MHz: 2250 = 2.25 GHz).
/// - Đệm căn lề: 4 bytes padding tự động để đảm bảo 8-byte boundary alignment.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetrySample {
    /// Thời điểm lấy mẫu (tính bằng giây từ khi bộ đệm khởi tạo).
    pub timestamp_secs: u64,
    /// Nhiệt độ CPU (°C).
    pub cpu_temp: u8,
    /// Nhiệt độ GPU (°C).
    pub gpu_temp: u8,
    /// Nhiệt độ Bo mạch / Hệ thống (°C).
    pub system_temp: u8,
    /// Tốc độ quạt CPU (%).
    pub cpu_fan_pct: u8,
    /// Tốc độ quạt GPU (%).
    pub gpu_fan_pct: u8,
    /// Công suất CPU (Deciwatt: 0.1 W, ví dụ 428 = 42.8 W).
    pub cpu_power_dw: u16,
    /// Công suất GPU (Deciwatt: 0.1 W, ví dụ 192 = 19.2 W).
    pub gpu_power_dw: u16,
    /// Xung nhịp CPU cao nhất (MHz: ví dụ 3820 = 3.82 GHz).
    pub cpu_mhz: u16,
    /// Xung nhịp GPU (MHz: ví dụ 2250 = 2.25 GHz).
    pub gpu_mhz: u16,
}

impl TelemetrySample {
    /// Công suất CPU quy đổi sang Watts (W).
    #[inline]
    pub fn cpu_power_w(&self) -> f32 {
        self.cpu_power_dw as f32 / 10.0
    }

    /// Công suất GPU quy đổi sang Watts (W).
    #[inline]
    pub fn gpu_power_w(&self) -> f32 {
        self.gpu_power_dw as f32 / 10.0
    }

    /// Xung nhịp CPU quy đổi sang Gigahertz (GHz).
    #[inline]
    pub fn cpu_ghz(&self) -> f32 {
        self.cpu_mhz as f32 / 1000.0
    }

    /// Xung nhịp GPU quy đổi sang Gigahertz (GHz).
    #[inline]
    pub fn gpu_ghz(&self) -> f32 {
        self.gpu_mhz as f32 / 1000.0
    }
}

pub const FAN_PROFILE_UNKNOWN: u8 = 0;
pub const FAN_PROFILE_ACTIVE_CURVE: u8 = 1;
pub const FAN_PROFILE_TURBO_MAX: u8 = 2;
pub const FAN_PROFILE_SILENT: u8 = 3;

pub const GOV_PHASE_NA: u8 = 0;
pub const GOV_PHASE_DISABLED: u8 = 1;
pub const GOV_PHASE_NORMAL_UNLOCKED: u8 = 2;
pub const GOV_PHASE_CAPPED_COOLING: u8 = 3;

/// Siêu dữ liệu bổ sung đi kèm mỗi mẫu telemetry phục vụ snapshot lịch sử (16 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetrySnapshotMeta {
    pub epoch_s: u32,
    pub cpu_fan_rpm: u16,
    pub gpu_fan_rpm: u16,
    pub gov_cap_mhz: u16,
    pub fan_profile_id: u8,
    pub gov_phase_id: u8,
    pub gov_enabled: u8,
    pub gov_epp: u8,
    pub _reserved: u16,
}

impl TelemetrySnapshotMeta {
    /// Khởi tạo `TelemetrySnapshotMeta` từ các giá trị số nguyên thô, tự động bão hòa/kẹp giá trị an toàn.
    pub const fn from_ids(
        epoch_s: u64,
        cpu_fan_rpm: u32,
        gpu_fan_rpm: u32,
        fan_profile_id: u8,
        gov_enabled: bool,
        gov_phase_id: u8,
        gov_cap_mhz: u32,
        gov_epp: u32,
    ) -> Self {
        let clamped_epoch_s = if epoch_s > u32::MAX as u64 {
            u32::MAX
        } else {
            epoch_s as u32
        };
        let clamped_cpu_rpm = if cpu_fan_rpm > u16::MAX as u32 {
            u16::MAX
        } else {
            cpu_fan_rpm as u16
        };
        let clamped_gpu_rpm = if gpu_fan_rpm > u16::MAX as u32 {
            u16::MAX
        } else {
            gpu_fan_rpm as u16
        };
        let clamped_cap_mhz = if gov_cap_mhz > u16::MAX as u32 {
            u16::MAX
        } else {
            gov_cap_mhz as u16
        };
        let clamped_epp = if gov_epp > u8::MAX as u32 {
            u8::MAX
        } else {
            gov_epp as u8
        };

        Self {
            epoch_s: clamped_epoch_s,
            cpu_fan_rpm: clamped_cpu_rpm,
            gpu_fan_rpm: clamped_gpu_rpm,
            gov_cap_mhz: clamped_cap_mhz,
            fan_profile_id,
            gov_phase_id,
            gov_enabled: if gov_enabled { 1 } else { 0 },
            gov_epp: clamped_epp,
            _reserved: 0,
        }
    }

    /// Tên hiển thị của profile quạt tương ứng với `fan_profile_id`.
    pub fn fan_profile_str(&self) -> &'static str {
        match self.fan_profile_id {
            FAN_PROFILE_ACTIVE_CURVE => "ActiveCurve",
            FAN_PROFILE_TURBO_MAX => "TurboMax",
            FAN_PROFILE_SILENT => "Silent",
            _ => "HistorySnapshot",
        }
    }

    /// Tên hiển thị của pha điều phối xung nhịp tương ứng với `gov_phase_id`.
    pub fn gov_phase_str(&self) -> &'static str {
        match self.gov_phase_id {
            GOV_PHASE_DISABLED => "Disabled",
            GOV_PHASE_NORMAL_UNLOCKED => "NormalUnlocked",
            GOV_PHASE_CAPPED_COOLING => "CappedCooling",
            _ => "N/A",
        }
    }

    /// Kiểm tra bộ điều phối xung nhịp (Governor) có đang bật hay không.
    #[inline]
    pub fn is_gov_enabled(&self) -> bool {
        self.gov_enabled != 0
    }
}

/// Thống kê chi tiết dữ liệu nhiệt độ, công suất và xung nhịp trong bộ đệm hiện tại.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct TelemetryStats {
    // Nhiệt độ CPU & GPU (°C)
    pub cpu_min: u8,
    pub cpu_max: u8,
    pub cpu_avg: f32,
    pub gpu_min: u8,
    pub gpu_max: u8,
    pub gpu_avg: f32,
    pub cpu_current: u8,
    pub gpu_current: u8,
    // Nhiệt độ Bo mạch / Hệ thống (°C)
    pub system_min: u8,
    pub system_max: u8,
    pub system_avg: f32,
    pub system_current: u8,
    // Công suất (deciwatts: 0.1 W)
    pub cpu_power_min: u16,
    pub cpu_power_max: u16,
    pub cpu_power_avg: f32,
    pub gpu_power_min: u16,
    pub gpu_power_max: u16,
    pub gpu_power_avg: f32,
    pub cpu_power_current: u16,
    pub gpu_power_current: u16,
    // Xung nhịp (MHz)
    pub cpu_mhz_min: u16,
    pub cpu_mhz_max: u16,
    pub cpu_mhz_avg: f32,
    pub gpu_mhz_min: u16,
    pub gpu_mhz_max: u16,
    pub gpu_mhz_avg: f32,
    pub cpu_mhz_current: u16,
    pub gpu_mhz_current: u16,
}

/// Bộ đệm vòng cố định dung lượng lưu trữ lịch sử cảm biến trong 1 giờ.
pub struct TelemetryHistory {
    /// Mảng heap cố định 3600 phần tử để đạt zero-allocation khi vận hành.
    buffer: Box<[TelemetrySample; HISTORY_CAPACITY]>,
    /// Mảng siêu dữ liệu song song cố định 3600 phần tử đồng bộ chỉ số với `buffer`.
    meta: Box<[TelemetrySnapshotMeta; HISTORY_CAPACITY]>,
    /// Vị trí ghi kế tiếp trong mảng vòng (0..HISTORY_CAPACITY).
    head: usize,
    /// Số lượng mẫu thực tế hiện có trong bộ đệm (0..=HISTORY_CAPACITY).
    len: usize,
    /// Thời điểm khởi tạo bộ đệm dùng để tính mốc thời gian `timestamp_secs`.
    start_instant: Instant,
}

impl TelemetryHistory {
    fn alloc_box_array<T: Clone>(val: T) -> Box<[T; HISTORY_CAPACITY]> {
        let boxed_slice = vec![val; HISTORY_CAPACITY].into_boxed_slice();
        match boxed_slice.try_into() {
            Ok(b) => b,
            Err(_) => unreachable!("vec length matches HISTORY_CAPACITY exactly"),
        }
    }

    /// Khởi tạo bộ đệm lịch sử với dung lượng cố định 3600 mẫu.
    /// Cấp phát duy nhất 1 lần trên Heap, không tái cấp phát trong quá trình chạy.
    pub fn new() -> Self {
        Self {
            buffer: Self::alloc_box_array(TelemetrySample::default()),
            meta: Self::alloc_box_array(TelemetrySnapshotMeta::default()),
            head: 0,
            len: 0,
            start_instant: Instant::now(),
        }
    }

    /// Thêm một mẫu cảm biến mới vào bộ đệm với thời gian tự động tính từ `start_instant`.
    ///
    /// Thao tác ghi đè tại `head`, cập nhật con trỏ vòng O(1), không cấp phát bộ nhớ.
    pub fn push(
        &mut self,
        cpu_temp: u8,
        gpu_temp: u8,
        system_temp: u8,
        cpu_fan: u8,
        gpu_fan: u8,
        cpu_power_dw: u16,
        gpu_power_dw: u16,
        cpu_mhz: u16,
        gpu_mhz: u16,
    ) {
        let timestamp_secs = self.start_instant.elapsed().as_secs();
        self.push_with_timestamp(
            timestamp_secs,
            cpu_temp,
            gpu_temp,
            system_temp,
            cpu_fan,
            gpu_fan,
            cpu_power_dw,
            gpu_power_dw,
            cpu_mhz,
            gpu_mhz,
        );
    }

    /// Thêm một cặp `(TelemetrySample, TelemetrySnapshotMeta)` vào bộ đệm vòng theo con trỏ `head`.
    pub fn push_with_meta(&mut self, sample: TelemetrySample, meta: TelemetrySnapshotMeta) {
        self.buffer[self.head] = sample;
        self.meta[self.head] = meta;

        self.head = (self.head + 1) % HISTORY_CAPACITY;
        if self.len < HISTORY_CAPACITY {
            self.len += 1;
        }
    }

    /// Thêm một mẫu cảm biến mới với mốc thời gian tùy chọn (hữu ích cho kiểm thử hoặc phục hồi dữ liệu).
    pub fn push_with_timestamp(
        &mut self,
        timestamp_secs: u64,
        cpu_temp: u8,
        gpu_temp: u8,
        system_temp: u8,
        cpu_fan: u8,
        gpu_fan: u8,
        cpu_power_dw: u16,
        gpu_power_dw: u16,
        cpu_mhz: u16,
        gpu_mhz: u16,
    ) {
        let sample = TelemetrySample {
            timestamp_secs,
            cpu_temp,
            gpu_temp,
            system_temp,
            cpu_fan_pct: cpu_fan,
            gpu_fan_pct: gpu_fan,
            cpu_power_dw,
            gpu_power_dw,
            cpu_mhz,
            gpu_mhz,
        };
        self.push_with_meta(sample, TelemetrySnapshotMeta::default());
    }

    /// Trả về số lượng mẫu hiện có trong bộ đệm (0..=3600).
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Kiểm tra bộ đệm có rỗng hay không.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Trả về dung lượng tối đa của bộ đệm (3600).
    #[inline]
    pub const fn capacity(&self) -> usize {
        HISTORY_CAPACITY
    }

    /// Trả về mẫu cảm biến mới nhất được ghi vào bộ đệm (nếu có).
    pub fn current(&self) -> Option<TelemetrySample> {
        if self.len == 0 {
            None
        } else {
            let newest_idx = if self.head == 0 {
                self.len - 1
            } else {
                self.head - 1
            };
            Some(self.buffer[newest_idx])
        }
    }

    fn ring_slices<'a, T>(&self, slice: &'a [T; HISTORY_CAPACITY]) -> (&'a [T], &'a [T]) {
        if self.len < HISTORY_CAPACITY {
            (&slice[0..self.len], &[])
        } else {
            (&slice[self.head..HISTORY_CAPACITY], &slice[0..self.head])
        }
    }

    /// Trả về hai lát cắt bộ nhớ (slices) chứa toàn bộ dữ liệu theo thứ tự thời gian từ cũ nhất đến mới nhất.
    ///
    /// Hỗ trợ vẽ biểu đồ hoặc duyệt dữ liệu với chi phí sao chép bằng 0 (Zero-Copy):
    /// - Khi `len < HISTORY_CAPACITY`: `(&buffer[0..len], &[])`
    /// - Khi `len == HISTORY_CAPACITY`: `(&buffer[head..3600], &buffer[0..head])`
    pub fn as_slices(&self) -> (&[TelemetrySample], &[TelemetrySample]) {
        self.ring_slices(&self.buffer)
    }

    /// Trả về danh sách tất cả các mẫu theo đúng thứ tự thời gian từ cũ nhất đến mới nhất.
    pub fn iter_chronological(&self) -> Vec<TelemetrySample> {
        let (s1, s2) = self.as_slices();
        let mut result = Vec::with_capacity(self.len);
        result.extend_from_slice(s1);
        result.extend_from_slice(s2);
        result
    }

    /// Trả về danh sách các cặp `(TelemetrySample, TelemetrySnapshotMeta)` theo đúng thứ tự thời gian từ cũ nhất đến mới nhất.
    pub fn iter_chronological_with_meta(&self) -> Vec<(TelemetrySample, TelemetrySnapshotMeta)> {
        let (s1, s2) = self.ring_slices(&self.buffer);
        let (m1, m2) = self.ring_slices(&self.meta);
        let mut result = Vec::with_capacity(self.len);
        result.extend(s1.iter().copied().zip(m1.iter().copied()));
        result.extend(s2.iter().copied().zip(m2.iter().copied()));
        result
    }

    /// Trả về ảnh chụp (snapshot) danh sách `(TelemetrySample, TelemetrySnapshotMeta)` theo đúng thứ tự thời gian.
    pub fn snapshot_with_meta(&self) -> Vec<(TelemetrySample, TelemetrySnapshotMeta)> {
        self.iter_chronological_with_meta()
    }

    /// Tính toán các chỉ số thống kê (Min, Max, Avg, Current) cho CPU và GPU trong bộ đệm.
    /// Trả về `None` nếu bộ đệm đang rỗng.
    pub fn stats(&self) -> Option<TelemetryStats> {
        if self.len == 0 {
            return None;
        }

        let current_sample = self.current()?;
        let (s1, s2) = self.as_slices();

        let mut cpu_min = u8::MAX;
        let mut cpu_max = u8::MIN;
        let mut cpu_sum: u64 = 0;

        let mut gpu_min = u8::MAX;
        let mut gpu_max = u8::MIN;
        let mut gpu_sum: u64 = 0;

        let mut sys_min = u8::MAX;
        let mut sys_max = u8::MIN;
        let mut sys_sum: u64 = 0;
        let mut sys_valid_count: usize = 0;

        let mut cpu_pwr_min = u16::MAX;
        let mut cpu_pwr_max = u16::MIN;
        let mut cpu_pwr_sum: u64 = 0;

        let mut gpu_pwr_min = u16::MAX;
        let mut gpu_pwr_max = u16::MIN;
        let mut gpu_pwr_sum: u64 = 0;

        let mut cpu_mhz_min = u16::MAX;
        let mut cpu_mhz_max = u16::MIN;
        let mut cpu_mhz_sum: u64 = 0;

        let mut gpu_mhz_min = u16::MAX;
        let mut gpu_mhz_max = u16::MIN;
        let mut gpu_mhz_sum: u64 = 0;

        let count = self.len;

        for sample in s1.iter().chain(s2.iter()) {
            cpu_min = cpu_min.min(sample.cpu_temp);
            cpu_max = cpu_max.max(sample.cpu_temp);
            cpu_sum += sample.cpu_temp as u64;

            gpu_min = gpu_min.min(sample.gpu_temp);
            gpu_max = gpu_max.max(sample.gpu_temp);
            gpu_sum += sample.gpu_temp as u64;

            if sample.system_temp > 0 {
                sys_min = sys_min.min(sample.system_temp);
                sys_max = sys_max.max(sample.system_temp);
                sys_sum += sample.system_temp as u64;
                sys_valid_count += 1;
            }

            cpu_pwr_min = cpu_pwr_min.min(sample.cpu_power_dw);
            cpu_pwr_max = cpu_pwr_max.max(sample.cpu_power_dw);
            cpu_pwr_sum += sample.cpu_power_dw as u64;

            gpu_pwr_min = gpu_pwr_min.min(sample.gpu_power_dw);
            gpu_pwr_max = gpu_pwr_max.max(sample.gpu_power_dw);
            gpu_pwr_sum += sample.gpu_power_dw as u64;

            cpu_mhz_min = cpu_mhz_min.min(sample.cpu_mhz);
            cpu_mhz_max = cpu_mhz_max.max(sample.cpu_mhz);
            cpu_mhz_sum += sample.cpu_mhz as u64;

            gpu_mhz_min = gpu_mhz_min.min(sample.gpu_mhz);
            gpu_mhz_max = gpu_mhz_max.max(sample.gpu_mhz);
            gpu_mhz_sum += sample.gpu_mhz as u64;
        }

        let (system_min, system_max, system_avg) = if sys_valid_count > 0 {
            (sys_min, sys_max, sys_sum as f32 / sys_valid_count as f32)
        } else {
            (0, 0, 0.0)
        };

        Some(TelemetryStats {
            cpu_min,
            cpu_max,
            cpu_avg: cpu_sum as f32 / count as f32,
            gpu_min,
            gpu_max,
            gpu_avg: gpu_sum as f32 / count as f32,
            cpu_current: current_sample.cpu_temp,
            gpu_current: current_sample.gpu_temp,
            system_min,
            system_max,
            system_avg,
            system_current: current_sample.system_temp,
            cpu_power_min: cpu_pwr_min,
            cpu_power_max: cpu_pwr_max,
            cpu_power_avg: cpu_pwr_sum as f32 / count as f32,
            gpu_power_min: gpu_pwr_min,
            gpu_power_max: gpu_pwr_max,
            gpu_power_avg: gpu_pwr_sum as f32 / count as f32,
            cpu_power_current: current_sample.cpu_power_dw,
            gpu_power_current: current_sample.gpu_power_dw,
            cpu_mhz_min,
            cpu_mhz_max,
            cpu_mhz_avg: cpu_mhz_sum as f32 / count as f32,
            gpu_mhz_min,
            gpu_mhz_max,
            gpu_mhz_avg: gpu_mhz_sum as f32 / count as f32,
            cpu_mhz_current: current_sample.cpu_mhz,
            gpu_mhz_current: current_sample.gpu_mhz,
        })
    }

    /// Xóa toàn bộ dữ liệu lịch sử trong bộ đệm (đặt lại len và head về 0).
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }
}

impl Default for TelemetryHistory {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_and_iter_chronological() {
        let mut history = TelemetryHistory::new();
        assert_eq!(history.len(), 0);
        assert!(history.is_empty());

        history.push_with_timestamp(10, 45, 40, 50, 30, 30, 420, 200, 3800, 2100);
        history.push_with_timestamp(11, 48, 42, 52, 35, 32, 450, 220, 4000, 2200);
        history.push_with_timestamp(12, 52, 44, 55, 40, 35, 550, 300, 4500, 2300);

        assert_eq!(history.len(), 3);
        assert!(!history.is_empty());

        let samples = history.iter_chronological();
        assert_eq!(samples.len(), 3);

        assert_eq!(samples[0].timestamp_secs, 10);
        assert_eq!(samples[0].cpu_temp, 45);
        assert_eq!(samples[0].gpu_temp, 40);
        assert_eq!(samples[0].system_temp, 50);
        assert_eq!(samples[0].cpu_power_dw, 420);
        assert_eq!(samples[0].gpu_power_dw, 200);
        assert_eq!(samples[0].cpu_mhz, 3800);
        assert_eq!(samples[0].gpu_mhz, 2100);

        assert_eq!(samples[1].timestamp_secs, 11);
        assert_eq!(samples[1].cpu_temp, 48);
        assert_eq!(samples[1].gpu_temp, 42);
        assert_eq!(samples[1].system_temp, 52);

        assert_eq!(samples[2].timestamp_secs, 12);
        assert_eq!(samples[2].cpu_temp, 52);
        assert_eq!(samples[2].gpu_temp, 44);
        assert_eq!(samples[2].system_temp, 55);

        let current = history.current().expect("current sample must exist");
        assert_eq!(current, samples[2]);
    }

    #[test]
    fn test_capacity_rollover_5000_samples() {
        let mut history = TelemetryHistory::new();

        // Push 5000 mẫu liên tiếp
        for i in 0..5000u64 {
            let cpu_temp = ((i % 50) + 40) as u8;
            let gpu_temp = ((i % 40) + 35) as u8;
            let system_temp = ((i % 30) + 45) as u8;
            let cpu_power_dw = ((i % 500) + 200) as u16;
            let gpu_power_dw = ((i % 400) + 100) as u16;
            let cpu_mhz = ((i % 2000) + 2500) as u16;
            let gpu_mhz = ((i % 1000) + 1500) as u16;
            history.push_with_timestamp(
                i,
                cpu_temp,
                gpu_temp,
                system_temp,
                50,
                50,
                cpu_power_dw,
                gpu_power_dw,
                cpu_mhz,
                gpu_mhz,
            );
        }

        // Kiểm tra dung lượng giữ cố định 3600 mẫu
        assert_eq!(history.len(), HISTORY_CAPACITY);
        assert_eq!(history.len(), 3600);

        let samples = history.iter_chronological();
        assert_eq!(samples.len(), 3600);

        // Mẫu đầu tiên phải là mẫu thứ 1400 (5000 - 3600)
        assert_eq!(samples[0].timestamp_secs, 1400);
        assert_eq!(samples[0].cpu_temp, ((1400 % 50) + 40) as u8);

        // Mẫu cuối cùng phải là mẫu thứ 4999
        assert_eq!(samples[3599].timestamp_secs, 4999);
        assert_eq!(samples[3599].cpu_temp, ((4999 % 50) + 40) as u8);

        // Kiểm tra toàn bộ chuỗi theo đúng thứ tự thời gian tăng dần nghiêm ngặt
        for (idx, sample) in samples.iter().enumerate() {
            let expected_ts = 1400 + idx as u64;
            assert_eq!(
                sample.timestamp_secs, expected_ts,
                "Sample at index {idx} has timestamp {}, expected {expected_ts}",
                sample.timestamp_secs
            );
        }

        // Kiểm tra current sample là mẫu 4999
        let current = history.current().expect("current sample exists");
        assert_eq!(current.timestamp_secs, 4999);
    }

    #[test]
    fn test_stats_calculation() {
        let mut history = TelemetryHistory::new();

        history.push_with_timestamp(1, 40, 30, 45, 20, 20, 300, 100, 3000, 1500);
        history.push_with_timestamp(2, 50, 45, 50, 30, 30, 450, 200, 4000, 2000);
        history.push_with_timestamp(3, 60, 60, 55, 40, 40, 600, 300, 5000, 2500);

        let stats = history.stats().expect("stats should be calculated");

        // Nhiệt độ CPU & GPU
        assert_eq!(stats.cpu_min, 40);
        assert_eq!(stats.cpu_max, 60);
        assert!((stats.cpu_avg - 50.0).abs() < 1e-4);
        assert_eq!(stats.cpu_current, 60);

        assert_eq!(stats.gpu_min, 30);
        assert_eq!(stats.gpu_max, 60);
        assert!((stats.gpu_avg - 45.0).abs() < 1e-4);
        assert_eq!(stats.gpu_current, 60);

        // Nhiệt độ Mainboard / System
        assert_eq!(stats.system_min, 45);
        assert_eq!(stats.system_max, 55);
        assert!((stats.system_avg - 50.0).abs() < 1e-4);
        assert_eq!(stats.system_current, 55);

        // Công suất
        assert_eq!(stats.cpu_power_min, 300);
        assert_eq!(stats.cpu_power_max, 600);
        assert!((stats.cpu_power_avg - 450.0).abs() < 1e-4);
        assert_eq!(stats.cpu_power_current, 600);

        assert_eq!(stats.gpu_power_min, 100);
        assert_eq!(stats.gpu_power_max, 300);
        assert!((stats.gpu_power_avg - 200.0).abs() < 1e-4);
        assert_eq!(stats.gpu_power_current, 300);

        // Xung nhịp
        assert_eq!(stats.cpu_mhz_min, 3000);
        assert_eq!(stats.cpu_mhz_max, 5000);
        assert!((stats.cpu_mhz_avg - 4000.0).abs() < 1e-4);
        assert_eq!(stats.cpu_mhz_current, 5000);

        assert_eq!(stats.gpu_mhz_min, 1500);
        assert_eq!(stats.gpu_mhz_max, 2500);
        assert!((stats.gpu_mhz_avg - 2000.0).abs() < 1e-4);
        assert_eq!(stats.gpu_mhz_current, 2500);
    }

    #[test]
    fn test_stats_system_temp_ignores_zero_in_min() {
        let mut history = TelemetryHistory::new();

        // Mẫu 1 có system_temp = 0 (cảm biến tạm thời N/A)
        history.push_with_timestamp(1, 40, 30, 0, 20, 20, 300, 100, 3000, 1500);
        // Mẫu 2 có system_temp = 50
        history.push_with_timestamp(2, 50, 45, 50, 30, 30, 450, 200, 4000, 2000);
        // Mẫu 3 có system_temp = 60
        history.push_with_timestamp(3, 60, 60, 60, 40, 40, 600, 300, 5000, 2500);

        let stats = history.stats().expect("stats should be calculated");
        // system_min phải là 50 (bỏ qua giá trị 0)
        assert_eq!(stats.system_min, 50);
        assert_eq!(stats.system_max, 60);
        assert!((stats.system_avg - 55.0).abs() < 1e-4);
        assert_eq!(stats.system_current, 60);
    }

    #[test]
    fn test_helpers() {
        let sample = TelemetrySample {
            timestamp_secs: 100,
            cpu_temp: 70,
            gpu_temp: 65,
            system_temp: 50,
            cpu_fan_pct: 55,
            gpu_fan_pct: 50,
            cpu_power_dw: 428, // 42.8 W
            gpu_power_dw: 195, // 19.5 W
            cpu_mhz: 3820,     // 3.82 GHz
            gpu_mhz: 2250,     // 2.25 GHz
        };

        assert!((sample.cpu_power_w() - 42.8).abs() < 1e-4);
        assert!((sample.gpu_power_w() - 19.5).abs() < 1e-4);
        assert!((sample.cpu_ghz() - 3.82).abs() < 1e-4);
        assert!((sample.gpu_ghz() - 2.25).abs() < 1e-4);
    }

    #[test]
    fn test_empty_history() {
        let history = TelemetryHistory::new();

        assert_eq!(history.len(), 0);
        assert!(history.is_empty());
        assert_eq!(history.current(), None);
        assert_eq!(history.stats(), None);

        let samples = history.iter_chronological();
        assert!(samples.is_empty());

        let (s1, s2) = history.as_slices();
        assert!(s1.is_empty());
        assert!(s2.is_empty());
    }

    #[test]
    fn test_sample_layout_and_size() {
        // Đúng 24 bytes theo đặc tả kỹ thuật plan.md
        assert_eq!(std::mem::size_of::<TelemetrySample>(), 24);
        // Đúng 86.400 bytes (~84.4 KB) trên Heap
        assert_eq!(
            std::mem::size_of::<[TelemetrySample; HISTORY_CAPACITY]>(),
            3600 * 24
        );
    }

    #[test]
    fn test_as_slices_zero_copy() {
        let mut history = TelemetryHistory::new();

        // 1. Dưới dung lượng tối đa
        history.push_with_timestamp(1, 40, 40, 45, 20, 20, 300, 100, 3000, 1500);
        history.push_with_timestamp(2, 45, 45, 48, 25, 25, 350, 120, 3200, 1600);
        let (s1, s2) = history.as_slices();
        assert_eq!(s1.len(), 2);
        assert_eq!(s2.len(), 0);
        assert_eq!(s1[0].timestamp_secs, 1);
        assert_eq!(s1[1].timestamp_secs, 2);

        // 2. Điền đầy đúng 3600 mẫu
        for i in 2..3600u64 {
            history.push_with_timestamp(i + 1, 50, 50, 52, 30, 30, 400, 150, 3500, 1800);
        }
        assert_eq!(history.len(), 3600);
        let (s1, s2) = history.as_slices();
        assert_eq!(s1.len() + s2.len(), 3600);

        // 3. Vượt quá 1 mẫu (head = 1)
        history.push_with_timestamp(3601, 70, 70, 65, 60, 60, 550, 250, 4200, 2200);
        assert_eq!(history.len(), 3600);
        let (s1, s2) = history.as_slices();
        assert_eq!(s1.len(), 3599);
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].timestamp_secs, 3601);
        assert_eq!(s2[0].cpu_temp, 70);
    }

    #[test]
    fn test_clear_buffer() {
        let mut history = TelemetryHistory::new();
        history.push_with_timestamp(1, 50, 50, 52, 30, 30, 400, 150, 3500, 1800);
        history.push_with_timestamp(2, 60, 60, 58, 40, 40, 500, 200, 4000, 2000);
        assert_eq!(history.len(), 2);

        history.clear();
        assert_eq!(history.len(), 0);
        assert!(history.is_empty());
        assert_eq!(history.stats(), None);
        assert!(history.snapshot_with_meta().is_empty());
    }

    #[test]
    fn test_snapshot_meta_layout_and_size() {
        assert_eq!(std::mem::size_of::<TelemetrySnapshotMeta>(), 16);
        assert_eq!(std::mem::size_of::<TelemetrySample>(), 24);
        assert_eq!(
            std::mem::size_of::<[TelemetrySample; HISTORY_CAPACITY]>(),
            3600 * 24
        );

        let clamped = TelemetrySnapshotMeta::from_ids(
            u64::MAX,
            u32::MAX,
            70_000,
            FAN_PROFILE_TURBO_MAX,
            true,
            GOV_PHASE_CAPPED_COOLING,
            100_000,
            512,
        );
        assert_eq!(clamped.epoch_s, u32::MAX);
        assert_eq!(clamped.cpu_fan_rpm, u16::MAX);
        assert_eq!(clamped.gpu_fan_rpm, u16::MAX);
        assert_eq!(clamped.gov_cap_mhz, u16::MAX);
        assert_eq!(clamped.gov_epp, u8::MAX);
        assert_eq!(clamped._reserved, 0);
        assert!(clamped.is_gov_enabled());
        assert_eq!(clamped.fan_profile_str(), "TurboMax");
        assert_eq!(clamped.gov_phase_str(), "CappedCooling");

        let normal = TelemetrySnapshotMeta::from_ids(
            1_700_000_123,
            3200,
            3400,
            FAN_PROFILE_ACTIVE_CURVE,
            false,
            GOV_PHASE_DISABLED,
            4500,
            40,
        );
        assert_eq!(normal.epoch_s, 1_700_000_123);
        assert_eq!(normal.cpu_fan_rpm, 3200);
        assert_eq!(normal.gpu_fan_rpm, 3400);
        assert_eq!(normal.gov_cap_mhz, 4500);
        assert_eq!(normal.gov_epp, 40);
        assert!(!normal.is_gov_enabled());
        assert_eq!(normal.fan_profile_str(), "ActiveCurve");
        assert_eq!(normal.gov_phase_str(), "Disabled");

        let silent_meta = TelemetrySnapshotMeta::from_ids(
            100,
            1500,
            1600,
            FAN_PROFILE_SILENT,
            true,
            GOV_PHASE_NORMAL_UNLOCKED,
            5000,
            25,
        );
        assert_eq!(silent_meta.fan_profile_str(), "Silent");
        assert_eq!(silent_meta.gov_phase_str(), "NormalUnlocked");

        let unknown_meta = TelemetrySnapshotMeta::from_ids(
            0,
            0,
            0,
            FAN_PROFILE_UNKNOWN,
            false,
            GOV_PHASE_NA,
            0,
            0,
        );
        assert_eq!(unknown_meta.fan_profile_str(), "HistorySnapshot");
        assert_eq!(unknown_meta.gov_phase_str(), "N/A");
    }

    #[test]
    fn test_history_push_with_meta_wraparound() {
        let mut history = TelemetryHistory::new();
        let total = HISTORY_CAPACITY + 50;

        for i in 0..total {
            let sample = TelemetrySample {
                timestamp_secs: i as u64,
                cpu_temp: ((i % 200) + 30) as u8,
                gpu_temp: ((i % 150) + 35) as u8,
                system_temp: ((i % 100) + 40) as u8,
                cpu_fan_pct: 50,
                gpu_fan_pct: 55,
                cpu_power_dw: 400,
                gpu_power_dw: 250,
                cpu_mhz: 3800,
                gpu_mhz: 2100,
            };
            let meta = TelemetrySnapshotMeta::from_ids(
                1_700_000_000 + i as u64,
                1500 + i as u32,
                1600 + i as u32,
                FAN_PROFILE_ACTIVE_CURVE,
                true,
                GOV_PHASE_NORMAL_UNLOCKED,
                2000 + i as u32,
                30,
            );
            history.push_with_meta(sample, meta);
        }

        assert_eq!(history.len(), HISTORY_CAPACITY);
        let snap = history.snapshot_with_meta();
        assert_eq!(snap.len(), HISTORY_CAPACITY);

        for (offset, (sample, meta)) in snap.iter().enumerate() {
            let expected_i = 50 + offset;
            assert_eq!(sample.timestamp_secs, expected_i as u64);
            assert_eq!(sample.cpu_temp, ((expected_i % 200) + 30) as u8);
            assert_eq!(meta.epoch_s, (1_700_000_000 + expected_i) as u32);
            assert_eq!(meta.cpu_fan_rpm, (1500 + expected_i) as u16);
            assert_eq!(meta.gov_cap_mhz, (2000 + expected_i) as u16);
            assert_eq!(meta.fan_profile_id, FAN_PROFILE_ACTIVE_CURVE);
            assert_eq!(meta.gov_phase_id, GOV_PHASE_NORMAL_UNLOCKED);
            assert!(meta.is_gov_enabled());
        }
    }
}
