//! Stateful hardware metrics collector wrapping `sysinfo`, `/proc/diskstats`, [`GpuProbe`],
//! and (as root on macOS) [`PowerProbe`].
//!
//! ### Why is `Collector` a struct with `&mut self` instead of static functions?
//! CPU % (global and per-process), Network RX/TX rates, and Disk Read/Write rates are all **delta metrics**:
//! you cannot compute "bytes per second" or "% of CPU ticks spent busy" from a single
//! instantaneous counter. `Collector` holds the previous OS counters and a monotonic
//! [`std::time::Instant`] timestamp so every [`Collector::collect`] call computes accurate
//! rates over the exact elapsed duration.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sysinfo::{
    CpuRefreshKind, DiskRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind,
    ProcessesToUpdate, RefreshKind, System, UpdateKind,
};

use crate::format::calc_percentage;
use crate::gpu::GpuProbe;
use crate::power::PowerProbe;
use crate::snapshot::{
    CpuMetrics, DiskMetrics, HostSummary, InterfaceMetrics, LoadAverage, MemoryMetrics,
    MountMetrics, NetworkMetrics, ProcessMetrics, ProcessSummary, SystemSnapshot,
};

const SECTOR_BYTES: u64 = 512;

/// How many processes each ranking in [`ProcessSummary`] keeps.
pub const TOP_PROCESS_LIMIT: usize = 20;

/// The process table is re-read at most about once a second, however fast the dashboard ticks.
///
/// Walking every process is the most expensive thing the collector does (hundreds of
/// syscalls), and a ranking that reshuffles four times a second is unreadable anyway.
/// Slightly under a second so that a 1000ms tick arriving a hair early still refreshes.
const PROCESS_REFRESH_INTERVAL: Duration = Duration::from_millis(900);

/// Longest that [`Collector::warm_up`] waits for the first `powermetrics` reading, which
/// normally arrives after one second.
const POWER_FIRST_SAMPLE_TIMEOUT: Duration = Duration::from_millis(2500);

/// Cached host attributes that do not change while the OS is running.
#[derive(Debug, Clone)]
struct StaticHostInfo {
    hostname: String,
    os_name: String,
    os_version: String,
    kernel_version: String,
    arch: String,
    cpu_model: String,
    physical_cores: Option<usize>,
}

/// Hardware telemetry collector for macOS and Linux.
pub struct Collector {
    sys: System,
    disks: Disks,
    networks: Networks,
    gpu_probe: GpuProbe,
    /// Running `powermetrics` child; `None` unless we are root on macOS.
    power_probe: Option<PowerProbe>,
    /// Whether `systui` itself runs as root (`sudo systui`).
    is_root: bool,
    host_static: StaticHostInfo,
    last_sample_at: Instant,
    /// Previous cumulative `(read_bytes, write_bytes)` from Linux `/proc/diskstats`.
    prev_proc_disk_io: Option<(u64, u64)>,
    /// Previous cumulative `(read_bytes, write_bytes)` from `sysinfo::Disks` (macOS IOKit / fallback).
    prev_sysinfo_disk_io: Option<(u64, u64)>,
    /// When the process table was last read, and the ranking built from it.
    last_process_sample: Option<(Instant, ProcessSummary)>,
}

impl Collector {
    /// Initializes OS handles and captures the baseline counter snapshot (`t = 0`).
    pub fn new() -> Result<Self> {
        let refresh_kind = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::everything())
            .with_memory(MemoryRefreshKind::everything());

        let mut sys = System::new_with_specifics(refresh_kind)
            .context("failed to initialize sysinfo::System")?;
        let is_root = running_as_root(&mut sys);
        // Per-process CPU % is a delta too, so take the baseline reading now.
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh_kind());
        let disks = Disks::new_with_refreshed_list_specifics(DiskRefreshKind::everything())
            .context("failed to initialize sysinfo::Disks")?;
        let networks = Networks::new_with_refreshed_list()
            .context("failed to initialize sysinfo::Networks")?;
        let gpu_probe = GpuProbe::detect();
        // `powermetrics` exists only on macOS and refuses to run for anyone but root.
        let power_probe = if cfg!(target_os = "macos") && is_root {
            PowerProbe::start()
        } else {
            None
        };

        let raw_os_name = System::name().unwrap_or_else(|_| std::env::consts::OS.to_string());
        let os_name = if raw_os_name.eq_ignore_ascii_case("darwin") {
            "macOS".to_string()
        } else {
            raw_os_name
        };

        let cpu_model = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown CPU".to_string());

        let host_static = StaticHostInfo {
            hostname: System::host_name().unwrap_or_else(|_| "unknown-host".to_string()),
            os_name,
            os_version: System::os_version().unwrap_or_else(|_| "unknown".to_string()),
            kernel_version: System::kernel_version().unwrap_or_else(|_| "unknown".to_string()),
            arch: System::cpu_arch(),
            cpu_model,
            physical_cores: System::physical_core_count().ok(),
        };

        let prev_proc_disk_io = read_linux_proc_diskstats();
        let prev_sysinfo_disk_io = sum_deduped_sysinfo_disk_totals(&disks);

        Ok(Self {
            sys,
            disks,
            networks,
            gpu_probe,
            power_probe,
            is_root,
            host_static,
            last_sample_at: Instant::now(),
            prev_proc_disk_io,
            prev_sysinfo_disk_io,
            last_process_sample: None,
        })
    }

    /// Convenience helper for `--once` CLI mode: warms up after baseline initialization so
    /// CPU %, Network B/s, and Disk Read/Write B/s reflect real live activity.
    pub fn collect_once_with_warmup(warmup: Duration) -> Result<SystemSnapshot> {
        let mut collector = Self::new()?;
        collector.warm_up(warmup);
        Ok(collector.collect())
    }

    /// Sleeps `min_delay` so the next [`Collector::collect`] has a real interval to compute
    /// rates over, then, if `powermetrics` is running, waits for its first reading too.
    ///
    /// Unprivileged runs only ever sleep `min_delay`. Under `sudo` on macOS the first power
    /// reading takes about a second, so startup is that much slower.
    pub fn warm_up(&mut self, min_delay: Duration) {
        thread::sleep(min_delay);
        if let Some(probe) = &mut self.power_probe {
            probe.wait_for_first_sample(POWER_FIRST_SAMPLE_TIMEOUT.saturating_sub(min_delay));
        }
    }

    /// Refreshes all OS counters and returns a new immutable [`SystemSnapshot`].
    pub fn collect(&mut self) -> SystemSnapshot {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_sample_at);
        let elapsed_secs = elapsed.as_secs_f64().max(0.001);
        let sample_interval_ms = elapsed.as_millis() as u64;
        self.last_sample_at = now;

        // 1. CPU & Memory
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();

        let global_usage_pct = self.sys.global_cpu_usage().clamp(0.0, 100.0);
        let per_core_usage_pct: Vec<f32> = self
            .sys
            .cpus()
            .iter()
            .map(|cpu| cpu.usage().clamp(0.0, 100.0))
            .collect();

        let ram_used_bytes = self.sys.used_memory();
        let ram_total_bytes = self.sys.total_memory();
        let swap_used_bytes = self.sys.used_swap();
        let swap_total_bytes = self.sys.total_swap();

        let memory = MemoryMetrics {
            ram_used_bytes,
            ram_total_bytes,
            ram_usage_pct: calc_percentage(ram_used_bytes, ram_total_bytes),
            swap_used_bytes,
            swap_total_bytes,
            swap_usage_pct: calc_percentage(swap_used_bytes, swap_total_bytes),
        };

        let load_average = System::load_average().ok().map(|load| LoadAverage {
            one: load.one,
            five: load.five,
            fifteen: load.fifteen,
        });

        // 2. Processes (CPU % is measured since the previous refresh, like the global figure)
        let processes = self.sample_processes(now);

        // 3. GPU (static on headless VPS; fast-timeout live poll via `nvidia-smi` / `ioreg`)
        let gpu = self.gpu_probe.sample();

        // 4. Network interfaces & aggregate external throughput
        self.networks.refresh(true);
        let network = self.build_network_metrics(elapsed_secs);

        // 5. Mounted disks & Disk I/O throughput
        self.disks
            .refresh_specifics(true, DiskRefreshKind::everything());
        let disks = self.build_disk_metrics(elapsed_secs);

        // 6. Power, clock speeds & thermal pressure (latest `powermetrics` reading; root only)
        let power = self.power_probe.as_ref().and_then(PowerProbe::sample);

        let host = HostSummary {
            hostname: self.host_static.hostname.clone(),
            os_name: self.host_static.os_name.clone(),
            os_version: self.host_static.os_version.clone(),
            kernel_version: self.host_static.kernel_version.clone(),
            arch: self.host_static.arch.clone(),
            uptime_secs: System::uptime().unwrap_or(0),
            cpu_model: self.host_static.cpu_model.clone(),
            logical_cores: per_core_usage_pct.len(),
            physical_cores: self.host_static.physical_cores,
        };

        SystemSnapshot {
            host,
            cpu: CpuMetrics {
                global_usage_pct,
                per_core_usage_pct,
                load_average,
            },
            memory,
            gpu,
            sample_interval_ms,
            network,
            disks,
            processes,
            power,
        }
    }

    /// Returns the process rankings, re-reading the process table only when the last reading
    /// is older than [`PROCESS_REFRESH_INTERVAL`].
    fn sample_processes(&mut self, now: Instant) -> ProcessSummary {
        if let Some((sampled_at, summary)) = &self.last_process_sample
            && now.saturating_duration_since(*sampled_at) < PROCESS_REFRESH_INTERVAL
        {
            return summary.clone();
        }

        self.sys
            .refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh_kind());
        let summary = self.build_process_summary();
        self.last_process_sample = Some((now, summary.clone()));
        summary
    }

    fn build_process_summary(&self) -> ProcessSummary {
        let all: Vec<ProcessMetrics> = self
            .sys
            .processes()
            .values()
            // Linux exposes threads as process-like entries; a thread's usage is already
            // included in its owning process, so listing both would double-count.
            .filter(|process| process.thread_kind().is_none())
            .map(|process| ProcessMetrics {
                pid: process.pid().as_u32(),
                name: process.name().to_string_lossy().into_owned(),
                cpu_usage_pct: process.cpu_usage().max(0.0),
                memory_bytes: process.memory(),
            })
            .collect();

        // macOS hands back zeroes for processes this user may not inspect. A live process
        // always has some resident memory there, so zero memory means "withheld". (On Linux
        // zero is a legitimate reading: kernel threads own no user memory.) Root may inspect
        // everything, so a zero it sees is a real one, such as a zombie awaiting its parent.
        let unreadable_count = if cfg!(target_os = "macos") && !self.is_root {
            all.iter().filter(|p| p.memory_bytes == 0).count()
        } else {
            0
        };

        ProcessSummary {
            unreadable_count,
            ..rank_top_processes(all, TOP_PROCESS_LIMIT)
        }
    }

    fn build_network_metrics(&self, elapsed_secs: f64) -> NetworkMetrics {
        let mut total_rx_delta: u64 = 0;
        let mut total_tx_delta: u64 = 0;
        let mut total_rx_bytes: u64 = 0;
        let mut total_tx_bytes: u64 = 0;
        let mut interfaces = Vec::new();

        for (raw_name, data) in &self.networks {
            let name = raw_name.to_string_lossy().to_string();
            if is_loopback_interface(&name) {
                continue;
            }

            let rx_delta = data.received();
            let tx_delta = data.transmitted();
            let cum_rx = data.total_received();
            let cum_tx = data.total_transmitted();

            // Skip completely dormant virtual interfaces (macOS creates 15+ idle `anpi*`/`utun*`/`gif*`).
            if cum_rx == 0 && cum_tx == 0 && rx_delta == 0 && tx_delta == 0 {
                continue;
            }

            total_rx_delta = total_rx_delta.saturating_add(rx_delta);
            total_tx_delta = total_tx_delta.saturating_add(tx_delta);
            total_rx_bytes = total_rx_bytes.saturating_add(cum_rx);
            total_tx_bytes = total_tx_bytes.saturating_add(cum_tx);

            interfaces.push(InterfaceMetrics {
                name,
                rx_bytes_per_sec: rx_delta as f64 / elapsed_secs,
                tx_bytes_per_sec: tx_delta as f64 / elapsed_secs,
                total_rx_bytes: cum_rx,
                total_tx_bytes: cum_tx,
            });
        }

        // Sort active interfaces first by live throughput, then by cumulative bytes transferred.
        interfaces.sort_by(|a, b| {
            let rate_a = a.rx_bytes_per_sec + a.tx_bytes_per_sec;
            let rate_b = b.rx_bytes_per_sec + b.tx_bytes_per_sec;
            rate_b
                .total_cmp(&rate_a)
                .then_with(|| {
                    (b.total_rx_bytes + b.total_tx_bytes)
                        .cmp(&(a.total_rx_bytes + a.total_tx_bytes))
                })
                .then_with(|| a.name.cmp(&b.name))
        });

        NetworkMetrics {
            total_rx_bytes_per_sec: total_rx_delta as f64 / elapsed_secs,
            total_tx_bytes_per_sec: total_tx_delta as f64 / elapsed_secs,
            total_rx_bytes,
            total_tx_bytes,
            interfaces,
        }
    }

    fn build_disk_metrics(&mut self, elapsed_secs: f64) -> DiskMetrics {
        // Collect meaningful mounted filesystems.
        let mut mounts = Vec::new();
        let mut seen_mounts = HashSet::new();

        for disk in &self.disks {
            let total_bytes = disk.total_space();
            if total_bytes == 0 {
                continue;
            }

            let mount_point = disk.mount_point().to_string_lossy().to_string();
            let fs_type = disk.file_system().to_string_lossy().to_string();

            if should_skip_mount(&mount_point, &fs_type) || !seen_mounts.insert(mount_point.clone())
            {
                continue;
            }

            let avail_bytes = disk.available_space();
            let used_bytes = total_bytes.saturating_sub(avail_bytes);
            mounts.push(MountMetrics {
                mount_point,
                fs_type,
                used_bytes,
                total_bytes,
                usage_pct: calc_percentage(used_bytes, total_bytes),
            });
        }

        // Keep `/` first, then sort remaining mounts alphabetically.
        mounts.sort_by(|a, b| {
            let a_root = a.mount_point == "/";
            let b_root = b.mount_point == "/";
            b_root
                .cmp(&a_root)
                .then_with(|| a.mount_point.cmp(&b.mount_point))
        });

        // Compute unprivileged Disk I/O Read/Write throughput:
        // 1. Linux `/proc/diskstats` (exact kernel block-layer sector counters).
        if let Some((curr_read, curr_write)) = read_linux_proc_diskstats() {
            let (prev_read, prev_write) = self.prev_proc_disk_io.unwrap_or((curr_read, curr_write));
            self.prev_proc_disk_io = Some((curr_read, curr_write));

            return DiskMetrics {
                read_bytes_per_sec: curr_read.saturating_sub(prev_read) as f64 / elapsed_secs,
                write_bytes_per_sec: curr_write.saturating_sub(prev_write) as f64 / elapsed_secs,
                total_read_bytes: curr_read,
                total_write_bytes: curr_write,
                io_source: "/proc/diskstats".to_string(),
                mounts,
            };
        }

        // 2. macOS IOKit `IOBlockStorageDriver` (via `sysinfo::Disks::usage()`) & cross-platform fallback.
        if let Some((curr_read, curr_write)) = sum_deduped_sysinfo_disk_totals(&self.disks) {
            let (prev_read, prev_write) =
                self.prev_sysinfo_disk_io.unwrap_or((curr_read, curr_write));
            self.prev_sysinfo_disk_io = Some((curr_read, curr_write));

            let io_source = if cfg!(target_os = "macos") {
                "IOKit"
            } else {
                "sysinfo-disk"
            };

            return DiskMetrics {
                read_bytes_per_sec: curr_read.saturating_sub(prev_read) as f64 / elapsed_secs,
                write_bytes_per_sec: curr_write.saturating_sub(prev_write) as f64 / elapsed_secs,
                total_read_bytes: curr_read,
                total_write_bytes: curr_write,
                io_source: io_source.to_string(),
                mounts,
            };
        }

        // 3. Final fallback (e.g. restricted container without block driver visibility):
        //    sum per-process disk I/O deltas via `sysinfo`.
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_disk_usage(),
        );
        let mut proc_read_delta: u64 = 0;
        let mut proc_write_delta: u64 = 0;
        let mut proc_total_read: u64 = 0;
        let mut proc_total_write: u64 = 0;
        for proc_entry in self.sys.processes().values() {
            let du = proc_entry.disk_usage();
            proc_read_delta = proc_read_delta.saturating_add(du.read_bytes);
            proc_write_delta = proc_write_delta.saturating_add(du.written_bytes);
            proc_total_read = proc_total_read.saturating_add(du.total_read_bytes);
            proc_total_write = proc_total_write.saturating_add(du.total_written_bytes);
        }

        DiskMetrics {
            read_bytes_per_sec: proc_read_delta as f64 / elapsed_secs,
            write_bytes_per_sec: proc_write_delta as f64 / elapsed_secs,
            total_read_bytes: proc_total_read,
            total_write_bytes: proc_total_write,
            io_source: "process-io".to_string(),
            mounts,
        }
    }
}

/// Whether this process has root privileges, judged by its effective user ID (the one
/// `sudo` changes).
fn running_as_root(sys: &mut System) -> bool {
    let Ok(own_pid) = sysinfo::get_current_pid() else {
        return false;
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[own_pid]),
        false,
        ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
    );
    sys.process(own_pid)
        .and_then(|process| process.effective_user_id())
        // `Uid` is a thin wrapper that dereferences to the platform's numeric user ID.
        .is_some_and(|uid| **uid == 0)
}

/// Which per-process fields to refresh each tick: just CPU and memory.
///
/// Command lines, environment, and open files are skipped (slow and unused), and so are
/// Linux threads ("tasks"), whose CPU time the kernel already rolls up into the process.
fn process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .without_tasks()
}

/// Ranks `all` by CPU and by memory, keeping the top `limit` of each.
///
/// Ties fall back to the other metric and then to the PID, so idle processes do not shuffle
/// around between ticks.
pub fn rank_top_processes(mut all: Vec<ProcessMetrics>, limit: usize) -> ProcessSummary {
    let total_count = all.len();

    all.sort_by(|a, b| {
        b.cpu_usage_pct
            .total_cmp(&a.cpu_usage_pct)
            .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    let top_by_cpu: Vec<ProcessMetrics> = all.iter().take(limit).cloned().collect();

    all.sort_by(|a, b| {
        b.memory_bytes
            .cmp(&a.memory_bytes)
            .then_with(|| b.cpu_usage_pct.total_cmp(&a.cpu_usage_pct))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    all.truncate(limit);

    ProcessSummary {
        total_count,
        unreadable_count: 0,
        top_by_cpu,
        top_by_memory: all,
    }
}

fn is_loopback_interface(name: &str) -> bool {
    name == "lo" || name == "lo0"
}

/// Filters pseudo-filesystems and duplicate OS internal mounts so the Disk table stays readable:
/// - macOS: APFS mounts `/System/Volumes/Data`, `/System/Volumes/VM`, `/System/Volumes/Preboot`, etc.
///   all share the exact same container pool as `/`, so keeping `/` + `/Volumes/*` avoids 6 duplicate rows.
/// - Linux VPS: `snapd` mounts `/snap/*` read-only `squashfs` loop devices that clutter dashboards.
pub fn should_skip_mount(mount_point: &str, fs_type: &str) -> bool {
    let fs_lower = fs_type.to_ascii_lowercase();
    if matches!(
        fs_lower.as_str(),
        "devfs"
            | "autofs"
            | "proc"
            | "sysfs"
            | " squashfs"
            | "squashfs"
            | "tmpfs"
            | "devtmpfs"
            | "overlay"
    ) {
        return true;
    }

    if mount_point == "/dev"
        || mount_point.starts_with("/System/Volumes/")
        || mount_point.starts_with("/private/var/vm")
        || mount_point.starts_with("/snap/")
        || mount_point.starts_with("/proc/")
        || mount_point.starts_with("/sys/")
        || mount_point.starts_with("/run/")
    {
        return true;
    }

    false
}

/// Computes cumulative `(total_read_bytes, total_written_bytes)` across real mounted physical disks.
///
/// Why filter with [`should_skip_mount`] first?
/// On macOS APFS, `getfsstat` returns `/` plus ~8 `/System/Volumes/*` helper mounts that all walk
/// up the IOKit tree to the *same* physical `IOBlockStorageDriver` (`disk0`). If swap/disk I/O
/// happens during the few microseconds between querying `/` and querying `/System/Volumes/Data`,
/// their cumulative byte counters differ slightly and naive set-deduplication would count `disk0`
/// multiple times! Skipping `/System/Volumes/*` helper mounts first ensures internal NVMe (`/` )
/// is sampled once, and grouping remaining external mounts whose cumulative counters are nearly
/// identical (within 16 MiB) avoids double-counting multi-volume external drives.
fn sum_deduped_sysinfo_disk_totals(disks: &Disks) -> Option<(u64, u64)> {
    const DRIVER_JITTER_BYTES: u64 = 16 * 1024 * 1024;
    let mut accepted: Vec<(u64, u64)> = Vec::new();

    for disk in disks {
        if disk.total_space() == 0 {
            continue;
        }
        let mount_point = disk.mount_point().to_string_lossy();
        let fs_type = disk.file_system().to_string_lossy();
        if should_skip_mount(&mount_point, &fs_type) {
            continue;
        }

        let usage = disk.usage();
        let r = usage.total_read_bytes;
        let w = usage.total_written_bytes;
        if r == 0 && w == 0 {
            continue;
        }

        let already_counted = accepted.iter().any(|&(ar, aw)| {
            r.abs_diff(ar) <= DRIVER_JITTER_BYTES && w.abs_diff(aw) <= DRIVER_JITTER_BYTES
        });
        if !already_counted {
            accepted.push((r, w));
        }
    }

    if accepted.is_empty() {
        None
    } else {
        let total_read = accepted
            .iter()
            .fold(0_u64, |acc, &(r, _)| acc.saturating_add(r));
        let total_write = accepted
            .iter()
            .fold(0_u64, |acc, &(_, w)| acc.saturating_add(w));
        Some((total_read, total_write))
    }
}

fn read_linux_proc_diskstats() -> Option<(u64, u64)> {
    let path = Path::new("/proc/diskstats");
    if !path.exists() {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    parse_proc_diskstats(&contents)
}

/// Parses Linux `/proc/diskstats` and returns cumulative `(read_bytes, write_bytes)` across whole
/// physical/virtual disks (e.g. `nvme0n1`, `sda`, `vda`, `xvda`, `mmcblk0`), excluding partitions
/// (`sda1`, `nvme0n1p1`, `vda1`) and virtual loop/RAM devices (`loop0`, `ram0`, `zram0`, `dm-0`).
///
/// Kernel format (`Documentation/admin-guide/iostats.rst`):
/// `major minor name rd_ios rd_merges rd_sectors rd_ticks wr_ios wr_merges wr_sectors ...`
pub fn parse_proc_diskstats(contents: &str) -> Option<(u64, u64)> {
    let mut total_read_sectors: u64 = 0;
    let mut total_write_sectors: u64 = 0;
    let mut matched_any = false;

    for line in contents.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // Need at least up to column 9 (`wr_sectors`).
        if cols.len() < 10 {
            continue;
        }
        let dev_name = cols[2];
        if !is_whole_block_disk(dev_name) {
            continue;
        }

        let Ok(read_sectors) = cols[5].parse::<u64>() else {
            continue;
        };
        let Ok(write_sectors) = cols[9].parse::<u64>() else {
            continue;
        };

        total_read_sectors = total_read_sectors.saturating_add(read_sectors);
        total_write_sectors = total_write_sectors.saturating_add(write_sectors);
        matched_any = true;
    }

    if matched_any {
        Some((
            total_read_sectors.saturating_mul(SECTOR_BYTES),
            total_write_sectors.saturating_mul(SECTOR_BYTES),
        ))
    } else {
        None
    }
}

/// Returns `true` for whole Linux block devices and `false` for partitions or virtual pseudo-disks.
///
/// Covered VPS & bare-metal naming schemes:
/// - NVMe: `nvme0n1`, `nvme1n1` (whole) vs `nvme0n1p1` (partition)
/// - VirtIO / SCSI / SATA / Xen: `vda`, `sda`, `xvda`, `hda`, `sdb` (whole) vs `vda1`, `sda2` (partition)
/// - eMMC / SD: `mmcblk0` (whole) vs `mmcblk0p1` (partition)
pub fn is_whole_block_disk(name: &str) -> bool {
    if name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("sr")
        || name.starts_with("fd")
    {
        return false;
    }

    // NVMe: `nvme<controller>n<namespace>` has no `p<part>` suffix.
    if let Some(rest) = name.strip_prefix("nvme") {
        // Expect `<digits>n<digits>`, with NO `p<digits>` partition suffix.
        if let Some((ctrl, ns)) = rest.split_once('n') {
            return !ctrl.is_empty()
                && ctrl.chars().all(|c| c.is_ascii_digit())
                && !ns.is_empty()
                && ns.chars().all(|c| c.is_ascii_digit());
        }
        return false;
    }

    // eMMC: `mmcblk<digits>` (whole) vs `mmcblk0p1` (partition).
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }

    // Classic lettered disks (`sd*`, `vd*`, `xvd*`, `hd*`): whole disk ends with ASCII letters only.
    for prefix in ["xvd", "sd", "vd", "hd"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase());
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_whole_linux_block_disks_vs_partitions() {
        // Whole disks across cloud VPS providers (Oracle, Linode, AWS, bare metal):
        assert!(is_whole_block_disk("sda"));
        assert!(is_whole_block_disk("sdb"));
        assert!(is_whole_block_disk("vda"));
        assert!(is_whole_block_disk("xvda"));
        assert!(is_whole_block_disk("nvme0n1"));
        assert!(is_whole_block_disk("nvme1n1"));
        assert!(is_whole_block_disk("mmcblk0"));

        // Partitions (must be excluded so we don't double-count I/O!):
        assert!(!is_whole_block_disk("sda1"));
        assert!(!is_whole_block_disk("vda15"));
        assert!(!is_whole_block_disk("xvda1"));
        assert!(!is_whole_block_disk("nvme0n1p1"));
        assert!(!is_whole_block_disk("nvme0n1p14"));
        assert!(!is_whole_block_disk("mmcblk0p1"));

        // Virtual / pseudo block devices:
        assert!(!is_whole_block_disk("loop0"));
        assert!(!is_whole_block_disk("ram0"));
        assert!(!is_whole_block_disk("zram0"));
        assert!(!is_whole_block_disk("dm-0"));
        assert!(!is_whole_block_disk("sr0"));
    }

    #[test]
    fn parses_proc_diskstats_without_double_counting_partitions() {
        let sample = "\
   7       0 loop0 100 0 800 10 0 0 0 0 0 10 10
 252       0 vda 1000 50 2000 400 500 20 4000 300 0 200 700
 252       1 vda1 950 50 1900 380 490 20 3900 290 0 190 670
 259       0 nvme0n1 100 0 1000 20 200 0 3000 40 0 30 60
 259       1 nvme0n1p1 100 0 1000 20 200 0 3000 40 0 30 60
";
        // Should sum ONLY `vda` (2000 read, 4000 write sectors) + `nvme0n1` (1000 read, 3000 write sectors).
        // Total read = 3000 * 512 = 1_536_000 bytes; Total write = 7000 * 512 = 3_584_000 bytes.
        let (read_bytes, write_bytes) =
            parse_proc_diskstats(sample).expect("should parse physical disks");

        assert_eq!(read_bytes, 3000 * 512);
        assert_eq!(write_bytes, 7000 * 512);
    }

    #[test]
    fn ranks_top_processes_by_cpu_and_by_memory() {
        let process = |pid: u32, cpu_usage_pct: f32, memory_bytes: u64| ProcessMetrics {
            pid,
            name: format!("proc-{pid}"),
            cpu_usage_pct,
            memory_bytes,
        };
        let all = vec![
            process(10, 5.0, 300),
            process(20, 250.0, 100),
            process(30, 0.0, 900),
            process(40, 0.0, 900),
            process(50, 5.0, 400),
        ];

        let summary = rank_top_processes(all, 3);
        let pids = |list: &[ProcessMetrics]| list.iter().map(|p| p.pid).collect::<Vec<_>>();

        assert_eq!(summary.total_count, 5);
        // CPU ties (5.0%) are broken by the larger memory footprint.
        assert_eq!(pids(&summary.top_by_cpu), vec![20, 50, 10]);
        // Memory ties (900 bytes, both idle) are broken by the lower PID.
        assert_eq!(pids(&summary.top_by_memory), vec![30, 40, 50]);

        let empty = rank_top_processes(Vec::new(), 3);
        assert_eq!(empty, ProcessSummary::default());
    }

    #[test]
    fn skips_noisy_helper_mounts() {
        assert!(!should_skip_mount("/", "apfs"));
        assert!(!should_skip_mount("/Volumes/ExternalSSD", "apfs"));
        assert!(!should_skip_mount("/data", "ext4"));

        assert!(should_skip_mount("/System/Volumes/Data", "apfs"));
        assert!(should_skip_mount("/System/Volumes/Preboot", "apfs"));
        assert!(should_skip_mount("/snap/core22/1621", "squashfs"));
        assert!(should_skip_mount("/dev", "devfs"));
    }
}
