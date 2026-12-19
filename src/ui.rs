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
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Sparkline, Table, Wrap},
};

use crate::{
    app::App,
    format::{format_bytes, format_rate, format_uptime},
    snapshot::GpuDetectionKind,
};

/// Renders the entire dashboard for a single frame.
pub fn render(frame: &mut Frame, app: &App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),      // Header bar: host, OS, uptime, refresh interval
            Constraint::Percentage(48), // Middle row: CPU panel (left) + Memory & GPU (right)
            Constraint::Min(8),         // Bottom row: Network panel (left) + Disks & I/O (right)
            Constraint::Length(1),      // Footer bar: keybindings
        ])
        .split(frame.area());

    render_header(frame, root[0], app);

    let mid_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root[1]);
    render_cpu_panel(frame, mid_cols[0], app);
    render_memory_and_gpu_panel(frame, mid_cols[1], app);

    let bot_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root[2]);
    render_network_panel(frame, bot_cols[0], app);
    render_disk_panel(frame, bot_cols[1], app);

    render_footer(frame, root[3]);
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let host = &app.snapshot.host;
    let cores_text = match host.physical_cores {
        Some(phys) => format!("{}C/{}T", phys, host.logical_cores),
        None => format!("{} cores", host.logical_cores),
    };

    let line = Line::from(vec![
        Span::styled(
            format!(" {} ", host.hostname),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!("{} {} ({})", host.os_name, host.os_version, host.arch),
            Style::default().fg(Color::White),
        ),
        Span::styled("  |  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{} [{}]", host.cpu_model, cores_text),
            Style::default().fg(Color::Yellow),
        ),
        Span::styled("  |  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("Up {}", format_uptime(host.uptime_secs)),
            Style::default().fg(Color::Green),
        ),
        Span::styled("  |  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("Tick {}ms", app.interval_ms),
            Style::default().fg(Color::Cyan),
        ),
    ]);

    let block = Block::default()
        .title(" systui — Hardware Monitor ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    frame.render_widget(Paragraph::new(line).block(block), area);
}

fn render_cpu_panel(frame: &mut Frame, area: Rect, app: &App) {
    let cpu = &app.snapshot.cpu;
    let block = Block::default()
        .title(format!(
            " CPU ({} logical cores) ",
            app.snapshot.host.logical_cores
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Blue));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Global CPU gauge
            Constraint::Min(2),    // Rolling CPU sparkline
            Constraint::Length(3), // Top/per-core summary lines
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

    // Render compact per-core chips (sorted highest-load first when > 12 cores so hot cores stand out).
    let mut indexed_cores: Vec<(usize, f32)> =
        cpu.per_core_usage_pct.iter().copied().enumerate().collect();
    if indexed_cores.len() > 12 {
        indexed_cores.sort_by(|a, b| b.1.total_cmp(&a.1));
    }

    let mut row1_spans = Vec::new();
    let mut row2_spans = Vec::new();
    for (pos, (core_idx, pct)) in indexed_cores.into_iter().take(12).enumerate() {
        let chip = Span::styled(
            format!("c{core_idx:<2}:{pct:>3.0}%  "),
            Style::default().fg(level_fg(pct)),
        );
        if pos < 6 {
            row1_spans.push(chip);
        } else {
            row2_spans.push(chip);
        }
    }

    let mut lines = vec![
        Line::from(Span::styled(
            "Per-core load:",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(row1_spans),
    ];
    if !row2_spans.is_empty() {
        lines.push(Line::from(row2_spans));
    }
    frame.render_widget(Paragraph::new(lines), chunks[2]);
}

fn render_memory_and_gpu_panel(frame: &mut Frame, area: Rect, app: &App) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),    // Memory + Swap + Sparkline
            Constraint::Length(5), // GPU info box
        ])
        .split(area);

    render_memory_box(frame, sections[0], app);
    render_gpu_box(frame, sections[1], app);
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
            Constraint::Min(1),    // RAM sparkline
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

    let lines = match gpu.kind {
        GpuDetectionKind::NvidiaSmi => {
            let util_str = gpu
                .utilization_pct
                .map(|u| format!("{u:.0}%"))
                .unwrap_or_else(|| "N/A".to_string());
            let vram_str = match (gpu.vram_used_mb, gpu.vram_total_mb) {
                (Some(used), Some(total)) if total > 0 => {
                    let pct = (used as f64 / total as f64) * 100.0;
                    format!("{used} / {total} MB ({pct:.0}%)")
                }
                _ => "N/A".to_string(),
            };
            let temp_str = gpu
                .temperature_c
                .map(|t| format!("{t:.0}°C"))
                .unwrap_or_else(|| "N/A".to_string());

            vec![
                Line::from(vec![
                    Span::styled(&gpu.name, Style::default().add_modifier(Modifier::BOLD)),
                    Span::raw("  "),
                    Span::styled(
                        format!("Load: {util_str}"),
                        Style::default().fg(Color::Green),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        format!("Temp: {temp_str}"),
                        Style::default().fg(Color::Yellow),
                    ),
                ]),
                Line::from(Span::styled(
                    format!("VRAM: {vram_str}  [live via nvidia-smi]"),
                    Style::default().fg(Color::Cyan),
                )),
            ]
        }
        GpuDetectionKind::MacOsSystemProfiler => {
            let mut meta_parts = Vec::new();
            if let Some(vendor) = &gpu.vendor {
                meta_parts.push(vendor.clone());
            }
            if let Some(cores) = gpu.cores {
                meta_parts.push(format!("{cores} GPU cores"));
            }
            let suffix = if meta_parts.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta_parts.join(", "))
            };

            let mut lines = vec![Line::from(vec![
                Span::styled(
                    &gpu.name,
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(suffix, Style::default().fg(Color::White)),
            ])];
            if let Some(util) = gpu.utilization_pct {
                // Apple Silicon shares RAM between CPU and GPU, so there is no VRAM total.
                let mut live = vec![Span::styled(
                    format!("Load: {util:.0}%"),
                    Style::default().fg(level_fg(util)),
                )];
                if let Some(used_mb) = gpu.vram_used_mb {
                    live.push(Span::raw("  "));
                    live.push(Span::styled(
                        format!("GPU mem in use: {}", format_bytes(used_mb * 1024 * 1024)),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                lines.push(Line::from(live));
            }
            if let Some(note) = &gpu.note {
                lines.push(Line::from(Span::styled(
                    format!("[{note}]"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines
        }
        GpuDetectionKind::NoneDetected => {
            vec![Line::from(Span::styled(
                &gpu.name, // "No dedicated GPU detected"
                Style::default().fg(Color::DarkGray),
            ))]
        }
    };

    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, area);
}

fn render_network_panel(frame: &mut Frame, area: Rect, app: &App) {
    let net = &app.snapshot.network;
    let block = Block::default()
        .title(" Network Traffic ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(2)])
        .split(inner);

    let summary = Paragraph::new(vec![Line::from(vec![
        Span::styled(
            format!("↓ RX: {:<11}", format_rate(net.total_rx_bytes_per_sec)),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("(total {})   ", format_bytes(net.total_rx_bytes)),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("↑ TX: {:<11}", format_rate(net.total_tx_bytes_per_sec)),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("(total {})", format_bytes(net.total_tx_bytes)),
            Style::default().fg(Color::DarkGray),
        ),
    ])]);
    frame.render_widget(summary, chunks[0]);

    let header = Row::new(vec!["Interface", "RX/s", "TX/s", "Total RX", "Total TX"])
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );

    let rows: Vec<Row> = if net.interfaces.is_empty() {
        vec![Row::new(vec![
            Cell::from("No active external interfaces"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
        ])]
    } else {
        net.interfaces
            .iter()
            .take(8)
            .map(|iface| {
                Row::new(vec![
                    Cell::from(iface.name.clone()),
                    Cell::from(format_rate(iface.rx_bytes_per_sec))
                        .style(Style::default().fg(Color::Green)),
                    Cell::from(format_rate(iface.tx_bytes_per_sec))
                        .style(Style::default().fg(Color::Yellow)),
                    Cell::from(format_bytes(iface.total_rx_bytes)),
                    Cell::from(format_bytes(iface.total_tx_bytes)),
                ])
            })
            .collect()
    };

    let table = Table::new(
        rows,
        [
            Constraint::Min(9),
            Constraint::Length(11),
            Constraint::Length(11),
            Constraint::Length(10),
            Constraint::Length(10),
        ],
    )
    .header(header);

    frame.render_widget(table, chunks[1]);
}

fn render_disk_panel(frame: &mut Frame, area: Rect, app: &App) {
    let disks = &app.snapshot.disks;
    let block = Block::default()
        .title(format!(" Disks & I/O [{}] ", disks.io_source))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(2)])
        .split(inner);

    let io_summary = Paragraph::new(vec![Line::from(vec![
        Span::styled(
            format!("Read: {:<11}", format_rate(disks.read_bytes_per_sec)),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("(total {})   ", format_bytes(disks.total_read_bytes)),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("Write: {:<11}", format_rate(disks.write_bytes_per_sec)),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("(total {})", format_bytes(disks.total_write_bytes)),
            Style::default().fg(Color::DarkGray),
        ),
    ])]);
    frame.render_widget(io_summary, chunks[0]);

    let header = Row::new(vec!["Mount", "FS", "Used / Total", "Use%"]).style(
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
            Row::new(vec![
                Cell::from(m.mount_point.clone()),
                Cell::from(m.fs_type.clone()),
                Cell::from(cap),
                Cell::from(pct).style(Style::default().fg(level_fg(m.usage_pct))),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Min(12),
            Constraint::Length(7),
            Constraint::Length(20),
            Constraint::Length(7),
        ],
    )
    .header(header);

    frame.render_widget(table, chunks[1]);
}

fn render_footer(frame: &mut Frame, area: Rect) {
    let footer = Line::from(vec![
        Span::styled(
            " [q / Esc] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Quit   "),
        Span::styled(
            " [r] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Refresh now   "),
        Span::styled(
            " [+ / -] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Faster / Slower tick (250ms step)"),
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
    use crate::snapshot::{
        CpuMetrics, DiskMetrics, GpuInfo, HostSummary, InterfaceMetrics, MemoryMetrics,
        MountMetrics, NetworkMetrics, SystemSnapshot,
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn sample_snapshot(gpu: GpuInfo) -> SystemSnapshot {
        SystemSnapshot {
            host: HostSummary {
                hostname: "sg1-oracle-vps".into(),
                os_name: "Ubuntu".into(),
                os_version: "24.04".into(),
                kernel_version: "6.8.0-45".into(),
                arch: "aarch64".into(),
                uptime_secs: 172_800,
                cpu_model: "Ampere Altra".into(),
                logical_cores: 4,
                physical_cores: Some(4),
            },
            cpu: CpuMetrics {
                global_usage_pct: 37.5,
                per_core_usage_pct: vec![40.0, 35.0, 50.0, 25.0],
            },
            memory: MemoryMetrics {
                ram_used_bytes: 6 * 1024 * 1024 * 1024,
                ram_total_bytes: 24 * 1024 * 1024 * 1024,
                ram_usage_pct: 25.0,
                swap_used_bytes: 512 * 1024 * 1024,
                swap_total_bytes: 2 * 1024 * 1024 * 1024,
                swap_usage_pct: 25.0,
            },
            gpu,
            sample_interval_ms: 1000,
            network: NetworkMetrics {
                total_rx_bytes_per_sec: 1024.0 * 512.0,
                total_tx_bytes_per_sec: 1024.0 * 128.0,
                total_rx_bytes: 10 * 1024 * 1024 * 1024,
                total_tx_bytes: 3 * 1024 * 1024 * 1024,
                interfaces: vec![InterfaceMetrics {
                    name: "enp0s6".into(),
                    rx_bytes_per_sec: 1024.0 * 512.0,
                    tx_bytes_per_sec: 1024.0 * 128.0,
                    total_rx_bytes: 10 * 1024 * 1024 * 1024,
                    total_tx_bytes: 3 * 1024 * 1024 * 1024,
                }],
            },
            disks: DiskMetrics {
                read_bytes_per_sec: 2.0 * 1024.0 * 1024.0,
                write_bytes_per_sec: 4.5 * 1024.0 * 1024.0,
                total_read_bytes: 50 * 1024 * 1024 * 1024,
                total_write_bytes: 80 * 1024 * 1024 * 1024,
                io_source: "/proc/diskstats".into(),
                mounts: vec![MountMetrics {
                    mount_point: "/".into(),
                    fs_type: "ext4".into(),
                    used_bytes: 40 * 1024 * 1024 * 1024,
                    total_bytes: 100 * 1024 * 1024 * 1024,
                    usage_pct: 40.0,
                }],
            },
        }
    }

    fn buffer_to_text(terminal: &Terminal<TestBackend>) -> String {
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
        let backend = TestBackend::new(120, 32);
        let mut terminal = Terminal::new(backend).expect("TestBackend terminal");

        terminal
            .draw(|frame| render(frame, &app))
            .expect("render succeeds");

        let screen = buffer_to_text(&terminal);
        assert!(screen.contains("sg1-oracle-vps"));
        assert!(screen.contains("Global CPU: 37.5%"));
        assert!(screen.contains("RAM: 6.0 GB / 24.0 GB (25.0%)"));
        assert!(screen.contains("No dedicated GPU detected"));
        assert!(screen.contains("enp0s6"));
        assert!(screen.contains("512.0 KB/s"));
        assert!(screen.contains("Read: 2.0 MB/s"));
        assert!(screen.contains("Write: 4.5 MB/s"));
        assert!(screen.contains("[q / Esc]"));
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
        let app_nv = App::new(sample_snapshot(nvidia), 1000);
        let mut term_nv = Terminal::new(TestBackend::new(120, 32)).unwrap();
        term_nv.draw(|f| render(f, &app_nv)).unwrap();
        let text_nv = buffer_to_text(&term_nv);
        assert!(text_nv.contains("NVIDIA L4"));
        assert!(text_nv.contains("Load: 82%"));
        assert!(text_nv.contains("12000 / 24000 MB"));

        let apple = GpuInfo {
            kind: GpuDetectionKind::MacOsSystemProfiler,
            name: "Apple M4".into(),
            vendor: Some("Apple".into()),
            cores: Some(10),
            utilization_pct: Some(37.0),
            vram_used_mb: Some(1_536),
            vram_total_mb: None,
            temperature_c: None,
            note: Some("live via ioreg IOAccelerator".into()),
        };
        let app_mac = App::new(sample_snapshot(apple), 1000);
        let mut term_mac = Terminal::new(TestBackend::new(120, 32)).unwrap();
        term_mac.draw(|f| render(f, &app_mac)).unwrap();
        let text_mac = buffer_to_text(&term_mac);
        assert!(text_mac.contains("Apple M4"));
        assert!(text_mac.contains("10 GPU cores"));
        assert!(text_mac.contains("Load: 37%"));
        assert!(text_mac.contains("GPU mem in use: 1.5 GB"));
        assert!(text_mac.contains("[live via ioreg IOAccelerator]"));
    }
}
