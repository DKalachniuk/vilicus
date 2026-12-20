//! Numeric desktop diagnostics. Both ends render the same analysis prompt.
use serde::{Deserialize, Serialize};
use std::fmt::Write;

pub const REPORTED_FRAMES: usize = 5;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub frames: u64,
    pub slow_frames: u64,
    pub frame_us: u64,
    pub max_frame_us: u64,
    #[serde(default)]
    pub max_logic_us: u64,
    pub max_wake_us: u64,
    pub max_lock_us: u64,
    pub max_pane_us: u64,
    pub max_parse_us: u64,
    #[serde(default)]
    pub snapshots: u64,
    #[serde(default)]
    pub max_replay_us: u64,
    pub output_bytes: u64,
    pub output_chunks: u64,
    pub input_batches: u64,
    pub input_bytes: u64,
    pub copies: u64,
    #[serde(default)]
    pub session_attaches: u64,
}

impl Counts {
    pub fn merge(&mut self, other: &Self) {
        self.frames += other.frames;
        self.slow_frames += other.slow_frames;
        self.frame_us += other.frame_us;
        self.max_frame_us = self.max_frame_us.max(other.max_frame_us);
        self.max_logic_us = self.max_logic_us.max(other.max_logic_us);
        self.max_wake_us = self.max_wake_us.max(other.max_wake_us);
        self.max_lock_us = self.max_lock_us.max(other.max_lock_us);
        self.max_pane_us = self.max_pane_us.max(other.max_pane_us);
        self.max_parse_us = self.max_parse_us.max(other.max_parse_us);
        self.snapshots += other.snapshots;
        self.max_replay_us = self.max_replay_us.max(other.max_replay_us);
        self.output_bytes += other.output_bytes;
        self.output_chunks += other.output_chunks;
        self.input_batches += other.input_batches;
        self.input_bytes += other.input_bytes;
        self.copies += other.copies;
        self.session_attaches += other.session_attaches;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub end_ms: u64,
    pub interval_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<Recorder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreground_frames: Vec<SlowFrame>,
    #[serde(flatten)]
    pub counts: Counts,
    #[serde(flatten)]
    pub resources: Resources,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    pub rss_mib: Option<u64>,
    pub private_mib: Option<u64>,
    pub available_mib: Option<u64>,
    pub cpu_pct: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorder {
    pub pid: u32,
    pub started_ms: u64,
    pub build: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneTiming {
    pub cols: u16,
    pub rows: u16,
    pub visible_cols: u16,
    pub visible_rows: u16,
    pub changed_rows: u16,
    pub input_us: u64,
    pub scan_us: u64,
    pub paint_us: u64,
    pub hover_us: u64,
    pub receiver_waiting: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SlowFrame {
    pub end_ms: u64,
    pub ui_us: u64,
    pub cpu_us: Option<u64>,
    pub lock_us: u64,
    pub pane_us: u64,
    pub pane: Option<PaneTiming>,
}

impl Sample {
    // Per-frame history stays in the hourly file. Only five individual frames travel.
    fn summary(&self) -> Self {
        Self {
            end_ms: self.end_ms,
            interval_ms: self.interval_ms,
            process: self.process.clone(),
            counts: self.counts.clone(),
            resources: self.resources.clone(),
            foreground_frames: Vec::new(),
        }
    }
}

fn ms(us: u64) -> f64 {
    us as f64 / 1000.0
}

fn value(v: Option<u64>) -> String {
    v.map_or_else(|| "n/a".into(), |n| n.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    host: String,
    os: String,
    arch: String,
    build: String,
    samples: usize,
    total: Counts,
    latest: Sample,
    worst: [Option<Sample>; 5],
    longest_wake: Option<Sample>,
    first_rss_mib: Option<u64>,
    peak_rss_mib: Option<u64>,
    min_available_mib: Option<u64>,
    partial: bool,
    #[serde(default)]
    foreground: [Option<(Recorder, SlowFrame)>; REPORTED_FRAMES],
    #[serde(default)]
    process_memory: Option<ProcessMemory>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ProcessMemory {
    first_ms: u64,
    samples: usize,
    first: Resources,
    peak_rss: Option<u64>,
    peak_private: Option<u64>,
}

impl Report {
    pub fn summarize(rows: &[Sample], host: &str, build: &str, partial: bool) -> Self {
        let mut total = Counts::default();
        for r in rows {
            total.merge(&r.counts);
        }
        let mut worst: Vec<_> = rows.iter().filter(|r| r.counts.frames > 0).collect();
        worst.sort_unstable_by_key(|r| std::cmp::Reverse((r.counts.max_frame_us, r.end_ms)));
        let latest = rows.iter().max_by_key(|r| r.end_ms);
        let mut frames: Vec<_> = rows
            .iter()
            .filter_map(|s| Some((s.process.as_ref()?, &s.foreground_frames)))
            .flat_map(|(p, frames)| frames.iter().map(move |f| (p, f)))
            .collect();
        frames.sort_unstable_by_key(|(_, f)| std::cmp::Reverse((f.ui_us, f.end_ms)));
        let process_memory = latest.and_then(|s| s.process.as_ref()).and_then(|process| {
            let matching = rows.iter().filter(|s| s.process.as_ref() == Some(process));
            let first = matching.clone().min_by_key(|s| s.end_ms)?;
            Some(ProcessMemory {
                first_ms: first.end_ms,
                first: first.resources.clone(),
                samples: matching.clone().count(),
                peak_rss: matching.clone().filter_map(|s| s.resources.rss_mib).max(),
                peak_private: matching.filter_map(|s| s.resources.private_mib).max(),
            })
        });
        Self {
            host: host.into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            build: build.into(),
            samples: rows.len(),
            total,
            latest: latest.map(Sample::summary).unwrap_or_default(),
            worst: std::array::from_fn(|i| worst.get(i).map(|r| r.summary())),
            longest_wake: rows
                .iter()
                .max_by_key(|r| r.counts.max_wake_us)
                .map(Sample::summary),
            foreground: std::array::from_fn(|i| frames.get(i).map(|&(p, f)| (p.clone(), *f))),
            process_memory,
            first_rss_mib: rows
                .iter()
                .filter(|r| r.resources.rss_mib.is_some())
                .min_by_key(|r| r.end_ms)
                .and_then(|r| r.resources.rss_mib),
            peak_rss_mib: rows.iter().filter_map(|r| r.resources.rss_mib).max(),
            min_available_mib: rows.iter().filter_map(|r| r.resources.available_mib).min(),
            partial,
        }
    }

    /// The receiving helper supplies the wording. Only short identifiers and numeric
    /// observations from the request appear in the prompt.
    pub fn text(&self) -> String {
        let label = |s: &str| {
            s.chars()
                .take(64)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        let total = &self.total;
        let mut text = format!(
            "Analyze terminal responsiveness and memory use on {}. Identify measured bottlenecks and explain what further evidence would help.\n\nVilicus desktop · last 24 hours · {} {} · current build {} · {} samples\n",
            label(&self.host),
            label(&self.os),
            label(&self.arch),
            label(&self.build),
            self.samples
        );
        let average = total.frame_us.checked_div(total.frames).unwrap_or(0);
        let _ = writeln!(
            text,
            "Longest UI logic pass: {:.2} ms.",
            ms(total.max_logic_us)
        );
        let _ = writeln!(
            text,
            "UI passes: {} ({} took ≥50 ms), mean {:.2} ms, max {:.2} ms.\nMaximum sampled machine-lock wait {:.2} ms, terminal pane {:.2} ms, output parse per chunk {:.2} ms.\nLongest client wake to next UI pass {:.2} ms (can include time hidden).\nTerminal output: {} bytes in {} chunks. Input queued: {} bytes in {} batches. Completed selections copied: {}.",
            total.frames,
            total.slow_frames,
            ms(average),
            ms(total.max_frame_us),
            ms(total.max_lock_us),
            ms(total.max_pane_us),
            ms(total.max_parse_us),
            ms(total.max_wake_us),
            total.output_bytes,
            total.output_chunks,
            total.input_bytes,
            total.input_batches,
            total.copies
        );
        let _ = writeln!(
            text,
            "Snapshots replayed: {}, longest {:.2} ms.\nDesktop working set across all samples, first / latest / peak: {} / {} / {} MiB. Lowest available system RAM: {} MiB.",
            total.snapshots,
            ms(total.max_replay_us),
            value(self.first_rss_mib),
            value(self.latest.resources.rss_mib),
            value(self.peak_rss_mib),
            value(self.min_available_mib)
        );
        let line = |text: &mut String, r: &Sample| {
            let t = (r.end_ms / 1000) % 86400;
            let _ = writeln!(
                text,
                "{:02}:{:02}:{:02} UTC (end {} ms, span {:.1} s): UI {:.2} ms, lock {:.2} ms, pane {:.2} ms, parse {:.2} ms, wake {:.2} ms, out {} B, CPU {}%, RSS {} MiB",
                t / 3600,
                t / 60 % 60,
                t % 60,
                r.end_ms,
                r.interval_ms as f64 / 1000.0,
                ms(r.counts.max_frame_us),
                ms(r.counts.max_lock_us),
                ms(r.counts.max_pane_us),
                ms(r.counts.max_parse_us),
                ms(r.counts.max_wake_us),
                r.counts.output_bytes,
                value(r.resources.cpu_pct),
                value(r.resources.rss_mib)
            );
            if let Some(p) = &r.process {
                let _ = writeln!(
                    text,
                    "  PID {} build {}, private committed {} MiB, {} session attaches, {} input batches.",
                    p.pid,
                    label(&p.build),
                    value(r.resources.private_mib),
                    r.counts.session_attaches,
                    r.counts.input_batches
                );
            }
        };
        if let (Some(p), Some(m)) = (&self.latest.process, &self.process_memory) {
            let _ = writeln!(
                text,
                "PID {} build {} (recorder start {} ms), {} samples from {} to {} ms. First / latest / peak working set {} / {} / {} MiB, private committed {} / {} / {} MiB.",
                p.pid,
                label(&p.build),
                p.started_ms,
                m.samples,
                m.first_ms,
                self.latest.end_ms,
                value(m.first.rss_mib),
                value(self.latest.resources.rss_mib),
                value(m.peak_rss),
                value(m.first.private_mib),
                value(self.latest.resources.private_mib),
                value(m.peak_private)
            );
        }
        if self.foreground.iter().any(Option::is_some) {
            text.push_str("\nSlowest individual focused UI passes (elapsed ms):\n");
            for (p, f) in self.foreground.iter().flatten() {
                let _ = write!(
                    text,
                    "End {} ms, PID {}, build {}, UI {:.2}, max UI lock wait {:.2}",
                    f.end_ms,
                    p.pid,
                    label(&p.build),
                    ms(f.ui_us),
                    ms(f.lock_us)
                );
                if let Some(cpu) = f.cpu_us {
                    let _ = write!(text, ", UI thread CPU {:.2}", ms(cpu));
                }
                if let Some(t) = f.pane {
                    let _ = write!(
                        text,
                        ", pane {:.2}, input/setup {:.2}, row scan {:.2}, row layout/paint {:.2}, hover {:.2}, grid {}x{}, visible {}x{}, {} changed rows, terminal receiver waiting {}",
                        ms(f.pane_us),
                        ms(t.input_us),
                        ms(t.scan_us),
                        ms(t.paint_us),
                        ms(t.hover_us),
                        t.cols,
                        t.rows,
                        t.visible_cols,
                        t.visible_rows,
                        t.changed_rows,
                        t.receiver_waiting
                    );
                }
                text.push('\n');
            }
        }
        if self.samples > 0 {
            text.push_str("\nLatest interval (timings are maxima, CPU is machine-wide):\n");
            line(&mut text, &self.latest);
            text.push_str("\nIntervals with the slowest UI passes:\n");
            for r in self.worst.iter().flatten() {
                line(&mut text, r);
            }
            if let Some(r) = self.longest_wake.as_ref()
                && r.counts.max_wake_us > 0
            {
                text.push_str("\nInterval with the longest client wake delay:\n");
                line(&mut text, r);
            }
        }

        if self.partial {
            text.push_str(
                "\nLocal storage reported an error. Historical coverage may be incomplete.",
            );
        }
        text.truncate(text.trim_end().len());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_intervals_and_reused_pids_do_not_mix_with_current_process_memory() {
        let mut old = serde_json::to_value(Sample::default()).unwrap();
        let fields = old.as_object_mut().unwrap();
        fields.remove("session_attaches");
        fields.remove("private_mib");
        fields.insert("rss_mib".into(), 900.into());
        let legacy: Sample = serde_json::from_value(old).unwrap();
        assert!(legacy.process.is_none());
        assert!(legacy.resources.private_mib.is_none());

        let sample = |start, end, size| Sample {
            end_ms: end,
            process: Some(Recorder {
                pid: 7,
                started_ms: start,
                build: "build".into(),
            }),
            resources: Resources {
                rss_mib: Some(size),
                private_mib: Some(size + 10),
                ..Default::default()
            },
            foreground_frames: vec![SlowFrame {
                end_ms: end,
                ui_us: end * 1000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut rows = vec![legacy, sample(1, 50, 500)];
        rows.extend((1..=6).rev().map(|n| sample(60, 60 + n, n)));
        let report = Report::summarize(&rows, "host", "build", false);
        let memory = report.process_memory.as_ref().unwrap();
        assert_eq!(memory.samples, 6);
        assert_eq!(memory.first.rss_mib, Some(1));
        assert_eq!(memory.peak_private, Some(16));
        assert_eq!(
            report
                .foreground
                .iter()
                .flatten()
                .map(|(_, f)| f.end_ms)
                .collect::<Vec<_>>(),
            [66, 65, 64, 63, 62]
        );
        assert!(report.latest.foreground_frames.is_empty());
        assert!(
            report
                .longest_wake
                .as_ref()
                .unwrap()
                .foreground_frames
                .is_empty()
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("foreground_frames")
        );
    }
}
