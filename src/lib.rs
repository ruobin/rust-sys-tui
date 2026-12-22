//! `sys_tui` — Beginner-friendly cross-platform terminal hardware dashboard (macOS & Linux).
//!
//! ### Suggested Reading Order for Learning Rust
//! 1. [`snapshot`] — Plain data structs + `serde::Serialize` (like Java `record`s / TS interfaces).
//! 2. [`mod@format`] — Pure functions (`u64 -> String`) and inline `#[cfg(test)]` unit tests.
//! 3. [`history`] — Fixed-capacity ring buffer wrapping `VecDeque<u64>` (`&self` vs `&mut self`).
//! 4. [`gpu`] — Cross-platform subprocess probing (`nvidia-smi` + macOS `system_profiler` / `ioreg`) with timeouts.
//! 5. [`collector`] — Stateful delta-rate collection (`Instant`, `/proc/diskstats`, `sysinfo`).
//! 6. [`power`] — A long-running child process read by a thread (`Arc<Mutex<_>>`, `Drop`); root-only `powermetrics`.
//! 7. [`app`] — UI state + keyboard reducer (`App::handle_key`).
//! 8. [`terminal`] — RAII terminal cleanup via `Drop` + panic hook (`try-with-resources` in Rust).
//! 9. [`ui`] — Pure immediate-mode `ratatui` rendering + headless `TestBackend` UI tests.

pub mod app;
pub mod cli;
pub mod collector;
pub mod format;
pub mod gpu;
pub mod history;
pub mod power;
pub mod snapshot;
pub mod terminal;
pub mod ui;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event};

use crate::{
    app::{App, AppAction},
    cli::Cli,
    collector::Collector,
    format::render_plain_snapshot,
    terminal::TerminalGuard,
};

const ONCE_WARMUP: Duration = Duration::from_millis(250);
/// How long to wait for a key while paused before redrawing anyway.
const PAUSED_POLL: Duration = Duration::from_millis(500);

/// Entrypoint dispatched by `src/main.rs`.
pub fn run(cli: Cli) -> Result<()> {
    // Non-interactive snapshot mode (`--once`, or `--json` which implies a single snapshot).
    if cli.once || cli.json {
        let snapshot = Collector::collect_once_with_warmup(ONCE_WARMUP)?;
        if cli.json {
            let json = serde_json::to_string_pretty(&snapshot)
                .context("failed to serialize hardware snapshot to JSON")?;
            println!("{json}");
        } else {
            print!("{}", render_plain_snapshot(&snapshot));
        }
        return Ok(());
    }

    run_interactive_tui(cli.interval_ms)
}

/// Runs the interactive full-screen Ratatui event loop until the user quits (`q` / `Esc` / `Ctrl+C`).
pub fn run_interactive_tui(initial_interval_ms: u64) -> Result<()> {
    // Capture a quick 200ms warmup sample before entering the alternate screen so the very first
    // frame already displays real CPU % and network/disk throughput instead of 0.0%. (Under
    // `sudo` on macOS the warmup also waits about a second for the first power reading.)
    let mut collector = Collector::new()?;
    collector.warm_up(Duration::from_millis(200));
    let initial_snapshot = collector.collect();

    let mut app = App::new(initial_snapshot, initial_interval_ms);

    // `guard` owns raw-mode and alternate-screen state; its `Drop` impl restores the terminal
    // automatically when `run_interactive_tui` exits via `Ok(())`, `?`, or panic!
    let mut guard = TerminalGuard::enter()?;
    let mut next_tick = Instant::now() + Duration::from_millis(app.interval_ms);

    while !app.should_quit {
        guard
            .terminal_mut()
            .draw(|frame| ui::render(frame, &app))
            .context("failed to draw TUI frame")?;

        // While paused there is no tick to wait for; any key or terminal resize still wakes us.
        let timeout = if app.paused {
            PAUSED_POLL
        } else {
            next_tick.saturating_duration_since(Instant::now())
        };
        if event::poll(timeout).context("failed to poll terminal input events")?
            && let Event::Key(key) = event::read().context("failed to read terminal event")?
        {
            match app.handle_key(key) {
                AppAction::Quit => break,
                AppAction::RefreshNow => {
                    app.apply_snapshot(collector.collect());
                    next_tick = Instant::now() + Duration::from_millis(app.interval_ms);
                }
                AppAction::IntervalChanged => {
                    next_tick = Instant::now() + Duration::from_millis(app.interval_ms);
                }
                // Resuming refreshes straight away instead of showing stale numbers for a tick.
                AppAction::PauseToggled => next_tick = Instant::now(),
                AppAction::None => {}
            }
        }

        if !app.paused && Instant::now() >= next_tick {
            app.apply_snapshot(collector.collect());
            next_tick = Instant::now() + Duration::from_millis(app.interval_ms);
        }
    }

    Ok(())
}
