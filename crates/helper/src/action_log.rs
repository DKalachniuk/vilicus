//! Structured, machine-local action timings shared by the desktop, gateway and MCP processes.
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub use vilicus_protocol::ActionSource;
use vilicus_protocol::{ActionRecord, LogQuery};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
static LOGGER: OnceLock<Logger> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

struct Logger {
    dir: PathBuf,
    tx: mpsc::SyncSender<Message>,
}

impl Logger {
    fn flush(&self) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .try_send(Message::Flush(tx))
            .map_err(|e| io::Error::other(e.to_string()))?;
        rx.recv_timeout(Duration::from_secs(1))
            .map_err(io::Error::other)
    }
}

enum Message {
    Record(ActionRecord),
    Flush(mpsc::Sender<()>),
}

/// Keep this guard for the lifetime of the component so its last actions get written on exit.
pub struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(log) = LOGGER.get() {
            let _ = log.flush();
        }
    }
}

pub fn init() -> Guard {
    LOGGER.get_or_init(|| {
        let dir = crate::log::default_file().with_file_name("actions");
        let (tx, rx) = mpsc::sync_channel(2048);
        let folder = dir.clone();
        let _ = std::thread::Builder::new()
            .name("action-log".into())
            .spawn(move || write_queue(&folder, rx));
        Logger { dir, tx }
    });
    Guard
}

fn write_queue(dir: &Path, rx: mpsc::Receiver<Message>) {
    let mut records = Vec::with_capacity(64);
    while let Ok(first) = rx.recv() {
        let mut flush = None;
        records.clear();
        for message in std::iter::once(first).chain(rx.try_iter()).take(64) {
            match message {
                Message::Record(record) => records.push(record),
                Message::Flush(done) => {
                    flush = Some(done);
                    break;
                }
            }
        }
        if let Some(first) = records.first_mut() {
            let lost = LOST.swap(0, Ordering::Relaxed);
            first.dropped = lost;
            if append(dir, &records, MAX_BYTES).is_err() {
                LOST.fetch_add(lost + records.len() as u64, Ordering::Relaxed);
            }
        }
        if let Some(done) = flush {
            let _ = done.send(());
        }
    }
}

/// Only pass a fixed operation name or a name already matched against the tool/route table.
pub struct Action {
    source: ActionSource,
    name: String,
    outcome: String,
    timestamp_ms: u64,
    start: Instant,
}

impl Action {
    pub fn start(source: ActionSource, name: &str) -> Self {
        Self {
            source,
            name: name.to_owned(),
            outcome: "handled".into(),
            timestamp_ms: crate::claude::now_ms(),
            start: Instant::now(),
        }
    }

    pub fn finish(mut self, outcome: &'static str) {
        self.outcome = outcome.into();
    }

    pub fn finish_http(mut self, status: u16) {
        self.outcome = status.to_string();
    }

    /// An already measured operation (widget frame or browser handler). Timestamp it on the
    /// recording machine so an incorrect browser clock cannot move entries across days.
    pub fn measured(source: ActionSource, name: &str, duration: Duration, outcome: &'static str) {
        let record = ActionRecord {
            timestamp_ms: crate::claude::now_ms().saturating_sub(duration.as_millis() as u64),
            duration_us: duration.as_micros().try_into().unwrap_or(u64::MAX),
            source,
            action: name.to_owned(),
            outcome: outcome.to_owned(),
            process_id: std::process::id(),
            dropped: 0,
        };
        enqueue(record);
    }
}

fn enqueue(record: ActionRecord) {
    if let Some(log) = LOGGER.get()
        && log.tx.try_send(Message::Record(record)).is_err()
    {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Action {
    fn drop(&mut self) {
        enqueue(ActionRecord {
            timestamp_ms: self.timestamp_ms,
            duration_us: self
                .start
                .elapsed()
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            source: self.source,
            action: std::mem::take(&mut self.name),
            outcome: if std::thread::panicking() {
                "panic".into()
            } else {
                std::mem::take(&mut self.outcome)
            },
            process_id: std::process::id(),
            dropped: 0,
        });
    }
}

// A stable lock file coordinates rotation across processes. Open the data file only
// after locking so a second writer cannot append to the renamed generation.
fn lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = crate::config::private_options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("actions.lock"))?;
    file.lock()?;
    Ok(file)
}

fn append(dir: &Path, records: &[ActionRecord], max: u64) -> io::Result<()> {
    let mut lines = Vec::new();
    for record in records {
        serde_json::to_writer(&mut lines, record)?;
        lines.push(b'\n');
    }
    let _lock = lock(dir)?;
    let path = dir.join("actions.jsonl");
    if let Ok(meta) = path.metadata()
        && meta.len() + lines.len() as u64 > max
    {
        fs::rename(&path, dir.join("actions.jsonl.1"))?;
    }
    crate::config::private_options()
        .append(true)
        .create(true)
        .open(path)?
        .write_all(&lines)
}

pub fn read(query: &LogQuery) -> io::Result<Vec<ActionRecord>> {
    match LOGGER.get() {
        Some(log) => {
            // Catch up with this helper when possible. A full queue still permits reading
            // the operations already on disk.
            let _ = log.flush();
            read_from(&log.dir, query)
        }
        None => Ok(Vec::new()),
    }
}

fn read_from(dir: &Path, query: &LogQuery) -> io::Result<Vec<ActionRecord>> {
    if !(1..=LogQuery::MAX_LIMIT).contains(&query.limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "limit must be 1 through 500",
        ));
    }
    let guard = lock(dir)?;
    let mut generations = Vec::new();
    for name in ["actions.jsonl.1", "actions.jsonl"] {
        let file = match File::open(dir.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let length = file.metadata()?.len();
        generations.push(std::io::Read::take(file, length));
    }
    // Rotation renames whole files. The open handles and captured lengths form a consistent
    // snapshot while readers filter its rows outside the writers' lock.
    drop(guard);
    let mut found = VecDeque::with_capacity(query.limit);
    for generation in generations {
        for line in BufReader::new(generation).lines() {
            if let Ok(record) = serde_json::from_str::<ActionRecord>(&line?)
                && query.matches(&record)
            {
                if found.len() == query.limit {
                    found.pop_front();
                }
                found.push_back(record);
            }
        }
    }
    Ok(found.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(timestamp_ms: u64) -> ActionRecord {
        ActionRecord {
            timestamp_ms,
            source: ActionSource::Ui,
            action: "terminal.copy".into(),
            duration_us: timestamp_ms * 1000,
            outcome: "ok".into(),
            process_id: 1,
            dropped: 0,
        }
    }

    #[test]
    fn rotation_keeps_the_latest_matches_across_two_generations() {
        let dir = tempfile::tempdir().unwrap();
        let width = (serde_json::to_vec(&event(1)).unwrap().len() + 1) as u64;
        for i in 1..=5 {
            append(dir.path(), &[event(i)], 2 * width).unwrap();
        }
        let mut query = LogQuery {
            limit: 3,
            min_duration_ms: 3,
            ..Default::default()
        };
        assert_eq!(
            read_from(dir.path(), &query).unwrap(),
            [event(3), event(4), event(5)]
        );
        query.limit = 1;
        assert_eq!(read_from(dir.path(), &query).unwrap(), [event(5)]);
        query.source = Some(ActionSource::Mcp);
        assert!(read_from(dir.path(), &query).unwrap().is_empty());
        query.source = None;
        query.since = 6;
        assert!(read_from(dir.path(), &query).unwrap().is_empty());
        query.limit = LogQuery::MAX_LIMIT + 1;
        assert!(read_from(dir.path(), &query).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3); // includes the lock
    }

    #[test]
    fn overlapping_writers_do_not_split_or_lose_records() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let path = dir.path();
                scope.spawn(move || {
                    for i in 0..10 {
                        append(path, &[event(worker * 10 + i)], MAX_BYTES).unwrap();
                    }
                });
            }
        });
        let mut rows = read_from(dir.path(), &LogQuery::default()).unwrap();
        rows.sort_by_key(|r| r.timestamp_ms);
        assert_eq!(rows, (0..40).map(event).collect::<Vec<_>>());
    }
}
