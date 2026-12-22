# `rust-sys-tui` (`systui`)

A clean, unprivileged terminal hardware monitor written in Rust for **macOS** (Apple Silicon / Intel) and **Linux VPS servers** (x86_64 / ARM64, headless or GPU-equipped).

Built both as a practical daily SSH/local dashboard and as **readable Rust study material** for experienced backend/full-stack engineers (Java, TypeScript, Python) learning Rust.

---

## What It Monitors (No `sudo` Required)

- **Host Summary**: hostname, OS + kernel version, CPU architecture, uptime, CPU model, physical/logical core counts.
- **CPU**: global CPU % gauge, 60-sample rolling sparkline, per-core load chips, and the 1 / 5 / 15-minute load average.
- **Memory & Swap**: RAM used / total / %, Swap used / total / %, and rolling RAM sparkline.
- **GPU (graceful across platforms)**:
  - Wherever live load is available it is drawn as a gauge with its own rolling sparkline, like CPU and RAM.
  - **Linux GPU server (`nvidia-smi`)**: live GPU load %, VRAM used/total, and temperature (guarded by a 400ms subprocess timeout so a hung driver never freezes the UI).
  - **macOS (`system_profiler` + `ioreg`)**: caches GPU model, vendor, and GPU core count once at startup, then reads live GPU load % and in-use GPU memory from the `IOAccelerator` registry entry each tick (~15ms, no `sudo`).
  - **Headless Linux VPS**: cleanly displays `No dedicated GPU detected` with zero per-tick overhead.
- **Network Traffic**: live aggregate external RX (download) & TX (upload) bytes/sec, cumulative totals, and top active interfaces sorted by live throughput.
- **Disk Capacity & Live Disk I/O**:
  - Mounted filesystems (`Mount`, `FS`, `Used / Total`, `Use%`), automatically filtering noisy `/System/Volumes/*` APFS helper mounts on macOS and `/snap/*` squashfs loop mounts on Ubuntu VPS hosts.
  - Unprivileged live **Read B/s** and **Write B/s**: reads `/proc/diskstats` whole-disk sector deltas on Linux and `IOKit` (`IOBlockStorageDriver`) counters on macOS, with per-process disk I/O fallback for restricted containers.
- **Top Processes**: two side-by-side tables, the busiest processes **by CPU** and **by memory** (PID, name, CPU % of one core, resident memory), re-read about once a second.
  - **macOS caveat**: without `sudo`, macOS only reports usage for *your own* processes. System daemons such as `WindowServer` cannot rank, so the panel shows how many it could not read (e.g. `203 need sudo to read`). Linux has no such restriction.

The layout adapts to the terminal: narrow windows drop secondary columns and header details instead of clipping them, short windows hide the process tables first, and anything under 70x18 gets a resize hint.

### Extra With `sudo` on macOS

Everything above works as a normal user. Running as root (`sudo ./target/release/systui`) adds what macOS reserves for it:

- **Power, Clock Speed & Thermal** (Apple Silicon, via `powermetrics`): estimated power draw of the chip and of its CPU, GPU, and Neural Engine parts with a rolling sparkline and peak, the average frequency and active share of each CPU cluster (efficiency / performance) and of the GPU, and the system's thermal pressure level (`Nominal`, `Moderate`, `Heavy`, ...).
  - Readings are averaged over one second, so startup waits about a second for the first one.
  - The power figures are Apple's estimates for the chip only: the display, SSD, and radios are not included.
- **Every process** in the Top Processes tables, including system daemons such as `WindowServer`.

`systui` starts `/usr/bin/powermetrics` as a child process and stops it on exit. Without root (and on Linux) none of this runs and the power row is simply absent.

---

## Quickstart

```bash
cd rust-sys-tui

# 1. Launch the interactive full-screen TUI (1000ms default tick)
cargo run

# 2. Fast 500ms refresh interval
cargo run -- --interval-ms 500

# 3. Single plain-text snapshot (250ms warmup for live rates) — great over SSH
cargo run -- --once

# 4. Single structured JSON snapshot — great for scripts or health checks
cargo run -- --once --json

# 5. Run unit tests (parsers, formatters, ring buffer, headless Ratatui UI rendering)
cargo test

# 6. macOS only: add power draw, clock speeds, thermal pressure, and all users' processes.
#    Build first, then run the binary as root (`sudo cargo run` would leave root-owned
#    files in target/ and break later builds).
cargo build --release
sudo ./target/release/systui
```

---

## CLI Flags

| Flag | Default | Description |
| :--- | :--- | :--- |
| *(none)* | — | Starts the interactive full-screen terminal dashboard |
| `--once` | `false` | Samples baseline + 250ms delta, prints a plain-text report (including the top 5 processes by CPU and by memory, and the power reading under `sudo` on macOS) to stdout, and exits |
| `--json` | `false` | Outputs the hardware snapshot as pretty-printed JSON, with the top 20 processes of each ranking (works with `--once`) |
| `--interval-ms <MS>` | `1000` | Interactive refresh interval in milliseconds (clamped to `250..=10000`) |
| `--help` / `--version` | — | Prints generated CLI help or package version |

---

## Interactive TUI Keybindings

| Key | Action |
| :--- | :--- |
| `q`, `Esc`, `Ctrl+C` | Quit cleanly and restore terminal state |
| `r` | Refresh hardware metrics immediately (works while paused) |
| `p` or `Space` | Pause / resume automatic refreshing, to read a spike or a process list in peace |
| `+` or `=` | Speed up refresh rate (`-250ms` interval, down to `250ms`) |
| `-` or `_` | Slow down refresh rate (`+250ms` interval, up to `10000ms`) |

---

## Building & Running on a Linux VPS

Rust compiles into a single self-contained native binary (no JVM, Node runtime, or Python virtualenv needed on the server).

### Option A: Build directly on the Linux VPS (simplest)

```bash
# 1. Install Rust toolchain once on the VPS (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# 2. From the project root, sync the folder (excluding local target/ build artifacts)
rsync -av --exclude target ./ user@your-vps:~/rust-sys-tui/

# 3. Build optimized release binary on the VPS
ssh user@your-vps 'cd ~/rust-sys-tui && cargo build --release'

# 4. Run quick snapshot over SSH or launch interactive TUI
ssh user@your-vps '~/rust-sys-tui/target/release/systui --once'
ssh -t user@your-vps '~/rust-sys-tui/target/release/systui'
```

*(Why `--release`? Rust's default `cargo build` optimizes for fast compilation with debug checks enabled; `cargo build --release` enables full LLVM optimizations and produces a small, near-zero-CPU binary at `target/release/systui`.)*

---

## Suggested Code Reading Order (For Learning Rust)

If you are coming from **Java / Spring Boot** or **TypeScript**, read the codebase in this order — each file introduces one or two core Rust ideas without magic:

1. [`src/snapshot.rs`](./src/snapshot.rs) — Plain data structs (`SystemSnapshot`, `GpuInfo`) + `#[derive(Serialize)]`. Think Java `record`s or TypeScript `interface` DTOs.
2. [`src/format.rs`](./src/format.rs) — Pure formatting functions (`u64 -> String`) and inline `#[cfg(test)]` unit tests.
3. [`src/history.rs`](./src/history.rs) — `RingHistory` wrapping `VecDeque<u64>`. Shows explicit mutation (`&mut self`) vs read-only borrowing (`&self`).
4. [`src/gpu.rs`](./src/gpu.rs) — Enums carrying state (`GpuProbe`), JSON parsing with `serde`, CSV parsing, and subprocess timeouts using OS threads.
5. [`src/collector.rs`](./src/collector.rs) — Stateful delta metrics using monotonic `Instant`, `/proc/diskstats` parsing on Linux, and `IOKit` via `sysinfo` on macOS.
6. [`src/power.rs`](./src/power.rs) — A long-running child process (`powermetrics`) read by a background thread: `Arc<Mutex<_>>` shared state and cleanup via `Drop`.
7. [`src/app.rs`](./src/app.rs) — UI state container and keyboard event reducer (`App::handle_key`).
8. [`src/terminal.rs`](./src/terminal.rs) — `TerminalGuard` implementing `Drop` (Rust's compiler-enforced `try-with-resources`) plus a panic hook.
9. [`src/ui.rs`](./src/ui.rs) — Pure immediate-mode `ratatui` layout rendering (`fn render(frame: &mut Frame, app: &App)`) and headless UI tests with `TestBackend`.
10. [`src/cli.rs`](./src/cli.rs), [`src/lib.rs`](./src/lib.rs), [`src/main.rs`](./src/main.rs) — `clap` derive CLI flags and the main event loop wiring everything together.

Next steps for deeper study:
- Architecture & OS telemetry trade-offs: [`docs/DESIGN.md`](./docs/DESIGN.md)
- Code walkthrough & Rust concepts + exercises: [`docs/IMPLEMENTATION_GUIDE.md`](./docs/IMPLEMENTATION_GUIDE.md)
