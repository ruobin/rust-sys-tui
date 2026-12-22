//! Root-only power, clock-speed, and thermal telemetry from macOS `powermetrics`.
//!
//! Everything else in `systui` works unprivileged. Power draw is the exception: Apple only
//! exposes it through `powermetrics`, which refuses to run unless it is root. So this probe
//! exists only under `sudo systui` on macOS, and the dashboard simply has no power row
//! otherwise.
//!
//! ### Why a long-running child instead of one command per tick?
//! [`crate::gpu`] runs `ioreg` afresh on every tick because `ioreg` answers in ~15ms.
//! `powermetrics` is different: it *measures over an interval*, so a single reading takes as
//! long as the interval itself (one second here). Blocking the collector for a second per
//! tick would freeze the keyboard. Instead the tool is started once and left running:
//!
//! ```text
//! powermetrics ──stdout pipe──▶ reader thread ──▶ Arc<Mutex<latest reading>> ◀── Collector
//!   (prints a sample                (parses each line                          (copies it out
//!    every second)                   as it arrives)                             on its tick)
//! ```
//!
//! The shared slot holds only the **latest** reading. A channel would queue every sample, and
//! while the dashboard is paused nobody would be draining the queue.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::snapshot::{CpuClusterMetrics, PowerMetrics};

/// An absolute path, not a `PATH` lookup: this child runs as root.
const POWERMETRICS_PATH: &str = "/usr/bin/powermetrics";

/// The window each reading is averaged over, and so also how often a new one arrives.
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(1000);

/// A reading older than this means `powermetrics` died or hung, so it is no longer shown.
const STALE_AFTER: Duration = Duration::from_millis(3500);

/// `powermetrics` prints one sample as a burst of lines and then goes silent until the next.
/// Once the reading has not changed for this long, the burst is over and the sample complete.
const QUIET_PERIOD: Duration = Duration::from_millis(40);

/// The latest reading, and when the reader thread last changed it.
type LatestReading = Option<(Instant, PowerMetrics)>;

/// Handle to a running `powermetrics` child process and the reading its output is parsed into.
#[derive(Debug)]
pub struct PowerProbe {
    child: Child,
    latest: Arc<Mutex<LatestReading>>,
}

impl PowerProbe {
    /// Starts `powermetrics` in the background. Returns `None` if it cannot be launched.
    ///
    /// The caller is expected to be root on macOS; anywhere else the tool is missing or exits
    /// at once, and the probe just never produces a reading.
    pub fn start() -> Option<Self> {
        let mut command = Command::new(POWERMETRICS_PATH);
        command
            .args(["--samplers", "cpu_power,gpu_power,thermal"])
            .args(["--sample-rate", &SAMPLE_INTERVAL.as_millis().to_string()])
            // Line-buffered, so a line reaches the pipe when printed, not when 4 KB pile up.
            .args(["--buffer-size", "1"])
            // No periodic "average of the last 10 samples" block mixed into the stream.
            .args(["--poweravg", "0"]);
        Self::spawn(command)
    }

    /// Launches `command` and parses whatever it prints as `powermetrics` text output.
    fn spawn(mut command: Command) -> Option<Self> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;

        let latest = Arc::new(Mutex::new(None));
        // `Arc::clone` copies the pointer, not the data: the thread and the probe now share
        // one slot, and it is freed when the last of them lets go.
        let slot = Arc::clone(&latest);
        thread::spawn(move || read_powermetrics_stream(stdout, &slot));

        Some(Self { child, latest })
    }

    /// Returns the most recent reading, or `None` before the first one and after the child
    /// has stopped producing them.
    pub fn sample(&self) -> Option<PowerMetrics> {
        lock(&self.latest)
            .as_ref()
            .filter(|(changed_at, _)| changed_at.elapsed() <= STALE_AFTER)
            .map(|(_, metrics)| metrics.clone())
    }

    /// Blocks until the first complete reading has arrived, the child has exited, or `timeout`
    /// has passed, whichever comes first.
    ///
    /// The first reading takes a full [`SAMPLE_INTERVAL`]. Waiting for it at startup means
    /// `--once` can report it, and the dashboard does not grow a row a second after opening.
    pub fn wait_for_first_sample(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let complete = lock(&self.latest)
                .as_ref()
                .is_some_and(|(changed_at, _)| changed_at.elapsed() >= QUIET_PERIOD);
            // `try_wait` returning `Ok(None)` is the only answer that means "still running".
            let exited = !matches!(self.child.try_wait(), Ok(None));
            if complete || exited {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Stops `powermetrics` when the probe goes out of scope, so quitting `systui` (or a panic
/// unwinding through it) never leaves a root process sampling in the background.
impl Drop for PowerProbe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Reap the child so it does not linger as a zombie.
        let _ = self.child.wait();
    }
}

/// Locks the shared slot. A poisoned mutex (the other thread panicked while holding it) still
/// guards a perfectly usable `Option`, so the poison flag is ignored instead of propagated.
fn lock(latest: &Mutex<LatestReading>) -> MutexGuard<'_, LatestReading> {
    latest.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Body of the reader thread: folds each line of `stream` into the shared reading until the
/// stream ends (the child exited or was killed), then clears the reading.
fn read_powermetrics_stream(stream: impl Read, latest: &Mutex<LatestReading>) {
    // Only this thread ever writes, so it keeps its own copy and publishes it after a change.
    let mut metrics = PowerMetrics::default();

    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if apply_powermetrics_line(&mut metrics, &line) {
            *lock(latest) = Some((Instant::now(), metrics.clone()));
        }
    }

    *lock(latest) = None;
}

/// Parses a complete block of `powermetrics` text output (see [`apply_powermetrics_line`]).
pub fn parse_powermetrics_text(text: &str) -> PowerMetrics {
    let mut metrics = PowerMetrics::default();
    for line in text.lines() {
        apply_powermetrics_line(&mut metrics, line);
    }
    metrics
}

/// Updates `metrics` from one line of `powermetrics` text output, returning whether the line
/// held a figure we track.
///
/// The output is a stream of `Key: value` lines, for example on Apple Silicon:
/// ```text
/// E-Cluster HW active frequency: 1162 MHz
/// E-Cluster HW active residency:  37.23% (600 MHz: 5.5% 972 MHz:  53% ...)
/// CPU Power: 180 mW
/// Combined Power (CPU + GPU + ANE): 192 mW
/// GPU HW active frequency: 444 MHz
/// Current pressure level: Nominal
/// ```
/// Each recognized line overwrites its own field and nothing else. That makes the parser
/// indifferent to the order of sections and to where one sample ends and the next begins,
/// neither of which the format marks reliably.
pub fn apply_powermetrics_line(metrics: &mut PowerMetrics, line: &str) -> bool {
    // Split at the first colon only: residency lines carry more colons in their breakdown.
    let Some((key, value)) = line.split_once(':') else {
        return false;
    };
    let (key, value) = (key.trim(), value.trim());

    // `E-Cluster HW active frequency` -> cluster `E`, field `HW active frequency`.
    if let Some((cluster_name, field)) = key.split_once("-Cluster ") {
        let Some(number) = leading_number(value) else {
            return false;
        };
        let is_frequency = match field {
            "HW active frequency" => true,
            "HW active residency" => false,
            _ => return false,
        };
        let cluster = cluster_entry(&mut metrics.cpu_clusters, cluster_name);
        if is_frequency {
            cluster.frequency_mhz = Some(number);
        } else {
            cluster.active_residency_pct = Some(number);
        }
        return true;
    }

    let (field, parsed) = match key {
        "CPU Power" => (&mut metrics.cpu_power_mw, parse_power_mw(value)),
        "GPU Power" => (&mut metrics.gpu_power_mw, parse_power_mw(value)),
        "ANE Power" => (&mut metrics.ane_power_mw, parse_power_mw(value)),
        "GPU HW active frequency" => (&mut metrics.gpu_frequency_mhz, leading_number(value)),
        "GPU HW active residency" => (&mut metrics.gpu_active_residency_pct, leading_number(value)),
        "Current pressure level" => {
            if value.is_empty() {
                return false;
            }
            metrics.thermal_pressure = Some(value.to_string());
            return true;
        }
        _ if key.starts_with("Combined Power") => {
            (&mut metrics.combined_power_mw, parse_power_mw(value))
        }
        _ => return false,
    };

    match parsed {
        Some(number) => {
            *field = Some(number);
            true
        }
        None => false,
    }
}

/// Finds the cluster called `name`, appending an empty entry the first time it is seen.
fn cluster_entry<'a>(
    clusters: &'a mut Vec<CpuClusterMetrics>,
    name: &str,
) -> &'a mut CpuClusterMetrics {
    let index = match clusters.iter().position(|cluster| cluster.name == name) {
        Some(index) => index,
        None => {
            clusters.push(CpuClusterMetrics {
                name: name.to_string(),
                frequency_mhz: None,
                active_residency_pct: None,
            });
            clusters.len() - 1
        }
    };
    &mut clusters[index]
}

/// Splits `"37.23% (600 MHz: ...)"` into the number it starts with and the rest.
fn split_leading_number(value: &str) -> Option<(f32, &str)> {
    let end = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let number = value[..end].parse::<f32>().ok()?;
    Some((number, &value[end..]))
}

fn leading_number(value: &str) -> Option<f32> {
    split_leading_number(value).map(|(number, _)| number)
}

/// Parses `"180 mW"` into milliwatts. Watts (`"1.58W"`) are accepted too, in case a chip or
/// macOS release reports larger draws that way.
fn parse_power_mw(value: &str) -> Option<f32> {
    let (number, unit) = split_leading_number(value)?;
    match unit.trim() {
        "mW" => Some(number),
        "W" => Some(number * 1000.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two clusters, as printed by `powermetrics --samplers cpu_power,gpu_power,thermal`
    /// on Apple Silicon (per-core residency breakdowns shortened).
    const APPLE_SILICON_SAMPLE: &str = "\
Machine model: Mac16,10
OS version: 26B123

*** Sampled system activity (Wed Dec 23 01:40:02 2026 -0800) (1004.89ms elapsed) ***


**** Processor usage ****

E-Cluster HW active frequency: 1162 MHz
E-Cluster HW active residency:  37.23% (600 MHz: 5.5% 972 MHz:  53% 1332 MHz:  21% 2064 MHz:  12%)
E-Cluster idle residency:  62.77%
CPU 0 frequency: 1218 MHz
CPU 0 idle residency:  70.94%
CPU 0 active residency:  29.06% (600 MHz: 2.9% 972 MHz:  14% 1332 MHz: 6.4% 2064 MHz: 3.0%)
P-Cluster HW active frequency: 3204 MHz
P-Cluster HW active residency:   8.69% (1260 MHz: 1.2% 3204 MHz: 7.5%)
P-Cluster idle residency:  91.31%
CPU 6 frequency: 3180 MHz
CPU 6 idle residency:  93.10%
CPU 6 active residency:   6.90% (1260 MHz: 0.9% 3204 MHz: 6.0%)

CPU Power: 4100 mW
GPU Power: 612 mW
ANE Power: 0 mW
Combined Power (CPU + GPU + ANE): 4712 mW

**** GPU usage ****

GPU HW active frequency: 444 MHz
GPU HW active residency:   3.52% (444 MHz: 3.5% 612 MHz:   0% 808 MHz:   0%)
GPU SW requested state: (P1 : 100% P2 :   0%)
GPU idle residency:  96.48%
GPU Power: 612 mW

**** Thermal pressure ****

Current pressure level: Nominal
";

    #[test]
    fn parses_apple_silicon_power_frequency_and_thermal_lines() {
        let metrics = parse_powermetrics_text(APPLE_SILICON_SAMPLE);

        assert_eq!(metrics.cpu_power_mw, Some(4100.0));
        assert_eq!(metrics.gpu_power_mw, Some(612.0));
        assert_eq!(metrics.ane_power_mw, Some(0.0));
        assert_eq!(metrics.combined_power_mw, Some(4712.0));
        assert_eq!(metrics.total_power_mw(), Some(4712.0));

        // Per-core `CPU 0 ...` lines are not mistaken for clusters or for `CPU Power`.
        assert_eq!(
            metrics.cpu_clusters,
            vec![
                CpuClusterMetrics {
                    name: "E".into(),
                    frequency_mhz: Some(1162.0),
                    active_residency_pct: Some(37.23),
                },
                CpuClusterMetrics {
                    name: "P".into(),
                    frequency_mhz: Some(3204.0),
                    active_residency_pct: Some(8.69),
                },
            ]
        );

        assert_eq!(metrics.gpu_frequency_mhz, Some(444.0));
        assert_eq!(metrics.gpu_active_residency_pct, Some(3.52));
        assert_eq!(metrics.thermal_pressure.as_deref(), Some("Nominal"));
    }

    #[test]
    fn a_later_sample_overwrites_fields_without_duplicating_clusters() {
        let mut metrics = parse_powermetrics_text(APPLE_SILICON_SAMPLE);

        assert!(apply_powermetrics_line(
            &mut metrics,
            "E-Cluster HW active frequency: 2064 MHz"
        ));
        assert!(apply_powermetrics_line(
            &mut metrics,
            "Current pressure level: Heavy"
        ));

        assert_eq!(metrics.cpu_clusters.len(), 2);
        assert_eq!(metrics.cpu_clusters[0].frequency_mhz, Some(2064.0));
        // Fields the new lines did not mention keep their previous value.
        assert_eq!(metrics.cpu_clusters[0].active_residency_pct, Some(37.23));
        assert_eq!(metrics.thermal_pressure.as_deref(), Some("Heavy"));
    }

    #[test]
    fn ignores_lines_it_does_not_track_or_cannot_parse() {
        let mut metrics = PowerMetrics::default();

        for line in [
            "",
            "**** Processor usage ****",
            "powermetrics must be invoked as the superuser",
            "CPU 0 frequency: 1218 MHz",
            "E-Cluster idle residency:  62.77%",
            "CPU Power: unavailable",
            "GPU Power: 12 horsepower",
            "Current pressure level:",
        ] {
            assert!(!apply_powermetrics_line(&mut metrics, line), "{line:?}");
        }
        assert_eq!(metrics, PowerMetrics::default());
        assert_eq!(metrics.total_power_mw(), None);
    }

    #[test]
    fn power_values_accept_milliwatts_and_watts() {
        assert_eq!(parse_power_mw("180 mW"), Some(180.0));
        assert_eq!(parse_power_mw("1.58W"), Some(1580.0));
        assert_eq!(parse_power_mw("mW"), None);

        // Without a combined figure the total is the sum of the parts that were reported.
        let partial = PowerMetrics {
            cpu_power_mw: Some(900.0),
            gpu_power_mw: Some(100.0),
            ..PowerMetrics::default()
        };
        assert_eq!(partial.total_power_mw(), Some(1000.0));
    }

    /// Stands in for `powermetrics` with a shell script, so the pipe, the reader thread, and
    /// the shared slot are exercised for real (no root needed).
    fn probe_running(script: &str) -> PowerProbe {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        PowerProbe::spawn(command).expect("sh is available")
    }

    #[test]
    fn probe_reads_a_running_stream_and_forgets_it_when_the_child_exits() {
        // One sample, then the child stays alive (as `powermetrics` would between samples).
        // `exec` makes `sleep` replace the shell, so killing the child leaves no orphan.
        let mut probe = probe_running(
            "echo 'CPU Power: 180 mW'; echo 'Current pressure level: Nominal'; exec sleep 30",
        );
        assert_eq!(probe.sample(), None);

        probe.wait_for_first_sample(Duration::from_secs(5));
        let metrics = probe.sample().expect("a reading after the first sample");
        assert_eq!(metrics.cpu_power_mw, Some(180.0));
        assert_eq!(metrics.thermal_pressure.as_deref(), Some("Nominal"));

        // Dropping the probe must kill the 30-second sleep rather than wait for it.
        let dropped_at = Instant::now();
        drop(probe);
        assert!(dropped_at.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn probe_gives_up_quickly_on_a_child_that_exits_without_output() {
        // What a non-root `powermetrics` does: complain on stderr and exit.
        let mut probe = probe_running("echo 'must be invoked as the superuser' >&2; exit 1");

        let waited_from = Instant::now();
        probe.wait_for_first_sample(Duration::from_secs(5));
        assert!(waited_from.elapsed() < Duration::from_secs(4));
        assert_eq!(probe.sample(), None);
    }
}
