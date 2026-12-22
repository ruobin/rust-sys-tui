//! Pure formatting helpers for bytes, transfer rates, uptime, and plain-text reports.
//!
//! Every function in this module is pure (`input -> String`), with zero OS dependencies,
//! which makes them fast and reliable to unit-test.

use crate::snapshot::{GpuDetectionKind, ProcessMetrics, SystemSnapshot};

/// How many processes per ranking the `--once` text report lists.
const PLAIN_TOP_PROCESSES: usize = 5;

const KB: f64 = 1024.0;
const MB: f64 = KB * 1024.0;
const GB: f64 = MB * 1024.0;
const TB: f64 = GB * 1024.0;

/// Formats a raw byte count using 1024-based binary units (`B`, `KB`, `MB`, `GB`, `TB`).
///
/// Using 1024 steps matches `htop` and physical RAM specs (so a 16 GiB Mac displays `16.0 GB`).
pub fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a byte-per-second throughput rate (`0 B/s`, `48.2 KB/s`, `12.5 MB/s`, ...).
pub fn format_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 1.0 {
        return "0 B/s".to_string();
    }
    if bytes_per_sec >= TB {
        format!("{:.2} TB/s", bytes_per_sec / TB)
    } else if bytes_per_sec >= GB {
        format!("{:.2} GB/s", bytes_per_sec / GB)
    } else if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.1} KB/s", bytes_per_sec / KB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Formats system uptime seconds as `Xd XXh XXm` or `XXh XXm XXs`.
pub fn format_uptime(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    if days > 0 {
        format!("{days}d {hours:02}h {mins:02}m")
    } else {
        format!("{hours:02}h {mins:02}m {secs:02}s")
    }
}

/// Computes `used / total * 100.0` safely, returning `0.0` when `total == 0`.
pub fn calc_percentage(used: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        ((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// Renders a clean plain-text hardware snapshot for `systui --once` (ideal over SSH).
pub fn render_plain_snapshot(snap: &SystemSnapshot) -> String {
    let mut out = String::with_capacity(1024);

    let cores_label = match snap.host.physical_cores {
        Some(phys) => format!("{} logical ({phys} physical)", snap.host.logical_cores),
        None => format!("{} logical", snap.host.logical_cores),
    };

    out.push_str(&format!(
        "=== systui Hardware Snapshot ({}) ===\n",
        snap.host.hostname
    ));
    out.push_str(&format!(
        "OS / Arch : {} {} (kernel {}) [{}]\n",
        snap.host.os_name, snap.host.os_version, snap.host.kernel_version, snap.host.arch
    ));
    out.push_str(&format!(
        "Uptime    : {}\n",
        format_uptime(snap.host.uptime_secs)
    ));
    out.push_str(&format!(
        "CPU Model : {} ({cores_label})\n",
        snap.host.cpu_model
    ));
    out.push_str(&format!(
        "CPU Usage : {:.1}% global",
        snap.cpu.global_usage_pct
    ));
    if !snap.cpu.per_core_usage_pct.is_empty() {
        let cores_summary: Vec<String> = snap
            .cpu
            .per_core_usage_pct
            .iter()
            .enumerate()
            .take(12)
            .map(|(idx, pct)| format!("c{idx}:{pct:.0}%"))
            .collect();
        out.push_str(&format!("  [{}]", cores_summary.join(" ")));
        if snap.cpu.per_core_usage_pct.len() > 12 {
            out.push_str(&format!(
                " +{} more",
                snap.cpu.per_core_usage_pct.len() - 12
            ));
        }
    }
    out.push('\n');
    if let Some(load) = snap.cpu.load_average {
        out.push_str(&format!(
            "Load Avg  : {:.2} / {:.2} / {:.2} (1 / 5 / 15 min)\n",
            load.one, load.five, load.fifteen
        ));
    }

    out.push_str(&format!(
        "Memory    : {} / {} ({:.1}%)   |   Swap: {} / {} ({:.1}%)\n",
        format_bytes(snap.memory.ram_used_bytes),
        format_bytes(snap.memory.ram_total_bytes),
        snap.memory.ram_usage_pct,
        format_bytes(snap.memory.swap_used_bytes),
        format_bytes(snap.memory.swap_total_bytes),
        snap.memory.swap_usage_pct,
    ));

    // GPU summary line
    match snap.gpu.kind {
        GpuDetectionKind::NvidiaSmi => {
            let util = snap
                .gpu
                .utilization_pct
                .map(|u| format!("{u:.0}%"))
                .unwrap_or_else(|| "N/A".to_string());
            let vram = match (snap.gpu.vram_used_mb, snap.gpu.vram_total_mb) {
                (Some(u), Some(t)) if t > 0 => format!("{u} / {t} MB"),
                _ => "N/A".to_string(),
            };
            let temp = snap
                .gpu
                .temperature_c
                .map(|t| format!("{t:.0}C"))
                .unwrap_or_else(|| "N/A".to_string());
            out.push_str(&format!(
                "GPU       : {} | Load: {util} | VRAM: {vram} | Temp: {temp}\n",
                snap.gpu.name
            ));
        }
        GpuDetectionKind::MacOsSystemProfiler => {
            let cores = snap
                .gpu
                .cores
                .map(|c| format!(", {c} GPU cores"))
                .unwrap_or_default();
            let vendor = snap
                .gpu
                .vendor
                .as_deref()
                .map(|v| format!(" ({v}{cores})"))
                .unwrap_or_default();
            let live = snap
                .gpu
                .utilization_pct
                .map(|u| {
                    let mem = snap
                        .gpu
                        .vram_used_mb
                        .map(|mb| format!(" | Mem in use: {}", format_bytes(mb * 1024 * 1024)))
                        .unwrap_or_default();
                    format!(" | Load: {u:.0}%{mem}")
                })
                .unwrap_or_default();
            out.push_str(&format!("GPU       : {}{vendor}{live}\n", snap.gpu.name));
            if let Some(note) = &snap.gpu.note {
                out.push_str(&format!("            Note: {note}\n"));
            }
        }
        GpuDetectionKind::NoneDetected => {
            out.push_str(&format!("GPU       : {}\n", snap.gpu.name));
        }
    }

    // Network summary
    out.push_str(&format!(
        "Network   : RX {} (total {})   |   TX {} (total {})\n",
        format_rate(snap.network.total_rx_bytes_per_sec),
        format_bytes(snap.network.total_rx_bytes),
        format_rate(snap.network.total_tx_bytes_per_sec),
        format_bytes(snap.network.total_tx_bytes),
    ));
    for iface in snap.network.interfaces.iter().take(4) {
        out.push_str(&format!(
            "            - {:<10} RX {:<11} TX {:<11} (total RX {}, TX {})\n",
            iface.name,
            format_rate(iface.rx_bytes_per_sec),
            format_rate(iface.tx_bytes_per_sec),
            format_bytes(iface.total_rx_bytes),
            format_bytes(iface.total_tx_bytes),
        ));
    }

    // Disk I/O & Mounts
    out.push_str(&format!(
        "Disk I/O  : Read {}   |   Write {}   [source: {}]\n",
        format_rate(snap.disks.read_bytes_per_sec),
        format_rate(snap.disks.write_bytes_per_sec),
        snap.disks.io_source,
    ));
    out.push_str("Mounts    :\n");
    for m in &snap.disks.mounts {
        out.push_str(&format!(
            "            - {:<22} {:>9} / {:<9} ({:>5.1}%) [{}]\n",
            m.mount_point,
            format_bytes(m.used_bytes),
            format_bytes(m.total_bytes),
            m.usage_pct,
            m.fs_type,
        ));
    }

    // Busiest processes
    out.push_str(&format!(
        "Processes : {} running",
        snap.processes.total_count
    ));
    if snap.processes.unreadable_count > 0 {
        out.push_str(&format!(
            " ({} owned by other users: usage not readable without sudo)",
            snap.processes.unreadable_count
        ));
    }
    out.push('\n');
    push_process_ranking(&mut out, "by CPU", &snap.processes.top_by_cpu);
    push_process_ranking(&mut out, "by memory", &snap.processes.top_by_memory);

    out
}

/// Appends one `Top <label>:` block listing the first [`PLAIN_TOP_PROCESSES`] of `ranking`.
fn push_process_ranking(out: &mut String, label: &str, ranking: &[ProcessMetrics]) {
    if ranking.is_empty() {
        return;
    }
    out.push_str(&format!("  Top {label}:\n"));
    for process in ranking.iter().take(PLAIN_TOP_PROCESSES) {
        out.push_str(&format!(
            "            - {:>6.1}% CPU  {:>9}  pid {:<7} {}\n",
            process.cpu_usage_pct,
            format_bytes(process.memory_bytes),
            process.pid,
            process.name,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_bytes(16 * 1024 * 1024 * 1024), "16.0 GB");
        assert_eq!(format_bytes(2 * 1024_u64.pow(4)), "2.00 TB");
    }

    #[test]
    fn formats_rates_cleanly() {
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(0.4), "0 B/s");
        assert_eq!(format_rate(f64::NAN), "0 B/s");
        assert_eq!(format_rate(500.0), "500 B/s");
        assert_eq!(format_rate(2048.0), "2.0 KB/s");
        assert_eq!(format_rate(5.5 * 1024.0 * 1024.0), "5.5 MB/s");
    }

    #[test]
    fn formats_uptime_with_and_without_days() {
        assert_eq!(format_uptime(65), "00h 01m 05s");
        assert_eq!(format_uptime(3_661), "01h 01m 01s");
        assert_eq!(format_uptime(90_061), "1d 01h 01m");
    }

    #[test]
    fn plain_snapshot_reports_load_average_and_top_processes() {
        let report = render_plain_snapshot(&SystemSnapshot::sample());

        assert!(report.contains("Load Avg  : 1.52 / 1.10 / 0.87 (1 / 5 / 15 min)"));
        assert!(report.contains("Processes : 143 running\n"));
        assert!(report.contains("-  187.5% CPU   900.0 MB  pid 4242    rustc"));

        // Each ranking leads with its own winner.
        let by_cpu = report.find("Top by CPU:").expect("CPU ranking present");
        let by_memory = report
            .find("Top by memory:")
            .expect("memory ranking present");
        assert!(
            report[by_cpu..by_memory]
                .trim_end()
                .lines()
                .nth(1)
                .unwrap()
                .ends_with("rustc")
        );
        assert!(
            report[by_memory..]
                .lines()
                .nth(1)
                .unwrap()
                .ends_with("postgres")
        );

        let mut restricted = SystemSnapshot::sample();
        restricted.processes.unreadable_count = 40;
        assert!(render_plain_snapshot(&restricted).contains(
            "Processes : 143 running (40 owned by other users: usage not readable without sudo)"
        ));
    }

    #[test]
    fn percentage_handles_zero_denominator() {
        assert_eq!(calc_percentage(0, 0), 0.0);
        assert_eq!(calc_percentage(50, 200), 25.0);
        assert_eq!(calc_percentage(300, 200), 100.0);
    }
}
