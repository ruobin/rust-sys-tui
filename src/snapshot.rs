//! Point-in-time hardware telemetry data structures.
//!
//! Think of these structs like Java `record`s or TypeScript `readonly interface` DTOs:
//! they hold plain data with no OS handles or mutable state, making them trivial to
//! serialize to JSON (`--once --json`), clone, or construct in unit tests.

use serde::Serialize;

/// Complete hardware snapshot captured at a single point in time.
#[derive(Debug, Clone, Serialize)]
pub struct SystemSnapshot {
    pub host: HostSummary,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub gpu: GpuInfo,
    pub sample_interval_ms: u64,
    pub network: NetworkMetrics,
    pub disks: DiskMetrics,
}

/// Static and semi-static host metadata (uptime advances on every refresh).
#[derive(Debug, Clone, Serialize)]
pub struct HostSummary {
    pub hostname: String,
    pub os_name: String,
    pub os_version: String,
    pub kernel_version: String,
    pub arch: String,
    pub uptime_secs: u64,
    pub cpu_model: String,
    pub logical_cores: usize,
    pub physical_cores: Option<usize>,
}

/// Global and per-logical-core CPU utilization (0.0..=100.0).
#[derive(Debug, Clone, Serialize)]
pub struct CpuMetrics {
    pub global_usage_pct: f32,
    pub per_core_usage_pct: Vec<f32>,
}

/// Physical RAM and Swap capacity and usage in bytes.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryMetrics {
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
    pub ram_usage_pct: f32,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_usage_pct: f32,
}

/// How GPU information was discovered on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuDetectionKind {
    /// Live telemetry queried via `nvidia-smi` (Linux/GPU servers).
    NvidiaSmi,
    /// Static GPU hardware metadata cached at startup via macOS `system_profiler`; live load %
    /// and in-use memory are filled in from `ioreg` when the GPU driver publishes them.
    MacOsSystemProfiler,
    /// Headless VPS or machine without a detected dedicated GPU.
    NoneDetected,
}

/// Cross-platform GPU metadata and optional live utilization metrics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GpuInfo {
    pub kind: GpuDetectionKind,
    pub name: String,
    pub vendor: Option<String>,
    pub cores: Option<u32>,
    pub utilization_pct: Option<f32>,
    /// On macOS this is the GPU's in-use share of unified memory, with no `vram_total_mb`.
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub temperature_c: Option<f32>,
    pub note: Option<String>,
}

impl GpuInfo {
    /// Clean fallback for headless Linux VPS servers without a dedicated GPU.
    pub fn none_detected() -> Self {
        Self {
            kind: GpuDetectionKind::NoneDetected,
            name: "No dedicated GPU detected".to_string(),
            vendor: None,
            cores: None,
            utilization_pct: None,
            vram_used_mb: None,
            vram_total_mb: None,
            temperature_c: None,
            note: None,
        }
    }
}

/// Aggregate and per-interface network traffic rates and cumulative byte totals.
#[derive(Debug, Clone, Serialize)]
pub struct NetworkMetrics {
    pub total_rx_bytes_per_sec: f64,
    pub total_tx_bytes_per_sec: f64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub interfaces: Vec<InterfaceMetrics>,
}

/// Traffic metrics for a single network interface (e.g. `en0`, `eth0`, `ens3`).
#[derive(Debug, Clone, Serialize)]
pub struct InterfaceMetrics {
    pub name: String,
    pub rx_bytes_per_sec: f64,
    pub tx_bytes_per_sec: f64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
}

/// Aggregate disk I/O throughput plus mounted filesystem capacities.
#[derive(Debug, Clone, Serialize)]
pub struct DiskMetrics {
    pub read_bytes_per_sec: f64,
    pub write_bytes_per_sec: f64,
    pub total_read_bytes: u64,
    pub total_write_bytes: u64,
    /// Describes which unprivileged backend produced the I/O rates
    /// (e.g. `"/proc/diskstats"`, `"IOKit"`, or `"process-io"`).
    pub io_source: String,
    pub mounts: Vec<MountMetrics>,
}

/// Capacity metrics for a single mounted filesystem.
#[derive(Debug, Clone, Serialize)]
pub struct MountMetrics {
    pub mount_point: String,
    pub fs_type: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub usage_pct: f32,
}
