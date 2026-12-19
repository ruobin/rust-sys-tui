//! Safe terminal lifecycle management using Rust RAII (`Drop`) and a panic hook.
//!
//! ### Why this matters in TUI apps
//! Entering a full-screen TUI switches your terminal into **raw mode** (disabling line
//! buffering, echo, and `Ctrl+C` signal generation) and switches to the **alternate screen**.
//! If an app exits early via `?` or panics without undoing both settings, your shell prompt
//! becomes invisible or stair-stepped until you type `reset` blindly.
//!
//! In Java, you would use `try (var term = new TerminalGuard()) { ... }` (`AutoCloseable`).
//! In Rust, implementing [`Drop`] attaches cleanup directly to the value's lexical lifetime —
//! callers cannot forget `try-with-resources` because the compiler inserts `drop()` automatically
//! on every normal return, early `?` error return, and stack unwind!

use std::io::{self, Stdout};
use std::panic;

use anyhow::{Context, Result};
use crossterm::{
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};

/// RAII wrapper around `ratatui::Terminal` that guarantees raw-mode and alternate-screen cleanup.
///
/// (Note: Ratatui 0.30 also offers `ratatui::init()` / `ratatui::restore()`, which use this
/// exact pattern under the hood. We write `TerminalGuard` explicitly here so the `Drop`
/// lifecycle is transparent and easy to study.)
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    /// Installs the panic hook, enables raw mode, enters the alternate screen, and hides the cursor.
    pub fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode().context("failed to enable terminal raw mode")?;

        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            // If entering the alternate screen fails, undo raw mode immediately.
            let _ = disable_raw_mode();
            return Err(err).context("failed to enter alternate screen");
        }

        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                restore_terminal_best_effort();
                Err(err).context("failed to initialize Ratatui terminal")
            }
        }
    }

    /// Borrows the inner Ratatui [`Terminal`] mutably for `terminal.draw(...)`.
    pub fn terminal_mut(&mut self) -> &mut Terminal<CrosstermBackend<Stdout>> {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        restore_terminal_best_effort();
    }
}

/// Installs a panic hook that restores terminal raw-mode / alternate-screen *before*
/// printing the panic message, so backtraces print cleanly on normal terminal lines.
pub fn install_panic_hook() {
    static HOOK_ONCE: std::sync::Once = std::sync::Once::new();
    HOOK_ONCE.call_once(|| {
        let default_hook = panic::take_hook();
        panic::set_hook(Box::new(move |panic_info| {
            restore_terminal_best_effort();
            default_hook(panic_info);
        }));
    });
}

/// Best-effort terminal cleanup (safe to call multiple times).
pub fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}
