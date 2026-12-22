//! Pure immediate-mode TUI renderer using `ratatui`.
//!
//! Notice the signature of [`render`]:
//! ```ignore
//! pub fn render(frame: &mut Frame, app: &App)
//! ```
//! `app` is borrowed as `&App` (an **immutable** shared reference). The UI layer cannot
//! accidentally mutate metrics, spawn threads, or touch OS handles during a paint pass.
//! And because `Frame` abstracts over the terminal backend, we can unit-test the entire
//! dashboard layout in memory using [`ratatui::backend::TestBackend`] without a real TTY!

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Sparkline, Table, Wrap},
};

use crate::{
    app::App,
    format::{format_bytes, format_rate, format_uptime},
    snapshot::{GpuDetectionKind, GpuInfo, ProcessMetrics},
};

/// Smallest terminal the dashboard lays out sensibly; anything smaller gets a resize hint.
pub const MIN_WIDTH: u16 = 70;
pub const MIN_HEIGHT: u16 = 18;

const HEADER_HEIGHT: u16 = 3;
const FOOTER_HEIGHT: u16 = 1;

/// Renders the entire dashboard for a single frame.
pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        render_too_small(frame, area);
        return;
    }

    let snapshot = &app.snapshot;
    let longest_io_table = snapshot
        .network
        .interfaces
        .len()
        .max(snapshot.disks.mounts.len());
    let heights = BodyHeights::plan(
        area.height - HEADER_HEIGHT - FOOTER_HEIGHT,
        u16::try_from(longest_io_table).unwrap_or(u16::MAX),
    );

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(HEADER_HEIGHT), // Host, OS, uptime, refresh interval
            Constraint::Length(heights.gauges), // CPU (left) + Memory & GPU (right)
            Constraint::Length(heights.io),    // Network (left) + Disks & I/O (right)
            Constraint::Length(heights.processes), // Top CPU (left) + Top Memory (right)
            Constraint::Length(FOOTER_HEIGHT), // Keybindings
        ])
        .split(area);

    render_header(frame, root[0], app);

    let gauge_cols = split_in_half(root[1]);
    render_cpu_panel(frame, gauge_cols[0], app);
    render_memory_and_gpu_panel(frame, gauge_cols[1], app);

    let io_cols = split_in_half(root[2]);
    render_network_panel(frame, io_cols[0], app);
    render_disk_panel(frame, io_cols[1], app);

    if heights.processes > 0 {
        let process_cols = split_in_half(root[3]);
        let processes = &snapshot.processes;
        render_process_table(
            frame,
            process_cols[0],
            format!(" Top CPU ({} processes) ", processes.total_count),
            // Say so when the OS hides some processes, or the ranking would look complete.
            (processes.unreadable_count > 0)
                .then(|| format!(" {} need sudo to read ", processes.unreadable_count)),
            &processes.top_by_cpu,
            RankedBy::Cpu,
        );
        render_process_table(
            frame,
            process_cols[1],
            " Top Memory ".to_string(),
            None,
            &processes.top_by_memory,
            RankedBy::Memory,
        );
    }

    render_footer(frame, root[4], app);
}

/// Heights of the three stacked body rows (everything between the header and the footer).
///
/// Worked out by hand rather than left to the layout solver so the result is predictable:
/// the CPU/memory row and the I/O row always keep their minimum, and the process tables take
/// whatever is left, disappearing entirely on terminals too short to show at least two rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BodyHeights {
    gauges: u16,
    io: u16,
    /// `0` hides the process tables.
    processes: u16,
}

impl BodyHeights {
    /// Border ×2, usage gauge, 2-line sparkline with its caption, 3 lines of per-core load.
    const GAUGES_MIN: u16 = 9;
    const GAUGES_MAX: u16 = 16;
    /// Border ×2, the throughput summary line, and the table header.
    const IO_CHROME: u16 = 4;
    const IO_ROWS_MAX: u16 = 4;
    /// Border ×2, the table header, and two processes.
    const PROCESSES_MIN: u16 = 5;

    /// Splits `body` lines; `wanted_io_rows` is the longer of the interface and mount lists.
    fn plan(body: u16, wanted_io_rows: u16) -> Self {
        let wanted_io_rows = wanted_io_rows.clamp(1, Self::IO_ROWS_MAX);
        // Table rows the I/O panels can show while leaving `reserved` lines to the other rows.
        let io_height = |reserved: u16| {
            let rows = body
                .saturating_sub(reserved + Self::IO_CHROME)
                .clamp(1, wanted_io_rows);
            Self::IO_CHROME + rows
        };

        let both_other_rows = Self::GAUGES_MIN + Self::PROCESSES_MIN;
        if body < both_other_rows + Self::IO_CHROME + 1 {
            let io = io_height(Self::GAUGES_MIN);
            return Self {
                gauges: body.saturating_sub(io),
                io,
                processes: 0,
            };
        }

        let io = io_height(both_other_rows);
        let rest = body - io;
        let gauges =
            ((u32::from(rest) * 45 / 100) as u16).clamp(Self::GAUGES_MIN, Self::GAUGES_MAX);
        Self {
            gauges,
            io,
            processes: rest - gauges,
        }
    }
}

fn split_in_half(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area)
}

fn render_too_small(frame: &mut Frame, area: Rect) {
    let lines = vec![
        Line::from(Span::styled(
            "Terminal too small",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(format!(
            "systui needs {MIN_WIDTH}x{MIN_HEIGHT}, this is {}x{}",
            area.width, area.height
        )),
        Line::from(Span::styled(
            "Enlarge the window, or press q to quit",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    // Start a little above the middle so the three lines sit centered vertically.
    let top = area.height.saturating_sub(lines.len() as u16) / 2;
    let centered = Rect {
        y: area.y + top,
        height: area.height - top,
        ..area
    };
    let message = Paragraph::new(lines)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true });
    frame.render_widget(message, centered);
}

/// A bordered panel with a left title and, when both fit on the top border, a dim
/// right-aligned one for secondary figures (load average, cumulative totals).
fn panel(area: Rect, color: Color, title: String, right_title: Option<String>) -> Block<'static> {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color));

    if let Some(right_title) = right_title {
        let needed = Span::raw(title.as_str()).width() + Span::raw(right_title.as_str()).width();
        // Both titles carry their own padding spaces, so only the two corner cells are extra.
        if needed + 2 <= usize::from(area.width) {
            block = block.title_top(
                Line::from(Span::styled(
                    right_title,
                    Style::default().fg(Color::DarkGray),
                ))
                .right_aligned(),
            );
        }
    }

    block.title(title)
}

/// Returns the first candidate that fits in `width` columns, or the last (shortest) one if
/// none do. Lets a panel list its summary line from most to least detailed.
fn first_fitting<const N: usize>(width: u16, candidates: [Line<'static>; N]) -> Line<'static> {
    let mut shortest = Line::default();
    for line in candidates {
        if line.width() <= usize::from(width) {
            return line;
        }
        shortest = line;
    }
    shortest
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let host = &app.snapshot.host;
    let cores_text = match host.physical_cores {
        Some(phys) => format!("{}C/{}T", phys, host.logical_cores),
        None => format!("{} cores", host.logical_cores),
    };

    let hostname = Span::styled(
        format!(" {} ", host.hostname),
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let status = if app.paused {
        Span::styled(
            " PAUSED ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!("Tick {}ms", app.interval_ms),
            Style::default().fg(Color::Cyan),
        )
    };

    // Segments between the hostname and the status, in display order. The number says how
    // soon a segment is sacrificed on a narrow terminal (highest goes first).
    let mut optional: Vec<(u8, Span<'static>)> = vec![
        (
            2,
            Span::styled(
                format!("{} {} ({})", host.os_name, host.os_version, host.arch),
                Style::default().fg(Color::White),
            ),
        ),
        (
            3,
            Span::styled(
                format!("{} [{}]", host.cpu_model, cores_text),
                Style::default().fg(Color::Yellow),
            ),
        ),
        (
            1,
            Span::styled(
                format!("Up {}", format_uptime(host.uptime_secs)),
                Style::default().fg(Color::Green),
            ),
        ),
    ];

    let available = usize::from(area.width.saturating_sub(2));
    let line = loop {
        let line = header_line(&hostname, &optional, &status);
        if line.width() <= available || optional.is_empty() {
            break line;
        }
        let most_expendable = optional
            .iter()
            .enumerate()
            .max_by_key(|(_, (drop_order, _))| *drop_order)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        optional.remove(most_expendable);
    };

    let block = Block::default()
        .title(" systui — Hardware Monitor ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    frame.render_widget(Paragraph::new(line).block(block), area);
}

fn header_line(
    hostname: &Span<'static>,
    optional: &[(u8, Span<'static>)],
    status: &Span<'static>,
) -> Line<'static> {
    let separator = || Span::styled("  |  ", Style::default().fg(Color::DarkGray));

    let mut spans = vec![hostname.clone(), Span::raw("  ")];
    for (_, segment) in optional {
        spans.push(segment.clone());
        spans.push(separator());
    }
    spans.push(status.clone());
    Line::from(spans)
}

/// Width of one per-core chip such as `c12:100% `.
const CORE_CHIP_WIDTH: usize = 9;
/// Lines the per-core block occupies: a caption plus two rows of chips, or three rows of chips.
const CORE_BLOCK_LINES: usize = 3;

fn render_cpu_panel(frame: &mut Frame, area: Rect, app: &App) {
    let cpu = &app.snapshot.cpu;
    let block = panel(
        area,
        Color::Blue,
        format!(" CPU ({} logical cores) ", app.snapshot.host.logical_cores),
        cpu.load_average.map(|load| {
            format!(
                " load {:.2} {:.2} {:.2} ",
                load.one, load.five, load.fifteen
            )
        }),
    );

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                       // Global CPU gauge
            Constraint::Min(2),                          // Rolling CPU sparkline
            Constraint::Length(CORE_BLOCK_LINES as u16), // Per-core chips
        ])
        .split(inner);

    let global_pct = cpu.global_usage_pct.clamp(0.0, 100.0);
    let gauge = Gauge::default()
        .gauge_style(usage_color(global_pct))
        .ratio((global_pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(format!("Global CPU: {global_pct:.1}%"));
    frame.render_widget(gauge, chunks[0]);

    let history_data = app.cpu_history.to_vec();
    let sparkline = Sparkline::default()
        .block(
            Block::default()
                .title(Span::styled(
                    format!(" History (last {} ticks) ", history_data.len()),
                    Style::default().fg(Color::DarkGray),
                ))
                .borders(Borders::TOP),
        )
        .data(&history_data)
        .max(100)
        .style(Style::default().fg(Color::Cyan));
    frame.render_widget(sparkline, chunks[1]);

    frame.render_widget(
        Paragraph::new(per_core_lines(&cpu.per_core_usage_pct, chunks[2].width)),
        chunks[2],
    );
}

/// Lays the per-core chips out in [`CORE_BLOCK_LINES`] lines of `width` columns.
///
/// Normally that is a caption and two rows of chips. If one more row would let every core
/// show, the caption gives up its line. And when even that is not enough, only the hottest
/// cores are shown (the caption says so): on a 64-core server the busy ones are the
/// interesting ones.
fn per_core_lines(per_core_usage_pct: &[f32], width: u16) -> Vec<Line<'static>> {
    let per_row_max = (usize::from(width) / CORE_CHIP_WIDTH).max(1);
    let captioned_capacity = per_row_max * (CORE_BLOCK_LINES - 1);

    let total = per_core_usage_pct.len();
    let mut cores: Vec<(usize, f32)> = per_core_usage_pct.iter().copied().enumerate().collect();
    let (caption, chip_rows) = if total <= captioned_capacity {
        (Some("Per-core load:".to_string()), CORE_BLOCK_LINES - 1)
    } else if total <= per_row_max * CORE_BLOCK_LINES {
        (None, CORE_BLOCK_LINES)
    } else {
        cores.sort_by(|a, b| b.1.total_cmp(&a.1));
        cores.truncate(captioned_capacity);
        (
            Some(format!(
                "Per-core load (hottest {captioned_capacity} of {total}):"
            )),
            CORE_BLOCK_LINES - 1,
        )
    };

    // Balance the rows, so that 10 cores read as 5 + 5 rather than 7 + 3.
    let per_row = if cores.len() <= per_row_max {
        per_row_max
    } else {
        cores.len().div_ceil(chip_rows)
    };

    let mut lines: Vec<Line> = caption
        .map(|text| Line::from(Span::styled(text, Style::default().fg(Color::DarkGray))))
        .into_iter()
        .collect();
    for row in cores.chunks(per_row) {
        let chips: Vec<Span> = row
            .iter()
            .map(|&(core_idx, pct)| {
                Span::styled(
                    format!("{:<CORE_CHIP_WIDTH$}", format!("c{core_idx}:{pct:.0}%")),
                    Style::default().fg(level_fg(pct)),
                )
            })
            .collect();
        lines.push(Line::from(chips));
    }
    lines
}

fn render_memory_and_gpu_panel(frame: &mut Frame, area: Rect, app: &App) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0), // Memory + Swap + Sparkline
            Constraint::Length(gpu_box_height(&app.snapshot.gpu, area.height)),
        ])
        .split(area);

    render_memory_box(frame, sections[0], app);
    render_gpu_box(frame, sections[1], app);
}

/// How tall the GPU box should be inside a column of `column_height` lines.
///
/// A GPU without live load only needs its name (and a note). One with live load gets a
/// gauge and a details line, plus a history sparkline once the memory box above can spare
/// the room.
fn gpu_box_height(gpu: &GpuInfo, column_height: u16) -> u16 {
    const BORDERS: u16 = 2;
    if gpu.utilization_pct.is_none() {
        return BORDERS + 1 + u16::from(gpu.note.is_some());
    }
    let sparkline_rows = match column_height {
        13.. => 2,
        11..=12 => 1,
        _ => 0,
    };
    BORDERS + 3 + sparkline_rows
}

fn render_memory_box(frame: &mut Frame, area: Rect, app: &App) {
    let mem = &app.snapshot.memory;
    let block = Block::default()
        .title(" Memory & Swap ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // RAM gauge
            Constraint::Length(1), // Swap gauge
            Constraint::Min(0),    // RAM sparkline, when there is room
        ])
        .split(inner);

    let ram_pct = mem.ram_usage_pct.clamp(0.0, 100.0);
    let ram_gauge = Gauge::default()
        .gauge_style(usage_color(ram_pct))
        .ratio((ram_pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(format!(
            "RAM: {} / {} ({ram_pct:.1}%)",
            format_bytes(mem.ram_used_bytes),
            format_bytes(mem.ram_total_bytes),
        ));
    frame.render_widget(ram_gauge, rows[0]);

    let swap_pct = mem.swap_usage_pct.clamp(0.0, 100.0);
    let swap_label = if mem.swap_total_bytes == 0 {
        "Swap: disabled / 0 B".to_string()
    } else {
        format!(
            "Swap: {} / {} ({swap_pct:.1}%)",
            format_bytes(mem.swap_used_bytes),
            format_bytes(mem.swap_total_bytes),
        )
    };
    let swap_gauge = Gauge::default()
        .gauge_style(Style::default().fg(Color::Yellow).bg(Color::Black))
        .ratio((swap_pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(swap_label);
    frame.render_widget(swap_gauge, rows[1]);

    if rows[2].height > 0 {
        let mem_hist = app.mem_history.to_vec();
        let spark = Sparkline::default()
            .data(&mem_hist)
            .max(100)
            .style(Style::default().fg(Color::Magenta));
        frame.render_widget(spark, rows[2]);
    }
}

fn render_gpu_box(frame: &mut Frame, area: Rect, app: &App) {
    let gpu = &app.snapshot.gpu;
    let block = Block::default()
        .title(" GPU ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Green));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let name_style = if gpu.kind == GpuDetectionKind::NoneDetected {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    };
    let name_line = Line::from(vec![
        Span::styled(gpu.name.clone(), name_style),
        Span::styled(gpu_meta_suffix(gpu), Style::default().fg(Color::White)),
    ]);

    // Without live load there is nothing to chart: show the name and why.
    let Some(load_pct) = gpu.utilization_pct else {
        let mut lines = vec![name_line];
        if let Some(note) = &gpu.note {
            lines.push(Line::from(Span::styled(
                note.clone(),
                Style::default().fg(Color::DarkGray),
            )));
        }
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    };

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Model
            Constraint::Length(1), // Load gauge
            Constraint::Length(1), // Memory / temperature / source
            Constraint::Min(0),    // Load sparkline, when there is room
        ])
        .split(inner);

    frame.render_widget(Paragraph::new(name_line), rows[0]);

    let load_pct = load_pct.clamp(0.0, 100.0);
    let gauge = Gauge::default()
        .gauge_style(usage_color(load_pct))
        .ratio((load_pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(format!("Load: {load_pct:.0}%"));
    frame.render_widget(gauge, rows[1]);

    let detail = first_fitting(
        rows[2].width,
        [gpu_detail_line(gpu, true), gpu_detail_line(gpu, false)],
    );
    frame.render_widget(Paragraph::new(detail), rows[2]);

    if rows[3].height > 0 {
        let gpu_hist = app.gpu_history.to_vec();
        let spark = Sparkline::default()
            .data(&gpu_hist)
            .max(100)
            .style(Style::default().fg(Color::Green));
        frame.render_widget(spark, rows[3]);
    }
}

/// ` (Apple, 10 GPU cores)`-style suffix; the vendor is left out when the model already
/// names it, as in "NVIDIA L4".
fn gpu_meta_suffix(gpu: &GpuInfo) -> String {
    let mut parts = Vec::new();
    if let Some(vendor) = &gpu.vendor
        && !gpu
            .name
            .to_ascii_lowercase()
            .contains(&vendor.to_ascii_lowercase())
    {
        parts.push(vendor.clone());
    }
    if let Some(cores) = gpu.cores {
        parts.push(format!("{cores} GPU cores"));
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// Memory and temperature of a GPU with live telemetry, optionally followed by a dim tag
/// naming where the numbers come from.
fn gpu_detail_line(gpu: &GpuInfo, with_source: bool) -> Line<'static> {
    let mut parts: Vec<Span> = Vec::new();

    match (gpu.vram_used_mb, gpu.vram_total_mb) {
        (Some(used), Some(total)) if total > 0 => {
            let pct = (used as f64 / total as f64) * 100.0;
            parts.push(Span::styled(
                format!("VRAM: {used} / {total} MB ({pct:.0}%)"),
                Style::default().fg(Color::Cyan),
            ));
        }
        // Apple Silicon shares RAM between CPU and GPU, so there is no VRAM total.
        (Some(used), _) => parts.push(Span::styled(
            format!("GPU mem in use: {}", format_bytes(used * 1024 * 1024)),
            Style::default().fg(Color::Cyan),
        )),
        _ => {}
    }

    if let Some(temp) = gpu.temperature_c {
        parts.push(Span::styled(
            format!("Temp: {temp:.0}°C"),
            Style::default().fg(Color::Yellow),
        ));
    }

    let source = match gpu.kind {
        GpuDetectionKind::NvidiaSmi => Some("live via nvidia-smi".to_string()),
        _ => gpu.note.clone(),
    };
    if with_source && let Some(source) = source {
        parts.push(Span::styled(
            format!("[{source}]"),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let mut spans = Vec::with_capacity(parts.len() * 2);
    for part in parts {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(part);
    }
    Line::from(spans)
}

fn render_network_panel(frame: &mut Frame, area: Rect, app: &App) {
    let net = &app.snapshot.network;
    let block = panel(
        area,
        Color::Cyan,
        " Network Traffic ".to_string(),
        Some(format!(
            " total ↓ {} ↑ {} ",
            format_bytes(net.total_rx_bytes),
            format_bytes(net.total_tx_bytes)
        )),
    );

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);

    let rx_style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let tx_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let rx = format_rate(net.total_rx_bytes_per_sec);
    let tx = format_rate(net.total_tx_bytes_per_sec);
    let summary = first_fitting(
        chunks[0].width,
        [
            Line::from(vec![
                Span::styled(format!("↓ RX: {rx:<14}"), rx_style),
                Span::styled(format!("↑ TX: {tx}"), tx_style),
            ]),
            Line::from(vec![
                Span::styled(format!("↓ {rx}  "), rx_style),
                Span::styled(format!("↑ {tx}"), tx_style),
            ]),
        ],
    );
    frame.render_widget(Paragraph::new(summary), chunks[0]);

    // Cumulative per-interface totals are the first thing to go when the panel is narrow.
    let show_totals = chunks[1].width >= 55;

    let mut header_cells = vec!["Interface", "RX/s", "TX/s"];
    let mut widths = vec![
        Constraint::Min(9),
        Constraint::Length(11),
        Constraint::Length(11),
    ];
    if show_totals {
        header_cells.extend(["Total RX", "Total TX"]);
        widths.extend([Constraint::Length(10), Constraint::Length(10)]);
    }
    let header = Row::new(header_cells).style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = if net.interfaces.is_empty() {
        vec![Row::new(vec![Cell::from("No active interfaces")])]
    } else {
        net.interfaces
            .iter()
            .take(8)
            .map(|iface| {
                let mut cells = vec![
                    Cell::from(iface.name.clone()),
                    Cell::from(format_rate(iface.rx_bytes_per_sec))
                        .style(Style::default().fg(Color::Green)),
                    Cell::from(format_rate(iface.tx_bytes_per_sec))
                        .style(Style::default().fg(Color::Yellow)),
                ];
                if show_totals {
                    cells.push(Cell::from(format_bytes(iface.total_rx_bytes)));
                    cells.push(Cell::from(format_bytes(iface.total_tx_bytes)));
                }
                Row::new(cells)
            })
            .collect()
    };

    frame.render_widget(Table::new(rows, widths).header(header), chunks[1]);
}

fn render_disk_panel(frame: &mut Frame, area: Rect, app: &App) {
    let disks = &app.snapshot.disks;
    let block = panel(
        area,
        Color::Yellow,
        format!(" Disks & I/O [{}] ", disks.io_source),
        Some(format!(
            " total R {} W {} ",
            format_bytes(disks.total_read_bytes),
            format_bytes(disks.total_write_bytes)
        )),
    );

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);

    let read_style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let write_style = Style::default()
        .fg(Color::Magenta)
        .add_modifier(Modifier::BOLD);
    let read = format_rate(disks.read_bytes_per_sec);
    let write = format_rate(disks.write_bytes_per_sec);
    let io_summary = first_fitting(
        chunks[0].width,
        [
            Line::from(vec![
                Span::styled(format!("Read: {read:<14}"), read_style),
                Span::styled(format!("Write: {write}"), write_style),
            ]),
            Line::from(vec![
                Span::styled(format!("R {read}  "), read_style),
                Span::styled(format!("W {write}"), write_style),
            ]),
        ],
    );
    frame.render_widget(Paragraph::new(io_summary), chunks[0]);

    // The filesystem type is the first thing to go when the panel is narrow.
    let show_fs = chunks[1].width >= 49;

    let (header_cells, widths) = if show_fs {
        (
            vec!["Mount", "FS", "Used / Total", "Use%"],
            vec![
                Constraint::Min(12),
                Constraint::Length(7),
                Constraint::Length(20),
                Constraint::Length(7),
            ],
        )
    } else {
        (
            vec!["Mount", "Used / Total", "Use%"],
            vec![
                Constraint::Min(8),
                Constraint::Length(19),
                Constraint::Length(6),
            ],
        )
    };
    let header = Row::new(header_cells).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = disks
        .mounts
        .iter()
        .take(8)
        .map(|m| {
            let cap = format!(
                "{} / {}",
                format_bytes(m.used_bytes),
                format_bytes(m.total_bytes)
            );
            let pct = format!("{:.1}%", m.usage_pct);

            let mut cells = vec![Cell::from(m.mount_point.clone())];
            if show_fs {
                cells.push(Cell::from(m.fs_type.clone()));
            }
            cells.push(Cell::from(cap));
            cells.push(Cell::from(pct).style(Style::default().fg(level_fg(m.usage_pct))));
            Row::new(cells)
        })
        .collect();

    frame.render_widget(Table::new(rows, widths).header(header), chunks[1]);
}

/// Which metric a process table is ranked by (and therefore which column it emphasizes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RankedBy {
    Cpu,
    Memory,
}

fn render_process_table(
    frame: &mut Frame,
    area: Rect,
    title: String,
    right_title: Option<String>,
    ranking: &[ProcessMetrics],
    ranked_by: RankedBy,
) {
    // Each table borrows the color of the panel it explains: CPU is blue, memory magenta.
    let accent = match ranked_by {
        RankedBy::Cpu => Color::Blue,
        RankedBy::Memory => Color::Magenta,
    };
    let block = panel(area, accent, title, right_title);

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if ranking.is_empty() {
        let empty = Paragraph::new(Span::styled(
            "No process data available",
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(empty, inner);
        return;
    }

    let plain = Style::default();
    let emphasized = Style::default().add_modifier(Modifier::BOLD);
    let (cpu_style, memory_style) = match ranked_by {
        RankedBy::Cpu => (emphasized, plain),
        RankedBy::Memory => (plain, emphasized),
    };

    // Numbers are right-aligned by padding, so their digits line up down the column.
    let header = Row::new(vec![
        Cell::from(format!("{:>7}", "PID")),
        Cell::from("Name"),
        Cell::from(format!("{:>6}", "CPU%")).style(cpu_style),
        Cell::from(format!("{:>9}", "Memory")).style(memory_style),
    ])
    .style(Style::default().fg(accent).add_modifier(Modifier::BOLD));

    let rows: Vec<Row> = ranking
        .iter()
        .map(|process| {
            // 100% of one core is already "busy", however many cores the host has.
            let cpu_color = level_fg(process.cpu_usage_pct.min(100.0));
            Row::new(vec![
                Cell::from(format!("{:>7}", process.pid))
                    .style(Style::default().fg(Color::DarkGray)),
                Cell::from(process.name.clone()),
                Cell::from(format!("{:>6.1}", process.cpu_usage_pct))
                    .style(cpu_style.fg(cpu_color)),
                Cell::from(format!("{:>9}", format_bytes(process.memory_bytes)))
                    .style(memory_style),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(7),
        Constraint::Min(8),
        Constraint::Length(6),
        Constraint::Length(9),
    ];
    frame.render_widget(Table::new(rows, widths).header(header), inner);
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let key = |label: &'static str, color: Color| {
        Span::styled(
            label,
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        )
    };
    let pause_action = if app.paused { " Resume  " } else { " Pause  " };

    let footer = Line::from(vec![
        key(" [q / Esc] ", Color::White),
        Span::raw(" Quit  "),
        key(" [r] ", Color::Cyan),
        Span::raw(" Refresh  "),
        key(" [p] ", Color::Green),
        Span::raw(pause_action),
        key(" [+ / -] ", Color::Yellow),
        Span::raw(" Tick speed"),
    ]);

    frame.render_widget(Paragraph::new(footer), area);
}

fn level_fg(pct: f32) -> Color {
    if pct >= 85.0 {
        Color::Red
    } else if pct >= 60.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn usage_color(pct: f32) -> Style {
    Style::default().fg(level_fg(pct)).bg(Color::Black)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::SystemSnapshot;
    use ratatui::{Terminal, backend::TestBackend};

    fn sample_snapshot(gpu: GpuInfo) -> SystemSnapshot {
        SystemSnapshot {
            gpu,
            ..SystemSnapshot::sample()
        }
    }

    fn apple_gpu() -> GpuInfo {
        GpuInfo {
            kind: GpuDetectionKind::MacOsSystemProfiler,
            name: "Apple M4".into(),
            vendor: Some("Apple".into()),
            cores: Some(10),
            utilization_pct: Some(37.0),
            vram_used_mb: Some(1_536),
            vram_total_mb: None,
            temperature_c: None,
            note: Some("live via ioreg IOAccelerator".into()),
        }
    }

    /// Draws `app` into an in-memory terminal and returns the screen as lines of text.
    fn draw(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("TestBackend");
        terminal
            .draw(|frame| render(frame, app))
            .expect("render succeeds");

        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_headless_linux_vps_dashboard_in_test_backend() {
        let app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
        let screen = draw(&app, 120, 32);

        assert!(screen.contains("sg1-oracle-vps"));
        assert!(screen.contains("Ampere Altra [4C/4T]"));
        assert!(screen.contains("Global CPU: 37.5%"));
        assert!(screen.contains("load 1.52 1.10 0.87"));
        assert!(screen.contains("c0:40%"));
        assert!(screen.contains("RAM: 6.0 GB / 24.0 GB (25.0%)"));
        assert!(screen.contains("No dedicated GPU detected"));
        assert!(screen.contains("enp0s6"));
        assert!(screen.contains("512.0 KB/s"));
        assert!(screen.contains("total ↓ 10.0 GB ↑ 3.0 GB"));
        assert!(screen.contains("Read: 2.0 MB/s"));
        assert!(screen.contains("Write: 4.5 MB/s"));
        assert!(screen.contains("total R 50.0 GB W 80.0 GB"));
        assert!(screen.contains("[q / Esc]"));
    }

    #[test]
    fn renders_top_processes_ranked_by_cpu_and_by_memory() {
        let app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
        let screen = draw(&app, 120, 32);

        assert!(screen.contains("Top CPU (143 processes)"));
        assert!(screen.contains("Top Memory"));

        // Both tables share screen lines, so the first data line shows each ranking's winner:
        // `rustc` leads on CPU (left) and `postgres` on memory (right).
        let first_row = screen
            .lines()
            .find(|line| line.contains("rustc") && line.contains("postgres"))
            .expect("a line holding the first row of both tables");
        assert!(first_row.find("rustc") < first_row.find("postgres"));
        assert!(first_row.contains("187.5"));
        assert!(first_row.contains("3.0 GB"));
        assert!(!screen.contains("need sudo"));

        // macOS withholds other users' processes; the panel admits what it cannot see.
        let mut restricted = sample_snapshot(GpuInfo::none_detected());
        restricted.processes.unreadable_count = 40;
        let screen = draw(&App::new(restricted, 1000), 120, 32);
        assert!(screen.contains("40 need sudo to read"));
    }

    #[test]
    fn renders_nvidia_and_macos_gpu_variants_cleanly() {
        let nvidia = GpuInfo {
            kind: GpuDetectionKind::NvidiaSmi,
            name: "NVIDIA L4".into(),
            vendor: Some("NVIDIA".into()),
            cores: None,
            utilization_pct: Some(82.0),
            vram_used_mb: Some(12_000),
            vram_total_mb: Some(24_000),
            temperature_c: Some(68.0),
            note: None,
        };
        let text_nv = draw(&App::new(sample_snapshot(nvidia), 1000), 120, 32);
        assert!(text_nv.contains("NVIDIA L4"));
        // The vendor is not repeated after a model name that already contains it.
        assert!(!text_nv.contains("NVIDIA L4 ("));
        assert!(text_nv.contains("Load: 82%"));
        assert!(text_nv.contains("VRAM: 12000 / 24000 MB (50%)"));
        assert!(text_nv.contains("Temp: 68°C"));

        let text_mac = draw(&App::new(sample_snapshot(apple_gpu()), 1000), 120, 32);
        assert!(text_mac.contains("Apple M4 (10 GPU cores)"));
        assert!(text_mac.contains("Load: 37%"));
        assert!(text_mac.contains("GPU mem in use: 1.5 GB"));
        assert!(text_mac.contains("[live via ioreg IOAccelerator]"));
    }

    #[test]
    fn gpu_box_grows_a_sparkline_only_with_live_load_and_room() {
        let live = apple_gpu();
        assert_eq!(gpu_box_height(&live, 9), 5);
        assert_eq!(gpu_box_height(&live, 11), 6);
        assert_eq!(gpu_box_height(&live, 16), 7);

        let static_only = GpuInfo {
            utilization_pct: None,
            ..apple_gpu()
        };
        assert_eq!(gpu_box_height(&static_only, 16), 4);
        assert_eq!(gpu_box_height(&GpuInfo::none_detected(), 16), 3);
    }

    #[test]
    fn body_heights_always_fill_the_body_and_respect_minimums() {
        for body in (MIN_HEIGHT - HEADER_HEIGHT - FOOTER_HEIGHT)..=120 {
            for wanted_io_rows in 0..=10 {
                let h = BodyHeights::plan(body, wanted_io_rows);
                assert_eq!(h.gauges + h.io + h.processes, body, "body {body}");
                assert!(h.gauges >= BodyHeights::GAUGES_MIN, "body {body}");
                assert!(h.io > BodyHeights::IO_CHROME, "body {body}");
                assert!(
                    h.processes == 0 || h.processes >= BodyHeights::PROCESSES_MIN,
                    "body {body}"
                );
            }
        }

        // An 80x24 terminal (20 body lines) keeps all three rows.
        assert_eq!(
            BodyHeights::plan(20, 8),
            BodyHeights {
                gauges: 9,
                io: 6,
                processes: 5
            }
        );
        // The shortest supported terminal drops the process tables.
        assert_eq!(BodyHeights::plan(14, 8).processes, 0);
        // A tall terminal gives the extra lines to the process tables.
        assert_eq!(
            BodyHeights::plan(56, 8),
            BodyHeights {
                gauges: 16,
                io: 8,
                processes: 32
            }
        );
    }

    #[test]
    fn narrow_terminal_drops_low_priority_detail_instead_of_clipping() {
        let app = App::new(sample_snapshot(apple_gpu()), 1000);
        let screen = draw(&app, 80, 24);

        // Header: the CPU model is sacrificed so the tick interval stays readable.
        assert!(screen.contains("sg1-oracle-vps"));
        assert!(!screen.contains("Ampere Altra"));
        assert!(screen.contains("Up 2d 00h 00m"));
        assert!(screen.contains("Tick 1000ms"));

        assert!(screen.contains("TX: 128.0 KB/s"));
        assert!(screen.contains("Write: 4.5 MB/s"));
        // Tables keep their essential columns and lose the optional ones.
        assert!(screen.contains("TX/s"));
        assert!(!screen.contains("Total TX"));
        assert!(screen.contains("Use%"));
        assert!(!screen.contains("FS "));
        assert!(screen.contains("40.0 GB / 100.0 GB"));

        // The GPU line drops its source tag whole instead of clipping it mid-word.
        assert!(screen.contains("GPU mem in use: 1.5 GB"));
        assert!(!screen.contains("[live via"));

        assert!(screen.contains("postgres"));
        assert!(screen.contains("Tick speed"));
    }

    #[test]
    fn too_small_terminal_shows_resize_hint_instead_of_a_broken_layout() {
        let app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
        let screen = draw(&app, MIN_WIDTH - 1, MIN_HEIGHT);

        assert!(screen.contains("Terminal too small"));
        assert!(screen.contains("systui needs 70x18, this is 69x18"));
        assert!(!screen.contains("Global CPU"));
    }

    #[test]
    fn paused_state_is_visible_in_header_and_footer() {
        let mut app = App::new(sample_snapshot(GpuInfo::none_detected()), 1000);
        app.paused = true;
        let screen = draw(&app, 120, 32);

        assert!(screen.contains("PAUSED"));
        assert!(!screen.contains("Tick 1000ms"));
        assert!(screen.contains("Resume"));
    }

    #[test]
    fn many_cores_show_only_the_hottest_and_say_so() {
        let text =
            |lines: &[Line]| -> Vec<String> { lines.iter().map(|line| line.to_string()).collect() };

        // 10 cores in 58 columns fit on two balanced rows.
        let ten: Vec<f32> = (0..10).map(|i| i as f32 * 10.0).collect();
        let lines = text(&per_core_lines(&ten, 58));
        assert_eq!(lines[0], "Per-core load:");
        assert_eq!(lines[1].split_whitespace().count(), 5);
        assert_eq!(lines[2].split_whitespace().count(), 5);

        // In 38 columns they need a third row, so the caption gives up its line.
        let lines = text(&per_core_lines(&ten, 38));
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("c0:0%"));
        assert!(lines[2].contains("c9:90%"));

        // 64 cores never fit: the 12 hottest are shown, hottest first.
        let many: Vec<f32> = (0..64).map(|i| i as f32).collect();
        let lines = text(&per_core_lines(&many, 58));
        assert_eq!(lines[0], "Per-core load (hottest 12 of 64):");
        assert!(lines[1].starts_with("c63:63%"));
        assert_eq!(lines.len(), 3);
    }
}
