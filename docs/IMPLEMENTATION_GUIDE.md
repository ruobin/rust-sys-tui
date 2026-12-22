# Implementation Guide — Learning Rust Through `systui`

This guide walks through the actual code in `rust-sys-tui` for an experienced software engineer coming from **Java / Spring Boot**, **TypeScript**, or **Python**.

Instead of abstract textbook rules, every section points to real lines in `src/` and explains *why* the Rust code is written that way.

---

## 1. Project Structure: `src/lib.rs` + Thin `src/main.rs`

Look at `Cargo.toml`:

```toml
[lib]
name = "sys_tui"
path = "src/lib.rs"

[[bin]]
name = "systui"
path = "src/main.rs"
```

- `src/main.rs` is only 7 lines of code: it parses CLI flags (`Cli::parse()`) and calls `sys_tui::run(cli)`.
- All real modules (`app`, `cli`, `collector`, `format`, `gpu`, `history`, `power`, `snapshot`, `terminal`, `ui`) live inside the library crate `sys_tui` (`src/lib.rs`).

**Java / TS comparison**:
Think of `src/lib.rs` like your `index.ts` barrel file or core application package, and `src/main.rs` like a tiny `@SpringBootApplication` `main()` method. In Rust, integration tests under `tests/` and external benchmarks can only import types from a `[lib]` target — keeping `main.rs` thin makes the entire app importable and testable.

---

## 2. Ownership & Borrowing in One Picture: `&mut self` vs `&App`

If you remember only **one** Rust rule from this project, look at the method signatures across the three stages of our pipeline:

1. **Collecting hardware metrics mutates internal OS baselines** (`src/collector.rs`):
   ```rust
   pub fn collect(&mut self) -> SystemSnapshot
   ```
   - Takes `&mut self` (an **exclusive mutable borrow** of `Collector`).
   - Returns an **owned** `SystemSnapshot` value (ownership moves to the caller; no defensive deep-copy needed!).

2. **Updating application state mutates history ring buffers** (`src/app.rs`):
   ```rust
   pub fn apply_snapshot(&mut self, snapshot: SystemSnapshot)
   ```
   - Takes `&mut self` to push new points into `cpu_history`, `mem_history`, `gpu_history`, and `power_history`.
   - Takes `snapshot: SystemSnapshot` **by value** (consuming ownership and storing `self.snapshot = snapshot` in O(1) pointer moves — zero heap cloning).

3. **Rendering the TUI only reads state** (`src/ui.rs`):
   ```rust
   pub fn render(frame: &mut Frame, app: &App)
   ```
   - `frame` is `&mut Frame` because drawing writes characters into the terminal frame buffer.
   - `app` is `&App` (a **shared immutable borrow**). The compiler *guarantees* `ui::render` cannot mutate metrics, reset history, or trigger I/O refreshes mid-render.

**Java / TS comparison**:
In Java or TypeScript, passing `app` to `render(app)` passes a mutable object reference unless you wrap everything in `Collections.unmodifiableList(...)` or TypeScript `DeepReadonly<App>` (which is erased at runtime). In Rust, `&App` enforces deep read-only access at compile time with zero wrapper allocations.

---

## 3. RAII & `Drop` vs Java `try-with-resources` (`src/terminal.rs`)

Open [`src/terminal.rs`](../src/terminal.rs). When `systui` enters full-screen TUI mode, it tells the OS terminal driver:
1. `enable_raw_mode()` — deliver keystrokes byte-by-byte without waiting for `Enter`.
2. `EnterAlternateScreen` — switch to a clean scratch screen (like `vim` or `htop`).

In **Java**, you would implement `AutoCloseable`:
```java
// Java: caller MUST remember try (...)! If someone writes `new TerminalGuard()` without `try`, cleanup is skipped.
try (var guard = TerminalGuard.enter()) {
    runLoop(guard);
}
```

In **Rust**, we implement the `Drop` trait on `TerminalGuard`:
```rust
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        restore_terminal_best_effort();
    }
}
```

Now look at `run_interactive_tui` in [`src/lib.rs`](../src/lib.rs):
```rust
let mut guard = TerminalGuard::enter()?;
// ... event loop using `?` for error propagation ...
Ok(()) // <-- `guard` goes out of scope here; compiler automatically calls `guard.drop()`!
```

Every exit path — `break` on `'q'`, early `Err` returned by `?`, or stack unwinding during a panic — automatically invokes `Drop::drop`. Callers *cannot* forget to close it.

Why do we **also** call `install_panic_hook()`?
Because Rust prints a panic message *before* unwinding the stack! Without our panic hook, the panic message prints while raw mode is still active (causing ugly stair-stepped lines), and *then* `Drop` restores the terminal. Installing the panic hook restores normal line mode *before* the panic message prints.

---

## 4. Monotonic Clocks (`Instant`) & Saturating Unsigned Math (`src/collector.rs`)

Look at how [`Collector::collect`](../src/collector.rs) measures elapsed time and byte deltas:

```rust
let now = Instant::now();
let elapsed = now.saturating_duration_since(self.last_sample_at);
let elapsed_secs = elapsed.as_secs_f64().max(0.001);
```

And look at how byte rates are calculated:
```rust
curr_read.saturating_sub(prev_read) as f64 / elapsed_secs
```

Two practical Rust habits to notice here:
1. **`std::time::Instant` vs `SystemTime`**:
   - `Instant` is a monotonic stopwatch (like Java's `System.nanoTime()` or JS `performance.now()`). It never jumps backward if `ntpd` adjusts the wall clock.
2. **`saturating_sub` on `u64`**:
   - Hardware byte counters are unsigned 64-bit integers (`u64`).
   - In Rust debug builds, `a - b` **panics on underflow** if `b > a` (for example, if a network interface resets or wraps around).
   - `curr.saturating_sub(prev)` clamps to `0` instead of panicking or wrapping to `18_446_744_073_709_551_615`! Whenever you subtract unsigned counters or durations in Rust systems code, reach for `.saturating_sub(...)`.

---

## 5. Fixed-Capacity Ring Buffers with `VecDeque<u64>` (`src/history.rs`)

Open [`src/history.rs`](../src/history.rs):

```rust
pub struct RingHistory {
    samples: VecDeque<u64>,
    capacity: usize,
}

pub fn push(&mut self, value: u64) {
    if self.samples.len() == self.capacity {
        self.samples.pop_front();
    }
    self.samples.push_back(value);
}
```

- `Vec<T>` in Rust (like Java `ArrayList<T>`) is fast at the back (`push`/`pop` are O(1)), but removing element `0` (`vec.remove(0)`) shifts every element left in O(N).
- `VecDeque<T>` (like Java `ArrayDeque<T>`) is a circular buffer: `pop_front()` and `push_back()` are both O(1) with zero reallocations once `with_capacity(60)` warms up.
- Notice `to_vec(&self) -> Vec<u64>`: because a circular buffer wraps around the end of its backing array, its data lives in *two* contiguous slices (`as_slices()`). Ratatui's `Sparkline::data(&[u64])` expects a single contiguous slice `&[u64]`, so copying 60 `u64`s (480 bytes) per frame gives `Sparkline` a clean slice cleanly and cheaply.

---

## 6. Algebraic Data Types (Enums With Data) & `Result` + `?` (`src/gpu.rs`)

In Java (pre-sealed classes), enums are fixed singletons, while in TypeScript we love discriminated unions:
```ts
type GpuProbe =
  | { kind: "nvidia_live"; lastInfo: GpuInfo }
  | { kind: "macos_live"; lastInfo: GpuInfo }
  | { kind: "cached"; info: GpuInfo };
```

Rust `enum`s give you TypeScript's discriminated unions compiled into a flat, zero-pointer-chase stack value (`src/gpu.rs`):

```rust
pub enum GpuProbe {
    NvidiaLive { last_info: GpuInfo },
    MacOsLive { last_info: GpuInfo },
    Cached(GpuInfo),
}
```

When you `match self` in `GpuProbe::sample(&mut self)`, the compiler enforces exhaustiveness: you cannot access `last_info` without matching `NvidiaLive`, and if you add another variant later (say `AmdRocm`), the compiler flags every `match` block you need to update.

Also notice `?` on both `Option<T>` and `Result<T, E>`:
- In `parse_macos_system_profiler_json(...) -> Option<GpuInfo>`, writing `.ok()?` or `.next()?` returns `None` early if JSON is empty or malformed — like TypeScript's optional chaining `?.`, except it exits the enclosing function cleanly.
- In `Collector::new() -> anyhow::Result<Self>`, writing `.context("failed to initialize sysinfo::System")?` attaches human-readable context (similar to wrapping a Java exception with `new RuntimeException("...", cause)`) and returns `Err` immediately on failure.

---

## 7. Headless UI Testing With `ratatui::backend::TestBackend` (`src/ui.rs`)

Most engineers assume terminal UIs can only be tested manually by eyeballing a terminal window. Open the bottom of [`src/ui.rs`](../src/ui.rs) (`mod tests`):

```rust
/// Draws `app` into an in-memory terminal and returns the screen as lines of text.
fn draw(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("TestBackend");
    terminal.draw(|frame| render(frame, app)).expect("render succeeds");
    // ...copy every cell of `terminal.backend().buffer()` into a String...
}

let app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
let screen = draw(&app, 120, 32);
assert!(screen.contains("Global CPU: 37.5%"));
```

Why this works so cleanly:
- `Terminal<B>` is generic over any type `B` implementing Ratatui's `Backend` trait (Rust's version of a Java `interface`, monomorphized at compile time for zero virtual-dispatch overhead).
- In production (`src/terminal.rs`), `B` is `CrosstermBackend<Stdout>`.
- In unit tests (`src/ui.rs`), `B` is `TestBackend` — an in-memory 2D cell grid of whatever size the test asks for!
- Our tests render Linux headless VPS, NVIDIA GPU, and Apple Silicon M4 snapshots into `TestBackend` in < 2 milliseconds during `cargo test`, verifying gauges, rates, process rankings, and GPU fallback messages without touching a real TTY.
- Because the size is just a parameter, the same helper tests the *responsive* behaviour: one test draws at `80x24` and asserts that optional columns were dropped rather than clipped, another draws at `69x18` and expects the "Terminal too small" hint.
- All test modules share one fixture, `SystemSnapshot::sample()` (`src/snapshot.rs`, compiled only under `#[cfg(test)]`), and tweak it with struct-update syntax: `SystemSnapshot { gpu, ..SystemSnapshot::sample() }`.

---

## 8. Threads, `Arc<Mutex<T>>`, and a Second `Drop` (`src/power.rs`)

Under `sudo` on macOS, `systui` keeps a `powermetrics` child process running and reads its output on a background thread. It is the only place in the project where two threads share data, which makes it a compact tour of Rust's concurrency rules.

```rust
pub struct PowerProbe {
    child: Child,
    latest: Arc<Mutex<LatestReading>>, // Option<(Instant, PowerMetrics)>
}

let latest = Arc::new(Mutex::new(None));
let slot = Arc::clone(&latest);
thread::spawn(move || read_powermetrics_stream(stdout, &slot));
```

- **`Arc<T>`** ("atomically reference-counted") is shared ownership: `Arc::clone` copies a pointer and bumps a counter, and the value is freed when the last clone is dropped. Neither the probe nor the thread "owns" the slot more than the other, which is exactly the situation plain ownership cannot express.
- **`Mutex<T>` wraps the data, not a code block.** In Java you write `synchronized (lock) { ... }` and must remember which lock guards which field. In Rust the only way to reach the `Option` inside is `latest.lock()`, which returns a guard; the lock is released when the guard goes out of scope. Forgetting to lock is a compile error, not a race.
- **`move ||`** transfers `stdout` and `slot` into the closure, because the thread may outlive the function that spawned it. The compiler rejects the closure if it merely borrowed them.
- **Why not a channel?** `std::sync::mpsc` is usually the first thing to reach for, but a channel is a queue. The dashboard only ever wants the newest reading, and while it is paused nobody would be receiving. A slot that the writer overwrites has the right shape.
- **`Drop` again.** `impl Drop for PowerProbe` kills and reaps the child, the same RAII idea as `TerminalGuard` in section 3, applied to a process instead of terminal modes.

The tests at the bottom of the file show how to test this without root or macOS: `PowerProbe::spawn` accepts any `Command`, so the tests hand it `sh -c "echo 'CPU Power: 180 mW'; ..."` and exercise the real pipe, thread, and mutex. The parser itself (`apply_powermetrics_line`) is a pure function tested against a pasted sample, like the `nvidia-smi` and `ioreg` parsers in `src/gpu.rs`.

---

## 9. Three Small Exercises to Try Yourself

Once you have read through `src/`, try these three self-contained exercises (15–25 minutes each) to practice writing Rust and interacting with the borrow checker.

Each one has a close relative already in the codebase that you can read as a worked example:

| To learn how to... | Read the existing feature | Start at |
| :--- | :--- | :--- |
| add UI state and a key binding | Pause / resume (`p` / `Space`) | `App::paused`, `AppAction::PauseToggled`, the `!app.paused` check in `run_interactive_tui` |
| add a field to the snapshot and show it everywhere | Load average | `LoadAverage` in `src/snapshot.rs`, then follow it into `collector.rs`, `format.rs`, `ui.rs` |
| collect, rank, and tabulate a list | Top processes | `rank_top_processes` in `src/collector.rs`, `render_process_table` in `src/ui.rs` |
| chart a quantity with no fixed ceiling | Chip power sparkline (root on macOS) | `App::power_history`, `render_power_panel` in `src/ui.rs` |

### Exercise 1: Add a Help Overlay (`?`)
- **Goal**: Pressing `?` shows a centered box listing every key binding on top of the dashboard; pressing `?` or `Esc` closes it (so `Esc` must only quit when the overlay is closed).
- **Files to touch**:
  1. `src/app.rs`: Add `pub show_help: bool` to `App`. In `App::handle_key`, toggle it on `KeyCode::Char('?')`, and make `KeyCode::Esc` close the overlay instead of quitting when it is open.
  2. `src/ui.rs`: At the end of `render`, when `app.show_help` is set, compute a centered `Rect`, render `ratatui::widgets::Clear` into it (to erase the dashboard underneath), then a bordered `Paragraph`.
- **Verify**: Add a unit test in `src/app.rs` (`Esc` closes before it quits) and one in `src/ui.rs` using the `draw` helper, then run `cargo test`.

### Exercise 2: Add CPU Temperature
- **Goal**: Show the hottest sensor reading (`Temp: 54°C`) in the CPU panel title and in `--once` output, and nothing at all on hosts without sensors (most VPS instances).
- **Files to touch**:
  1. `src/snapshot.rs`: Add `pub temperature_c: Option<f32>` to `CpuMetrics`.
  2. `src/collector.rs`: Keep a `sysinfo::Components` in `Collector` (`Components::new_with_refreshed_list()` returns a `Result`; store `.ok()` so a host without sensors still starts). Each tick call `refresh(false)`, then fold `component.temperature()` (an `Option<f32>`) over all components with `f32::max`.
  3. `src/format.rs` & `src/ui.rs`: Render it where the load average is rendered (and update `SystemSnapshot::sample()` — follow the compiler errors; Rust's struct exhaustiveness errors will guide you to every spot!).
- **Verify**: `cargo test && cargo run -- --once`.

### Exercise 3: Add a Network Throughput Sparkline
- **Goal**: Chart download speed over the last 60 ticks inside the Network panel, the way CPU and GPU load are charted.
- **Files to touch**:
  1. `src/app.rs`: Add `pub rx_history: RingHistory` and push `snapshot.network.total_rx_bytes_per_sec as u64` in both `App::new` and `App::apply_snapshot`.
  2. `src/ui.rs`: In `render_network_panel`, add a `Constraint::Length(2)` chunk and render a `Sparkline` into it. Leave out `.max(...)`: unlike a percentage, throughput has no fixed ceiling, and `Sparkline` scales to the largest sample by default.
  3. `src/ui.rs`: The panel is now two lines taller, so raise `BodyHeights::IO_CHROME` to match and let the `body_heights_always_fill_the_body_and_respect_minimums` test tell you whether an 80x24 terminal still fits everything.
- **Verify**: `cargo test && cargo run`.

