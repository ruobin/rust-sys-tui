//! Command-line argument parsing via `clap` derive macros.
//!
//! Compare `#[derive(Parser)]` with Spring Boot's `@ConfigurationProperties` or Python's
//! `argparse`: at compile time, Rust generates argument parsing, `--help`, `--version`,
//! and type validation directly from struct fields and doc comments.

use clap::Parser;

/// Beginner-friendly cross-platform terminal hardware dashboard (macOS & Linux).
#[derive(Debug, Clone, Parser)]
#[command(name = "systui", version, about)]
pub struct Cli {
    /// Collect a single hardware snapshot (~250ms warmup for live rates), print to stdout, and exit.
    #[arg(long)]
    pub once: bool,

    /// Output the hardware snapshot as pretty-printed JSON (designed for `--once --json`).
    #[arg(long)]
    pub json: bool,

    /// Refresh interval in milliseconds for the interactive TUI (clamped to 250..=10000).
    #[arg(long, default_value_t = 1000)]
    pub interval_ms: u64,
}
