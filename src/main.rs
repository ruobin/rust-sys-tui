//! Thin binary entrypoint for `systui`.
//!
//! Keeping `main.rs` tiny (parse CLI flags -> call `sys_tui::run`) is a standard Rust
//! idiom: it lets integration tests, benchmarks, and unit tests import everything from
//! the `sys_tui` library crate (`src/lib.rs`).

use anyhow::Result;
use clap::Parser;
use sys_tui::cli::Cli;

fn main() -> Result<()> {
    let cli = Cli::parse();
    sys_tui::run(cli)
}
