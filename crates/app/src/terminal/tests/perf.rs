//! Release benchmarks. Run with scripts/bench-terminal.ps1.
use super::*;
use std::hint::black_box;

#[path = "../../../../../benches/timing.rs"]
mod timing;
use timing::measure;

const COLS: u16 = 120;
const ROWS: u16 = 36;
const HISTORY: usize = 5_000;

#[cfg(windows)]
#[path = "../../../../../benches/pty_keys.rs"]
mod pty_keys;

#[cfg(windows)]
#[test]
#[ignore = "release performance baseline"]
fn acknowledged_frame() {
    use std::time::Instant;
    let _load = timing::CpuLoad::from_env();
    pty_keys::workloads(|name, client, id, wait_marker| {
        let ctx = egui::Context::default();
        let mut delivery = Vec::new();
        let mut draw = Vec::new();
        let mut total = Vec::new();
        for i in 0..106 {
            let (key, marker) = if i % 2 == 0 {
                (b'a', "ack-a")
            } else {
                (b'b', "ack-b")
            };
            let start = Instant::now();
            client.input(0, id, vec![key], (100, 30));
            wait_marker(marker);
            let acknowledged = Instant::now();
            let (_, frame) = run_pane(
                &ctx,
                Id::unique(id),
                client.lock(0).screens.get_mut(&id).unwrap(),
                Default::default(),
            );
            let drawn = Instant::now();
            assert!(frame.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text.starts_with(marker))));
            if i >= 5 {
                delivery.push((acknowledged - start).as_secs_f64() * 1_000.0);
                draw.push((drawn - acknowledged).as_secs_f64() * 1_000.0);
                total.push((drawn - start).as_secs_f64() * 1_000.0);
            }
        }
        timing::report(&format!("{name}_enqueue_to_ack"), &mut delivery);
        timing::report(&format!("{name}_ack_to_draw"), &mut draw);
        timing::report(&format!("{name}_enqueue_to_draw"), &mut total);
    });
}

#[cfg(windows)]
fn report_peak_working_set() {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // The current-process handle is always valid and the buffer has exactly 'size' bytes.
    unsafe {
        assert_ne!(
            GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size),
            0
        );
    }
    let result = serde_json::json!({
        "case": "snapshot_peak_working_set", "unit": "MiB", "samples": 1,
        "median": counters.PeakWorkingSetSize as f64 / 1048576.0, "p95": null
    });
    println!("VILICUS_BENCH {result}");
}

#[test]
#[ignore = "release performance baseline"]
fn terminal_workloads() {
    let _load = timing::CpuLoad::from_env();
    // Run snapshots first so the Windows high-water mark excludes egui and its fonts.
    {
        let mut screen = Screen::new(COLS, ROWS, HISTORY);
        for i in 0..HISTORY + usize::from(ROWS) {
            screen.process(
                format!("\x1b[32m{i:05}\x1b[m  Finished compiling terminal worker\r\n").as_bytes(),
            );
        }
        assert_eq!(screen.vt().scrollback_len(), HISTORY);
        measure("snapshot_full_history", 41, || {
            black_box(screen.snapshot());
        });
        #[cfg(windows)]
        report_peak_working_set();
    }

    // A CLI-style redraw with a coloured status, box borders, a URL, and mouse reporting.
    let mut redraw = String::from("\x1b[H");
    for row in 0..ROWS {
        if row > 0 {
            redraw.push_str("\r\n");
        }
        if row % 8 == 0 {
            redraw.push_str(&"─".repeat(usize::from(COLS) - 1));
        } else {
            redraw.push_str(
                "│ \x1b[36mworking\x1b[m  crates/app/src/terminal.rs  https://example.test/task",
            );
        }
    }
    let mut screen = Screen::new(COLS, ROWS, HISTORY);
    screen.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
    measure("parse_tui_redraw", 151, || {
        black_box(screen.process(redraw.as_bytes()));
    });
    let ctx = egui::Context::default();
    pane_frame(&ctx, &mut screen, vec![]);
    let mut time = 1.0;
    measure("redraw_and_type", 151, || {
        screen.process(redraw.as_bytes());
        time += 1.0;
        let (bytes, _) = pane_run(&ctx, &mut screen, time, vec![Event::Text("x".into())]);
        assert_eq!(bytes, b"x");
    });
    let events = drag(&ctx, (1, 2), (1, 8), Modifiers::SHIFT);
    measure("redraw_and_shift_drag", 151, || {
        for event in &events {
            screen.process(redraw.as_bytes());
            time += 1.0;
            let (bytes, commands) = pane_run(&ctx, &mut screen, time, vec![event.clone()]);
            assert!(bytes.is_empty());
            if matches!(event, Event::PointerButton { pressed: false, .. }) {
                assert_eq!(copies(&commands), ["working"]);
            }
        }
    });

    // Another viewer can size the session wider than this window.
    let mut wide = Screen::new(400, ROWS, 0);
    let border = "─".repeat(400);
    wide.process(vec![border; usize::from(ROWS)].join("\r\n").as_bytes());
    measure("wide_terminal_pane", 151, || {
        time += 1.0;
        let (bytes, _) = pane_run(&ctx, &mut wide, time, vec![Event::Text("x".into())]);
        assert_eq!(bytes, b"x");
    });
}
