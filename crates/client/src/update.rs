//! Sending builds to helpers that run an older one.
//!
//! [`Offers`] (one per client, shared by every machine's task) knows which files this
//! computer can offer: its own exe, the exe the local helper runs from (when it is on a local
//! drive), and the other
//! processor type's `vilicus.exe` next to either in a `dist\<arch>\` layout. It reads them
//! again every [`ClientOptions::rescan`](crate::ClientOptions) on a blocking thread and
//! publishes the newest published build of each processor type that a release manifest next to
//! it, signed by a trusted publisher key, names exactly (see `vilicus-release`).
//!
//! Each machine's `Sender` decides, on its connection's task, whether the helper should get
//! one of them (`to_send`: connected with `update`, same processor type, an older build with
//! an id, not failed there, the same file (build id and SHA-256) not refused or broken off on
//! this connection). It sends at most one file per
//! connection at a time, in [`UPDATE_PIECE`] pieces, each only after the helper acknowledged
//! the one before, so typing never waits behind a queue of pieces. Files are opened and read on
//! blocking threads, which report back through a channel the connection's task waits on.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use tokio::{
    sync::{Notify, mpsc, watch},
    task::spawn_blocking,
    time::{Instant, sleep, sleep_until},
};
use tokio_tungstenite::tungstenite::Message;
use vilicus_build::{Arch, Build, BuildId, FileInfo};
use vilicus_protocol::{ClientMsg, FEATURE_UPDATE, UPDATE_MAX_SIZE, UPDATE_PIECE, UpdateStatus};
use vilicus_release::{Keys, Manifest, WINDOWS};

use crate::{ConnState, HelperBuild, MachineState, UpdateNote, Wake, connection::Out, lock};

/// How often the files that can be offered are read again.
pub const RESCAN: Duration = Duration::from_secs(60);
/// How long to wait before offering again to a helper that answered `busy`.
pub const BUSY_RETRY: Duration = Duration::from_secs(60);

/// A file this computer can send: the newest published build of one processor type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub path: PathBuf,
    pub build: Build,
    /// The file's length when it was read.
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
    /// The signed release manifest next to the file that names it (the text of
    /// `vilicus-release.json`), sent with the offer.
    pub manifest: String,
}

/// The offer for each processor type.
pub type Best = HashMap<Arch, Offer>;

/// The files this computer can offer, shared by every machine's task.
pub struct Offers {
    own_exe: Option<PathBuf>,
    /// The publisher keys a file's release manifest must be signed by.
    keys: Keys,
    rescan: Duration,
    /// The exe the local helper runs from, as its `auth_ok` said.
    local_exe: Mutex<Option<PathBuf>>,
    /// What each file said when it was last read.
    cache: Mutex<HashMap<PathBuf, Scanned>>,
    /// The latest scan's result; machines' tasks wait for changes.
    best: watch::Sender<Arc<Best>>,
    /// Asks for a scan now (the local exe changed, or an offered file did).
    wanted: Notify,
}

/// What a file said when it was read; valid while its length and modification time stay.
struct Scanned {
    len: u64,
    modified: Option<SystemTime>,
    /// The processor type and build, for a published build of a known processor type.
    offerable: Option<(Arch, Build)>,
    /// Computed only for a file that is offered.
    sha256: Option<String>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Offers {
    /// Offers `own_exe` (and, once a local helper reports it, its exe). The client reads
    /// them again every `rescan`.
    pub fn new(own_exe: Option<PathBuf>, rescan: Duration) -> Arc<Offers> {
        Offers::with_keys(own_exe, rescan, Keys::publisher())
    }

    /// [`Offers::new`], trusting `keys` instead of the publisher keys compiled in (tests).
    pub fn with_keys(own_exe: Option<PathBuf>, rescan: Duration, keys: Keys) -> Arc<Offers> {
        Arc::new(Offers {
            own_exe,
            keys,
            rescan,
            local_exe: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
            best: watch::Sender::new(Arc::new(Best::new())),
            wanted: Notify::new(),
        })
    }

    /// The files that may be offered: `own_exe` and `local_exe` (only on a local drive, see
    /// [`is_local_drive`]), each followed by the other processor type's `vilicus.exe` when it
    /// sits in `dist\arm64\` or `dist\x64\`; every path once.
    pub fn candidates(own_exe: Option<&Path>, local_exe: Option<&Path>) -> Vec<PathBuf> {
        let local_exe = local_exe.filter(|exe| is_local_drive(exe));
        let mut paths: Vec<PathBuf> = Vec::new();
        for exe in [own_exe, local_exe].into_iter().flatten() {
            for path in [Some(exe.to_owned()), dist_sibling(exe)]
                .into_iter()
                .flatten()
            {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    /// The newest published build per processor type among the candidates. Blocking: reads
    /// the files that are new or changed since the last call, and hashes the offered ones.
    pub fn best(&self) -> Best {
        let local = locked(&self.local_exe).clone();
        self.best_among(&Offers::candidates(
            self.own_exe.as_deref(),
            local.as_deref(),
        ))
    }

    /// [`Offers::best`] among `paths`: only files with a release manifest next to them, signed
    /// by one of the trusted keys, that names exactly that file.
    fn best_among(&self, paths: &[PathBuf]) -> Best {
        let mut cache = locked(&self.cache);
        cache.retain(|path, _| paths.contains(path));
        let mut best = Best::new();
        for path in paths {
            let Some(scanned) = scanned(&mut cache, path) else {
                continue;
            };
            let Some((arch, build)) = scanned.offerable.clone() else {
                continue;
            };
            let size = scanned.len;
            if best.get(&arch).is_some_and(|o| o.build.id >= build.id) {
                continue;
            }
            let Some((text, manifest)) = signed_manifest(path, &self.keys, arch, &build.id) else {
                continue;
            };
            // Hashed only for a file that would be the new offer.
            let Some(sha256) = hashed(&mut cache, path) else {
                continue;
            };
            if manifest
                .covers(build.id.as_str(), WINDOWS, arch, size, &sha256)
                .is_err()
            {
                continue;
            }
            best.insert(
                arch,
                Offer {
                    path: path.clone(),
                    build,
                    size,
                    sha256,
                    manifest: text,
                },
            );
        }
        best
    }

    /// Remembers the exe the local helper runs from; a change is scanned at once.
    pub(crate) fn set_local_exe(&self, exe: Option<PathBuf>) {
        let mut local = locked(&self.local_exe);
        if *local != exe {
            *local = exe;
            drop(local);
            self.wanted.notify_one();
        }
    }

    /// Asks for a scan now (an offered file changed under a sender).
    fn rescan_soon(&self) {
        self.wanted.notify_one();
    }
}

/// Whether `path` is an absolute path on a drive letter (`C:\…` or `\\?\C:\…`): never a share
/// (`\\server\…`, `\\?\UNC\…`), a device path (`\\.\…`) or a relative path. A path a helper
/// reports (for its exe) is only used then: whoever claims this computer's name must not make
/// the app read, offer or start a file elsewhere.
pub fn is_local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

/// For `...\dist\<arch>\<exe>`, `...\dist\<other arch>\vilicus.exe` (folder names in any
/// case).
fn dist_sibling(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    let dist = folder.parent()?;
    if !dist.file_name()?.to_str()?.eq_ignore_ascii_case("dist") {
        return None;
    }
    let other = match Arch::parse(&folder.file_name()?.to_str()?.to_ascii_lowercase())? {
        Arch::Arm64 => Arch::X64,
        Arch::X64 => Arch::Arm64,
    };
    Some(dist.join(other.as_str()).join("vilicus.exe"))
}

/// What `path` says, read again when its length or modification time changed; `None` when it
/// can't be read now (missing, or being written) or is larger than [`UPDATE_MAX_SIZE`] (never
/// read: no helper would take it).
fn scanned<'a>(cache: &'a mut HashMap<PathBuf, Scanned>, path: &Path) -> Option<&'a Scanned> {
    let Some((len, modified)) = stat(path).filter(|(len, _)| *len <= UPDATE_MAX_SIZE) else {
        cache.remove(path);
        return None;
    };
    let fresh = cache
        .get(path)
        .is_some_and(|s| s.len == len && s.modified == modified);
    if !fresh {
        let offerable = match vilicus_build::read_file(path) {
            Ok(FileInfo {
                arch: Some(arch),
                build: Some(build),
            }) if build.published => Some((arch, build)),
            // Not an exe, a development build, or two different stamps: never offered.
            Ok(_) => None,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => None,
            Err(_) => {
                cache.remove(path);
                return None;
            }
        };
        cache.insert(
            path.to_owned(),
            Scanned {
                len,
                modified,
                offerable,
                sha256: None,
            },
        );
    }
    cache.get(path)
}

/// The release manifest next to `path` (`vilicus-release.json` in its folder), with its text,
/// when one of `keys` signed it and it names a Windows file of processor type `arch` for build
/// `build`. Whether it names this very file (size and hash) is checked once the file is hashed.
fn signed_manifest(
    path: &Path,
    keys: &Keys,
    arch: Arch,
    build: &BuildId,
) -> Option<(String, Manifest)> {
    let manifest_path = path.with_file_name(vilicus_release::FILE_NAME);
    let len = fs::metadata(&manifest_path).ok()?.len();
    if len > vilicus_release::MAX_ENVELOPE as u64 {
        return None;
    }
    let text = fs::read_to_string(&manifest_path).ok()?;
    let manifest = vilicus_release::verify(&text, keys).ok()?.manifest;
    (manifest.build == build.as_str() && manifest.entry(WINDOWS, arch).is_some())
        .then_some((text, manifest))
}

/// The length and modification time of the file at `path`.
fn stat(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let meta = fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((meta.len(), meta.modified().ok()))
}

/// The SHA-256 of a scanned file, computed once. `None`, and the file is forgotten, when it
/// can't be read or changed meanwhile (the next scan reads it again).
fn hashed(cache: &mut HashMap<PathBuf, Scanned>, path: &Path) -> Option<String> {
    let entry = cache.get_mut(path)?;
    if let Some(sha256) = &entry.sha256 {
        return Some(sha256.clone());
    }
    let sha256 = vilicus_build::sha256_file(path).ok();
    match sha256 {
        Some(sha256) if stat(path) == Some((entry.len, entry.modified)) => {
            entry.sha256 = Some(sha256.clone());
            Some(sha256)
        }
        _ => {
            cache.remove(path);
            None
        }
    }
}

/// Scans every `rescan`, and when asked to; publishes a result that differs from the last.
/// Runs until the client's runtime ends.
pub(crate) async fn scan(offers: Arc<Offers>) {
    loop {
        let scanning = offers.clone();
        if let Ok(best) = spawn_blocking(move || scanning.best()).await {
            offers.best.send_if_modified(|current| {
                let changed = **current != best;
                if changed {
                    *current = Arc::new(best);
                }
                changed
            });
        }
        tokio::select! {
            () = sleep(offers.rescan) => {}
            () = offers.wanted.notified() => {}
        }
    }
}

/// What a connection refused or broke off: (build id, SHA-256). The same build with another
/// SHA-256 (e.g. a scan read it while `build-release.ps1` was still copying it) is another
/// file.
pub(crate) type Done = HashSet<(String, String)>;

/// The offer to send to the machine `s` now, if any: it is connected and announced `update`,
/// runs a build with an id that is older than the offer for its processor type, and neither
/// rejected that build before (its failed record) nor this file on this connection (`done`).
pub(crate) fn to_send<'a>(s: &MachineState, best: &'a Best, done: &Done) -> Option<&'a Offer> {
    if !matches!(s.conn, ConnState::Connected { .. })
        || !s.features.iter().any(|f| f == FEATURE_UPDATE)
    {
        return None;
    }
    let offer = best.get(&Arch::parse(s.helper.arch.as_deref()?)?)?;
    let running = BuildId::parse(s.helper.build.as_deref()?)?;
    let id = &offer.build.id;
    let failed_there = s
        .helper
        .failed
        .as_ref()
        .is_some_and(|f| f.build == id.as_str());
    let done_here = done.contains(&(id.as_str().to_owned(), offer.sha256.clone()));
    (offer.build.published && *id > running && !failed_there && !done_here).then_some(offer)
}

/// The note once the machine logged in again: a refusal or a broken transfer belonged to the
/// old connection, and an install is over once the helper reports that build (running, or
/// failed).
pub(crate) fn note_after_login(note: UpdateNote, helper: &HelperBuild) -> UpdateNote {
    match note {
        UpdateNote::Installing { build }
            if helper.build.as_deref() != Some(build.as_str())
                && helper.failed.as_ref().is_none_or(|f| f.build != build) =>
        {
            UpdateNote::Installing { build }
        }
        _ => UpdateNote::None,
    }
}

/// Sends builds to one machine, across its connections.
pub(crate) struct Sender {
    state: Arc<Mutex<MachineState>>,
    wake: Wake,
    offers: Arc<Offers>,
    best: watch::Receiver<Arc<Best>>,
    computer_name: String,
    busy_retry: Duration,
    /// Where blocking jobs report.
    jobs_tx: mpsc::UnboundedSender<Job>,
    jobs: mpsc::UnboundedReceiver<Job>,
    /// The id of the latest transfer; jobs of older ones are ignored.
    last_transfer: u64,
    conn: Conn,
}

/// What one connection knows about sending.
#[derive(Default)]
struct Conn {
    /// Files (build id, SHA-256) this helper refused or whose transfer broke off: not offered
    /// again on this connection.
    done: Done,
    /// The helper is installing what it got: nothing more on this connection.
    finished: bool,
    /// When to offer again after `busy`.
    retry_at: Option<Instant>,
    transfer: Option<Transfer>,
}

struct Transfer {
    id: u64,
    offer: Offer,
    /// The file, open from before `update_begin` on; `None` while a blocking job has it.
    file: Option<File>,
    phase: Phase,
}

enum Phase {
    /// The file is being opened; nothing was sent yet.
    Opening,
    /// `update_begin` went out; waiting for `go`, `busy` or `refused`.
    Offered,
    /// A piece is being read; nothing is in flight.
    Reading,
    /// A piece is in flight; waiting for `ack`, `installing` or `broken`.
    Sent,
    /// Reading the file failed. The protocol has no cancel, so a piece at an impossible offset
    /// went out: the helper discards the transfer (and frees its claim) and answers `broken`.
    Aborting { reason: String },
}

/// What a blocking job of transfer `id` reports.
pub(crate) enum Job {
    Opened {
        id: u64,
        result: Result<File, String>,
    },
    /// The `update_piece` frame for the bytes at `offset`, or why they couldn't be read.
    Read {
        id: u64,
        file: File,
        result: Result<Message, String>,
    },
}

/// What the machine's task should handle next.
pub(crate) enum Event {
    /// The offers changed: decide again.
    Changed,
    /// The wait after `busy` is over.
    Retry,
    Job(Job),
}

/// Sleeps until `at`; never returns when there is nothing to wait for.
async fn sleep_until_some(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Sender {
    pub(crate) fn new(
        state: Arc<Mutex<MachineState>>,
        wake: Wake,
        offers: Arc<Offers>,
        computer_name: String,
        busy_retry: Duration,
    ) -> Sender {
        let (jobs_tx, jobs) = mpsc::unbounded_channel();
        Sender {
            state,
            wake,
            best: offers.best.subscribe(),
            offers,
            computer_name,
            busy_retry,
            jobs_tx,
            jobs,
            last_transfer: 0,
            conn: Conn::default(),
        }
    }

    /// Sets the note and wakes the UI.
    fn note(&self, note: UpdateNote) {
        lock(&self.state).update = note;
        (self.wake)();
    }

    /// After a login, before the connection runs: the local helper's exe can be offered.
    pub(crate) fn connected(&mut self, hostname: &str, helper: &HelperBuild) {
        if !self.computer_name.is_empty() && hostname.eq_ignore_ascii_case(&self.computer_name) {
            self.offers
                .set_local_exe(helper.exe.as_deref().map(PathBuf::from));
        }
    }

    /// The connection runs (its state is in place): starts fresh and decides.
    pub(crate) fn online(&mut self) {
        self.conn = Conn::default();
        self.check();
    }

    /// The connection ended, and with it any transfer.
    pub(crate) fn disconnected(&mut self) {
        self.conn = Conn::default();
        let mut s = lock(&self.state);
        if matches!(s.update, UpdateNote::Sending { .. }) {
            s.update = UpdateNote::None;
            drop(s);
            (self.wake)();
        }
    }

    /// The next thing to handle. Cancel safe.
    pub(crate) async fn event(&mut self) -> Event {
        let retry_at = self.conn.retry_at;
        tokio::select! {
            // Never ends: `jobs_tx` is held here.
            Some(job) = self.jobs.recv() => Event::Job(job),
            // Fails only when the offers are gone, i.e. while the client is dropped.
            Ok(()) = self.best.changed() => Event::Changed,
            () = sleep_until_some(retry_at) => Event::Retry,
        }
    }

    pub(crate) fn on_event(&mut self, event: Event, out: &Out) {
        match event {
            Event::Changed => self.check(),
            Event::Retry => {
                self.conn.retry_at = None;
                self.check();
            }
            Event::Job(job) => self.on_job(job, out),
        }
    }

    /// Starts a transfer if the machine should get an offer now: its file is opened first.
    fn check(&mut self) {
        let conn = &self.conn;
        if conn.finished || conn.transfer.is_some() || conn.retry_at.is_some() {
            return;
        }
        let best = self.best.borrow_and_update().clone();
        let Some(offer) = to_send(&lock(&self.state), &best, &conn.done).cloned() else {
            return;
        };
        self.last_transfer += 1;
        let id = self.last_transfer;
        let (path, size) = (offer.path.clone(), offer.size);
        self.conn.transfer = Some(Transfer {
            id,
            offer,
            file: None,
            phase: Phase::Opening,
        });
        let jobs = self.jobs_tx.clone();
        spawn_blocking(move || {
            let result = open(&path, size);
            let _ = jobs.send(Job::Opened { id, result });
        });
    }

    /// The transfer `id`, if it is the current one.
    fn transfer(&mut self, id: u64) -> Option<&mut Transfer> {
        self.conn.transfer.as_mut().filter(|t| t.id == id)
    }

    fn on_job(&mut self, job: Job, out: &Out) {
        match job {
            Job::Opened { id, result } => {
                let Some(t) = self.transfer(id) else { return };
                match result {
                    Ok(file) => {
                        t.file = Some(file);
                        t.phase = Phase::Offered;
                        let offer = &t.offer;
                        send(
                            out,
                            &ClientMsg::UpdateBegin {
                                build: offer.build.id.as_str().to_owned(),
                                size: offer.size,
                                sha256: offer.sha256.clone(),
                                manifest: Some(offer.manifest.clone()),
                            },
                        );
                    }
                    // Changed or gone since the scan: offered again once scanned again.
                    Err(_) => {
                        self.conn.transfer = None;
                        self.offers.rescan_soon();
                    }
                }
            }
            Job::Read { id, file, result } => {
                let Some(t) = self.transfer(id) else { return };
                t.file = Some(file);
                match result {
                    Ok(frame) => {
                        t.phase = Phase::Sent;
                        // Fails only when the connection is ending.
                        let _ = out.send(frame);
                    }
                    Err(reason) => {
                        t.phase = Phase::Aborting { reason };
                        send(
                            out,
                            &ClientMsg::UpdatePiece {
                                offset: u64::MAX,
                                data: Vec::new(),
                            },
                        );
                    }
                }
            }
        }
    }

    /// The helper's answer to `update_begin` or `update_piece`.
    pub(crate) fn on_status(&mut self, status: UpdateStatus) {
        let Some(t) = &self.conn.transfer else {
            return;
        };
        let build = t.offer.build.id.as_str().to_owned();
        let size = t.offer.size;
        let (offered, sent) = match &t.phase {
            // Our own reason, not the helper's answer to the impossible piece.
            Phase::Aborting { reason } => {
                let reason = reason.clone();
                return self.end(UpdateNote::Broken { build, reason });
            }
            phase => (
                matches!(phase, Phase::Offered),
                matches!(phase, Phase::Sent),
            ),
        };
        match status {
            UpdateStatus::Go if offered => {
                self.read(0);
                self.note(UpdateNote::Sending {
                    build,
                    sent: 0,
                    size,
                });
            }
            UpdateStatus::Ack { next } if sent => {
                self.read(next);
                self.note(UpdateNote::Sending {
                    build,
                    sent: next,
                    size,
                });
            }
            UpdateStatus::Busy if offered => {
                self.conn.transfer = None;
                self.conn.retry_at = Some(Instant::now() + self.busy_retry);
            }
            UpdateStatus::Installing if sent => {
                self.conn.transfer = None;
                self.conn.finished = true;
                self.note(UpdateNote::Installing { build });
            }
            UpdateStatus::Refused { reason } => self.end(UpdateNote::Refused { build, reason }),
            UpdateStatus::Broken { reason } => self.end(UpdateNote::Broken { build, reason }),
            // Out of turn: not an answer this transfer waits for.
            _ => {}
        }
    }

    /// The transfer failed: its file isn't offered again on this connection. A newer offer
    /// that came meanwhile (its change was seen, but skipped during the transfer) goes now.
    fn end(&mut self, note: UpdateNote) {
        if let Some(t) = self.conn.transfer.take() {
            let offer = t.offer;
            self.conn
                .done
                .insert((offer.build.id.as_str().to_owned(), offer.sha256));
        }
        self.note(note);
        self.check();
    }

    /// Reads the piece at `offset` on a blocking thread.
    fn read(&mut self, offset: u64) {
        let Some(t) = self.conn.transfer.as_mut() else {
            return;
        };
        let Some(mut file) = t.file.take() else {
            return;
        };
        t.phase = Phase::Reading;
        let (id, size, path) = (t.id, t.offer.size, t.offer.path.clone());
        let jobs = self.jobs_tx.clone();
        spawn_blocking(move || {
            let result = read_piece(&mut file, &path, offset, size).map(|data| {
                // Encoded here too: 350 KB of JSON stay off the connection's task.
                Message::text(ClientMsg::UpdatePiece { offset, data }.to_json())
            });
            let _ = jobs.send(Job::Read { id, file, result });
        });
    }
}

fn send(out: &Out, msg: &ClientMsg) {
    // Fails only when the connection is ending.
    let _ = out.send(Message::text(msg.to_json()));
}

/// Opens an offered file, unless it changed size since it was scanned. Blocking.
fn open(path: &Path, size: u64) -> Result<File, String> {
    let file = File::open(path).map_err(|e| format!("can't open {}: {e}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|e| format!("can't read {}: {e}", path.display()))?
        .len();
    if len != size {
        return Err(format!("{} changed since it was read", path.display()));
    }
    Ok(file)
}

/// The bytes at `offset` of `file` (at `path`, `size` bytes): one piece, or what is left.
/// Blocking.
fn read_piece(file: &mut File, path: &Path, offset: u64, size: u64) -> Result<Vec<u8>, String> {
    if offset >= size {
        return Err(format!(
            "the helper asked for byte {offset} of a {size}-byte file"
        ));
    }
    let len = (size - offset).min(UPDATE_PIECE as u64) as usize;
    let mut data = vec![0; len];
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.read_exact(&mut data))
        .map_err(|e| format!("can't read {}: {e}", path.display()))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use vilicus_build::{BuildId, sha256_file, testing::fake_exe};
    use vilicus_protocol::{FEATURE_PROJECTS, FEATURE_UPDATE, FailedUpdate};
    use vilicus_release::testing as signing;

    use super::*;
    use crate::{ConnState, DesktopState, MachineConfig};

    const ARM64: u16 = 0xAA64;
    const X64: u16 = 0x8664;
    const OLD: &str = "20261125T110000Z-aaaaaaa";
    const NEW: &str = "20261125T130000Z-bbbbbbb";
    const NEWEST: &str = "20261125T140000Z-ccccccc";

    fn build(id: &str, published: bool) -> Build {
        Build {
            id: BuildId::parse(id).expect("valid id"),
            published,
        }
    }

    /// What `best` should give for `path`, holding build `id` (published).
    fn offer_of(path: &Path, id: &str) -> Offer {
        Offer {
            path: path.to_owned(),
            build: build(id, true),
            size: fs::metadata(path).unwrap().len(),
            sha256: sha256_file(path).unwrap(),
            manifest: fs::read_to_string(path.with_file_name(vilicus_release::FILE_NAME)).unwrap(),
        }
    }

    /// Offers trusting test key 1.
    fn offers(own_exe: Option<PathBuf>) -> Arc<Offers> {
        Offers::with_keys(own_exe, RESCAN, signing::keys(1))
    }

    /// Writes a release manifest naming the stamped exe at `path` (alone), signed with test
    /// key `key`, into its folder.
    fn sign_with(key: u8, path: &Path) {
        let info = vilicus_build::read_file(path).unwrap();
        let (arch, stamp) = (info.arch.unwrap(), info.build.unwrap());
        let size = fs::metadata(path).unwrap().len();
        let sha = sha256_file(path).unwrap();
        let text = signing::signed(
            &signing::key(key),
            stamp.id.as_str(),
            &[(WINDOWS, arch, size, &sha)],
        );
        fs::write(path.with_file_name(vilicus_release::FILE_NAME), text).unwrap();
    }

    /// Writes `bytes` as `<dir>\<folder>\vilicus.exe`; signed when `signed`.
    fn exe_in(dir: &Path, folder: &str, bytes: Vec<u8>, signed: bool) -> PathBuf {
        let path = dir.join(folder).join("vilicus.exe");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        if signed {
            sign_with(1, &path);
        }
        path
    }

    #[cfg(windows)]
    #[test]
    fn candidates_add_the_other_dist_folder() {
        let p = PathBuf::from;
        let arm = p(r"C:\x\dist\arm64\vilicus.exe");
        let x64 = p(r"C:\x\dist\x64\vilicus.exe");
        let tools = p(r"C:\tools\vilicus.exe");
        assert_eq!(
            Offers::candidates(Some(&arm), None),
            [arm.clone(), x64.clone()]
        );
        assert_eq!(
            Offers::candidates(Some(&tools), None),
            std::slice::from_ref(&tools)
        );
        assert_eq!(
            Offers::candidates(None, Some(&x64)),
            [x64.clone(), arm.clone()]
        );
        // Both, each with its sibling, and every file once.
        assert_eq!(
            Offers::candidates(Some(&tools), Some(&arm)),
            [tools.clone(), arm.clone(), x64.clone()]
        );
        assert_eq!(
            Offers::candidates(Some(&arm), Some(&x64)),
            [arm.clone(), x64.clone()]
        );
        // Folder names in any case; only `dist\<arch>` counts.
        assert_eq!(
            Offers::candidates(Some(&p(r"D:\b\Dist\X64\vilicus.exe")), None),
            [
                p(r"D:\b\Dist\X64\vilicus.exe"),
                p(r"D:\b\Dist\arm64\vilicus.exe")
            ]
        );
        let elsewhere = p(r"C:\x\build\arm64\vilicus.exe");
        assert_eq!(Offers::candidates(Some(&elsewhere), None), [elsewhere]);
        assert!(Offers::candidates(None, None).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn only_absolute_local_drive_paths_count() {
        let local = [
            r"C:\x\vilicus.exe",
            r"d:\dist\x64\vilicus.exe",
            r"\\?\C:\x\vilicus.exe",
        ];
        let not_local = [
            r"\\server\share\vilicus.exe",
            r"\\?\UNC\server\share\vilicus.exe",
            r"\\.\C:\x\vilicus.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\vilicus.exe",
            r"vilicus.exe",
            r"dist\x64\vilicus.exe",
            r"\x\vilicus.exe",
            r"C:vilicus.exe",
            "",
        ];
        for path in local {
            assert!(is_local_drive(Path::new(path)), "{path}");
        }
        for path in not_local {
            assert!(!is_local_drive(Path::new(path)), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_helper_exe_off_a_local_drive_is_no_candidate() {
        let p = PathBuf::from;
        let own = p(r"C:\tools\vilicus.exe");
        for local in [
            r"\\server\share\dist\arm64\vilicus.exe",
            r"\\?\UNC\server\share\dist\arm64\vilicus.exe",
            r"dist\arm64\vilicus.exe",
        ] {
            // Neither the path nor its `dist` sibling.
            assert!(
                Offers::candidates(None, Some(&p(local))).is_empty(),
                "{local}"
            );
            assert_eq!(
                Offers::candidates(Some(&own), Some(&p(local))),
                std::slice::from_ref(&own),
                "{local}"
            );
        }
        let verbatim = p(r"\\?\C:\x\dist\arm64\vilicus.exe");
        assert_eq!(
            Offers::candidates(None, Some(&verbatim)),
            [verbatim.clone(), p(r"\\?\C:\x\dist\x64\vilicus.exe")]
        );
    }

    #[test]
    fn a_file_over_the_size_limit_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = exe_in(
            dir.path(),
            "big",
            fake_exe(ARM64, Some(&format!("{NEW}|1"))),
            true,
        );
        // One byte too many; the rest reads as zeros.
        fs::OpenOptions::new()
            .write(true)
            .open(&big)
            .unwrap()
            .set_len(UPDATE_MAX_SIZE + 1)
            .unwrap();
        let small = exe_in(
            dir.path(),
            "small",
            fake_exe(ARM64, Some(&format!("{OLD}|1"))),
            true,
        );
        let offers = offers(None);
        let best = offers.best_among(&[big.clone(), small.clone()]);
        assert_eq!(best, Best::from([(Arch::Arm64, offer_of(&small, OLD))]));
    }

    #[test]
    fn best_picks_the_newest_published_per_arch() {
        let dir = tempfile::tempdir().unwrap();
        let file =
            |name: &str, bytes: Vec<u8>, signed: bool| exe_in(dir.path(), name, bytes, signed);
        let old = file("old", fake_exe(ARM64, Some(&format!("{OLD}|1"))), true);
        let new = file("new", fake_exe(ARM64, Some(&format!("{NEW}|1"))), true);
        let plain = file("plain", fake_exe(ARM64, Some(&format!("{NEWEST}|0"))), true);
        let x64 = file(
            "x64",
            fake_exe(X64, Some("20261125T100000Z-ddddddd|1")),
            true,
        );
        let bare = file("bare", fake_exe(ARM64, None), false);
        // Newer, but signed by a key the window doesn't trust, or not signed at all.
        let untrusted = file(
            "untrusted",
            fake_exe(ARM64, Some("20261125T160000Z-fffffff|1")),
            false,
        );
        sign_with(2, &untrusted);
        let unsigned = file(
            "unsigned",
            fake_exe(ARM64, Some("20261125T170000Z-abcdefa|1")),
            false,
        );
        let missing = dir.path().join("missing").join("vilicus.exe");
        let paths = [
            old.clone(),
            new.clone(),
            plain,
            x64.clone(),
            bare,
            untrusted,
            unsigned.clone(),
            missing,
        ];
        let offers = offers(None);
        let expected = Best::from([
            (Arch::Arm64, offer_of(&new, NEW)),
            (Arch::X64, offer_of(&x64, "20261125T100000Z-ddddddd")),
        ]);
        assert_eq!(offers.best_among(&paths), expected);
        // Again, from the cache.
        assert_eq!(offers.best_among(&paths), expected);
        // A file that changed is read again, and its new manifest with it.
        let mut rebuilt = fake_exe(ARM64, Some("20261125T150000Z-eeeeeee|1"));
        rebuilt.extend_from_slice(b"longer than before");
        fs::write(&old, rebuilt).unwrap();
        sign_with(1, &old);
        assert_eq!(
            offers.best_among(&paths)[&Arch::Arm64],
            offer_of(&old, "20261125T150000Z-eeeeeee")
        );
        // A manifest that appears later makes a file offerable.
        sign_with(1, &unsigned);
        assert_eq!(
            offers.best_among(&paths)[&Arch::Arm64],
            offer_of(&unsigned, "20261125T170000Z-abcdefa")
        );
        // One that names another file of the same build (same length) does not.
        let mut same_length = fs::read(&unsigned).unwrap();
        *same_length.last_mut().unwrap() ^= 1;
        let impostor = file("impostor", same_length, false);
        fs::copy(
            unsigned.with_file_name(vilicus_release::FILE_NAME),
            impostor.with_file_name(vilicus_release::FILE_NAME),
        )
        .unwrap();
        fs::remove_file(unsigned.with_file_name(vilicus_release::FILE_NAME)).unwrap();
        let mut with_impostor = paths.to_vec();
        with_impostor.push(impostor);
        assert_eq!(
            offers.best_among(&with_impostor)[&Arch::Arm64],
            offer_of(&old, "20261125T150000Z-eeeeeee")
        );
    }

    #[cfg(windows)]
    #[test]
    fn best_reads_the_own_and_the_local_exe_and_their_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        for arch in ["arm64", "x64"] {
            fs::create_dir_all(dist.join(arch)).unwrap();
        }
        let own = dist.join("arm64").join("vilicus.exe");
        let sibling = dist.join("x64").join("vilicus.exe");
        let local = dir.path().join("vilicus.exe");
        fs::write(&own, fake_exe(ARM64, Some(&format!("{OLD}|1")))).unwrap();
        fs::write(&sibling, fake_exe(X64, Some(&format!("{OLD}|1")))).unwrap();
        fs::write(&local, fake_exe(ARM64, Some(&format!("{NEW}|1")))).unwrap();
        for exe in [&own, &sibling, &local] {
            sign_with(1, exe);
        }
        let offers = offers(Some(own.clone()));
        assert_eq!(
            offers.best(),
            Best::from([
                (Arch::Arm64, offer_of(&own, OLD)),
                (Arch::X64, offer_of(&sibling, OLD)),
            ])
        );
        offers.set_local_exe(Some(local.clone()));
        assert_eq!(offers.best()[&Arch::Arm64], offer_of(&local, NEW));
    }

    /// A connected machine with the `update` feature, running `OLD` (published) on arm64.
    fn machine(change: impl FnOnce(&mut MachineState)) -> MachineState {
        let mut s = MachineState::new(MachineConfig {
            name: "Studio".into(),
            address: "studio:7777".into(),
            token: "t".into(),
            ..Default::default()
        });
        s.conn = ConnState::Connected {
            hostname: "studio".into(),
            desktop: DesktopState::Active,
        };
        s.features = vec![FEATURE_PROJECTS.into(), FEATURE_UPDATE.into()];
        s.helper = HelperBuild {
            build: Some(OLD.into()),
            published: true,
            arch: Some("arm64".into()),
            exe: Some(r"C:\vilicus\vilicus.exe".into()),
            failed: None,
        };
        change(&mut s);
        s
    }

    fn failed(build: &str) -> Option<FailedUpdate> {
        Some(FailedUpdate {
            build: build.into(),
            reason: "didn't come up".into(),
        })
    }

    #[test]
    fn send_rule() {
        let offer = Offer {
            path: r"C:\dist\arm64\vilicus.exe".into(),
            build: build(NEW, true),
            size: 10,
            sha256: "ab".repeat(32),
            manifest: "signed".into(),
        };
        let best = Best::from([(Arch::Arm64, offer.clone())]);
        let unpublished = Best::from([(
            Arch::Arm64,
            Offer {
                build: build(NEW, false),
                ..offer.clone()
            },
        )]);
        let nothing = Best::new();
        let none: &[(&str, &str)] = &[];
        let sha_a = "ab".repeat(32);
        let sha_b = "cd".repeat(32);
        let this_file = [(NEW, sha_a.as_str())];
        let another_file = [(NEW, sha_b.as_str())];
        /// (name, machine, offers, done on this connection as (build, SHA-256), sent?)
        type Case<'a> = (
            &'a str,
            MachineState,
            &'a Best,
            &'a [(&'a str, &'a str)],
            bool,
        );
        let cases: Vec<Case> = vec![
            ("an older build", machine(|_| {}), &best, none, true),
            (
                "an older plain build",
                machine(|s| s.helper.published = false),
                &best,
                none,
                true,
            ),
            (
                "another build failed there",
                machine(|s| s.helper.failed = failed(NEWEST)),
                &best,
                none,
                true,
            ),
            (
                "no build id",
                machine(|s| s.helper.build = None),
                &best,
                none,
                false,
            ),
            (
                "not a build id",
                machine(|s| s.helper.build = Some("dev".into())),
                &best,
                none,
                false,
            ),
            (
                "another processor type",
                machine(|s| s.helper.arch = Some("x64".into())),
                &best,
                none,
                false,
            ),
            (
                "no processor type",
                machine(|s| s.helper.arch = None),
                &best,
                none,
                false,
            ),
            (
                "the same build",
                machine(|s| s.helper.build = Some(NEW.into())),
                &best,
                none,
                false,
            ),
            (
                "a newer build",
                machine(|s| s.helper.build = Some(NEWEST.into())),
                &best,
                none,
                false,
            ),
            (
                "this build failed there",
                machine(|s| s.helper.failed = failed(NEW)),
                &best,
                none,
                false,
            ),
            (
                "refused or broken on this connection",
                machine(|_| {}),
                &best,
                &this_file,
                false,
            ),
            (
                "the same build with another SHA-256 broke on this connection",
                machine(|_| {}),
                &best,
                &another_file,
                true,
            ),
            (
                "not connected",
                machine(|s| {
                    s.conn = ConnState::Offline {
                        reason: "gone".into(),
                    }
                }),
                &best,
                none,
                false,
            ),
            (
                "no update feature",
                machine(|s| s.features = vec![FEATURE_PROJECTS.into()]),
                &best,
                none,
                false,
            ),
            (
                "an unpublished offer",
                machine(|_| {}),
                &unpublished,
                none,
                false,
            ),
            ("nothing offered", machine(|_| {}), &nothing, none, false),
        ];
        for (name, s, best, done, send) in cases {
            let done: Done = done
                .iter()
                .map(|(b, sha)| (b.to_string(), sha.to_string()))
                .collect();
            assert_eq!(to_send(&s, best, &done), send.then_some(&offer), "{name}");
        }
    }

    #[test]
    fn notes_after_a_login() {
        let helper = |build: &str, failed_build: Option<&str>| HelperBuild {
            build: Some(build.into()),
            failed: failed_build.and_then(failed),
            ..HelperBuild::default()
        };
        let installing = UpdateNote::Installing { build: NEW.into() };
        let cases = [
            (
                UpdateNote::Refused {
                    build: NEW.into(),
                    reason: "r".into(),
                },
                helper(OLD, None),
                UpdateNote::None,
            ),
            (
                UpdateNote::Broken {
                    build: NEW.into(),
                    reason: "r".into(),
                },
                helper(OLD, None),
                UpdateNote::None,
            ),
            (
                UpdateNote::Sending {
                    build: NEW.into(),
                    sent: 5,
                    size: 10,
                },
                helper(OLD, None),
                UpdateNote::None,
            ),
            // Still waiting for a quiet moment, or restarting.
            (installing.clone(), helper(OLD, None), installing.clone()),
            (installing.clone(), helper(NEW, None), UpdateNote::None),
            (installing.clone(), helper(OLD, Some(NEW)), UpdateNote::None),
            (UpdateNote::None, helper(OLD, None), UpdateNote::None),
        ];
        for (before, helper, after) in cases {
            assert_eq!(
                note_after_login(before.clone(), &helper),
                after,
                "{before:?}"
            );
        }
    }

    /// A sender for `machine(|_| {})` (arm64, running `OLD`) with a file offered as `NEW`,
    /// and the frames it sends. It retries a busy helper after 10 ms.
    struct Exchange {
        sender: Sender,
        offers: Arc<Offers>,
        state: Arc<Mutex<MachineState>>,
        out: Out,
        frames: mpsc::UnboundedReceiver<Message>,
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Exchange {
        fn new(bytes: &[u8]) -> Exchange {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vilicus.exe");
            fs::write(&path, bytes).unwrap();
            let offers = Offers::new(None, RESCAN);
            let state = Arc::new(Mutex::new(machine(|_| {})));
            let sender = Sender::new(
                state.clone(),
                Arc::new(|| {}),
                offers.clone(),
                String::new(),
                Duration::from_millis(10),
            );
            let offer = Offer {
                path: path.clone(),
                build: build(NEW, true),
                size: bytes.len() as u64,
                sha256: sha256_file(&path).unwrap(),
                manifest: "signed".into(),
            };
            offers
                .best
                .send_replace(Arc::new(Best::from([(Arch::Arm64, offer)])));
            let (out, frames) = mpsc::unbounded_channel();
            Exchange {
                sender,
                offers,
                state,
                out,
                frames,
                path,
                _dir: dir,
            }
        }

        /// Handles the sender's next event (a finished job, or the end of a wait).
        async fn step(&mut self) {
            let event = tokio::time::timeout(Duration::from_secs(10), self.sender.event())
                .await
                .expect("an event");
            self.sender.on_event(event, &self.out);
        }

        /// What was sent since the last call.
        fn sent(&mut self) -> Vec<ClientMsg> {
            std::iter::from_fn(|| self.frames.try_recv().ok())
                .map(|frame| ClientMsg::from_json(frame.to_text().unwrap()).unwrap())
                .collect()
        }

        fn note(&self) -> UpdateNote {
            lock(&self.state).update.clone()
        }
    }

    #[tokio::test]
    async fn pieces_go_one_at_a_time_after_each_ack() {
        let bytes: Vec<u8> = (0..UPDATE_PIECE + 10).map(|i| (i % 251) as u8).collect();
        let (size, piece) = (bytes.len() as u64, UPDATE_PIECE as u64);
        let sending = |sent| UpdateNote::Sending {
            build: NEW.into(),
            sent,
            size,
        };
        let mut x = Exchange::new(&bytes);
        x.sender.online();
        x.step().await;
        let sha256 = sha256_file(&x.path).unwrap();
        assert_eq!(
            x.sent(),
            [ClientMsg::UpdateBegin {
                build: NEW.into(),
                size,
                sha256,
                manifest: Some("signed".into()),
            }]
        );
        // Out of turn: nothing was asked for yet.
        x.sender.on_status(UpdateStatus::Ack { next: 5 });
        x.sender.on_status(UpdateStatus::Installing);
        assert_eq!(x.note(), UpdateNote::None);

        x.sender.on_status(UpdateStatus::Go);
        assert_eq!(x.note(), sending(0));
        x.step().await;
        assert_eq!(
            x.sent(),
            [ClientMsg::UpdatePiece {
                offset: 0,
                data: bytes[..UPDATE_PIECE].to_vec()
            }]
        );
        // One piece in flight: nothing more until it is acknowledged.
        x.sender.on_status(UpdateStatus::Go);
        assert!(x.sent().is_empty());
        x.sender.on_status(UpdateStatus::Ack { next: piece });
        assert_eq!(x.note(), sending(piece));
        x.step().await;
        assert_eq!(
            x.sent(),
            [ClientMsg::UpdatePiece {
                offset: piece,
                data: bytes[UPDATE_PIECE..].to_vec()
            }]
        );
        x.sender.on_status(UpdateStatus::Installing);
        assert_eq!(x.note(), UpdateNote::Installing { build: NEW.into() });
        // Nothing more on this connection; the next one decides again.
        x.sender.check();
        assert!(x.sent().is_empty());
        x.sender.online();
        x.step().await;
        assert!(matches!(x.sent()[..], [ClientMsg::UpdateBegin { .. }]));
    }

    #[tokio::test]
    async fn busy_waits_and_a_refusal_ends_the_offer_on_this_connection() {
        let mut x = Exchange::new(b"some bytes");
        x.sender.online();
        x.step().await;
        assert_eq!(x.sent().len(), 1);
        x.sender.on_status(UpdateStatus::Busy);
        assert_eq!(x.note(), UpdateNote::None);
        // Not again before the wait is over.
        x.sender.check();
        assert!(x.sent().is_empty());
        x.step().await; // the wait ends
        x.step().await; // the file is open again
        assert!(matches!(x.sent()[..], [ClientMsg::UpdateBegin { .. }]));

        // A newer build is found while this offer waits for its answer.
        let mut newest = x.offers.best.borrow()[&Arch::Arm64].clone();
        newest.build = build(NEWEST, true);
        x.offers
            .best
            .send_replace(Arc::new(Best::from([(Arch::Arm64, newest)])));
        x.step().await;
        assert!(x.sent().is_empty(), "one offer at a time");

        x.sender.on_status(UpdateStatus::Refused {
            reason: "no".into(),
        });
        assert_eq!(
            x.note(),
            UpdateNote::Refused {
                build: NEW.into(),
                reason: "no".into()
            }
        );
        // The refused build isn't offered again, the newer one is.
        x.step().await;
        assert!(matches!(&x.sent()[..], [ClientMsg::UpdateBegin { build, .. }] if build == NEWEST));
    }

    #[tokio::test]
    async fn a_corrected_file_of_the_same_build_is_offered_after_a_break() {
        let mut x = Exchange::new(b"bytes read while being copied");
        x.sender.online();
        x.step().await;
        let first = sha256_file(&x.path).unwrap();
        assert!(
            matches!(&x.sent()[..], [ClientMsg::UpdateBegin { sha256, .. }] if *sha256 == first)
        );
        x.sender.on_status(UpdateStatus::Go);
        x.step().await;
        x.sent();
        x.sender.on_status(UpdateStatus::Broken {
            reason: "the file's SHA-256 doesn't match the announced one".into(),
        });
        // Not again on this connection: the same build with the same SHA-256.
        assert!(x.sender.conn.transfer.is_none());
        // The scan finds the finished copy: the same build id, another SHA-256.
        let bytes = b"the finished copy of the same build";
        fs::write(&x.path, bytes).unwrap();
        let corrected = Offer {
            path: x.path.clone(),
            build: build(NEW, true),
            size: bytes.len() as u64,
            sha256: sha256_file(&x.path).unwrap(),
            manifest: "signed again".into(),
        };
        x.offers
            .best
            .send_replace(Arc::new(Best::from([(Arch::Arm64, corrected.clone())])));
        x.step().await;
        assert!(
            x.sender.conn.transfer.is_some(),
            "the corrected file isn't offered on this connection"
        );
        x.step().await;
        assert_eq!(
            x.sent(),
            [ClientMsg::UpdateBegin {
                build: NEW.into(),
                size: corrected.size,
                sha256: corrected.sha256,
                manifest: Some("signed again".into()),
            }]
        );
    }

    #[tokio::test]
    async fn a_file_that_cant_be_read_ends_the_transfer() {
        let mut x = Exchange::new(&[7u8; 100]);
        x.sender.online();
        x.step().await;
        x.sent();
        // The file shrinks after it was opened.
        fs::OpenOptions::new()
            .write(true)
            .open(&x.path)
            .unwrap()
            .set_len(10)
            .unwrap();
        x.sender.on_status(UpdateStatus::Go);
        x.step().await;
        // The helper is made to discard what it has (and free its claim).
        assert_eq!(
            x.sent(),
            [ClientMsg::UpdatePiece {
                offset: u64::MAX,
                data: Vec::new()
            }]
        );
        x.sender.on_status(UpdateStatus::Broken {
            reason: "expected the piece at offset 0, got 18446744073709551615".into(),
        });
        let note = x.note();
        let UpdateNote::Broken { build, reason } = &note else {
            panic!("{note:?}");
        };
        assert_eq!(build, NEW);
        assert!(reason.starts_with("can't read "), "{reason}");
        x.sender.check();
        assert!(x.sent().is_empty());
    }
}
