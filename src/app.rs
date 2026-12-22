//! Application state and keyboard event reducer.
//!
//! Following the Elm / Redux / Immediate-Mode UI pattern:
//! - [`Collector`](crate::collector::Collector) produces an immutable [`SystemSnapshot`].
//! - [`App`] owns the latest snapshot, rolling sparkline histories, and UI settings (`interval_ms`).
//! - [`ui::render`](crate::ui::render) borrows `&App` immutably to paint each terminal frame.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::history::RingHistory;
use crate::snapshot::SystemSnapshot;

/// Default number of historical samples kept for the CPU, RAM, GPU, and power sparklines.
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
    /// Automatic refreshing was paused or resumed (`p` / `Space`); see [`App::paused`].
    PauseToggled,
    /// User asked to exit (`q`, `Esc`, or `Ctrl+C`).
    Quit,
}

/// Complete UI state for the terminal dashboard.
#[derive(Debug, Clone)]
pub struct App {
    pub snapshot: SystemSnapshot,
    pub cpu_history: RingHistory,
    pub mem_history: RingHistory,
    /// Stays empty on hosts whose GPU reports no live load.
    pub gpu_history: RingHistory,
    /// Chip power draw in milliwatts; stays empty without a `powermetrics` reading.
    pub power_history: RingHistory,
    pub interval_ms: u64,
    /// While `true` the event loop skips timed refreshes, so the screen holds still for reading.
    pub paused: bool,
    pub should_quit: bool,
    pub tick_count: u64,
}

impl App {
    /// Creates a new [`App`] seeded with an initial hardware snapshot.
    pub fn new(initial_snapshot: SystemSnapshot, interval_ms: u64) -> Self {
        let clamped_interval = interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        let mut cpu_history = RingHistory::new(HISTORY_CAPACITY);
        let mut mem_history = RingHistory::new(HISTORY_CAPACITY);
        let mut gpu_history = RingHistory::new(HISTORY_CAPACITY);
        let mut power_history = RingHistory::new(HISTORY_CAPACITY);

        cpu_history.push(percent_sample(initial_snapshot.cpu.global_usage_pct));
        mem_history.push(percent_sample(initial_snapshot.memory.ram_usage_pct));
        if let Some(gpu_pct) = initial_snapshot.gpu.utilization_pct {
            gpu_history.push(percent_sample(gpu_pct));
        }
        if let Some(power_mw) = total_power_mw(&initial_snapshot) {
            power_history.push(power_mw);
        }

        Self {
            snapshot: initial_snapshot,
            cpu_history,
            mem_history,
            gpu_history,
            power_history,
            interval_ms: clamped_interval,
            paused: false,
            should_quit: false,
            tick_count: 1,
        }
    }

    /// Incorporates a newly collected hardware snapshot and appends to rolling sparklines.
    pub fn apply_snapshot(&mut self, snapshot: SystemSnapshot) {
        self.cpu_history
            .push(percent_sample(snapshot.cpu.global_usage_pct));
        self.mem_history
            .push(percent_sample(snapshot.memory.ram_usage_pct));
        if let Some(gpu_pct) = snapshot.gpu.utilization_pct {
            self.gpu_history.push(percent_sample(gpu_pct));
        }
        if let Some(power_mw) = total_power_mw(&snapshot) {
            self.power_history.push(power_mw);
        }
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
            KeyCode::Char('p') | KeyCode::Char('P') | KeyCode::Char(' ') => {
                self.paused = !self.paused;
                AppAction::PauseToggled
            }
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

/// Rounds a `0.0..=100.0` percentage to the whole number a sparkline bar is drawn from.
fn percent_sample(pct: f32) -> u64 {
    pct.round().clamp(0.0, 100.0) as u64
}

/// The chip's power draw in whole milliwatts, when the snapshot carries a power reading.
fn total_power_mw(snapshot: &SystemSnapshot) -> Option<u64> {
    let power_mw = snapshot.power.as_ref()?.total_power_mw()?;
    Some(power_mw.round().max(0.0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::PowerMetrics;

    fn dummy_snapshot(cpu_pct: f32, ram_pct: f32) -> SystemSnapshot {
        let mut snapshot = SystemSnapshot::sample();
        snapshot.cpu.global_usage_pct = cpu_pct;
        snapshot.memory.ram_usage_pct = ram_pct;
        snapshot
    }

    fn press(app: &mut App, code: KeyCode) -> AppAction {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn keybindings_adjust_interval_and_quit() {
        let mut app = App::new(dummy_snapshot(20.0, 25.0), 1000);
        assert_eq!(app.interval_ms, 1000);

        // `+` speeds up refresh (1000ms -> 750ms)
        assert_eq!(
            press(&mut app, KeyCode::Char('+')),
            AppAction::IntervalChanged
        );
        assert_eq!(app.interval_ms, 750);

        // `-` slows down refresh (750ms -> 1000ms)
        assert_eq!(
            press(&mut app, KeyCode::Char('-')),
            AppAction::IntervalChanged
        );
        assert_eq!(app.interval_ms, 1000);

        // `r` requests immediate refresh
        assert_eq!(press(&mut app, KeyCode::Char('r')), AppAction::RefreshNow);

        // `q` sets should_quit
        assert_eq!(press(&mut app, KeyCode::Char('q')), AppAction::Quit);
        assert!(app.should_quit);
    }

    #[test]
    fn p_and_space_toggle_pause() {
        let mut app = App::new(dummy_snapshot(20.0, 25.0), 1000);
        assert!(!app.paused);

        assert_eq!(press(&mut app, KeyCode::Char('p')), AppAction::PauseToggled);
        assert!(app.paused);

        assert_eq!(press(&mut app, KeyCode::Char(' ')), AppAction::PauseToggled);
        assert!(!app.paused);
    }

    #[test]
    fn histories_follow_snapshots_and_gpu_history_needs_live_load() {
        let mut app = App::new(dummy_snapshot(20.0, 25.0), 1000);
        assert_eq!(app.cpu_history.to_vec(), vec![20]);
        // The sample host has no GPU, so there is nothing to chart.
        assert!(app.gpu_history.is_empty());

        let mut with_gpu = dummy_snapshot(60.0, 30.0);
        with_gpu.gpu.utilization_pct = Some(41.6);
        app.apply_snapshot(with_gpu);

        assert_eq!(app.cpu_history.to_vec(), vec![20, 60]);
        assert_eq!(app.mem_history.to_vec(), vec![25, 30]);
        assert_eq!(app.gpu_history.to_vec(), vec![42]);
        assert_eq!(app.tick_count, 2);
    }

    #[test]
    fn power_history_records_milliwatts_only_while_powermetrics_reports() {
        let mut app = App::new(dummy_snapshot(20.0, 25.0), 1000);
        assert!(app.power_history.is_empty());

        let mut with_power = dummy_snapshot(20.0, 25.0);
        with_power.power = Some(PowerMetrics::sample());
        app.apply_snapshot(with_power);
        assert_eq!(app.power_history.to_vec(), vec![4712]);

        // A tick without a reading (the tool stopped) leaves the history as it was.
        app.apply_snapshot(dummy_snapshot(20.0, 25.0));
        assert_eq!(app.power_history.to_vec(), vec![4712]);
    }
}
