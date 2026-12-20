//! Per-window diagnostics. The UI only merges numbers. Disk and OS sampling run on a worker.
mod store;
mod system;
pub(crate) use system::thread_cpu_us;

use eframe::egui;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vilicus_client::{Client, Outcome, RequestId, Uuid};
pub(crate) use vilicus_protocol::performance::{Counts, Sample};
use vilicus_protocol::performance::{PaneTiming, Recorder, Report, SlowFrame};

const PERIOD: Duration = Duration::from_secs(60);

pub(crate) struct Wake {
    origin: Instant,
    pending: AtomicU64,
}

impl Wake {
    fn tick(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64 + 1
    }
    pub fn notified(&self) {
        let _ = self
            .pending
            .compare_exchange(0, self.tick(), Ordering::Relaxed, Ordering::Relaxed);
    }
    pub fn take_delay(&self) -> u64 {
        match self.pending.swap(0, Ordering::Relaxed) {
            0 => 0,
            t => self.tick().saturating_sub(t),
        }
    }
}

fn ms(us: u64) -> f64 {
    us as f64 / 1000.0
}

fn value(v: Option<u64>) -> String {
    v.map_or_else(|| "n/a".into(), |n| n.to_string())
}

struct Preview {
    latest: Sample,
    report: String,
    payload: Report,
    warning: Option<String>,
}

#[derive(Default, Clone)]
struct Interval {
    counts: Counts,
    foreground_frames: Vec<SlowFrame>,
}

fn worker(
    dir: PathBuf,
    host: String,
    counts: Arc<Mutex<Interval>>,
    requests: mpsc::Receiver<()>,
    replies: mpsc::Sender<Preview>,
    ctx: egui::Context,
    period: Duration,
) {
    let mut start = Instant::now();
    let process = Recorder {
        started_ms: crate::feed_view::now_ms(),
        pid: std::process::id(),
        build: vilicus_build::current()
            .map(|b| b.id.as_str().to_owned())
            .unwrap_or_else(|| "development".into()),
    };
    let mut cpu = system::sample(None).1;
    let mut unsaved: Vec<Sample> = Vec::new();
    let mut error = store::prune(&dir, crate::feed_view::now_ms()).err();
    loop {
        let event = requests.recv_timeout(period.saturating_sub(start.elapsed()));
        let stop = event == Err(mpsc::RecvTimeoutError::Disconnected);
        let flush = stop || start.elapsed() >= period;
        let now = crate::feed_view::now_ms();
        let sampled_at = Instant::now();
        let (resources, next_cpu) = system::sample(cpu);
        let measured = {
            let mut counters = counts.lock().unwrap();
            if flush {
                std::mem::take(&mut *counters)
            } else {
                counters.clone()
            }
        };
        let sample = Sample {
            end_ms: now,
            interval_ms: (sampled_at - start).as_millis() as u64,
            counts: measured.counts,
            foreground_frames: measured.foreground_frames,
            process: Some(process.clone()),
            resources,
        };
        if flush {
            unsaved.retain(|r| r.end_ms >= now.saturating_sub(store::DAY));
            error = store::prune(&dir, now).err();
            match store::save(&dir, &sample) {
                Ok(()) => unsaved.retain(|r| {
                    if let Err(e) = store::save(&dir, r) {
                        error = Some(e);
                        true
                    } else {
                        false
                    }
                }),
                Err(e) => {
                    error = Some(e);
                    unsaved.push(sample.clone());
                }
            }
            start = sampled_at;
            cpu = next_cpu;
        }
        if stop {
            break;
        }
        if event.is_ok() {
            let mut warning = error
                .as_ref()
                .map(|e| format!("Couldn't maintain local metrics: {e}"));
            let mut history = match store::history(&dir, now) {
                Ok((rows, skipped)) => {
                    if skipped > 0 {
                        warning = Some(format!(
                            "Partial history: {skipped} unreadable metrics files."
                        ));
                    }
                    rows
                }
                Err(e) => {
                    warning = Some(format!("Saved history unavailable: {e}"));
                    Vec::new()
                }
            };
            history.extend(
                unsaved
                    .iter()
                    .filter(|r| r.end_ms >= now.saturating_sub(store::DAY))
                    .cloned(),
            );
            if !flush {
                history.push(sample.clone());
            }
            let payload = Report::summarize(&history, &host, &process.build, warning.is_some());
            let report = payload.text();
            let _ = replies.send(Preview {
                latest: sample,
                payload,
                report,
                warning,
            });
            ctx.request_repaint();
        }
    }
}

pub(crate) struct Performance {
    pub open: bool,
    pub wake: Arc<Wake>,
    counts: Arc<Mutex<Interval>>,
    requests: Option<mpsc::SyncSender<()>>,
    replies: mpsc::Receiver<Preview>,
    worker: Option<JoinHandle<()>>,
    preview: Option<Preview>,
    loading: bool,
    refresh_at: Instant,
    note: String,
    pending: Option<(usize, RequestId)>,
    dir: PathBuf,
}

impl Performance {
    pub fn new(ctx: egui::Context, host: String) -> Self {
        let dir = vilicus_helper::log::default_file().with_file_name("metrics");
        Self::in_directory(ctx, host, dir)
    }

    fn in_directory(ctx: egui::Context, host: String, dir: PathBuf) -> Self {
        let counts = Arc::new(Mutex::new(Interval::default()));
        let (tx, rx) = mpsc::sync_channel(1);
        let (reply, replies) = mpsc::channel();
        let thread_counts = counts.clone();
        let folder = dir.clone();
        let worker =
            thread::spawn(move || worker(folder, host, thread_counts, rx, reply, ctx, PERIOD));
        Self {
            open: false,
            wake: Arc::new(Wake {
                origin: Instant::now(),
                pending: AtomicU64::new(0),
            }),
            counts,
            requests: Some(tx),
            replies,
            worker: Some(worker),
            preview: None,
            loading: false,
            refresh_at: Instant::now(),
            note: String::new(),
            pending: None,
            dir,
        }
    }

    pub fn record(
        &self,
        mut frame: Counts,
        elapsed: Duration,
        focused: bool,
        pane: Option<PaneTiming>,
        cpu_start: Option<u64>,
    ) {
        frame.frames = 1;
        frame.frame_us = elapsed.as_micros() as u64;
        frame.max_frame_us = frame.frame_us;
        frame.slow_frames = u64::from(frame.frame_us >= 50_000);
        let slow = (focused && frame.slow_frames != 0).then(|| SlowFrame {
            end_ms: crate::feed_view::now_ms(),
            ui_us: frame.frame_us,
            cpu_us: cpu_start.and_then(|start| thread_cpu_us()?.checked_sub(start)),
            pane_us: frame.max_pane_us,
            lock_us: frame.max_lock_us,
            pane,
        });
        let mut interval = self.counts.lock().unwrap();
        if let Some(slow) = slow {
            interval.foreground_frames.push(slow);
        }
        interval.counts.merge(&frame);
    }

    pub fn show(&mut self) {
        self.open = true;
        if self.pending.is_none() {
            self.note.clear();
        }
        self.refresh();
    }

    fn refresh(&mut self) {
        if !self.loading {
            self.refresh_at = Instant::now() + PERIOD;
            self.loading = self.requests.as_ref().unwrap().try_send(()).is_ok();
            self.preview = None;
            if !self.loading {
                self.note = "The metrics recorder is unavailable.".into();
            }
        }
    }

    pub fn client_reset(&mut self) {
        if self.pending.take().is_some() {
            self.note = "Reconnected before the agent queue answered.".into();
        }
    }

    pub fn poll(&mut self, client: Option<&Client>) {
        if let Ok(result) = self.replies.try_recv() {
            self.loading = false;
            self.preview = Some(result);
        }
        if let Some((m, req)) = self.pending
            && let Some(answer) = client.and_then(|c| c.take_outcome(m, req))
        {
            self.pending = None;
            self.note = match answer {
                Outcome::Failed(e) => format!("Couldn't queue the report: {e}"),
                Outcome::Done => "Report queued for analysis.".into(),
                _ => "Unexpected response from the agent queue.".into(),
            };
        }
    }

    pub fn dialog(
        &mut self,
        ctx: &egui::Context,
        client: Option<&Client>,
        recipient: Option<(usize, Uuid, String)>,
    ) {
        if !self.open {
            return;
        }
        if Instant::now() >= self.refresh_at && !self.loading {
            self.refresh();
        }
        ctx.request_repaint_after(
            self.refresh_at
                .saturating_duration_since(Instant::now())
                .max(Duration::from_secs(1)),
        );
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("local performance")).show(ctx, |ui| {
            ui.set_max_width(580.0);
            ui.heading("Performance on this PC");
            ui.label(format!("Last 24 hours · {}", self.dir.display()));
            if self.loading {
                ui.label("Reading metrics…");
            }
            if let Some(preview) = &self.preview {
                let r = &preview.latest;
                let t = r.end_ms / 1000 % 86400;
                ui.strong(format!(
                    "Latest interval · {:02}:{:02}:{:02} UTC",
                    t / 3600,
                    t / 60 % 60,
                    t % 60
                ));
                egui::Grid::new("performance readings")
                    .striped(true)
                    .show(ui, |ui| {
                        for (label, reading) in [
                            (
                                "Longest UI pass",
                                format!("{:.2} ms", ms(r.counts.max_frame_us)),
                            ),
                            (
                                "Longest machine-lock wait",
                                format!("{:.2} ms", ms(r.counts.max_lock_us)),
                            ),
                            (
                                "Output received",
                                format!("{} KiB", r.counts.output_bytes / 1024),
                            ),
                            ("System CPU", format!("{} %", value(r.resources.cpu_pct))),
                            (
                                "Desktop private committed",
                                format!("{} MiB", value(r.resources.private_mib)),
                            ),
                            (
                                "Desktop working set",
                                format!("{} MiB", value(r.resources.rss_mib)),
                            ),
                            (
                                "Available RAM",
                                format!("{} MiB", value(r.resources.available_mib)),
                            ),
                        ] {
                            ui.label(label);
                            ui.monospace(reading);
                            ui.end_row();
                        }
                    });
                ui.collapsing("24-hour report for AI", |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(200.0)
                        .show(ui, |ui| {
                            ui.label(&preview.report);
                        });
                });
                if let Some(warning) = &preview.warning {
                    ui.label(warning);
                }
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.loading, egui::Button::new("Refresh"))
                    .clicked()
                {
                    self.refresh();
                }
                if let Some(preview) = &self.preview {
                    let report = &preview.report;
                    if ui.button("Copy for AI").clicked() {
                        ctx.copy_text(report.clone());
                        self.note = "Copied the report.".into();
                    }
                    if let (Some(client), Some((m, id, label))) = (client, recipient)
                        && ui
                            .add_enabled(
                                self.pending.is_none(),
                                egui::Button::new(format!(
                                    "Send to {}",
                                    crate::privacy::text(ctx, &label)
                                )),
                            )
                            .clicked()
                    {
                        let req = client.send_performance_report(m, id, preview.payload.clone());
                        self.pending = Some((m, req));
                        self.note = "Requesting delivery…".into();
                    }
                }
                close = ui.button("Close").clicked();
            });
            if !self.note.is_empty() {
                ui.label(crate::privacy::text(ctx, &self.note));
            }
        });
        if close || modal.should_close() {
            self.open = false;
            crate::terminal::focus(ctx);
        }
    }

    pub fn record_logic(&self, elapsed: Duration) {
        let mut counts = self.counts.lock().unwrap();
        counts.counts.max_logic_us = counts.counts.max_logic_us.max(elapsed.as_micros() as u64);
    }
}

impl Drop for Performance {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(thread) = self.worker.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
