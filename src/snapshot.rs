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
    pub processes: ProcessSummary,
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
    /// `None` on hosts where the OS does not report a load average.
    pub load_average: Option<LoadAverage>,
}

/// Run-queue load averaged over the last 1, 5, and 15 minutes (the `uptime` / `top` numbers).
///
/// Unlike CPU %, load is not capped at 100: on a 4-core host, a load of `4.0` means "fully busy".
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LoadAverage {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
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

/// The busiest processes at the moment of the snapshot, ranked two ways.
///
/// Carrying both rankings (instead of one list plus a "sort by" setting) keeps the snapshot a
/// plain value: the collector needs no UI state, and the dashboard can show "what is burning
/// CPU" next to "what is holding RAM" without re-sampling.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ProcessSummary {
    /// Number of running processes (threads are not counted).
    pub total_count: usize,
    /// How many of those the OS would not report usage for, so they can never rank.
    ///
    /// macOS only lets an unprivileged user read the CPU and memory of their **own**
    /// processes; system daemons such as `WindowServer` need `sudo`. Always `0` on Linux,
    /// where `/proc/<pid>/stat` is world-readable.
    pub unreadable_count: usize,
    pub top_by_cpu: Vec<ProcessMetrics>,
    pub top_by_memory: Vec<ProcessMetrics>,
}

/// CPU and memory usage of a single process.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessMetrics {
    pub pid: u32,
    pub name: String,
    /// Percent of **one** core, like `top`: a process keeping 2.5 cores busy reports `250.0`.
    pub cpu_usage_pct: f32,
    /// Resident memory (RSS) in bytes.
    pub memory_bytes: u64,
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

#[cfg(test)]
impl SystemSnapshot {
    /// A fully populated headless Linux VPS snapshot shared by the unit tests of every module.
    ///
    /// Tests tweak it with struct-update syntax, e.g.
    /// `SystemSnapshot { gpu: my_gpu, ..SystemSnapshot::sample() }`.
    pub(crate) fn sample() -> Self {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;

        let process =
            |pid: u32, name: &str, cpu_usage_pct: f32, memory_bytes: u64| ProcessMetrics {
                pid,
                name: name.to_string(),
                cpu_usage_pct,
                memory_bytes,
            };

        Self {
            host: HostSummary {
                hostname: "sg1-oracle-vps".into(),
                os_name: "Ubuntu".into(),
                os_version: "24.04".into(),
                kernel_version: "6.8.0-45".into(),
                arch: "aarch64".into(),
                uptime_secs: 172_800,
                cpu_model: "Ampere Altra".into(),
                logical_cores: 4,
                physical_cores: Some(4),
            },
            cpu: CpuMetrics {
                global_usage_pct: 37.5,
                per_core_usage_pct: vec![40.0, 35.0, 50.0, 25.0],
                load_average: Some(LoadAverage {
                    one: 1.52,
                    five: 1.1,
                    fifteen: 0.87,
                }),
            },
            memory: MemoryMetrics {
                ram_used_bytes: 6 * GIB,
                ram_total_bytes: 24 * GIB,
                ram_usage_pct: 25.0,
                swap_used_bytes: 512 * MIB,
                swap_total_bytes: 2 * GIB,
                swap_usage_pct: 25.0,
            },
            gpu: GpuInfo::none_detected(),
            sample_interval_ms: 1000,
            network: NetworkMetrics {
                total_rx_bytes_per_sec: 1024.0 * 512.0,
                total_tx_bytes_per_sec: 1024.0 * 128.0,
                total_rx_bytes: 10 * GIB,
                total_tx_bytes: 3 * GIB,
                interfaces: vec![InterfaceMetrics {
                    name: "enp0s6".into(),
                    rx_bytes_per_sec: 1024.0 * 512.0,
                    tx_bytes_per_sec: 1024.0 * 128.0,
                    total_rx_bytes: 10 * GIB,
                    total_tx_bytes: 3 * GIB,
                }],
            },
            disks: DiskMetrics {
                read_bytes_per_sec: 2.0 * 1024.0 * 1024.0,
                write_bytes_per_sec: 4.5 * 1024.0 * 1024.0,
                total_read_bytes: 50 * GIB,
                total_write_bytes: 80 * GIB,
                io_source: "/proc/diskstats".into(),
                mounts: vec![MountMetrics {
                    mount_point: "/".into(),
                    fs_type: "ext4".into(),
                    used_bytes: 40 * GIB,
                    total_bytes: 100 * GIB,
                    usage_pct: 40.0,
                }],
            },
            processes: ProcessSummary {
                total_count: 143,
                unreadable_count: 0,
                top_by_cpu: vec![
                    process(4242, "rustc", 187.5, 900 * MIB),
                    process(981, "postgres", 12.3, 3 * GIB),
                    process(17, "sshd", 0.4, 12 * MIB),
                ],
                top_by_memory: vec![
                    process(981, "postgres", 12.3, 3 * GIB),
                    process(4242, "rustc", 187.5, 900 * MIB),
                    process(17, "sshd", 0.4, 12 * MIB),
                ],
            },
        }
    }
}
