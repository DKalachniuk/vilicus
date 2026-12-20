//! The background part's side of the host channel: [`Hosts`] serves the pipe that session
//! hosts connect to, launches a host for each new session (a process of its own outside tests,
//! see [`HostLauncher`]), and keeps a [`HostLink`] for every connected session.
//!
//! The pipe is served from a thread of its own, with its own runtime. Each connection has a
//! reader task, which only ever runs `read_frame` to completion (frames are not cancel-safe)
//! and applies the host's messages in order, and a writer task, which sends one ordered queue.
//! A new host says hello and gets `welcome`, then `start`; a returning host (after a restart of
//! the background part) brings its session back with its hello. Hosts keep their sessions when
//! the background part stops, and connect to the next one.

use std::{
    collections::HashMap,
    fs, io,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow, bail};
use tokio::{
    io::{ReadHalf, WriteHalf},
    sync::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        watch,
    },
    task::{AbortHandle, JoinSet},
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::{
    autostart::{self, HostProcess},
    channel::{self, CHANNEL_VERSION, CtlMsg, HostMsg, StartSpec},
    host::{self, HostArgs},
    link::{HostLink, lock},
    log,
};

/// How long a spawn waits for its host's hello, and then for its session to start.
pub const SPAWN_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a viewer waits for its snapshot.
pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `close` waits for a host's connection to end.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connected host has to say hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a pipe instance that can't be made is tried again.
const SERVE_RETRY: Duration = Duration::from_secs(5);
/// While the instances of a registry that just stopped (in this process) may still be closing,
/// the first instance is tried again this often, for at most `QUICK_RETRY_FOR`.
#[cfg(windows)]
const QUICK_RETRY: Duration = Duration::from_millis(50);
#[cfg(windows)]
const QUICK_RETRY_FOR: Duration = Duration::from_secs(2);
/// How long `shutdown` lets what is queued for the hosts leave.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `shutdown` lets the runtime see the pipes' cancelled reads complete, which closes
/// them (dropping the runtime completes what is left).
const SETTLE: Duration = Duration::from_millis(50);
/// What a spawn whose host never answered says.
const NO_ANSWER: &str = "the session host didn't answer";
/// What a spawn whose host process ended before its hello says.
const ENDED_EARLY: &str = "the session host ended before it connected";
/// How often a spawn waiting for its hello checks that the host process still runs.
const EXIT_CHECK: Duration = Duration::from_millis(100);
/// What a spawn says while the registry stops.
const STOPPING: &str = "the background part is stopping";

/// How hosts are started.
#[derive(Debug, Clone)]
pub enum HostLauncher {
    /// `host::run` on a thread of this process: the sessions end with the process (tests).
    InProcess,
    /// `exe session-host …` processes, each started through `exe spawn-host …` outside this
    /// process's tree (see [`autostart::start_host`]): the sessions outlive this process.
    Process { exe: PathBuf },
    /// No host can be started: every spawn fails with this reason (e.g. the background part
    /// can't find its own exe).
    Unavailable(String),
}

/// `%LOCALAPPDATA%\vilicus\hosts`, next to `helper.log`: where the background part keeps the
/// hosts' markers.
pub fn markers_dir() -> PathBuf {
    log::default_file().with_file_name("hosts")
}

#[derive(Debug, Clone)]
pub struct HostsConfig {
    /// The host channel's pipe name.
    pub pipe: String,
    /// The folder of the hosts' marker files; no markers when `None`.
    pub markers: Option<PathBuf>,
    pub launcher: HostLauncher,
}

impl Default for HostsConfig {
    /// In-process hosts on a scratch pipe, without markers: safe for tests.
    fn default() -> HostsConfig {
        HostsConfig {
            pipe: channel::scratch_pipe_name("hub"),
            markers: None,
            launcher: HostLauncher::InProcess,
        }
    }
}

/// The session hosts of this background part and the pipe they connect to.
///
/// Methods documented as *blocking* wait on a host (its hello, start, snapshot or end); async
/// code calls them through `spawn_blocking`. Nothing waits under the registry's lock.
pub struct Hosts {
    shared: Arc<Shared>,
    /// The serving thread, until `shutdown` joins it.
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

/// What the serving thread and the connections share.
struct Shared {
    cfg: HostsConfig,
    on_change: Arc<dyn Fn() + Send + Sync>,
    registry: Mutex<Registry>,
    /// Wakes `wait_for_markers` when a session joins.
    joined: Condvar,
    /// True once stopping.
    stop: watch::Sender<bool>,
}

#[derive(Default)]
struct Registry {
    links: HashMap<Uuid, Arc<HostLink>>,
    /// Hosts launched for a spawn that haven't said hello yet.
    spawning: HashMap<Uuid, Spawning>,
    stopped: bool,
    /// The sessions the last `wait_for_markers` expected back: their hosts held their markers.
    expected: Vec<Uuid>,
}

struct Spawning {
    spec: StartSpec,
    events: mpsc::Sender<SpawnEvent>,
}

/// What a waiting spawn learns.
enum SpawnEvent {
    /// The host said hello and was sent its start; the queue to its connection.
    Hello(UnboundedSender<CtlMsg>),
    Started(Arc<HostLink>),
    Failed(String),
}

impl Hosts {
    /// Serves `cfg.pipe` on a thread of its own, with its own runtime. `on_change` is called
    /// (from that thread, or from the caller's in `remove` and `close_all`) whenever a session
    /// joins or leaves, or its title, size or status changes. Errs only if the thread or the runtime can't be made: a pipe that can't be
    /// served yet is logged and tried again.
    pub fn start(
        cfg: HostsConfig,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Arc<Hosts>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let shared = Arc::new(Shared {
            cfg,
            on_change,
            registry: Mutex::default(),
            joined: Condvar::new(),
            stop: watch::Sender::new(false),
        });
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("vilicus-hosts".into())
                .spawn(move || {
                    runtime.block_on(serve(shared));
                    // Completes what the pipes still have in flight, which closes them.
                    drop(runtime);
                })?
        };
        Ok(Arc::new(Hosts {
            shared,
            thread: Mutex::new(Some(thread)),
        }))
    }

    /// Starts session `id` (a new id, chosen by the caller) in a new host and returns it once
    /// it runs. A start that fails is an error with the host's reason; a host process that
    /// ends before its hello fails the spawn at once, and one that never answers is ended.
    /// Blocking: waits for the host (up to [`SPAWN_TIMEOUT`] for its hello, then as long for
    /// the start), and for its process to start (see [`autostart::start_host`]).
    pub fn spawn(&self, id: Uuid, spec: StartSpec) -> anyhow::Result<Arc<HostLink>> {
        // The only sender goes with the spawn (into the registry, then to the connection), so
        // the spawn learns at once when it is dropped (the connection or the registry ended).
        let (events, rx) = mpsc::channel();
        {
            let mut registry = lock(&self.shared.registry);
            if registry.stopped {
                bail!(STOPPING);
            }
            if registry.links.contains_key(&id) || registry.spawning.contains_key(&id) {
                bail!("session {id} exists already");
            }
            registry.spawning.insert(id, Spawning { spec, events });
        }
        let process = match self.launch(id) {
            Ok(process) => process,
            Err(e) => {
                self.forget(id);
                log::line(format!("session {id}: can't start its host: {e:#}"));
                return Err(e);
            }
        };

        // Its hello, while its process (if any) runs.
        let deadline = Instant::now() + SPAWN_TIMEOUT;
        let hello = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = match process {
                Some(_) => left.min(EXIT_CHECK),
                None => left,
            };
            match rx.recv_timeout(wait) {
                Ok(event) => break Some(event),
                // The registry stopped.
                Err(RecvTimeoutError::Disconnected) => break None,
                Err(RecvTimeoutError::Timeout) => {
                    let ended = process.as_ref().is_some_and(|p| !p.is_running());
                    if !ended && Instant::now() < deadline {
                        continue;
                    }
                    // A reader that took the spawn just now sent `Hello` under the registry's
                    // lock, so it is waiting by the time `forget` finds the spawn gone.
                    if !self.forget(id) {
                        break rx.try_recv().ok();
                    }
                    if let Some(process) = process.as_ref().filter(|_| ended) {
                        log::line(format!(
                            "session {id}: its host (pid {}) ended before it connected",
                            process.pid()
                        ));
                        bail!(ENDED_EARLY);
                    }
                    break None;
                }
            }
        };
        let out = match hello {
            Some(SpawnEvent::Hello(out)) => out,
            Some(SpawnEvent::Failed(error)) => return Err(anyhow!(error)),
            Some(SpawnEvent::Started(_)) | None => {
                // A host process is ended by `no_answer`; an in-process host ends by itself
                // after its start timeout. A late hello is refused.
                self.forget(id);
                return Err(self.no_answer(id, process.as_ref()));
            }
        };

        // Its start.
        match rx.recv_timeout(SPAWN_TIMEOUT) {
            Ok(SpawnEvent::Started(link)) => Ok(link),
            Ok(SpawnEvent::Failed(error)) => Err(anyhow!(error)),
            Ok(SpawnEvent::Hello(_)) | Err(_) => {
                // Nobody waits from here on: a `started` that comes later is closed by the
                // reader, one that came just now here.
                drop(rx);
                match self.remove(id) {
                    Some(link) => link.close(),
                    None => {
                        let _ = out.send(CtlMsg::Close);
                    }
                }
                Err(self.no_answer(id, process.as_ref()))
            }
        }
    }

    /// The session `id`, if its host is connected.
    pub fn get(&self, id: Uuid) -> Option<Arc<HostLink>> {
        lock(&self.shared.registry).links.get(&id).cloned()
    }

    /// Every connected session, in no particular order.
    pub fn all(&self) -> Vec<Arc<HostLink>> {
        lock(&self.shared.registry)
            .links
            .values()
            .cloned()
            .collect()
    }

    /// Ends session `id` and its host; false if there is no such session. Blocking: waits up
    /// to 5 s for the host's connection to end.
    pub fn close(&self, id: Uuid) -> bool {
        let Some(link) = self.remove(id) else {
            return false;
        };
        link.close();
        wait_closed(&[link]);
        true
    }

    /// Ends every session and its host, returning how many there were. Blocking: waits up to
    /// 5 s in all for the hosts' connections to end.
    pub fn close_all(&self) -> usize {
        self.close_all_ids().len()
    }

    pub(crate) fn close_all_ids(&self) -> Vec<Uuid> {
        let links: Vec<_> = lock(&self.shared.registry)
            .links
            .drain()
            .map(|(_, link)| link)
            .collect();
        if links.is_empty() {
            return Vec::new();
        }
        (self.shared.on_change)();
        for link in &links {
            link.close();
        }
        wait_closed(&links);
        links.iter().map(|link| link.id()).collect()
    }

    /// Waits for the hosts that ran before this background part started: returns (connected,
    /// expected). The markers that can be deleted belong to hosts that are gone and are
    /// removed; each one still held is a host expected back. Waits until every expected host
    /// has connected, or `timeout`; `(0, 0)` at once when none is expected. Blocking.
    pub fn wait_for_markers(&self, timeout: Duration) -> (usize, usize) {
        let Some(dir) = &self.shared.cfg.markers else {
            return (0, 0);
        };
        let deadline = Instant::now() + timeout;
        let expected = held_markers(dir);
        let mut registry = lock(&self.shared.registry);
        registry.expected.clone_from(&expected);
        loop {
            let connected = expected
                .iter()
                .filter(|id| registry.links.contains_key(id))
                .count();
            let left = deadline.saturating_duration_since(Instant::now());
            if connected == expected.len() || left.is_zero() || registry.stopped {
                return (connected, expected.len());
            }
            registry = self
                .shared
                .joined
                .wait_timeout(registry, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// The sessions the last [`Hosts::wait_for_markers`] expected back (their hosts were still
    /// running) that haven't connected yet: late, not gone.
    pub fn late(&self) -> Vec<Uuid> {
        let registry = lock(&self.shared.registry);
        (registry.expected.iter())
            .filter(|id| !registry.links.contains_key(id))
            .copied()
            .collect()
    }

    /// Stops serving and drops every connection: what is queued for a host still leaves
    /// first (up to 2 s), and every pipe instance is closed before this returns, so a new
    /// registry can serve the same name at once. The hosts keep their sessions and connect to
    /// the next background part; viewers' streams end. Blocking.
    pub fn shutdown(&self) {
        let Some(thread) = lock(&self.thread).take() else {
            return;
        };
        lock(&self.shared.registry).stopped = true;
        self.shared.stop.send_replace(true);
        // Never from the serving thread itself (it holds no `Hosts`, but be safe).
        if thread.thread().id() != thread::current().id() {
            let _ = thread.join();
        }
    }

    /// Starts the host of the spawn of `id`; returns its process if it runs in one.
    fn launch(&self, id: Uuid) -> anyhow::Result<Option<HostProcess>> {
        let cfg = &self.shared.cfg;
        match &cfg.launcher {
            HostLauncher::InProcess => {
                let args = HostArgs {
                    id,
                    pipe: cfg.pipe.clone(),
                    markers: cfg.markers.clone(),
                    start_timeout: host::START_TIMEOUT,
                };
                // Weak: the host runs as long as its session, and holds nothing of the registry.
                let shared = Arc::downgrade(&self.shared);
                thread::Builder::new()
                    .name(format!("session-host {id}"))
                    .spawn(move || {
                        // Errs only before it connects, so the spawn still waits for its hello.
                        if let Err(e) = host::run(args)
                            && let Some(shared) = shared.upgrade()
                            && let Some(spawn) = lock(&shared.registry).spawning.remove(&id)
                        {
                            let _ = spawn.events.send(SpawnEvent::Failed(format!("{e:#}")));
                        }
                    })
                    .context("starting the session host")?;
                Ok(None)
            }
            HostLauncher::Process { exe } => {
                let args = autostart::host_args(id, &cfg.pipe, cfg.markers.as_deref());
                let process =
                    autostart::start_host(exe, &args).context("starting the session host")?;
                Ok(Some(process))
            }
            HostLauncher::Unavailable(reason) => bail!("can't start a session host: {reason}"),
        }
    }

    /// Forgets the spawn of `id`; false if a host's hello took it already.
    fn forget(&self, id: Uuid) -> bool {
        lock(&self.shared.registry).spawning.remove(&id).is_some()
    }

    /// Why the spawn of `id` got no answer. While the registry runs, the host's `process` (if
    /// any) is ended: it never answered. While it stops, the host goes to the next background
    /// part.
    fn no_answer(&self, id: Uuid, process: Option<&HostProcess>) -> anyhow::Error {
        if lock(&self.shared.registry).stopped {
            return anyhow!(STOPPING);
        }
        if let Some(process) = process
            && process.end()
        {
            log::line(format!(
                "session {id}: its host (pid {}) didn't answer within {} s; ended it",
                process.pid(),
                SPAWN_TIMEOUT.as_secs()
            ));
        }
        anyhow!(NO_ANSWER)
    }

    /// Takes session `id` out of the list.
    fn remove(&self, id: Uuid) -> Option<Arc<HostLink>> {
        let link = lock(&self.shared.registry).links.remove(&id)?;
        (self.shared.on_change)();
        Some(link)
    }
}

impl Drop for Hosts {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Waits up to [`CLOSE_TIMEOUT`] in all for the connections of closed `links` to end.
fn wait_closed(links: &[Arc<HostLink>]) {
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    for link in links {
        if !link.wait_ended(deadline) {
            log::line(format!(
                "session {}: its host didn't end within {} s of being closed",
                link.id(),
                CLOSE_TIMEOUT.as_secs()
            ));
        }
    }
}

/// The ids of the markers in `dir` whose hosts still hold them; the others are removed.
fn held_markers(dir: &std::path::Path) -> Vec<Uuid> {
    /// What deleting a file another process holds without delete sharing fails with.
    #[cfg(windows)]
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for entry in entries.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        #[cfg(windows)]
        match fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => held.push(id),
            Err(e) => log::line(format!(
                "can't remove the marker {}: {e}",
                entry.path().display()
            )),
        }
        #[cfg(unix)]
        if let Ok(file) = fs::File::open(entry.path()) {
            match file.try_lock() {
                Ok(()) => {
                    let _ = fs::remove_file(entry.path());
                }
                Err(std::fs::TryLockError::WouldBlock) => held.push(id),
                Err(e) => log::line(format!(
                    "can't check marker {}: {e}",
                    entry.path().display()
                )),
            }
        }
    }
    held
}

/// The serving thread: accepts hosts until stopped, then closes every connection.
#[cfg(windows)]
async fn serve(shared: Arc<Shared>) {
    let mut stop = shared.stop.subscribe();
    let mut conns = Conns::default();
    if let Some(mut server) = instance(&shared.cfg.pipe, true, &mut stop).await {
        loop {
            let connected = tokio::select! {
                // Cancel-safe: no connection is lost when stopping wins.
                connected = server.connect() => connected,
                _ = stop.wait_for(|stopping| *stopping) => break,
            };
            // The next instance first, so a host never finds none.
            let Some(next) = instance(&shared.cfg.pipe, false, &mut stop).await else {
                break;
            };
            let pipe = std::mem::replace(&mut server, next);
            match connected {
                Ok(()) => conns.accept(pipe, &shared),
                Err(e) => {
                    log::line(format!("a session host failed to connect: {e}"));
                    // Keeps a lasting failure from spinning.
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    conns.close(&shared).await;
}

#[cfg(unix)]
async fn serve(shared: Arc<Shared>) {
    let mut stop = shared.stop.subscribe();
    let mut conns = Conns::default();
    let listener = loop {
        if *stop.borrow() {
            return;
        }
        match channel::listen(&shared.cfg.pipe) {
            Ok(listener) => break listener,
            Err(e) => log::line(format!("can't serve the host channel: {e}")),
        }
        tokio::select! {
            () = sleep(SERVE_RETRY) => {}
            _ = stop.wait_for(|stopping| *stopping) => return,
        }
    };
    loop {
        tokio::select! {
            result = listener.accept() => match result {
                Ok((stream, _)) => conns.accept(stream, &shared),
                Err(e) => {
                    log::line(format!("a session host failed to connect: {e}"));
                    sleep(Duration::from_millis(100)).await;
                }
            },
            _ = stop.wait_for(|stopping| *stopping) => break,
        }
    }
    conns.close(&shared).await;
}

/// Makes a pipe instance (`first`: the first one, which fails if the name is served already),
/// trying again until it works; `None` once stopping.
#[cfg(windows)]
async fn instance(
    pipe: &str,
    first: bool,
    stop: &mut watch::Receiver<bool>,
) -> Option<channel::Server> {
    let quick_until = Instant::now() + QUICK_RETRY_FOR;
    let mut logged: Option<String> = None;
    loop {
        let wait = match channel::create_server(pipe, first) {
            Ok(server) => {
                if logged.is_some() {
                    log::line(format!("serving the host channel {pipe}"));
                }
                return Some(server);
            }
            // A registry that stopped just now in this process may still be closing its
            // instances.
            Err(e)
                if first
                    && e.kind() == io::ErrorKind::PermissionDenied
                    && Instant::now() < quick_until =>
            {
                QUICK_RETRY
            }
            Err(e) => {
                let line = format!(
                    "can't serve the host channel {pipe}: {e}; trying again every {} s",
                    SERVE_RETRY.as_secs()
                );
                if logged.as_ref() != Some(&line) {
                    log::line(&line);
                    logged = Some(line);
                }
                SERVE_RETRY
            }
        };
        tokio::select! {
            () = sleep(wait) => {}
            _ = stop.wait_for(|stopping| *stopping) => return None,
        }
    }
}

/// The connections' tasks.
#[derive(Default)]
struct Conns {
    readers: JoinSet<()>,
    writers: JoinSet<()>,
}

impl Conns {
    /// Serves a connected host, if it runs as this user.
    fn accept(&mut self, pipe: channel::Server, shared: &Arc<Shared>) {
        // Tasks of connections that ended.
        while self.readers.try_join_next().is_some() {}
        while self.writers.try_join_next().is_some() {}
        match channel::client_is_same_user(&pipe) {
            Ok(true) => {}
            Ok(false) => {
                log::line("a process of another user connected to the host channel; dropped it");
                return;
            }
            Err(e) => {
                log::line(format!(
                    "can't check the user of a host channel client, dropped it: {e}"
                ));
                return;
            }
        }
        let (read, write) = tokio::io::split(pipe);
        let (out, queue) = unbounded_channel();
        let writer = self
            .writers
            .spawn(write_ctl(write, queue, shared.stop.subscribe()));
        self.readers
            .spawn(read_host(read, out, writer, shared.clone()));
    }

    /// Closes every connection: the writers send what is queued (they saw `stop`), then all
    /// tasks end, and the links with them.
    async fn close(mut self, shared: &Shared) {
        let _ = timeout(FLUSH_TIMEOUT, async {
            while self.writers.join_next().await.is_some() {}
        })
        .await;
        self.writers.shutdown().await;
        self.readers.shutdown().await;
        let links: Vec<_> = {
            let mut registry = lock(&shared.registry);
            registry.stopped = true;
            registry.spawning.clear();
            registry.links.drain().map(|(_, link)| link).collect()
        };
        for link in links {
            link.ended();
        }
        // Dropped pipes cancel their reads (and the listening one its connect); a pipe closes
        // once the runtime has seen that complete.
        sleep(SETTLE).await;
    }
}

/// A connection's writer: sends the queue in order until it closes, the pipe breaks or the
/// registry stops (then what is queued still leaves).
async fn write_ctl(
    mut write: WriteHalf<channel::Server>,
    mut queue: UnboundedReceiver<CtlMsg>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        // Only cancel-safe futures race here; a frame, once begun, is written to the end.
        let msg = tokio::select! {
            msg = queue.recv() => msg,
            _ = stop.wait_for(|stopping| *stopping) => break,
        };
        let Some(msg) = msg else {
            return;
        };
        if channel::write_frame(&mut write, &msg).await.is_err() {
            return;
        }
    }
    while let Ok(msg) = queue.try_recv() {
        if channel::write_frame(&mut write, &msg).await.is_err() {
            return;
        }
    }
}

/// What a connection is to the registry, after the hello.
enum Role {
    /// A new host that was sent its start, for the spawn waiting on `events`.
    Starting(mpsc::Sender<SpawnEvent>),
    /// A new host whose start failed; it ends.
    Failed,
    Session(Arc<HostLink>),
}

/// A connection's reader: the hello, then every message in order, until the connection ends.
async fn read_host(
    mut read: ReadHalf<channel::Server>,
    out: UnboundedSender<CtlMsg>,
    writer: AbortHandle,
    shared: Arc<Shared>,
) {
    // Cancelled only when the connection is given up anyway.
    let hello = match timeout(HELLO_TIMEOUT, channel::read_frame::<_, HostMsg>(&mut read)).await {
        Ok(Ok(Some(hello))) => hello,
        // Gone without a word.
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            log::line(format!("a session host sent a broken hello: {e}"));
            return;
        }
        Err(_) => {
            log::line(format!(
                "a session host said no hello within {} s; dropped it",
                HELLO_TIMEOUT.as_secs()
            ));
            return;
        }
    };
    // A refusal leaves through the writer, which ends once `out` is dropped here.
    let Some((id, mut role)) = welcome(hello, &out, &shared) else {
        return;
    };
    // A frame that isn't a message (or too large) ends the connection: the host is broken.
    while let Ok(Some(msg)) = channel::read_frame::<_, HostMsg>(&mut read).await {
        role = on_msg(id, role, msg, &out, &shared);
    }
    match role {
        Role::Session(link) => {
            let removed = {
                let mut registry = lock(&shared.registry);
                let current = registry
                    .links
                    .get(&id)
                    .is_some_and(|l| Arc::ptr_eq(l, &link));
                current && registry.links.remove(&id).is_some()
            };
            link.ended();
            if !link.is_closing() {
                log::line(format!("session {id}: its host ended unexpectedly"));
            }
            if removed {
                (shared.on_change)();
            }
        }
        Role::Starting(events) => {
            // Fails only when the spawn gave up.
            let _ = events.send(SpawnEvent::Failed(
                "the session host ended before its session started".into(),
            ));
        }
        Role::Failed => {}
    }
    writer.abort();
}

/// Answers a hello: the session's id and what the connection is, or `None` (and a refusal
/// queued, if any) if it isn't served.
fn welcome(hello: HostMsg, out: &UnboundedSender<CtlMsg>, shared: &Shared) -> Option<(Uuid, Role)> {
    let HostMsg::Hello {
        id, pid, session, ..
    } = hello
    else {
        log::line("a session host spoke before its hello; dropped it");
        return None;
    };
    let refuse = |line: String, reason: String| {
        log::line(line);
        let _ = out.send(CtlMsg::Refused { reason });
        None
    };
    let welcome = CtlMsg::Welcome {
        version: CHANNEL_VERSION,
        features: vec![],
    };
    let mut registry = lock(&shared.registry);
    if registry.stopped {
        // It connects to the next background part.
        return None;
    }
    match session {
        None => {
            let Some(Spawning { spec, events }) = registry.spawning.remove(&id) else {
                drop(registry);
                return refuse(
                    format!("session {id}: refused a new host (pid {pid}) nobody started"),
                    format!("nobody started session {id}"),
                );
            };
            // The welcome first: a host ignores everything before it.
            let _ = out.send(welcome);
            let _ = out.send(CtlMsg::Start { spec });
            // Under the lock, see `Hosts::spawn`.
            let _ = events.send(SpawnEvent::Hello(out.clone()));
            Some((id, Role::Starting(events)))
        }
        Some(info) => {
            if registry.links.contains_key(&id) {
                drop(registry);
                return refuse(
                    format!("session {id}: refused a second host (pid {pid}) for it"),
                    format!("session {id} is connected already"),
                );
            }
            // The welcome first, so it precedes whatever viewers ask.
            let _ = out.send(welcome);
            let link = Arc::new(HostLink::new(id, info, out.clone()));
            registry.links.insert(id, link.clone());
            drop(registry);
            log::line(format!("session {id}: its host (pid {pid}) connected"));
            shared.joined.notify_all();
            (shared.on_change)();
            Some((id, Role::Session(link)))
        }
    }
}

/// Applies a message on the connection of session `id`; returns what the connection is now.
fn on_msg(
    id: Uuid,
    role: Role,
    msg: HostMsg,
    out: &UnboundedSender<CtlMsg>,
    shared: &Shared,
) -> Role {
    let events = match role {
        Role::Session(link) => {
            if link.on_msg(msg) {
                (shared.on_change)();
            }
            return Role::Session(link);
        }
        Role::Starting(events) => events,
        Role::Failed => {
            if let HostMsg::Log { line } = msg {
                log::line(format!("session {id}: {line}"));
            }
            return Role::Failed;
        }
    };
    match msg {
        HostMsg::Started { info } => {
            let link = Arc::new(HostLink::new(id, info, out.clone()));
            {
                let mut registry = lock(&shared.registry);
                if registry.stopped {
                    return Role::Session(link);
                }
                registry.links.insert(id, link.clone());
            }
            if events.send(SpawnEvent::Started(link.clone())).is_ok() {
                shared.joined.notify_all();
                (shared.on_change)();
            } else {
                // The spawn gave up meanwhile: nobody wants this session.
                {
                    let mut registry = lock(&shared.registry);
                    if registry
                        .links
                        .get(&id)
                        .is_some_and(|l| Arc::ptr_eq(l, &link))
                    {
                        registry.links.remove(&id);
                    }
                }
                link.close();
            }
            Role::Session(link)
        }
        HostMsg::StartFailed { error } => {
            // Fails only when the spawn gave up; the host ends either way.
            let _ = events.send(SpawnEvent::Failed(error));
            Role::Failed
        }
        HostMsg::Log { line } => {
            log::line(format!("session {id}: {line}"));
            Role::Starting(events)
        }
        _ => Role::Starting(events),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_markers_live_next_to_the_log() {
        let dir = markers_dir();
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("hosts")));
        assert_eq!(dir.parent(), log::default_file().parent());
    }
}
