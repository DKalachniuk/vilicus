use super::*;
use std::fs;

#[cfg(windows)]
#[test]
fn windows_samples_this_process_and_its_calling_thread() {
    let (resources, _) = system::sample(None);
    assert!(resources.rss_mib.is_some_and(|mib| mib > 0));
    assert!(resources.private_mib.is_some_and(|mib| mib > 0));
    assert!(system::thread_cpu_us().is_some());
}

#[test]
fn retention_trims_the_boundary_hour_and_leaves_other_files_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let hour = 3_600_000;
    let cutoff = hour * 2 + 5_000;
    let now = cutoff + store::DAY;
    for end_ms in [hour - 1, cutoff - 1, cutoff, now, now + 1] {
        store::save(
            dir,
            &Sample {
                end_ms,
                ..Default::default()
            },
        )
        .unwrap();
    }
    let unrelated = dir.join("other.json");
    fs::write(&unrelated, "keep").unwrap();
    store::prune(dir, now).unwrap();
    let (mut rows, skipped) = store::history(dir, now).unwrap();
    rows.sort_by_key(|r| r.end_ms);
    assert_eq!(
        rows.iter().map(|r| r.end_ms).collect::<Vec<_>>(),
        [cutoff, now]
    );
    assert_eq!(skipped, 0);
    let old = dir.join(format!("ui-v1-0-{}.json", std::process::id()));
    assert!(!old.exists());
    let boundary = dir.join(format!("ui-v1-2-{}.json", std::process::id()));
    let kept: Vec<Sample> = serde_json::from_slice(&fs::read(boundary).unwrap()).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].end_ms, cutoff);
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
    fs::write(dir.join("ui-v1-2-1234567.json"), "truncated").unwrap();
    assert_eq!(store::history(dir, now).unwrap().1, 1);
}

fn preview(perf: &mut Performance) -> String {
    perf.show();
    let result = perf.replies.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(result.warning.is_none(), "{:?}", result.warning);
    perf.loading = false;
    result.report
}

#[test]
fn history_loads_only_report_candidates_and_preserves_every_frame_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let frames: Vec<_> = (0..12)
        .map(|i| SlowFrame {
            end_ms: 100 + i,
            ui_us: 50_000 + i,
            ..Default::default()
        })
        .collect();
    let sample = Sample {
        end_ms: 120,
        foreground_frames: frames.clone(),
        ..Default::default()
    };
    store::save(tmp.path(), &sample).unwrap();
    let (history, skipped) = store::history(tmp.path(), 125).unwrap();
    assert_eq!(skipped, 0);
    let mut loaded: Vec<_> = history[0]
        .foreground_frames
        .iter()
        .map(|f| f.ui_us)
        .collect();
    loaded.sort_unstable();
    assert_eq!(loaded, [50_007, 50_008, 50_009, 50_010, 50_011]);
    let path = tmp
        .path()
        .join(format!("ui-v1-0-{}.json", std::process::id()));
    let saved: Vec<Sample> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved[0].foreground_frames, frames);
}

#[test]
fn live_report_shutdown_flush_and_restart_preserve_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let start = || {
        Performance::in_directory(
            egui::Context::default(),
            "test PC".into(),
            tmp.path().into(),
        )
    };
    let mut perf = start();
    perf.record(
        Counts {
            output_chunks: 2,
            output_bytes: 4096,
            copies: 1,
            ..Default::default()
        },
        Duration::from_millis(70),
        true,
        Some(PaneTiming {
            changed_rows: 2,
            ..Default::default()
        }),
        None,
    );
    let first = preview(&mut perf);
    assert!(first.contains("UI passes: 1 (1 took ≥50 ms)"));
    assert!(first.contains("4096 bytes in 2 chunks"));
    assert!(first.contains("Completed selections copied: 1"));
    assert!(first.contains("2 changed rows"));
    assert!(
        store::history(tmp.path(), crate::feed_view::now_ms())
            .unwrap()
            .0
            .is_empty()
    );
    drop(perf);
    let mut next = start();
    next.record(
        Counts::default(),
        Duration::from_millis(4),
        false,
        None,
        None,
    );
    next.record(
        Counts::default(),
        Duration::from_millis(100),
        false,
        None,
        None,
    );
    let text = preview(&mut next);
    assert!(text.contains("UI passes: 3 (2 took ≥50 ms), mean 58.00 ms, max 100.00 ms."));
    assert_eq!(text.matches("max UI lock wait").count(), 1);
    assert!(text.len() < vilicus_helper::claude::MESSAGE_MAX);
}

#[test]
fn wake_delay_starts_at_the_first_pending_notification() {
    let wake = Wake {
        origin: Instant::now(),
        pending: AtomicU64::new(0),
    };
    assert_eq!(wake.take_delay(), 0);
    wake.notified();
    let first = wake.pending.load(Ordering::Relaxed);
    wake.notified();
    assert_eq!(wake.pending.load(Ordering::Relaxed), first);
    wake.take_delay();
    assert_eq!(wake.take_delay(), 0);
}

#[test]
fn idle_window_flushes_on_the_timer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_owned();
    let counts = Arc::new(Mutex::new(Interval {
        counts: Counts {
            frames: 3,
            ..Default::default()
        },
        ..Default::default()
    }));
    let (tx, rx) = mpsc::channel();
    let (reply, _replies) = mpsc::channel();
    let handle = thread::spawn(move || {
        worker(
            dir,
            "test".into(),
            counts,
            rx,
            reply,
            egui::Context::default(),
            Duration::from_millis(20),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (rows, _) = store::history(tmp.path(), crate::feed_view::now_ms()).unwrap();
        if rows.iter().any(|r| r.counts.frames == 3) {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    drop(tx);
    handle.join().unwrap();
    let (rows, _) = store::history(tmp.path(), crate::feed_view::now_ms()).unwrap();
    assert_eq!(rows.iter().map(|r| r.counts.frames).sum::<u64>(), 3);
}

#[test]
fn copy_and_queue_require_separate_clicks() {
    use egui::{Event, Modifiers, PointerButton, Pos2, Rect};
    use vilicus_client::MachineConfig;
    let tmp = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut perf = Performance::in_directory(ctx.clone(), "test PC".into(), tmp.path().into());
    perf.show();
    let result = perf.replies.recv_timeout(Duration::from_secs(5)).unwrap();
    let expected = result.report.clone();
    perf.preview = Some(result);
    perf.loading = false;
    let client = Client::new(
        vec![MachineConfig {
            name: "test".into(),
            address: "127.0.0.1:0".into(),
            ..Default::default()
        }],
        Arc::new(|| {}),
    );
    let run = |perf: &mut Performance, events: Vec<Event>| {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1000.0, 750.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |_| {
            perf.dialog(
                &ctx,
                Some(&client),
                Some((0, Uuid::nil(), "test agent".into())),
            )
        });
        output.textures_delta.clear();
        output
    };
    let button = |full: &egui::FullOutput, name: &str| {
        full.shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == name => {
                    Some(t.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect(name)
    };
    let click = |perf: &mut Performance, pos| {
        let event = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        run(perf, vec![Event::PointerMoved(pos), event(true)]);
        run(perf, vec![event(false)])
    };
    run(&mut perf, vec![]);
    let full = run(&mut perf, vec![]);
    assert!(perf.pending.is_none());
    let full = click(&mut perf, button(&full, "Copy for AI"));
    assert!(
        full.platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if *t == expected))
    );
    assert!(perf.pending.is_none());
    let full = run(&mut perf, vec![]);
    click(&mut perf, button(&full, "Send to test agent"));
    assert!(perf.pending.is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    while perf.pending.is_some() {
        perf.poll(Some(&client));
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(
        perf.note.contains("Couldn't queue the report"),
        "{}",
        perf.note
    );
}
