//! The feed: what happened on this machine, as its controllers (and Vilicus itself) posted it,
//! kept by its background part in `feed.json` (`%LOCALAPPDATA%\vilicus\feed.json`) for 30
//! days. Every window merges all members' feeds.
//!
//! The file holds `[{ entry, poster }]`, oldest first: `poster` is the session of the controller
//! that posted the entry, where the user's reply is typed. It is written whole after every
//! change. A file that can't be read is never replaced: the feed then runs in memory, and the
//! hub logs why.
//!
//! [`Feed`]'s lock is a leaf: nothing else is taken while it is held. Each change is saved and
//! announced (`watch`) under it, so saves and announcements keep their order.
//!
//! A reply is queued before its entry is marked answered: meanwhile the entry is held by a
//! [`Claim`], so that no other reply or dismissal takes it, and it is open again if the reply
//! can't be queued.
//!
//! **What waits for the user.** The open `needs_you` entries are this machine's open set
//! ([`Feed::open_notes`]), with a rev that moves on (to the change's time, or just past the rev
//! before) at every change of it, and starts at the load's time: a set from after a restart is
//! newer than any from before. The links send it to every member (`links`), which show it with
//! their own ([`merge_notes`]); [`Feed::watch_needs_you`] counts the changes of both.

use std::{
    collections::HashSet,
    fs, io,
    path::PathBuf,
    sync::{Mutex, Weak, mpsc},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use vilicus_protocol::{
    AgentProvider, FeedAuthor, FeedEntry, FeedKind, FeedSession, MessageFrom, NeedsYouNote,
    NeedsYouState, NewEntry, Uuid,
};

use crate::{
    claude::{FailReason, collapse, now_ms},
    config::write_atomic,
    hub::Hub,
    link::lock,
    log,
    network::strip_controls,
    projects::{check_name, key},
};

/// How long entries are kept.
pub(crate) const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// How often entries older than [`KEEP`] go (and the Claude records' old turns).
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// An entry's text is at most this many characters; a summary's, [`SUMMARY_MAX`].
const TEXT_MAX: usize = 500;
const SUMMARY_MAX: usize = 4000;
/// An entry has at most this many links, each at most [`LINK_MAX`] characters.
const LINKS_MAX: usize = 5;
const LINK_MAX: usize = 2000;
/// How much of a waiting session's question Vilicus's entry quotes.
const QUESTION_CHARS: usize = 300;
/// How many changes a window may fall behind before it gets the whole feed again.
const CHANGES_KEPT: usize = 256;
/// Why an entry that isn't open can't be answered or dismissed.
const NOT_WAITING: &str = "That entry is not waiting for an answer";

/// One entry as the file keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    entry: FeedEntry,
    /// The posting controller's own session on this machine.
    #[serde(default)]
    poster: Option<Uuid>,
}

/// This machine's feed (see the module's comment).
pub(crate) struct Feed {
    state: Mutex<State>,
    changes: broadcast::Sender<FeedEntry>,
    /// Bumped at every change of the open set (under the lock), and by `Links` at every change
    /// of the members' sets: whatever shows what waits for the user follows it.
    needs_you: watch::Sender<u64>,
}

struct State {
    /// Where the feed is saved; `None` keeps it in memory (no file, or one that can't be read).
    file: Option<PathBuf>,
    /// Oldest first.
    entries: Vec<Stored>,
    /// The open entries whose reply is being queued (see [`Claim`]); memory only.
    claimed: HashSet<Uuid>,
    /// Set by `stop`: the next background part owns the file from then on.
    stopped: bool,
    /// The open set's rev (unix ms of its latest change, see the module's comment).
    open_rev: u64,
}

/// An open entry held while the user's reply to it is being queued ([`Feed::claim`]): no other
/// reply or dismissal takes it meanwhile, and Vilicus doesn't close it. Once the reply is
/// queued, [`Claim::answer`] marks it answered; dropped without that, it is open as before.
pub(crate) struct Claim<'a> {
    feed: &'a Feed,
    /// The entry as it was claimed.
    pub entry: FeedEntry,
    /// The posting controller's own session, where the reply goes first.
    pub poster: Option<Uuid>,
}

impl Claim<'_> {
    /// Marks the entry answered with `reply` at `now`: saved, then announced. The entry as it
    /// is now; an error only if the feed stopped or the entry went meanwhile.
    pub fn answer(self, reply: &str, now: u64) -> Result<FeedEntry, String> {
        let answered = NeedsYouState::Answered {
            reply: reply.to_owned(),
            at: now,
        };
        // The claim is released when `self` is dropped, after this.
        Ok(self.feed.close(self.entry.id, answered, now, true)?.0)
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        lock(&self.feed.state).claimed.remove(&self.entry.id);
    }
}

impl Feed {
    /// Reads `file` (`None`: in memory only) and drops the entries older than 30 days at `now`
    /// (saving the rest if any went). A missing file is an empty feed. The second value is a
    /// warning for the log when the file can't be read: the feed is then empty, kept in memory,
    /// and the file stays as it is.
    pub fn load(file: Option<PathBuf>, now: u64) -> (Feed, Option<String>) {
        let (file, entries, warning) = match file {
            None => (None, Vec::new(), None),
            Some(path) => match read(&path) {
                Ok(entries) => (Some(path), entries, None),
                Err(why) => {
                    let warning = format!(
                        "the feed file {} can't be read ({why}); the feed is kept in memory \
                         until it is fixed or deleted",
                        path.display()
                    );
                    (None, Vec::new(), Some(warning))
                }
            },
        };
        let feed = Feed {
            state: Mutex::new(State {
                file,
                entries,
                claimed: HashSet::new(),
                stopped: false,
                open_rev: now,
            }),
            changes: broadcast::channel(CHANGES_KEPT).0,
            needs_you: watch::Sender::new(0),
        };
        feed.prune(now);
        (feed, warning)
    }

    /// The open `needs_you` entries as notes, oldest first, and the set's rev.
    pub fn open_notes(&self) -> (u64, Vec<NeedsYouNote>) {
        let state = lock(&self.state);
        let open = state.entries.iter().map(|s| &s.entry);
        let notes = open
            .filter(|e| e.needs_you == Some(NeedsYouState::Open))
            .map(|e| NeedsYouNote {
                id: e.id,
                project: e.project.clone(),
                text: e.text.clone(),
            })
            .collect();
        (state.open_rev, notes)
    }

    /// A counter that changes whenever what waits for the user may have: this machine's open
    /// set, or (bumped through [`Feed::needs_you_counter`]) another member's.
    pub fn watch_needs_you(&self) -> watch::Receiver<u64> {
        self.needs_you.subscribe()
    }

    /// The counter [`Feed::watch_needs_you`] follows, for `Links` to bump when a member's set
    /// changes.
    pub fn needs_you_counter(&self) -> watch::Sender<u64> {
        self.needs_you.clone()
    }

    /// The open set changed at `now` (under the lock): its rev moves on and the watchers hear.
    fn open_changed(&self, state: &mut State, now: u64) {
        state.open_rev = now.max(state.open_rev.saturating_add(1));
        self.needs_you.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Posts `entry` at `now`, after the checks (see [`check`]): a new id, and an open state
    /// for a `needs_you`. Saved, then announced. `poster`: the posting controller's own session
    /// here, where a reply goes.
    pub fn post(
        &self,
        entry: NewEntry,
        poster: Option<Uuid>,
        now: u64,
    ) -> Result<FeedEntry, String> {
        let NewEntry {
            project,
            author,
            kind,
            text,
            task,
            links,
            session,
        } = check(entry)?;
        let entry = FeedEntry {
            id: Uuid::new_v4(),
            at: now,
            project,
            author,
            kind,
            text,
            task,
            links,
            session,
            needs_you: (kind == FeedKind::NeedsYou).then_some(NeedsYouState::Open),
        };
        let mut state = lock(&self.state);
        state.live()?;
        state.entries.push(Stored {
            entry: entry.clone(),
            poster,
        });
        state.save();
        let _ = self.changes.send(entry.clone());
        if entry.needs_you.is_some() {
            self.open_changed(&mut state, now);
        }
        Ok(entry)
    }

    /// Holds the open entry `id` while a reply to it is queued (see [`Claim`]); refused when it
    /// isn't open, or another reply holds it.
    pub fn claim(&self, id: Uuid) -> Result<Claim<'_>, String> {
        let mut state = lock(&self.state);
        state.live()?;
        let stored = state.open(id, false)?;
        let (entry, poster) = (stored.entry.clone(), stored.poster);
        state.claimed.insert(id);
        Ok(Claim {
            feed: self,
            entry,
            poster,
        })
    }

    /// Closes the open entry `id` at `now` without an answer (not while a reply holds it); the
    /// entry as it is now.
    pub fn dismiss(&self, id: Uuid, now: u64) -> Result<FeedEntry, String> {
        Ok(self
            .close(id, NeedsYouState::Dismissed { at: now }, now, false)?
            .0)
    }

    /// Moves the open entry `id` to `to` at `now`, saved and announced. `claimed`: the caller
    /// holds its claim (else a claimed entry is refused).
    fn close(
        &self,
        id: Uuid,
        to: NeedsYouState,
        now: u64,
        claimed: bool,
    ) -> Result<(FeedEntry, Option<Uuid>), String> {
        let mut state = lock(&self.state);
        state.live()?;
        let stored = state.open(id, claimed)?;
        stored.entry.needs_you = Some(to);
        let closed = (stored.entry.clone(), stored.poster);
        state.save();
        let _ = self.changes.send(closed.0.clone());
        self.open_changed(&mut state, now);
        Ok(closed)
    }

    /// Dismisses Vilicus's own open entries about session `session`, at `now`: it moved on.
    pub fn close_vilicus(&self, session: Uuid, now: u64) {
        self.close_where(now, |s| s == session);
    }

    /// Dismisses Vilicus's own open entry about the controller of `project` (`None`: the
    /// root), whose task is `task`, at `now`: the one about no session that says it keeps
    /// ending or couldn't start. Its setting changed, or it runs again.
    pub fn close_controller_note(&self, project: Option<&str>, task: &str, now: u64) {
        let project = project.map(key);
        self.dismiss_where(now, |e| {
            e.session.is_none()
                && e.task.as_deref() == Some(task)
                && e.project.as_deref().map(key) == project
        });
    }

    /// Dismisses Vilicus's own open entries about sessions that no longer need the user (`still`
    /// is false for them), at `now`: a session that moved on while no background part ran.
    /// `still` may take other locks: it is asked before this one's is taken.
    pub fn close_stale(&self, now: u64, still: impl Fn(Uuid) -> bool) {
        let open: Vec<Uuid> = {
            let state = lock(&self.state);
            let entries = state.entries.iter().map(|s| &s.entry);
            entries
                .filter(|e| is_vilicus_open(e))
                .filter_map(|e| Some(e.session?.id))
                .collect()
        };
        let stale: Vec<Uuid> = open.into_iter().filter(|s| !still(*s)).collect();
        self.close_where(now, |s| stale.contains(&s));
    }

    /// Dismisses Vilicus's open entries about the sessions `which` picks (under the lock: it
    /// takes no other).
    fn close_where(&self, now: u64, which: impl Fn(Uuid) -> bool) {
        self.dismiss_where(now, |e| e.session.is_some_and(|s| which(s.id)));
    }

    /// Dismisses Vilicus's open entries that `which` picks (under the lock: it takes no
    /// other).
    fn dismiss_where(&self, now: u64, which: impl Fn(&FeedEntry) -> bool) {
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        let mut closed = Vec::new();
        let State {
            entries, claimed, ..
        } = &mut *state;
        for stored in entries {
            let entry = &mut stored.entry;
            // One being answered is the user's now: it is answered in a moment.
            let picked = is_vilicus_open(entry) && !claimed.contains(&entry.id) && which(entry);
            if picked {
                entry.needs_you = Some(NeedsYouState::Dismissed { at: now });
                closed.push(entry.clone());
            }
        }
        if closed.is_empty() {
            return;
        }
        state.save();
        for entry in closed {
            let _ = self.changes.send(entry);
        }
        self.open_changed(&mut state, now);
    }

    /// When the latest summary of `project` (compared by key) was posted, if there is one.
    pub fn last_summary(&self, project: &str) -> Option<u64> {
        let project = key(project);
        let state = lock(&self.state);
        let entries = state.entries.iter().map(|s| &s.entry);
        entries
            .filter(|e| e.kind == FeedKind::Summary)
            .filter(|e| e.project.as_deref().is_some_and(|p| key(p) == project))
            .map(|e| e.at)
            .max()
    }

    /// Every entry, oldest first.
    pub fn entries(&self) -> Vec<FeedEntry> {
        let state = lock(&self.state);
        state.entries.iter().map(|s| s.entry.clone()).collect()
    }

    /// New and changed entries, as they happen.
    pub fn watch(&self) -> broadcast::Receiver<FeedEntry> {
        self.changes.subscribe()
    }

    /// Drops the entries older than 30 days at `now` (open or not), saving the rest if any
    /// went. Windows forget them by themselves.
    pub fn prune(&self, now: u64) {
        let oldest = now.saturating_sub(millis(KEEP));
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        let before = state.entries.len();
        let open_gone = (state.entries.iter())
            .any(|s| s.entry.at < oldest && s.entry.needs_you == Some(NeedsYouState::Open));
        state.entries.retain(|s| s.entry.at >= oldest);
        if state.entries.len() != before {
            state.save();
        }
        if open_gone {
            self.open_changed(&mut state, now);
        }
    }

    /// From now on nothing changes and nothing is saved: the next background part owns the
    /// file.
    pub fn stop(&self) {
        lock(&self.state).stopped = true;
    }
}

impl State {
    /// Why nothing may change any more, if so.
    fn live(&self) -> Result<(), String> {
        if self.stopped {
            return Err("Vilicus is stopping here; try again in a moment".into());
        }
        Ok(())
    }

    /// Entry `id`, while it is open and no reply holds it (`claimed`: the caller's own claim
    /// does).
    fn open(&mut self, id: Uuid, claimed: bool) -> Result<&mut Stored, String> {
        let held = self.claimed.contains(&id) && !claimed;
        let stored = (self.entries.iter_mut())
            .find(|s| s.entry.id == id)
            .ok_or_else(|| format!("No feed entry {id} here"))?;
        if held || stored.entry.needs_you != Some(NeedsYouState::Open) {
            return Err(NOT_WAITING.into());
        }
        Ok(stored)
    }

    /// Writes the whole feed to its file, if it has one; a failure is logged.
    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let saved = serde_json::to_string(&self.entries)
            .map_err(io::Error::other)
            .and_then(|text| {
                if let Some(dir) = file.parent() {
                    fs::create_dir_all(dir)?;
                }
                write_atomic(file, &text)
            });
        if let Err(e) = saved {
            log::line(format!("can't save the feed file {}: {e}", file.display()));
        }
    }
}

/// Whether `entry` is Vilicus's own and still open.
fn is_vilicus_open(entry: &FeedEntry) -> bool {
    entry.author == FeedAuthor::Vilicus && entry.needs_you == Some(NeedsYouState::Open)
}

/// The entries in `path`; none if the file doesn't exist. The error never quotes the file.
fn read(path: &std::path::Path) -> Result<Vec<Stored>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.kind().to_string()),
    };
    // Never the error's own text: it may quote a value.
    serde_json::from_str(&text).map_err(|e| format!("not valid at line {}", e.line()))
}

/// `entry` as it is posted, or why not: the text 1–500 characters (a summary's up to 4,000) once
/// trimmed, at most 5 links, each `http://` or `https://` and at most 2,000 characters, and a
/// task and a project of 1–40 characters (trimmed); never a kind or an author of a later build.
/// Control and bidi control characters are dropped from the text (its line breaks and tabs
/// stay), the task and the project first (see `network::strip_controls`).
/// Public (`vilicus_helper::check_entry`), so that `vilicus mcp` refuses an entry before it
/// goes out.
pub fn check(entry: NewEntry) -> Result<NewEntry, String> {
    if entry.kind == FeedKind::Unknown {
        return Err("Unknown entry kind".into());
    }
    if entry.author == FeedAuthor::Unknown {
        return Err("Unknown author".into());
    }
    // What a controller or Claude wrote reaches every window and tray: no control or bidi
    // control characters (but a text's line breaks and tabs).
    let text = strip_controls(&entry.text, true).trim().to_owned();
    let (max, refused) = match entry.kind {
        FeedKind::Summary => (SUMMARY_MAX, "A summary must be 1–4,000 characters"),
        _ => (TEXT_MAX, "An entry's text must be 1–500 characters"),
    };
    if !(1..=max).contains(&text.chars().count()) {
        return Err(refused.into());
    }
    if entry.links.len() > LINKS_MAX {
        return Err(format!("An entry has at most {LINKS_MAX} links"));
    }
    for link in &entry.links {
        let lower = link.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err("Links must start with http:// or https://".into());
        }
        if link.chars().count() > LINK_MAX {
            return Err("A link must be at most 2,000 characters".into());
        }
    }
    let name = |what: &str, name: &str| check_name(what, &strip_controls(name, false));
    let task = entry.task.map(|t| name("Task", &t)).transpose()?;
    let project = (entry.project).map(|p| name("Project", &p)).transpose()?;
    Ok(NewEntry {
        text,
        task,
        project,
        ..entry
    })
}

/// Vilicus's "needs you" for a session stuck at start: `"<task>" on <machine> is stuck at
/// start: …`.
pub(crate) fn stuck_text(provider: AgentProvider, task: Option<&str>, machine: &str) -> String {
    format!(
        "{} on {machine} is stuck at start: {}",
        named(provider, task, true),
        match provider {
            AgentProvider::Claude => "open it and answer Claude's question",
            AgentProvider::Codex =>
                "open the terminal, check sign-in and review the Vilicus hooks in /hooks",
        }
    )
}

/// Vilicus's "needs you" for a session waiting on `question` (its first 300 characters).
pub(crate) fn waiting_text(
    provider: AgentProvider,
    task: Option<&str>,
    machine: &str,
    question: &str,
) -> String {
    format!(
        "{} on {machine} is waiting for an answer: {}",
        named(provider, task, true),
        collapse(question, QUESTION_CHARS)
    )
}

/// The feed entry for an unconfirmed or failed delivery.
pub(crate) fn problem_text(
    provider: AgentProvider,
    from: &MessageFrom,
    task: Option<&str>,
    machine: &str,
    reason: FailReason,
    within: Duration,
) -> String {
    let from = match from {
        MessageFrom::You { .. } => "you".to_owned(),
        // The tag without its brackets: `Acme controller`, `Root controller`, `Vilicus`.
        other => (other.tag().trim())
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    };
    let why = failure(provider, reason, within);
    let prefix = match (provider, reason) {
        (
            AgentProvider::Claude,
            FailReason::UnconfirmedDraft | FailReason::YouTyped | FailReason::SubmitMismatch,
        ) => "Unconfirmed message",
        _ => "Couldn't deliver a message",
    };
    format!(
        "{prefix} from {from} to {} on {machine}: {why}",
        named(provider, task, false)
    )
}

/// Explains what the helper observed and how a held draft can be resolved.
pub(crate) fn failure(
    provider: AgentProvider,
    reason: FailReason,
    confirm_within: Duration,
) -> String {
    match reason {
        FailReason::UnconfirmedDraft if provider == AgentProvider::Claude => format!(
            "No submit confirmation within {} s. Review the draft in the terminal. Queued messages wait until you submit a prompt.",
            confirm_within.as_secs()
        ),
        FailReason::SubmitMismatch => {
            "The submitted prompt differs from the staged message. Its sender is unknown.".into()
        }
        FailReason::YouTyped if provider == AgentProvider::Claude => {
            "Typing interrupted the paste before Enter. Review the draft and submit it when ready."
                .into()
        }
        FailReason::UnconfirmedDraft => format!(
            "Codex didn't confirm it within {} s. Check the draft in the terminal. Queued \
             messages resume after you submit a prompt or switch to a new thread.",
            confirm_within.as_secs()
        ),
        FailReason::Ended => format!("{provider:?} ended"),
        FailReason::ThreadEnded => "the Codex thread ended before delivery was confirmed".into(),
        FailReason::UnexpectedSubmit => {
            "Codex submitted a prompt that could not be matched to the pending message".into()
        }
        FailReason::YouTyped => "you typed into the session at the same time".into(),
    }
}

/// A session by its task, quoted, or `a Claude session` (`A …` at the start of a sentence).
fn named(provider: AgentProvider, task: Option<&str>, starts: bool) -> String {
    match (task, starts) {
        (Some(task), _) => format!("\"{task}\""),
        (None, true) => format!("A {provider:?} session"),
        (None, false) => format!("a {provider:?} session"),
    }
}

/// Every hour, while `hub` lives: entries older than 30 days go, and so do the Claude records'
/// old turns (`Hub::prune`). Ends once `stop` is dropped (with the hub) or the hub is gone.
pub(crate) fn spawn_pruning(hub: Weak<Hub>, stop: mpsc::Receiver<()>) {
    let started = thread::Builder::new()
        .name("vilicus-prune".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(PRUNE_EVERY) {
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                hub.prune(now_ms());
            }
        });
    if let Err(e) = started {
        log::line(format!("can't start pruning the feed: {e}"));
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What waits for the user: this machine's own notes first, then each member's set in the order
/// given, every note once (by id; the first copy stays).
pub(crate) fn merge_notes(
    own: Vec<NeedsYouNote>,
    members: impl IntoIterator<Item = Vec<NeedsYouNote>>,
) -> Vec<NeedsYouNote> {
    let mut seen = HashSet::new();
    own.into_iter()
        .chain(members.into_iter().flatten())
        .filter(|note| seen.insert(note.id))
        .collect()
}

/// The session `id` of this machine (`machine`: its network id, nil without a network).
pub(crate) fn session_of(machine: Option<Uuid>, id: Uuid) -> FeedSession {
    FeedSession {
        machine: machine.unwrap_or(Uuid::nil()),
        id,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Some time in 2027, in unix ms.
    const NOW: u64 = 1_800_000_000_000;
    const DAY: u64 = 24 * 3600 * 1000;

    /// A new entry of `kind` from Acme's controller about Acme.
    fn new(kind: FeedKind, text: &str) -> NewEntry {
        NewEntry {
            project: Some("Acme".into()),
            author: FeedAuthor::Controller {
                project: "Acme".into(),
            },
            kind,
            text: text.into(),
            task: None,
            links: Vec::new(),
            session: None,
        }
    }

    fn links(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| match i % 2 {
                0 => format!("https://example.com/{i}"),
                _ => format!("http://example.com/{i}"),
            })
            .collect()
    }

    #[test]
    fn entries_are_checked() {
        let (feed, warning) = Feed::load(None, NOW);
        assert_eq!(warning, None);
        let post = |entry: NewEntry| feed.post(entry, None, NOW);
        let refused = |entry: NewEntry| post(entry).unwrap_err();

        // The text: 1–500 characters, a summary's up to 4,000.
        let text = "An entry's text must be 1–500 characters";
        assert_eq!(refused(new(FeedKind::Done, "")), text);
        assert_eq!(refused(new(FeedKind::NeedsYou, " \n ")), text);
        assert_eq!(refused(new(FeedKind::Done, &"é".repeat(501))), text);
        let summary = "A summary must be 1–4,000 characters";
        assert_eq!(refused(new(FeedKind::Summary, &"x".repeat(4001))), summary);
        assert_eq!(refused(new(FeedKind::Summary, "")), summary);
        // At most 5 links, each http(s).
        let mut six = new(FeedKind::Done, "PRs");
        six.links = links(6);
        assert_eq!(refused(six), "An entry has at most 5 links");
        let mut ftp = new(FeedKind::Done, "a file");
        ftp.links = vec!["ftp://example.com/f".into()];
        assert_eq!(refused(ftp), "Links must start with http:// or https://");
        let mut long = new(FeedKind::Done, "a long link");
        long.links = vec![format!("https://example.com/{}", "x".repeat(2000))];
        assert_eq!(refused(long), "A link must be at most 2,000 characters");
        // A task (and a project) of 1–40 characters.
        let mut task = new(FeedKind::Done, "done");
        task.task = Some("t".repeat(41));
        assert_eq!(refused(task), "Task names must be 1–40 characters");
        let mut empty = new(FeedKind::Done, "done");
        empty.task = Some(" ".into());
        assert_eq!(refused(empty), "Task names must be 1–40 characters");
        let mut project = new(FeedKind::Done, "done");
        project.project = Some("p".repeat(41));
        assert_eq!(refused(project), "Project names must be 1–40 characters");
        // A kind or an author of a later build is never posted here.
        assert_eq!(refused(new(FeedKind::Unknown, "x")), "Unknown entry kind");
        let mut unknown = new(FeedKind::Done, "x");
        unknown.author = FeedAuthor::Unknown;
        assert_eq!(refused(unknown), "Unknown author");
        assert!(feed.entries().is_empty(), "nothing refused is kept");

        // The edges pass.
        post(new(FeedKind::Done, "x")).unwrap();
        post(new(FeedKind::Problem, &"é".repeat(500))).unwrap();
        post(new(FeedKind::Summary, &"x".repeat(4000))).unwrap();
        let mut five = new(FeedKind::Started, "five PRs");
        five.links = links(5);
        five.links[0] = format!("HTTPS://example.com/{}", "x".repeat(1980));
        assert_eq!(five.links[0].chars().count(), 2000);
        five.task = Some(format!(" {} ", "t".repeat(40)));
        let posted = post(five.clone()).unwrap();
        assert_eq!(posted.links, five.links);
        assert_eq!(posted.task, Some("t".repeat(40)), "trimmed");
        assert_eq!(feed.entries().len(), 4);
    }

    #[test]
    fn posted_text_and_names_lose_control_and_bidi_characters() {
        let (feed, _) = Feed::load(None, NOW);
        let mut odd = new(
            FeedKind::Summary,
            "Done:\r\n\t\u{1b}[31mPR #42\u{1b}[0m\u{202E} merged\u{7}\nBlocked: none\u{200E}",
        );
        odd.project = Some("Ac\u{202E}me\u{1b}".into());
        odd.task = Some("\u{2066}Login\u{9} bug\u{2069}".into());
        let posted = feed.post(odd, None, NOW).unwrap();
        // Line breaks and tabs stay in the text (a summary has lines); nothing else does.
        assert_eq!(posted.text, "Done:\n\t[31mPR #42[0m merged\nBlocked: none");
        assert_eq!(posted.project.as_deref(), Some("Acme"));
        assert_eq!(posted.task.as_deref(), Some("Login bug"));
        // A text of nothing but such characters is empty.
        let refused = feed.post(new(FeedKind::Done, "\u{1b}\u{202E}\u{7}"), None, NOW);
        assert_eq!(
            refused.unwrap_err(),
            "An entry's text must be 1–500 characters"
        );
    }

    #[test]
    fn a_post_is_stamped_and_a_needs_you_opens() {
        let (feed, _) = Feed::load(None, NOW);
        let mut changes = feed.watch();
        let mut asked = new(FeedKind::NeedsYou, "  Deploy?  ");
        asked.session = Some(FeedSession {
            machine: Uuid::nil(),
            id: Uuid::from_u128(5),
        });
        let open = feed.post(asked, None, NOW).unwrap();
        assert_eq!((open.at, open.text.as_str()), (NOW, "Deploy?"));
        assert_eq!(open.needs_you, Some(NeedsYouState::Open));
        assert_eq!(open.session.map(|s| s.id), Some(Uuid::from_u128(5)));
        let done = feed
            .post(new(FeedKind::Done, "Merged"), None, NOW + 1)
            .unwrap();
        assert_eq!(done.needs_you, None);
        assert_ne!(open.id, done.id);
        assert_eq!(feed.entries(), [open.clone(), done.clone()]);
        assert_eq!(changes.try_recv().unwrap(), open);
        assert_eq!(changes.try_recv().unwrap(), done);
    }

    #[test]
    fn old_entries_go() {
        let keep = u64::try_from(KEEP.as_millis()).unwrap();
        assert_eq!(keep, 30 * DAY);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("feed.json");
        let (feed, _) = Feed::load(Some(file.clone()), NOW);
        let old = feed
            .post(new(FeedKind::Done, "old"), None, NOW - keep - 1)
            .unwrap();
        let edge = feed
            .post(new(FeedKind::Done, "edge"), None, NOW - keep)
            .unwrap();
        let open = feed
            .post(
                new(FeedKind::NeedsYou, "old question"),
                None,
                NOW - keep - 1,
            )
            .unwrap();
        let new_one = feed.post(new(FeedKind::Done, "new"), None, NOW).unwrap();
        assert_eq!(feed.entries().len(), 4);

        // At load.
        let (loaded, _) = Feed::load(Some(file.clone()), NOW);
        assert_eq!(loaded.entries(), [edge.clone(), new_one.clone()]);
        let (again, _) = Feed::load(Some(file.clone()), NOW - keep - 1);
        assert_eq!(again.entries(), [edge.clone(), new_one.clone()], "saved");

        // And when pruned (every hour), open or not.
        feed.prune(NOW);
        assert_eq!(feed.entries(), [edge.clone(), new_one.clone()]);
        assert!(
            !feed
                .entries()
                .iter()
                .any(|e| e.id == old.id || e.id == open.id)
        );
        feed.prune(NOW + 1);
        assert_eq!(feed.entries(), [new_one]);
    }

    #[test]
    fn the_file_round_trips_and_a_broken_one_stays() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("feed.json");
        let (feed, warning) = Feed::load(Some(file.clone()), NOW);
        assert_eq!(warning, None, "a missing file is an empty feed");
        let poster = Uuid::from_u128(9);
        let mut full = new(FeedKind::NeedsYou, "Deploy?");
        full.task = Some("Login bug".into());
        full.links = links(2);
        full.session = Some(FeedSession {
            machine: Uuid::from_u128(1),
            id: poster,
        });
        let asked = feed.post(full, Some(poster), NOW).unwrap();
        feed.post(new(FeedKind::Done, "Merged"), None, NOW).unwrap();
        let dismissed = feed
            .post(new(FeedKind::NeedsYou, "Merge?"), None, NOW)
            .unwrap();
        let claim = feed.claim(asked.id).unwrap();
        assert_eq!((&claim.entry, claim.poster), (&asked, Some(poster)));
        let answered = claim.answer("yes", NOW + 1).unwrap();
        assert_eq!(
            answered.needs_you,
            Some(NeedsYouState::Answered {
                reply: "yes".into(),
                at: NOW + 1
            })
        );
        feed.dismiss(dismissed.id, NOW + 2).unwrap();

        let (loaded, warning) = Feed::load(Some(file.clone()), NOW + 3);
        assert_eq!(warning, None);
        assert_eq!(loaded.entries(), feed.entries());
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved[0]["poster"], poster.to_string());
        assert_eq!(saved[0]["entry"]["id"], asked.id.to_string());
        assert!(saved[1]["poster"].is_null(), "{saved}");

        // A file that can't be read stays as it is; the feed runs in memory.
        fs::write(&file, "[{ not json").unwrap();
        let (broken, warning) = Feed::load(Some(file.clone()), NOW);
        let warning = warning.expect("a warning for the log");
        assert!(warning.contains(&file.display().to_string()), "{warning}");
        assert!(broken.entries().is_empty());
        let posted = broken
            .post(new(FeedKind::NeedsYou, "Still?"), None, NOW)
            .unwrap();
        broken.dismiss(posted.id, NOW).unwrap();
        broken.prune(NOW + 31 * DAY);
        assert_eq!(fs::read_to_string(&file).unwrap(), "[{ not json");
    }

    #[test]
    fn a_reply_being_queued_holds_its_entry() {
        let (feed, _) = Feed::load(None, NOW);
        let mut changes = feed.watch();
        let poster = Uuid::from_u128(9);
        let asked = feed.post(new(FeedKind::NeedsYou, "Deploy?"), Some(poster), NOW);
        let asked = asked.unwrap();
        changes.try_recv().unwrap();
        let state = |id: Uuid| {
            feed.entries()
                .into_iter()
                .find(|e| e.id == id)
                .unwrap()
                .needs_you
        };
        let not_waiting = Some(NOT_WAITING.to_owned());

        // While one reply is being queued, a second reply and a dismissal are refused.
        let first = feed.claim(asked.id).unwrap();
        assert_eq!(feed.claim(asked.id).err(), not_waiting);
        assert_eq!(feed.dismiss(asked.id, NOW).err(), not_waiting);
        assert_eq!(state(asked.id), Some(NeedsYouState::Open));
        // A reply that couldn't be queued leaves it open, unchanged and unannounced.
        drop(first);
        assert_eq!(state(asked.id), Some(NeedsYouState::Open));
        assert!(changes.try_recv().is_err());
        // The next one is queued: answered, once.
        let second = feed.claim(asked.id).unwrap();
        let answered = second.answer("yes", NOW + 1).unwrap();
        let expected = NeedsYouState::Answered {
            reply: "yes".into(),
            at: NOW + 1,
        };
        assert_eq!(answered.needs_you, Some(expected.clone()));
        assert_eq!(changes.try_recv().unwrap(), answered);
        assert_eq!(feed.claim(asked.id).err(), not_waiting);
        assert_eq!(state(asked.id), Some(expected));

        // Vilicus doesn't close its own entry while the user's reply to it is being queued.
        let session = Uuid::from_u128(5);
        let mut stuck = new(FeedKind::NeedsYou, "stuck");
        stuck.author = FeedAuthor::Vilicus;
        stuck.session = Some(FeedSession {
            machine: Uuid::nil(),
            id: session,
        });
        let stuck = feed.post(stuck, None, NOW).unwrap();
        let reply = feed.claim(stuck.id).unwrap();
        feed.close_vilicus(session, NOW + 2);
        feed.close_stale(NOW + 2, |_| false);
        assert_eq!(state(stuck.id), Some(NeedsYouState::Open));
        let answered = reply.answer("1", NOW + 3).unwrap();
        assert!(
            matches!(answered.needs_you, Some(NeedsYouState::Answered { .. })),
            "{answered:?}"
        );
        // A claim of an entry that isn't there, or never asked anything.
        assert!(feed.claim(Uuid::new_v4()).is_err());
        let done = feed.post(new(FeedKind::Done, "Merged"), None, NOW).unwrap();
        assert_eq!(feed.claim(done.id).err(), not_waiting);
    }

    #[test]
    fn vilicus_closes_its_own_needs_you() {
        let (feed, _) = Feed::load(None, NOW);
        let about = |kind: FeedKind, author: FeedAuthor, session: u128| {
            let mut entry = new(kind, "about a session");
            entry.author = author;
            entry.session = Some(FeedSession {
                machine: Uuid::nil(),
                id: Uuid::from_u128(session),
            });
            feed.post(entry, None, NOW).unwrap()
        };
        let acme = || FeedAuthor::Controller {
            project: "Acme".into(),
        };
        let mine = about(FeedKind::NeedsYou, FeedAuthor::Vilicus, 1);
        let other_session = about(FeedKind::NeedsYou, FeedAuthor::Vilicus, 2);
        let controllers = about(FeedKind::NeedsYou, acme(), 1);
        let problem = about(FeedKind::Problem, FeedAuthor::Vilicus, 1);
        let stale = about(FeedKind::NeedsYou, FeedAuthor::Vilicus, 3);
        let state = |id: Uuid| {
            feed.entries()
                .into_iter()
                .find(|e| e.id == id)
                .unwrap()
                .needs_you
        };

        feed.close_vilicus(Uuid::from_u128(1), NOW + 1);
        assert_eq!(
            state(mine.id),
            Some(NeedsYouState::Dismissed { at: NOW + 1 })
        );
        for open in [&other_session, &controllers, &stale] {
            assert_eq!(state(open.id), Some(NeedsYouState::Open));
        }
        assert_eq!(state(problem.id), None);

        // At start: those whose session moved on while no background part ran.
        feed.close_stale(NOW + 2, |session| session == Uuid::from_u128(2));
        assert_eq!(state(other_session.id), Some(NeedsYouState::Open));
        assert_eq!(
            state(stale.id),
            Some(NeedsYouState::Dismissed { at: NOW + 2 })
        );
        assert_eq!(state(controllers.id), Some(NeedsYouState::Open));
    }

    /// The note an open entry shows as.
    fn note_of(entry: &FeedEntry) -> NeedsYouNote {
        NeedsYouNote {
            id: entry.id,
            project: entry.project.clone(),
            text: entry.text.clone(),
        }
    }

    #[test]
    fn the_open_set_follows_the_entries_and_its_rev_only_grows() {
        let (feed, _) = Feed::load(None, NOW);
        let mut changes = feed.watch_needs_you();
        changes.borrow_and_update();
        // At start: none, at the start's time.
        assert_eq!(feed.open_notes(), (NOW, vec![]));
        // An entry that asks nothing changes nothing.
        feed.post(new(FeedKind::Done, "Merged"), None, NOW + 5)
            .unwrap();
        assert_eq!(feed.open_notes(), (NOW, vec![]));
        assert!(!changes.has_changed().unwrap());

        // A needs_you opens: the set's rev is its time.
        let first = feed
            .post(new(FeedKind::NeedsYou, "Deploy?"), None, NOW + 10)
            .unwrap();
        assert_eq!(feed.open_notes(), (NOW + 10, vec![note_of(&first)]));
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        // Another in the same millisecond (or with a clock that went back) still moves it on.
        let mut root = new(FeedKind::NeedsYou, "Which region?");
        root.project = None;
        let second = feed.post(root, None, NOW + 10).unwrap();
        assert_eq!(
            feed.open_notes(),
            (NOW + 11, vec![note_of(&first), note_of(&second)])
        );
        assert_eq!(note_of(&second).project, None);
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        feed.dismiss(first.id, NOW + 3).unwrap();
        assert_eq!(feed.open_notes(), (NOW + 12, vec![note_of(&second)]));
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        // Answered: closed.
        let claim = feed.claim(second.id).unwrap();
        assert_eq!(
            feed.open_notes().1,
            [note_of(&second)],
            "open while claimed"
        );
        claim.answer("eu-west", NOW + 20).unwrap();
        assert_eq!(feed.open_notes(), (NOW + 20, vec![]));
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        // Vilicus closing its own.
        let session = Uuid::from_u128(5);
        let mut stuck = new(FeedKind::NeedsYou, "stuck");
        stuck.author = FeedAuthor::Vilicus;
        stuck.session = Some(FeedSession {
            machine: Uuid::nil(),
            id: session,
        });
        feed.post(stuck, None, NOW + 30).unwrap();
        changes.borrow_and_update();
        feed.close_vilicus(Uuid::from_u128(6), NOW + 31);
        assert_eq!(feed.open_notes().0, NOW + 30, "nothing closed");
        assert!(!changes.has_changed().unwrap());
        feed.close_vilicus(session, NOW + 32);
        assert_eq!(feed.open_notes(), (NOW + 32, vec![]));
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        // Pruned: only an open one that goes changes the set.
        let old = NOW + 40 - millis(KEEP);
        feed.post(new(FeedKind::Done, "old"), None, old - 1)
            .unwrap();
        feed.prune(NOW + 40);
        assert_eq!(feed.open_notes().0, NOW + 32);
        assert!(!changes.has_changed().unwrap());
        feed.post(new(FeedKind::NeedsYou, "old?"), None, old - 1)
            .unwrap();
        assert_eq!(feed.open_notes().1.len(), 1);
        changes.borrow_and_update();
        feed.prune(NOW + 41);
        assert_eq!(feed.open_notes(), (NOW + 41, vec![]));
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn own_notes_come_first_and_none_twice() {
        let n = |id: u128, text: &str| NeedsYouNote {
            id: Uuid::from_u128(id),
            project: None,
            text: text.into(),
        };
        let own = vec![n(1, "own"), n(2, "own too")];
        let members = vec![
            vec![n(3, "b's"), n(1, "b's copy of own")],
            vec![],
            vec![n(4, "c's"), n(3, "c's copy of b's")],
        ];
        assert_eq!(
            merge_notes(own, members),
            [n(1, "own"), n(2, "own too"), n(3, "b's"), n(4, "c's")]
        );
        assert!(merge_notes(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn vilicus_texts() {
        let claude = AgentProvider::Claude;
        assert!(stuck_text(AgentProvider::Codex, None, "pc").contains("/hooks"));
        let task = Some("Login bug");
        assert_eq!(
            stuck_text(claude, task, "pc"),
            "\"Login bug\" on pc is stuck at start: open it and answer Claude's question"
        );
        assert_eq!(
            stuck_text(claude, None, "pc"),
            "A Claude session on pc is stuck at start: open it and answer Claude's question"
        );
        assert_eq!(
            waiting_text(claude, task, "pc", "Claude needs your\n permission"),
            "\"Login bug\" on pc is waiting for an answer: Claude needs your permission"
        );
        let long = waiting_text(claude, task, "pc", &"x".repeat(301));
        assert!(long.ends_with(&format!(": {}…", "x".repeat(300))), "{long}");
        let acme = MessageFrom::Controller {
            project: "Acme".into(),
        };
        let within = Duration::from_secs(15);
        assert_eq!(
            failure(AgentProvider::Codex, FailReason::UnexpectedSubmit, within),
            "Codex submitted a prompt that could not be matched to the pending message"
        );
        assert_eq!(
            failure(AgentProvider::Codex, FailReason::ThreadEnded, within),
            "the Codex thread ended before delivery was confirmed"
        );
        assert_eq!(
            problem_text(
                claude,
                &acme,
                task,
                "pc",
                FailReason::UnconfirmedDraft,
                within
            ),
            "Unconfirmed message from Acme controller to \"Login bug\" on pc: No submit \
             confirmation within 15 s. Review the draft in the terminal. Queued messages wait \
             until you submit a prompt."
        );
        assert_eq!(
            problem_text(
                claude,
                &MessageFrom::Root,
                task,
                "pc",
                FailReason::Ended,
                within
            ),
            "Couldn't deliver a message from Root controller to \"Login bug\" on pc: Claude ended"
        );
        let reply = MessageFrom::You {
            about: Some("Deploy?".into()),
        };
        assert_eq!(
            problem_text(claude, &reply, None, "pc", FailReason::YouTyped, within),
            "Unconfirmed message from you to a Claude session on pc: Typing interrupted the paste before Enter. Review the draft and submit it when ready."
        );
        assert_eq!(
            problem_text(
                claude,
                &MessageFrom::Vilicus,
                task,
                "pc",
                FailReason::Ended,
                within
            ),
            "Couldn't deliver a message from Vilicus to \"Login bug\" on pc: Claude ended"
        );
    }
}
