//! Application state and keyboard event reducer.
//!
//! Following the Elm / Redux / Immediate-Mode UI pattern:
//! - [`Collector`](crate::collector::Collector) produces an immutable [`SystemSnapshot`].
//! - [`App`] owns the latest snapshot, rolling sparkline histories, and UI settings (`interval_ms`).
//! - [`ui::render`](crate::ui::render) borrows `&App` immutably to paint each terminal frame.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::history::RingHistory;
use crate::snapshot::SystemSnapshot;

/// Default number of historical samples kept for CPU and RAM sparklines.
pub const HISTORY_CAPACITY: usize = 60;
pub const MIN_INTERVAL_MS: u64 = 250;
pub const MAX_INTERVAL_MS: u64 = 10_000;
pub const INTERVAL_STEP_MS: u64 = 250;

/// Side-effect instruction returned by [`App::handle_key`] to the outer event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// No immediate side-effect needed.
    None,
    /// User asked to trigger an immediate hardware refresh (`r`).
    RefreshNow,
    /// Tick interval changed (`+` / `-`).
    IntervalChanged,
    /// User asked to exit (`q`, `Esc`, or `Ctrl+C`).
    Quit,
}

/// Complete UI state for the terminal dashboard.
#[derive(Debug, Clone)]
pub struct App {
    pub snapshot: SystemSnapshot,
    pub cpu_history: RingHistory,
    pub mem_history: RingHistory,
    pub interval_ms: u64,
    pub should_quit: bool,
    pub tick_count: u64,
}

impl App {
    /// Creates a new [`App`] seeded with an initial hardware snapshot.
    pub fn new(initial_snapshot: SystemSnapshot, interval_ms: u64) -> Self {
        let clamped_interval = interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        let mut cpu_history = RingHistory::new(HISTORY_CAPACITY);
        let mut mem_history = RingHistory::new(HISTORY_CAPACITY);

        cpu_history.push(initial_snapshot.cpu.global_usage_pct.round() as u64);
        mem_history.push(initial_snapshot.memory.ram_usage_pct.round() as u64);

        Self {
            snapshot: initial_snapshot,
            cpu_history,
            mem_history,
            interval_ms: clamped_interval,
            should_quit: false,
            tick_count: 1,
        }
    }

    /// Incorporates a newly collected hardware snapshot and appends to rolling sparklines.
    pub fn apply_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.cpu_history
            .push(snapshot.cpu.global_usage_pct.round().clamp(0.0, 100.0) as u64);
        self.mem_history
            .push(snapshot.memory.ram_usage_pct.round().clamp(0.0, 100.0) as u64);
        self.snapshot = snapshot;
        self.tick_count = self.tick_count.saturating_add(1);
    }

    /// Processes a single terminal key event and returns what the event loop should do next.
    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        // Ignore key-release events on terminals supporting the Kitty keyboard protocol.
        if key.kind == KeyEventKind::Release {
            return AppAction::None;
        }

        // Ctrl+C quits cleanly just like `q` / `Esc`.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return AppAction::Quit;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                self.should_quit = true;
                AppAction::Quit
            }
            KeyCode::Char('r') | KeyCode::Char('R') => AppAction::RefreshNow,
            // `+` or `=` speeds up polling (smaller interval_ms).
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.interval_ms = self
                    .interval_ms
                    .saturating_sub(INTERVAL_STEP_MS)
                    .max(MIN_INTERVAL_MS);
                AppAction::IntervalChanged
            }
            // `-` or `_` slows down polling (larger interval_ms).
            KeyCode::Char('-') | KeyCode::Char('_') => {
                self.interval_ms = self
                    .interval_ms
                    .saturating_add(INTERVAL_STEP_MS)
                    .min(MAX_INTERVAL_MS);
                AppAction::IntervalChanged
            }
            _ => AppAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{
        CpuMetrics, DiskMetrics, GpuInfo, HostSummary, MemoryMetrics, NetworkMetrics,
    };

    fn dummy_snapshot(cpu_pct: f32, ram_pct: f32) -> SystemSnapshot {
        SystemSnapshot {
            host: HostSummary {
                hostname: "test-host".into(),
                os_name: "Linux".into(),
                os_version: "24.04".into(),
                kernel_version: "6.8.0".into(),
                arch: "x86_64".into(),
                uptime_secs: 3600,
                cpu_model: "Test CPU".into(),
                logical_cores: 4,
                physical_cores: Some(4),
            },
            cpu: CpuMetrics {
                global_usage_pct: cpu_pct,
                per_core_usage_pct: vec![cpu_pct; 4],
            },
            memory: MemoryMetrics {
                ram_used_bytes: 4 * 1024 * 1024 * 1024,
                ram_total_bytes: 16 * 1024 * 1024 * 1024,
                ram_usage_pct: ram_pct,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                swap_usage_pct: 0.0,
            },
            gpu: GpuInfo::none_detected(),
            sample_interval_ms: 1000,
            network: NetworkMetrics {
                total_rx_bytes_per_sec: 0.0,
                total_tx_bytes_per_sec: 0.0,
                total_rx_bytes: 0,
                total_tx_bytes: 0,
                interfaces: vec![],
            },
            disks: DiskMetrics {
                read_bytes_per_sec: 0.0,
                write_bytes_per_sec: 0.0,
                total_read_bytes: 0,
                total_write_bytes: 0,
                io_source: "/proc/diskstats".into(),
                mounts: vec![],
            },
        }
    }

    #[test]
    fn keybindings_adjust_interval_and_quit() {
        let mut app = App::new(dummy_snapshot(20.0, 25.0), 1000);
        assert_eq!(app.interval_ms, 1000);

        // `+` speeds up refresh (1000ms -> 750ms)
        let act = app.handle_key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::NONE));
        assert_eq!(act, AppAction::IntervalChanged);
        assert_eq!(app.interval_ms, 750);

        // `-` slows down refresh (750ms -> 1000ms)
        let act = app.handle_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE));
        assert_eq!(act, AppAction::IntervalChanged);
        assert_eq!(app.interval_ms, 1000);

        // `r` requests immediate refresh
        let act = app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(act, AppAction::RefreshNow);

        // `q` sets should_quit
        let act = app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(act, AppAction::Quit);
        assert!(app.should_quit);
    }
}
