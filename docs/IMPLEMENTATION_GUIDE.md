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
- All real modules (`app`, `cli`, `collector`, `format`, `gpu`, `history`, `snapshot`, `terminal`, `ui`) live inside the library crate `sys_tui` (`src/lib.rs`).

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
   - Takes `&mut self` to push new points into `cpu_history` and `mem_history`.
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
let app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
let backend = TestBackend::new(120, 32);
let mut terminal = Terminal::new(backend).expect("TestBackend terminal");

terminal.draw(|frame| render(frame, &app)).expect("render succeeds");
```

Why this works so cleanly:
- `Terminal<B>` is generic over any type `B` implementing Ratatui's `Backend` trait (Rust's version of a Java `interface`, monomorphized at compile time for zero virtual-dispatch overhead).
- In production (`src/terminal.rs`), `B` is `CrosstermBackend<Stdout>`.
- In unit tests (`src/ui.rs`), `B` is `TestBackend` — an in-memory `120 x 32` 2D cell grid!
- Our tests render Linux headless VPS, NVIDIA GPU, and Apple Silicon M4 snapshots into `TestBackend` in < 2 milliseconds during `cargo test`, verifying gauges, rates, and GPU fallback messages without touching a real TTY.

---

## 8. Three Small Exercises to Try Yourself

Once you have read through `src/`, try these three self-contained exercises (15–25 minutes each) to practice writing Rust and interacting with the borrow checker:

### Exercise 1: Add a Pause / Resume Toggle (`p` / `Space`)
- **Goal**: Pressing `p` or `Space` freezes metric updates so you can inspect a spike in the sparkline, and shows `[PAUSED]` in the header bar.
- **Files to touch**:
  1. `src/app.rs`: Add `pub paused: bool` to `App` (initialized to `false`). Match `KeyCode::Char('p') | KeyCode::Char(' ')` in `App::handle_key` to toggle `self.paused = !self.paused`.
  2. `src/lib.rs`: In `run_interactive_tui`, only call `app.apply_snapshot(collector.collect())` on timer expiry when `!app.paused` (keep `r` working even while paused!).
  3. `src/ui.rs`: In `render_header` and `render_footer`, display a yellow `PAUSED` badge when `app.paused` is `true`.
- **Verify**: Add a unit test in `src/app.rs` and `src/ui.rs`, then run `cargo test`.

### Exercise 2: Add System Load Average (`1m / 5m / 15m`) to the Header
- **Goal**: Display Unix load averages (`Load: 2.15, 1.80, 1.42`) in the header bar and `--once` output.
- **Files to touch**:
  1. `src/snapshot.rs`: Add `pub load_avg: (f64, f64, f64)` to `HostSummary`.
  2. `src/collector.rs`: Call `sysinfo::System::load_average()` inside `Collector::collect()` (it returns `Result<LoadAvg, Error>`, so map `Ok(l) => (l.one, l.five, l.fifteen)` and fallback to `(0.0, 0.0, 0.0)`).
  3. `src/format.rs` & `src/ui.rs`: Render the 1/5/15-minute load averages in `render_plain_snapshot` and `render_header` (and update test helper structs — follow the compiler errors; Rust's struct exhaustiveness errors will guide you to every spot!).
- **Verify**: `cargo test && cargo run -- --once`.

### Exercise 3: Add a Top-5 CPU Processes Panel (Press `t` to Toggle)
- **Goal**: Add an optional process view showing PID, Process Name, CPU %, and Memory MB for the 5 busiest processes.
- **Files to touch**:
  1. `src/snapshot.rs`: Create `pub struct ProcessEntry { pub pid: u32, pub name: String, pub cpu_pct: f32, pub memory_bytes: u64 }` and add `pub top_processes: Vec<ProcessEntry>` to `SystemSnapshot`.
  2. `src/collector.rs`: Refresh processes with `ProcessRefreshKind::nothing().with_cpu().with_memory()`, collect into a `Vec`, sort descending by `cpu_pct` (`b.cpu_pct.total_cmp(&a.cpu_pct)`), and `.truncate(5)`.
  3. `src/ui.rs`: Render a `ratatui::widgets::Table` when `app.show_processes` is toggled on with `t`.
- **Verify**: `cargo test && cargo run`.
