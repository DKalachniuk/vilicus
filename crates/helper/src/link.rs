//! The background part's end of one session host: a [`HostLink`] per session, with the
//! interface the hub and the server had on `session::Session`.
//!
//! A link keeps a copy of the session's info (from the host's hello or `started`, then its
//! `title`, `exited` and `resized`) and labels, and feeds viewers from the host's stream. It
//! reports the title steady ([`steady_title`]): Claude Code's spinner doesn't move it. The
//! screen lives only in the host: a viewer starts from a snapshot that comes back in the same
//! ordered stream as the output, and its receiver subscribes when that snapshot frame is read,
//! so its stream continues exactly where the snapshot ends. Output nobody is subscribed to is
//! dropped (after a reconnect, output can come before the first snapshot).
//!
//! The connection's reader (in `hosts`) applies the host's messages in order with
//! [`HostLink::on_msg`]; everything sent to the host goes through one ordered queue.

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

use tokio::sync::{broadcast, mpsc::UnboundedSender};
use uuid::Uuid;
use vilicus_protocol::{SessionInfo, SessionStatus};

use crate::{
    channel::{CtlMsg, HostInfo, HostMsg},
    hosts::SNAPSHOT_TIMEOUT,
    log,
    session::{Attachment, StreamItem},
};

/// How far a viewer may fall behind before it needs a fresh snapshot (as in `session.rs`).
const STREAM_CAPACITY: usize = 1024;

/// One session, run by a session host and reached through its connection.
pub struct HostLink {
    id: Uuid,
    /// What the host last told about the session, with the labels as last set.
    info: Mutex<HostInfo>,
    /// To the connection's writer, in order.
    out: UnboundedSender<CtlMsg>,
    stream: Mutex<Stream>,
    /// Set when the session is closed on purpose: the end of its connection is expected.
    closing: AtomicBool,
    /// Shell whose managed Codex terminal most recently reported an idle composer.
    idle_codex_shell: Mutex<Option<(u32, u64)>>,
    /// Whether the connection has ended; `ended_cv` wakes those waiting for that.
    ended: Mutex<bool>,
    ended_cv: Condvar,
}

/// The viewers' side.
struct Stream {
    /// `None` once the session is closed or its connection ended: viewers' streams end.
    tx: Option<broadcast::Sender<StreamItem>>,
    /// Viewers waiting for their snapshot, by request.
    waiting: HashMap<u64, mpsc::SyncSender<Attachment>>,
    next_request: u64,
}

impl HostLink {
    /// A link to session `id`, whose host's connection takes messages through `out`.
    pub(crate) fn new(id: Uuid, info: HostInfo, out: UnboundedSender<CtlMsg>) -> HostLink {
        HostLink {
            id,
            info: Mutex::new(info),
            out,
            stream: Mutex::new(Stream {
                tx: Some(broadcast::channel(STREAM_CAPACITY).0),
                waiting: HashMap::new(),
                next_request: 1,
            }),
            closing: AtomicBool::new(false),
            idle_codex_shell: Mutex::new(None),
            ended: Mutex::new(false),
            ended_cv: Condvar::new(),
        }
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn idle_codex_shell(&self) -> Option<(u32, u64)> {
        *lock(&self.idle_codex_shell)
    }

    pub fn info(&self) -> SessionInfo {
        let info = lock(&self.info);
        SessionInfo {
            busy: info.busy,
            id: self.id,
            command: info.command.clone(),
            cwd: info.cwd.clone(),
            title: steady_title(&info.title).into_owned(),
            started_at: info.started_at,
            status: info.status.clone(),
            cols: info.cols,
            rows: info.rows,
            project: info.project.clone(),
            task: info.task.clone(),
            codex: None,
            claude: None,
        }
    }

    pub fn status(&self) -> SessionStatus {
        lock(&self.info).status.clone()
    }

    /// The project and task labels.
    pub fn labels(&self) -> (Option<String>, Option<String>) {
        let info = lock(&self.info);
        (info.project.clone(), info.task.clone())
    }

    /// Replaces both labels, here and in the host, which keeps them for the next background
    /// part. Nothing is published until the hub says so.
    pub fn set_labels(&self, project: Option<String>, task: Option<String>) {
        let mut info = lock(&self.info);
        info.project = project.clone();
        info.task = task.clone();
        // Under the lock, so the host gets the changes in the order they were made here.
        self.send(CtlMsg::Labels { project, task });
    }

    /// Starts a viewer. The session takes the viewer's size only when nobody else is watching
    /// or about to. `None` if the host is gone or its snapshot doesn't come within
    /// [`SNAPSHOT_TIMEOUT`]. Blocking: waits for the host's snapshot.
    pub fn attach(&self, cols: u16, rows: u16) -> Option<Attachment> {
        self.viewer(Some((cols, rows)))
    }

    /// A fresh snapshot and stream for a viewer that fell behind; never resizes. Like
    /// [`HostLink::attach`], blocking and `None` if the host is gone.
    pub fn resubscribe(&self) -> Option<Attachment> {
        self.viewer(None)
    }

    /// Queues input for the shell, delivered in order without blocking the caller; dropped
    /// unless the session runs.
    pub fn write(&self, data: Vec<u8>) {
        if !data.is_empty() && self.status() == SessionStatus::Running {
            self.send(CtlMsg::Input { data });
        }
    }

    /// Asks the host to resize the session; the new size arrives as `resized`.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.send(CtlMsg::Resize { cols, rows });
    }

    fn viewer(&self, size: Option<(u16, u16)>) -> Option<Attachment> {
        let (tx, rx) = mpsc::sync_channel(1);
        let request = {
            let mut stream = lock(&self.stream);
            // A viewer waiting for its snapshot is watching already.
            let watched = stream.tx.as_ref()?.receiver_count() > 0 || !stream.waiting.is_empty();
            if let Some((cols, rows)) = size
                && !watched
            {
                // First, so the snapshot is taken at the new size.
                self.send(CtlMsg::Resize { cols, rows });
            }
            let request = stream.next_request;
            stream.next_request += 1;
            stream.waiting.insert(request, tx);
            self.send(CtlMsg::Snapshot { request });
            request
        };
        match rx.recv_timeout(SNAPSHOT_TIMEOUT) {
            Ok(attachment) => Some(attachment),
            Err(_) => {
                // Gone, or too slow: a snapshot that comes later finds nobody waiting.
                lock(&self.stream).waiting.remove(&request);
                None
            }
        }
    }

    /// Applies a message from the host, in the order the host sent them; true if the
    /// session's info changed.
    pub(crate) fn on_msg(&self, msg: HostMsg) -> bool {
        match msg {
            HostMsg::CodexComposer {
                shell_pid,
                shell_created,
                idle,
            } => {
                *lock(&self.idle_codex_shell) = idle.then_some((shell_pid, shell_created));
                false
            }
            HostMsg::Output { data } => {
                self.broadcast(|| StreamItem::Output(data.into()));
                false
            }
            HostMsg::Resized { cols, rows } => {
                {
                    let mut info = lock(&self.info);
                    info.cols = cols;
                    info.rows = rows;
                }
                self.broadcast(|| StreamItem::Resized { cols, rows });
                true
            }
            HostMsg::Snapshot {
                request,
                cols,
                rows,
                data,
            } => {
                let mut stream = lock(&self.stream);
                if let Some(viewer) = stream.waiting.remove(&request)
                    && let Some(tx) = &stream.tx
                {
                    // Subscribed here, between this snapshot and the output after it. Fails
                    // only when the viewer gave up waiting.
                    let _ = viewer.send(Attachment {
                        snapshot: data,
                        cols,
                        rows,
                        rx: tx.subscribe(),
                    });
                }
                false
            }
            // A spinner tick is no change: the reported title stays the same.
            HostMsg::Title { title } => {
                let mut info = lock(&self.info);
                let changed = steady_title(&info.title) != steady_title(&title);
                info.title = title;
                changed
            }
            HostMsg::Busy { busy } => {
                lock(&self.info).busy = Some(busy);
                true
            }
            // Not the end of the output: that may still be on its way.
            HostMsg::Exited { code } => {
                *lock(&self.idle_codex_shell) = None;
                lock(&self.info).status = SessionStatus::Exited { code };
                true
            }
            HostMsg::Log { line } => {
                log::line(format!("session {}: {line}", self.id));
                false
            }
            // Nothing for a started session, or unknown.
            HostMsg::Hello { .. }
            | HostMsg::Started { .. }
            | HostMsg::StartFailed { .. }
            | HostMsg::Unknown => false,
        }
    }

    fn broadcast(&self, item: impl FnOnce() -> StreamItem) {
        // Most sessions have no viewer. Avoid copying their output into an
        // Arc. Snapshot subscription takes this same lock between frames.
        if let Some(tx) = &lock(&self.stream).tx
            && tx.receiver_count() > 0
        {
            let _ = tx.send(item());
        }
    }

    fn send(&self, msg: CtlMsg) {
        // Fails only once the connection's writer stopped: the host is gone.
        let _ = self.out.send(msg);
    }

    /// Asks the host to end the session and ends its viewers' streams.
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.send(CtlMsg::Close);
        self.end_stream();
    }

    /// Whether [`HostLink::close`] was called.
    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Whether viewers can still be served: the session isn't closed and its host's
    /// connection hasn't ended. While it is, a viewer that got no snapshot may ask again.
    pub(crate) fn is_live(&self) -> bool {
        lock(&self.stream).tx.is_some()
    }

    /// The host's connection has ended (or was dropped): viewers' streams end, waiting
    /// viewers get nothing.
    pub(crate) fn ended(&self) {
        self.end_stream();
        *lock(&self.ended) = true;
        self.ended_cv.notify_all();
    }

    /// Waits until the connection has ended, or `deadline`; true if it has.
    pub(crate) fn wait_ended(&self, deadline: Instant) -> bool {
        let mut ended = lock(&self.ended);
        while !*ended {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            ended = self
                .ended_cv
                .wait_timeout(ended, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn end_stream(&self) {
        let mut stream = lock(&self.stream);
        stream.tx = None;
        stream.waiting.clear();
    }
}

/// The title as reported: Claude Code's working spinner (`◐`, `◑`, `◒`, `◓` before a space)
/// always shows as `◐`, so its ticks, about two a second, don't change the session list.
/// Done here, not in the host: hosts started by older builds keep sending raw titles.
pub(crate) fn steady_title(title: &str) -> Cow<'_, str> {
    for frame in ['◑', '◒', '◓'] {
        if let Some(rest) = title.strip_prefix(frame)
            && rest.starts_with(' ')
        {
            return Cow::Owned(format!("◐{rest}"));
        }
    }
    Cow::Borrowed(title)
}

/// Locks `m` even if a thread panicked while holding it: one panic must not stop the session
/// list for every client.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link_titled(title: &str) -> HostLink {
        let info = HostInfo {
            busy: None,
            command: String::new(),
            cwd: String::new(),
            started_at: 0,
            title: title.into(),
            cols: 80,
            rows: 24,
            status: SessionStatus::Running,
            project: None,
            task: None,
        };
        HostLink::new(Uuid::nil(), info, tokio::sync::mpsc::unbounded_channel().0)
    }

    #[test]
    fn steady_title_holds_claudes_spinner_still() {
        for (raw, shown) in [
            ("◑ Fix bug", "◐ Fix bug"),
            ("◒ Fix bug", "◐ Fix bug"),
            ("◓ Fix bug", "◐ Fix bug"),
            ("◐ Fix bug", "◐ Fix bug"),
            ("✳ Fix bug", "✳ Fix bug"),
            ("◑", "◑"),
            ("◑Fix", "◑Fix"),
            ("a ◑ b", "a ◑ b"),
            ("", ""),
            (
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                r"C:\Program Files\PowerShell\7\pwsh.exe",
            ),
        ] {
            assert_eq!(steady_title(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn a_spinner_tick_is_no_change() {
        let link = link_titled("◑ Fix bug");
        assert_eq!(link.info().title, "◐ Fix bug");
        assert!(!link.on_msg(HostMsg::Title {
            title: "◐ Fix bug".into()
        }));
        assert!(!link.on_msg(HostMsg::Title {
            title: "◑ Fix bug".into()
        }));
        assert!(link.on_msg(HostMsg::Title {
            title: "✳ Fix bug".into()
        }));
        assert_eq!(link.info().title, "✳ Fix bug");
        assert!(link.on_msg(HostMsg::Title {
            title: "✳ Other".into()
        }));
    }
}
