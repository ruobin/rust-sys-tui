# Architecture & Cross-Platform Design (`systui`)

This document explains how `systui` is structured, how an immediate-mode Terminal UI loop works, and how we collect hardware metrics cleanly across **macOS** and **Linux VPS** hosts: unprivileged by default, with a few root-only extras on macOS.

---

## 1. High-Level Architecture

`systui` uses a strict **one-way data flow** (very similar to React/Redux in TypeScript, or a clean Collector -> Model -> View pipeline):

```mermaid
flowchart LR
    OS["OS Kernel / Hardware\n(sysinfo, /proc/diskstats,\nIOKit, nvidia-smi, system_profiler,\npowermetrics as root)"]
    Collector["Collector (&mut self)\nsrc/collector.rs + src/gpu.rs\n+ src/power.rs"]
    Snapshot["SystemSnapshot (owned DTO)\nsrc/snapshot.rs"]
    App["App State (&mut self)\n+ RingHistory Sparklines\nsrc/app.rs + src/history.rs"]
    UI["Pure TUI Renderer (&App)\nsrc/ui.rs"]
    Once["Plain Text / JSON (--once)\nsrc/format.rs + serde_json"]

    OS --> Collector
    Collector -->|"collect()"| Snapshot
    Snapshot -->|"apply_snapshot()"| App
    Snapshot -->|"--once / --json"| Once
    App -->|"render(frame, &app)"| UI
```

ASCII view of the interactive loop (`src/lib.rs`):

```text
  +-------------------------------------------------------------------+
  |                        Event / Tick Loop                          |
  |                                                                   |
  |   1. ui::render(frame, &app)   <-- borrows &App IMMUTABLY         |
  |          |                                                        |
  |   2. crossterm::event::poll(time_until_next_tick)                 |
  |          |-- Key 'q' / Esc --> break (Drop restores terminal!)    |
  |          |-- Key '+' / '-' --> adjust app.interval_ms             |
  |          |-- Key 'p' / Space --> toggle app.paused (ticks skipped)|
  |          |-- Key 'r' or tick expired:                             |
  |                 snap = collector.collect()   (&mut collector)     |
  |                 app.apply_snapshot(snap)     (&mut app)           |
  +-------------------------------------------------------------------+
```

### Why Immediate-Mode TUI (`ratatui`)?

In older GUI toolkits (Java Swing, browser DOM), widgets hold their own state (`cpuLabel.setText("42%")`) — called **retained mode**.

`ratatui` uses **immediate mode**:
1. On every tick (default once per second) or key press, `ui::render(frame, &app)` describes the *entire* screen from scratch into an in-memory character grid (`Buffer`).
2. `ratatui` diffs the new `Buffer` against the previous frame's `Buffer` and emits minimal ANSI escape codes to `stdout` for only the cells that changed.
3. Because `ui::render` takes `&App` (a read-only reference), rendering has **zero side effects** and can be unit-tested against `ratatui::backend::TestBackend` without a real terminal.

---

## 2. Why Delta Metrics Need Two Samples (`--once` Warmup)

Counters exposed by operating systems for CPU, network, and disk I/O are **cumulative totals since boot**:
- CPU: cumulative clock ticks spent in `user`, `system`, `idle`, `iowait`.
- Network: cumulative bytes received (`total_rx`) and transmitted (`total_tx`).
- Disk I/O: cumulative 512-byte sectors read/written (Linux) or cumulative driver bytes read/written (macOS).

A single read at `t = 0` only tells you "this server has received 250 GB since it booted 10 days ago" — it cannot tell you current `KB/s` or current `CPU %`.

Therefore:
- **In `--once` mode**: `Collector::collect_once_with_warmup(250ms)` captures baseline counters at `t = 0`, sleeps `250ms`, captures counters at `t = 250ms`, and divides deltas by exact `Instant::elapsed()` seconds.
- **In interactive TUI mode**: `run_interactive_tui` does a `200ms` warmup before entering the alternate screen so Frame #1 already shows real CPU % and live network/disk throughput instead of `0.0%`.
- **As root on macOS**: both modes go through `Collector::warm_up`, which also waits (up to 2.5s) for the first `powermetrics` reading. That reading is itself an average over one second, so startup is about a second slower. See Deep Dive D.

---

## 3. Cross-Platform Telemetry Design & Trade-Offs

A key design constraint is **zero root/`sudo` requirement** so `systui` is safe to run as an unprivileged user on production VPS hosts and personal Macs. Root is never needed; on macOS it is *rewarded* with the two things Apple reserves for it (the last table row, and other users' processes).

| Subsystem | Linux VPS Strategy | macOS Strategy | Trade-Offs & Edge Cases Handled |
| :--- | :--- | :--- | :--- |
| **CPU & RAM/Swap** | `sysinfo::System` (`/proc/stat`, `/proc/meminfo`) | `sysinfo::System` (`host_processor_info`, `vm_statistics64`) | Cross-platform and fast (< 1ms per refresh). Load average comes from `System::load_average()` (`/proc/loadavg`, `getloadavg`). |
| **Top Processes** | `sysinfo` process table (`/proc/<pid>/stat`), threads excluded | `sysinfo` process table (`proc_pidinfo`) | Re-read at most ~once a second. macOS withholds other users' processes from unprivileged callers. See Deep Dive C. |
| **Network RX/TX** | `sysinfo::Networks` (`/sys/class/net/*`) | `sysinfo::Networks` (`getifaddrs` `if_data`) | Excludes loopback (`lo`, `lo0`) and dormant 0-byte virtual interfaces (`anpi*`, `gif*`, idle `utun*`) so active NICs (`eth0`, `en0`, `en1`) stay at the top. |
| **Disk Capacity** | `sysinfo::Disks` (`statvfs`) | `sysinfo::Disks` (`getfsstat`) | Skips Ubuntu `/snap/*` `squashfs` loop mounts and macOS `/System/Volumes/*` APFS helper mounts so `/` isn't duplicated 6–10 times. |
| **Disk Read/Write B/s** | Primary: `/proc/diskstats` whole-disk sector deltas (`512 B/sector`) | Primary: `IOKit` `IOBlockStorageDriver` via `sysinfo::Disks::usage()` | See detailed section below on partition & APFS container deduplication. Falls back to per-process `disk_usage()` in restricted containers. |
| **GPU Info** | `nvidia-smi` CSV query with 400ms timeout; clean `"No dedicated GPU detected"` if absent | `system_profiler SPDisplaysDataType -json` **cached once at startup**; live load % and in-use memory from `ioreg -r -d 1 -w 0 -c IOAccelerator` per tick (400ms timeout) | Avoids 120ms per-tick lag on macOS and prevents hung GPU drivers from freezing the TUI. |

| **Power, Clock Speed & Thermal** | Not collected | `/usr/bin/powermetrics --samplers cpu_power,gpu_power,thermal`, kept running as a child process; **root only** | Absent without root: the snapshot's `power` is `None` and the UI has no power row. See Deep Dive D. |

### Deep Dive A: Unprivileged Disk I/O Without Double-Counting

Disk throughput has two classic cross-platform traps that `src/collector.rs` explicitly solves:

1. **Linux `/proc/diskstats` partition trap**:
   `/proc/diskstats` lists *both* the whole block device (`vda`, `sda`, `nvme0n1`) *and* its child partitions (`vda1`, `sda1`, `nvme0n1p1`). Every write to `vda1` increments both `vda1` and `vda`. Summing every row doubles actual throughput.
   - **Our fix**: `is_whole_block_disk()` whitelists whole physical/virtual disks (`sd[a-z]+`, `vd[a-z]+`, `xvd[a-z]+`, `hd[a-z]+`, `nvme<N>n<M>`, `mmcblk<N>`) and skips partitions (`nvme0n1p1`, `vda1`) as well as virtual devices (`loop*`, `ram*`, `zram*`, `dm-*`).

2. **macOS APFS + IOKit shared-driver trap**:
   On Apple Silicon Macs, `getfsstat` returns `/` plus ~8 internal APFS volumes (`/System/Volumes/Data`, `/System/Volumes/VM`, `/System/Volumes/Preboot`, etc.) that all live on the **same physical NVMe controller (`disk0`)**. When querying IOKit's `IOBlockStorageDriver`, every one of those volumes walks up the IOKit parent tree to `disk0` and returns `disk0`'s cumulative bytes! Worse, if swap I/O happens during the few microseconds between querying `/` and querying `/System/Volumes/VM`, the two cumulative byte readings differ slightly, defeating exact-equality `HashSet` deduplication.
   - **Our fix**: `sum_deduped_sysinfo_disk_totals()` filters out `/System/Volumes/*` helper mounts *before* reading IOKit counters (so internal NVMe `/` is sampled once), and deduplicates any remaining external multi-partition mounts within a 16 MiB jitter window.

### Deep Dive B: How We Read macOS Live GPU % Without `sudo`

- On Linux NVIDIA hosts, NVIDIA's user-space management library (`NVML` / `nvidia-smi`) exposes live core utilization %, VRAM used/total, and die temperature to unprivileged users.
- On Apple Silicon macOS, Apple does not expose live GPU utilization % through public unprivileged `sysctl` calls, and `powermetrics --samplers gpu_power` (what `asitop` shells out to) requires root.
- The GPU driver does, however, publish a `PerformanceStatistics` dictionary on its `IOAccelerator` IORegistry entry, readable by any user: `"Device Utilization %"` (the figure Activity Monitor's GPU History shows) and `"In use system memory"` (bytes of unified memory the GPU currently holds).
- `GpuProbe::detect()` runs `system_profiler SPDisplaysDataType -json` **once at startup** for the model (e.g., `Apple M4`), vendor (`Apple`), and core count (`10 GPU cores`), then probes `ioreg -r -d 1 -w 0 -c IOAccelerator`. If the driver reports utilization, the probe becomes `GpuProbe::MacOsLive` and re-runs only the ~15ms `ioreg` call each tick; otherwise it falls back to `GpuProbe::Cached` with a note that live load is unavailable.
- Apple Silicon has no separate VRAM pool, so `vram_total_mb` stays `None` on macOS and the UI labels the figure "GPU mem in use". Temperature is not published there either.

### Deep Dive C: The Process Table (Two Rankings, One Scan, and What macOS Hides)

- **Two rankings in the snapshot, no "sort by" state.** `ProcessSummary` carries `top_by_cpu` and `top_by_memory` (20 entries each). The alternative, a single list plus a sort key chosen in the UI, would make the collector depend on UI state or force the snapshot to carry every process. Two short lists keep `SystemSnapshot` a plain value, let the dashboard show both views side by side, and give `--json` consumers both answers.
- **CPU % is per core, like `top`.** A process keeping 2.5 cores busy reports `250.0`. It is a delta metric (CPU time used since the previous scan), so `Collector::new()` takes a baseline scan and `--once` relies on its 250ms warmup.
- **The scan is throttled.** Walking ~800 processes is the collector's most expensive step. `Collector::sample_processes` re-reads the table only when the last reading is older than `PROCESS_REFRESH_INTERVAL` (900ms) and otherwise returns the cached ranking, so a 250ms tick costs no more than it did before the panel existed. A ranking that reshuffles four times a second would be unreadable anyway.
- **Linux threads are excluded.** `sysinfo` can list every thread as a process-like entry. The kernel already rolls thread CPU time into the owning process, so `process_refresh_kind()` asks for `.without_tasks()` and the summary filters on `thread_kind().is_none()`.
- **macOS hides other users' processes.** `proc_pidinfo(PROC_PIDTASKINFO)` only succeeds for processes owned by the calling user (or for root), and `sysinfo` reports zeroes for the rest. `ps` and Activity Monitor get around this with privileged helpers. Rather than present an incomplete ranking as complete, the collector counts processes with zero resident memory on macOS as `unreadable_count`, and the panel title says e.g. `203 need sudo to read`. On Linux `/proc/<pid>/stat` is world-readable, zero memory is a legitimate reading for kernel threads, and the count stays `0`. It also stays `0` when `systui` itself is root (`running_as_root` checks the process's effective user ID), since nothing is withheld from root and telling it to use `sudo` would be wrong.

### Deep Dive D: Root-Only Power Telemetry From `powermetrics`

Power draw, per-cluster CPU frequency, GPU frequency, and thermal pressure are only available on macOS through `powermetrics`, and `powermetrics` exits immediately unless it is root. `src/power.rs` therefore only does anything under `sudo systui`, and four decisions shape it:

- **A long-running child, not a command per tick.** `ioreg` answers in ~15ms, so the GPU probe runs it afresh every tick. `powermetrics` *measures over an interval*: one reading takes as long as the interval (one second here). Running it per tick would block the collector, and with it the keyboard, for a second at a time. Instead `PowerProbe::start` launches it once with `--sample-rate 1000` and leaves it printing a sample per second into a pipe.
- **A reader thread and a "latest value" slot.** A background thread reads the pipe line by line and folds each line into a `PowerMetrics` behind an `Arc<Mutex<_>>`; `Collector::collect` copies the current value out on its own schedule. The slot holds only the latest reading. A channel would queue every sample, and while the dashboard is paused nothing would drain it.
- **A parser that needs no sample boundaries.** The text output is a stream of `Key: value` lines (`CPU Power: 180 mW`, `E-Cluster HW active frequency: 1162 MHz`, `Current pressure level: Nominal`) with no reliable end-of-sample marker. `apply_powermetrics_line` updates the one field a line names and nothing else, so section order and sample boundaries do not matter, and lines that a given chip or macOS release does not print just leave their field `None`. Because a sample arrives as a quick burst of lines, the one place that needs a *complete* sample (`wait_for_first_sample`, for `--once`) waits until the reading has been quiet for 40ms.
- **Cleanup and failure are both `Drop`-shaped.** `impl Drop for PowerProbe` kills and reaps the child, so quitting, an early `?` return, or a panic never leaves a root process sampling in the background. If the child dies on its own, the reader thread sees end-of-file and clears the slot, and a reading that stops changing for 3.5s is treated as stale; either way the power row disappears instead of showing frozen numbers.

The child is launched by absolute path (`/usr/bin/powermetrics`) rather than looked up on `PATH`, because whatever it resolves to runs as root. The reported watts are Apple's own estimates for the chip (CPU + GPU + Neural Engine), not a measurement of the whole machine.

---

## 4. Adaptive Layout

`ui::render` plans the screen by hand instead of handing a list of constraints to the layout solver, because "which panel shrinks first" should be a decision, not an emergent property:

- **Rows** (`BodyHeights::plan`): the CPU / memory row keeps at least 9 lines and the network / disk row at least 5. The process tables take whatever is left, and are hidden entirely when fewer than two processes would fit. Extra height goes to the process tables once the gauges reach 16 lines.
- **The power row** exists only when the snapshot carries a `powermetrics` reading, and comes in two forms: a pair of bordered panels (with a sparkline) on terminals of 30 lines or more, and a single unframed line below that. The one-line form is what lets an 80x24 terminal keep its process tables; the row is sized first and the other rows are planned exactly as they would be on a terminal that many lines shorter.
- **Columns**: each panel lists its content from most to least detailed and uses the first version that fits (`first_fitting`). Narrow tables drop cumulative totals and the filesystem type, the header drops the CPU model before the OS before the uptime, and per-core chips fall back to "hottest N of M" on many-core hosts.
- **Secondary figures** (load average, cumulative network and disk totals) live in right-aligned panel titles, which cost no rows and simply disappear when the border is too short for both titles.
- Below `70x18` the dashboard shows a resize hint instead of a layout too cramped to read.

Each rule is covered by a `TestBackend` test at a specific size (`80x24`, `69x18`), plus an exhaustive check that the row heights always add up to the available lines, with and without the power row.

---

## 5. Terminal Safety Guarantees

Full-screen terminal apps enable **raw mode** and the **alternate screen buffer**. If a program crashes without restoring them, your shell stops echoing typed characters and stops handling newline carriage returns.

`src/terminal.rs` defends against terminal corruption at two independent layers:
1. **RAII via `Drop` (`TerminalGuard`)**: Any normal return (`q` / `Esc`), early `?` error return, or unwinding panic automatically runs `TerminalGuard::drop()`, which calls `show_cursor()`, `disable_raw_mode()`, and `LeaveAlternateScreen`.
2. **Custom Panic Hook (`install_panic_hook`)**: Runs *before* Rust formats the panic message to `stderr`, restoring normal terminal line-wrapping first so any panic backtrace is readable instead of stair-stepped across the screen.
