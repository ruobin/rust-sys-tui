//! Cross-platform, unprivileged GPU detection and live telemetry.
//!
//! Design goals:
//! 1. **Linux / GPU VPS (`nvidia-smi`)**: Query live GPU utilization %, VRAM used/total,
//!    and temperature with a strict subprocess timeout so a hung GPU driver never freezes the TUI.
//! 2. **macOS (`system_profiler` + `ioreg`)**: Detect Apple Silicon / discrete GPU model, vendor,
//!    and GPU core count **once at startup** and cache it (running `system_profiler` takes ~120ms,
//!    so calling it inside the render/tick loop would make the UI sluggish). Live GPU load % and
//!    in-use GPU memory come from the `IOAccelerator` registry entry's `PerformanceStatistics`
//!    dictionary, read each tick via `ioreg` (~15ms, no `sudo` needed).
//! 3. **Headless Linux VPS without GPU**: Return `"No dedicated GPU detected"` cleanly with
//!    zero subprocess overhead on subsequent ticks.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::snapshot::{GpuDetectionKind, GpuInfo};

const NVIDIA_SMI_ARGS: &[&str] = &[
    "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
    "--format=csv,noheader,nounits",
];

const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_millis(400);
const SYSTEM_PROFILER_TIMEOUT: Duration = Duration::from_millis(2500);

const IOREG_ACCELERATOR_ARGS: &[&str] = &["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"];
const IOREG_TIMEOUT: Duration = Duration::from_millis(400);

/// Stateful GPU probe that caches static hardware info and only polls `nvidia-smi` when available.
#[derive(Debug)]
pub enum GpuProbe {
    /// Host has `nvidia-smi`; poll live metrics on refresh.
    NvidiaLive { last_info: GpuInfo },
    /// macOS host whose GPU driver publishes live counters in the IORegistry; static metadata
    /// comes from `system_profiler` once, live load/memory from `ioreg` on every refresh.
    MacOsLive { last_info: GpuInfo },
    /// Static hardware metadata (macOS `system_profiler` or headless `"No dedicated GPU detected"`).
    Cached(GpuInfo),
}

impl GpuProbe {
    /// Detects available GPU backend at startup.
    pub fn detect() -> Self {
        // 1. Try `nvidia-smi` first (works on Linux GPU VPS servers and any host with NVIDIA drivers).
        if let Some(info) = query_nvidia_smi() {
            return Self::NvidiaLive { last_info: info };
        }

        // 2. On macOS, query `system_profiler SPDisplaysDataType -json` once and cache forever,
        //    then check whether the GPU driver exposes live counters through `ioreg`.
        if cfg!(target_os = "macos")
            && let Some(mut info) = query_macos_system_profiler()
        {
            return match query_macos_ioreg_stats() {
                Some(stats) => {
                    stats.apply_to(&mut info);
                    Self::MacOsLive { last_info: info }
                }
                None => Self::Cached(info),
            };
        }

        // 3. Headless VPS or host without a supported GPU tool.
        Self::Cached(GpuInfo::none_detected())
    }

    /// Returns the latest [`GpuInfo`], polling `nvidia-smi` / `ioreg` only if that live backend
    /// was found at startup. A failed poll keeps showing the previous reading.
    pub fn sample(&mut self) -> GpuInfo {
        match self {
            Self::NvidiaLive { last_info } => {
                if let Some(fresh) = query_nvidia_smi() {
                    *last_info = fresh;
                }
                last_info.clone()
            }
            Self::MacOsLive { last_info } => {
                if let Some(stats) = query_macos_ioreg_stats() {
                    stats.apply_to(last_info);
                }
                last_info.clone()
            }
            Self::Cached(info) => info.clone(),
        }
    }
}

fn query_nvidia_smi() -> Option<GpuInfo> {
    let stdout = run_command_with_timeout("nvidia-smi", NVIDIA_SMI_ARGS, NVIDIA_SMI_TIMEOUT)?;
    parse_nvidia_smi_csv(&stdout)
}

fn query_macos_system_profiler() -> Option<GpuInfo> {
    let stdout = run_command_with_timeout(
        "system_profiler",
        &["SPDisplaysDataType", "-json"],
        SYSTEM_PROFILER_TIMEOUT,
    )?;
    parse_macos_system_profiler_json(&stdout)
}

fn query_macos_ioreg_stats() -> Option<MacGpuLiveStats> {
    let stdout = run_command_with_timeout("ioreg", IOREG_ACCELERATOR_ARGS, IOREG_TIMEOUT)?;
    parse_macos_ioreg_accelerator(&stdout)
}

/// Spawns an external command and enforces a wall-clock timeout without async runtime dependencies.
///
/// If the subprocess exceeds `timeout`, it is killed (`SIGKILL`) and `None` is returned so the
/// dashboard remains responsive even if a kernel driver hangs.
fn run_command_with_timeout(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    // Drain stdout on a background thread so the child never blocks on a full OS pipe buffer.
    let mut stdout_pipe = child.stdout.take()?;
    let reader_handle = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = reader_handle.join().ok()?;
                return Some(output);
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Parses CSV output from:
/// `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits`
///
/// Supports single-GPU and multi-GPU hosts, as well as `[N/A]` fields on unified-memory / MIG devices.
pub fn parse_nvidia_smi_csv(csv: &str) -> Option<GpuInfo> {
    struct Row {
        name: String,
        util: Option<f32>,
        mem_used: Option<u64>,
        mem_total: Option<u64>,
        temp: Option<f32>,
    }

    let mut rows = Vec::new();
    for line in csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 5 || cols[0].is_empty() {
            continue;
        }
        rows.push(Row {
            name: cols[0].to_string(),
            util: cols[1].parse::<f32>().ok(),
            mem_used: cols[2].parse::<u64>().ok(),
            mem_total: cols[3].parse::<u64>().ok(),
            temp: cols[4].parse::<f32>().ok(),
        });
    }

    if rows.is_empty() {
        return None;
    }

    let count = rows.len();
    let name = if count == 1 {
        rows[0].name.clone()
    } else {
        format!("{count}x {}", rows[0].name)
    };

    // Average utilization across GPUs where utilization is reported.
    let util_values: Vec<f32> = rows.iter().filter_map(|r| r.util).collect();
    let utilization_pct = if util_values.is_empty() {
        None
    } else {
        Some(util_values.iter().sum::<f32>() / util_values.len() as f32)
    };

    // Sum VRAM across GPUs if available.
    let vram_used_mb = rows
        .iter()
        .map(|r| r.mem_used)
        .collect::<Option<Vec<u64>>>()
        .map(|vals| vals.into_iter().sum());
    let vram_total_mb = rows
        .iter()
        .map(|r| r.mem_total)
        .collect::<Option<Vec<u64>>>()
        .map(|vals| vals.into_iter().sum());

    // Peak temperature across GPUs.
    let temperature_c = rows.iter().filter_map(|r| r.temp).reduce(f32::max);

    Some(GpuInfo {
        kind: GpuDetectionKind::NvidiaSmi,
        name,
        vendor: Some("NVIDIA".to_string()),
        cores: None,
        utilization_pct,
        vram_used_mb,
        vram_total_mb,
        temperature_c,
        note: None,
    })
}

/// Minimal serde projection of `system_profiler SPDisplaysDataType -json`.
#[derive(Debug, Deserialize)]
struct SystemProfilerRoot {
    #[serde(rename = "SPDisplaysDataType", default)]
    displays: Vec<SystemProfilerDisplayEntry>,
}

#[derive(Debug, Deserialize)]
struct SystemProfilerDisplayEntry {
    #[serde(rename = "_name")]
    name: Option<String>,
    sppci_model: Option<String>,
    spdisplays_vendor: Option<String>,
    sppci_cores: Option<String>,
}

/// Parses JSON from `system_profiler SPDisplaysDataType -json` on macOS.
pub fn parse_macos_system_profiler_json(json_str: &str) -> Option<GpuInfo> {
    let parsed: SystemProfilerRoot = serde_json::from_str(json_str).ok()?;
    let entry = parsed.displays.into_iter().next()?;

    let name = entry
        .sppci_model
        .or(entry.name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;

    let vendor = entry.spdisplays_vendor.map(|raw| {
        raw.trim()
            .strip_prefix("sppci_vendor_")
            .unwrap_or(raw.trim())
            .to_string()
    });

    let cores = entry
        .sppci_cores
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok());

    Some(GpuInfo {
        kind: GpuDetectionKind::MacOsSystemProfiler,
        name,
        vendor,
        cores,
        utilization_pct: None,
        vram_used_mb: None,
        vram_total_mb: None,
        temperature_c: None,
        note: Some("Live GPU load unavailable: driver publishes no ioreg counters".to_string()),
    })
}

/// Live GPU counters published by the macOS GPU driver in the IORegistry.
#[derive(Debug, Clone, PartialEq)]
pub struct MacGpuLiveStats {
    /// `"Device Utilization %"` (0..=100); the busiest GPU on multi-GPU Intel Macs.
    pub utilization_pct: f32,
    /// `"In use system memory"` in bytes, summed across GPUs (absent on some drivers).
    pub in_use_memory_bytes: Option<u64>,
}

impl MacGpuLiveStats {
    /// Overwrites the live fields of `info`, leaving the cached model/vendor/cores untouched.
    fn apply_to(&self, info: &mut GpuInfo) {
        info.utilization_pct = Some(self.utilization_pct);
        info.vram_used_mb = self.in_use_memory_bytes.map(|b| b / (1024 * 1024));
        info.note = Some("live via ioreg IOAccelerator".to_string());
    }
}

/// Parses `ioreg -r -d 1 -w 0 -c IOAccelerator` output, which contains one line per GPU like:
/// `"PerformanceStatistics" = {"Device Utilization %"=37,"In use system memory"=1482457088,...}`
///
/// Returns `None` when no accelerator reports `"Device Utilization %"`.
pub fn parse_macos_ioreg_accelerator(text: &str) -> Option<MacGpuLiveStats> {
    let mut utilization: Option<f32> = None;
    let mut in_use_memory: Option<u64> = None;

    for line in text.lines() {
        if !line.contains("\"PerformanceStatistics\"") {
            continue;
        }
        if let Some(util) = ioreg_dict_number(line, "Device Utilization %") {
            let util = (util as f32).clamp(0.0, 100.0);
            utilization = Some(utilization.map_or(util, |prev| prev.max(util)));
        }
        if let Some(bytes) = ioreg_dict_number(line, "In use system memory") {
            in_use_memory = Some(in_use_memory.unwrap_or(0) + bytes);
        }
    }

    Some(MacGpuLiveStats {
        utilization_pct: utilization?,
        in_use_memory_bytes: in_use_memory,
    })
}

/// Extracts the unsigned integer after `"key"=` in a single-line ioreg dictionary.
///
/// The closing quote plus `=` is part of the needle, so `"In use system memory"` does not
/// match the neighbouring `"In use system memory (driver)"` key.
fn ioreg_dict_number(line: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"=");
    let rest = &line[line.find(&needle)? + needle.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_nvidia_smi_csv_row() {
        let csv = "NVIDIA GeForce RTX 4090, 67, 10240, 24564, 63\n";
        let gpu = parse_nvidia_smi_csv(csv).expect("should parse valid CSV");

        assert_eq!(gpu.kind, GpuDetectionKind::NvidiaSmi);
        assert_eq!(gpu.name, "NVIDIA GeForce RTX 4090");
        assert_eq!(gpu.vendor.as_deref(), Some("NVIDIA"));
        assert_eq!(gpu.utilization_pct, Some(67.0));
        assert_eq!(gpu.vram_used_mb, Some(10_240));
        assert_eq!(gpu.vram_total_mb, Some(24_564));
        assert_eq!(gpu.temperature_c, Some(63.0));
    }

    #[test]
    fn parses_multi_gpu_and_na_fields_from_nvidia_smi() {
        let csv = "\
            NVIDIA A100-SXM4-80GB, 40, 20000, 81920, 52\n\
            NVIDIA A100-SXM4-80GB, [N/A], 30000, 81920, 58\n";
        let gpu = parse_nvidia_smi_csv(csv).expect("should parse multi-GPU CSV");

        assert_eq!(gpu.name, "2x NVIDIA A100-SXM4-80GB");
        assert_eq!(gpu.utilization_pct, Some(40.0));
        assert_eq!(gpu.vram_used_mb, Some(50_000));
        assert_eq!(gpu.vram_total_mb, Some(163_840));
        assert_eq!(gpu.temperature_c, Some(58.0));
    }

    #[test]
    fn rejects_empty_or_malformed_nvidia_smi_output() {
        assert!(parse_nvidia_smi_csv("").is_none());
        assert!(parse_nvidia_smi_csv("not,enough,columns").is_none());
    }

    #[test]
    fn parses_apple_silicon_system_profiler_json() {
        let sample_json = r#"{
          "SPDisplaysDataType" : [
            {
              "_name" : "Apple M4",
              "spdisplays_mtlgpufamilysupport" : "spdisplays_metal4",
              "spdisplays_vendor" : "sppci_vendor_Apple",
              "sppci_bus" : "spdisplays_builtin",
              "sppci_cores" : "10",
              "sppci_device_type" : "spdisplays_gpu",
              "sppci_model" : "Apple M4"
            }
          ]
        }"#;

        let gpu = parse_macos_system_profiler_json(sample_json).expect("should parse Apple M4 GPU");
        assert_eq!(gpu.kind, GpuDetectionKind::MacOsSystemProfiler);
        assert_eq!(gpu.name, "Apple M4");
        assert_eq!(gpu.vendor.as_deref(), Some("Apple"));
        assert_eq!(gpu.cores, Some(10));
        assert!(gpu.utilization_pct.is_none());
        assert!(
            gpu.note
                .as_deref()
                .unwrap_or_default()
                .contains("unavailable")
        );
    }

    #[test]
    fn parses_apple_silicon_ioreg_performance_statistics() {
        let sample = r#"+-o AGXAcceleratorG16G  <class AGXAcceleratorG16G, id 0x1000003d8, registered, matched, active, busy 0 (7827 ms), retain 107>
    {
      "IOMatchedAtBoot" = Yes
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=7557398528,"Tiler Utilization %"=36,"Renderer Utilization %"=36,"Device Utilization %"=37,"In use system memory"=1482457088}
      "model" = "Apple M4"
    }
"#;
        let stats = parse_macos_ioreg_accelerator(sample).expect("should parse live GPU stats");
        assert_eq!(stats.utilization_pct, 37.0);
        assert_eq!(stats.in_use_memory_bytes, Some(1_482_457_088));

        let mut info = parse_macos_system_profiler_json(
            r#"{"SPDisplaysDataType":[{"sppci_model":"Apple M4","sppci_cores":"10"}]}"#,
        )
        .unwrap();
        stats.apply_to(&mut info);
        assert_eq!(info.name, "Apple M4");
        assert_eq!(info.cores, Some(10));
        assert_eq!(info.utilization_pct, Some(37.0));
        assert_eq!(info.vram_used_mb, Some(1_413));
        assert!(info.note.as_deref().unwrap_or_default().contains("ioreg"));
    }

    #[test]
    fn ioreg_takes_busiest_gpu_and_rejects_output_without_utilization() {
        let dual = "\
            \"PerformanceStatistics\" = {\"Device Utilization %\"=12,\"In use system memory\"=100}\n\
            \"PerformanceStatistics\" = {\"Device Utilization %\"=80,\"In use system memory\"=200}\n";
        let stats = parse_macos_ioreg_accelerator(dual).unwrap();
        assert_eq!(stats.utilization_pct, 80.0);
        assert_eq!(stats.in_use_memory_bytes, Some(300));

        assert!(parse_macos_ioreg_accelerator("").is_none());
        assert!(
            parse_macos_ioreg_accelerator("\"PerformanceStatistics\" = {\"recoveryCount\"=0}")
                .is_none()
        );
    }
}
