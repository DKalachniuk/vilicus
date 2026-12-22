//! Links between background parts: one encrypted connection to every member this machine can
//! reach, over which the members keep their lists, addresses and linked lists in sync.
//!
//! - **Outgoing** (`spawn`). One attempt loop per member. While no link to the member is up
//!   (whoever started it), it tries every known address of the member in parallel, started
//!   `TRY_STAGGER` apart: the address that last worked from here first, then the member's
//!   newest. A try runs the member handshake (`vilicus_secure`), sends `hello` and reads the
//!   far end's, and passes only if that names the member tried, in this network: the same
//!   private address can reach another member at another site, and such an address is never
//!   recorded for the member tried. A try that reaches another member that way is kept as the
//!   link to that member if none is up, and closed otherwise. The first try that passes wins
//!   (its address is recorded for the member and tried first next time) and the others are
//!   dropped. If none passes, the loop waits `link_retry` (1 s doubling to 30 s), unless
//!   addresses change meanwhile.
//! - **Inbound** (`serve_inbound`). A secure connection whose first message is `hello` with
//!   this network's id (`server.rs`) is answered with this machine's own `hello`.
//! - **One link per pair.** Of two links started from both sides, the one the lower machine id
//!   started stays: both sides decide alike. Of two started by one machine, that machine keeps
//!   the newer; its far end keeps both until the other is closed. A link that replaces others
//!   closes them only once something arrives on it after the hellos (the far end keeps it): a
//!   try given up after its hello never costs the link that works.
//! - **On a link.** Both hellos carry the member lists, which are merged and saved. After every
//!   change each side sends `members` (the full list). Only the member itself takes a `rename`
//!   of itself. Every change of this machine's live links goes out as `linked` on all links; a
//!   `linked` a member sends about itself is kept and passed on once to the other links, so
//!   every member knows the links of the members it is linked to and of theirs (routes have at
//!   most two links).
//! - **Leaving** (Reset, see `Hub::reset_network`). The member that resets sends `leaving` on
//!   every link, and each link ends once it went out; no new link is taken meanwhile. A member
//!   takes a `leaving` from any member (unless its record of the one leaving is newer: it came
//!   back since), drops it, remembers it as left (`NetworkState::leave`) and, if that was news,
//!   passes it on once to its other links. A `hello` or `members` that still lists a member
//!   that left is answered with that `leaving`, so a member that was away hears it too. (Any
//!   holder of the key could send one about anybody: it is no authentication boundary, Reset is
//!   the remedy.)
//! - **A changed network or key** (Reset, or a lone machine joining) ends every link: none of
//!   them is for the network this machine is in now. Nothing a link, a try or an inbound hello
//!   of the network before brings is taken in (each change checks the network id with it).
//! - **Own addresses.** Read again every `address_poll` (or the forced ones); a change goes out
//!   as `members` and restarts every attempt loop from the first step.
//! - **Join requests** (see `join`). A member holding a request sends `join_request` on every
//!   link (and again on each new one), `join_ended` when it is over; a member passes a window's
//!   approve or deny to the holder as `join_decision`. Requests of a member whose link went
//!   down are forgotten until it links again.
//! - **What waits for the user** (see `feed`). Each link sends this machine's open `needs_you`
//!   entries as `needs_you_open` right after the hellos and after every change of them (each
//!   time with a newer rev). A member keeps the newest set of each member, whoever passed it
//!   on, and passes a set newer than the one it had on once to its other links (so sets cross
//!   members in between); a new link gets every set held but its far end's own. A member's set
//!   goes when it leaves, and all of them on Reset; sets of machines that aren't members now
//!   are never shown (`Hub::needs_you_open`).
//! - **Controllers** (see `controllers`). Each link sends this machine's pause and claims as
//!   `controller_state` right after the hellos and after every change of them. A member takes
//!   in what is newer (`merge_state`); what it learned changes its own state, which then goes
//!   out on all its links (back to the sender too, which learns nothing from it), so a change
//!   crosses members in between.
//! - **Relayed streams** (see `relay`) travel on links too, both ways whichever side started
//!   the link, with queues of their own that the writer takes in turn; a link that ends ends
//!   them.
//!
//! The network lock is never held across an await; membership changes (which save the file)
//! run through `blocking`.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    net::TcpStream,
    sync::{
        Notify, broadcast,
        mpsc::{self, error::TrySendError},
        watch,
    },
    task::{AbortHandle, JoinHandle, JoinSet},
    time::{
        Instant, MissedTickBehavior, interval, interval_at, sleep, sleep_until, timeout, timeout_at,
    },
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{Bytes, Message, protocol::WebSocketConfig},
};
use uuid::Uuid;
use vilicus_protocol::{MemberInfo, NeedsYouNote, PeerMsg};
use vilicus_secure::{Mode, NetworkKey, Opener, Sealer, initiate};

use crate::{
    controllers::Sharing,
    hub::Hub,
    join, log,
    network::{NetworkState, check_machine_name, now, strip_controls},
    relay::{self, Streams},
    server::{Ws, blocking, close},
};

/// Parallel tries at a member's addresses start this far apart.
pub const TRY_STAGGER: Duration = Duration::from_millis(250);
/// The longest one try may take: connecting, both handshakes and both hellos.
const TRY_TIMEOUT: Duration = Duration::from_secs(10);
/// A link sends a ping this often while it has nothing else to send...
const PING_EVERY: Duration = Duration::from_secs(15);
/// ...and is given up when nothing at all arrives for this long.
const SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// A link that is refused for one already there gets in after all if that one doesn't answer
/// a ping within this time (it is half-open: its far end slept or moved).
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// A link that ends sooner than this counts as a failed round for the attempt loop.
const SETTLED: Duration = PING_EVERY;
/// Messages waiting to go out on one link. A link that falls this far behind is closed; the
/// next one starts over with hellos.
const QUEUE: usize = 256;
/// The largest message (and WebSocket frame) a link takes in.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// The most members kept in one `linked` list from another member.
const MAX_LINKED: usize = 256;
/// The most notes kept of one member's `needs_you_open` (and sent of this machine's own: the
/// newest), well within `MAX_MESSAGE` at 500 characters a note.
const MAX_NOTES: usize = 1000;
/// A note from another member keeps at most this many characters of its project's name (a
/// project name's most) and of its text (an entry's most).
const NOTE_PROJECT_CHARS: usize = 40;
const NOTE_TEXT_CHARS: usize = 500;
/// The most messages a link's writer sends in one go before it flushes.
const BATCH: usize = 64;
/// `link_retry` without a network configuration (never used in practice).
const DEFAULT_RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// A `hello`: who speaks, its network, and every member it knows.
pub(crate) struct Hello {
    pub machine_id: Uuid,
    pub network_id: Uuid,
    pub members: Vec<MemberInfo>,
}

/// A secure connection whose first message was a `hello` (see `server.rs`).
pub(crate) struct Inbound {
    pub ws: Ws,
    pub sealer: Sealer,
    pub opener: Opener,
    pub hello: Hello,
}

// --- The registry -------------------------------------------------------------------------

/// The links of one hub: every link session running, by member; the linked lists members
/// reported; and the address that last worked for each member. Inert until something links.
///
/// Its lock is a leaf: nothing else is taken while it is held (sends are `try_send`).
pub(crate) struct Links {
    state: Mutex<State>,
    /// Bumped, after the lock is released, whenever the set of linked members changes.
    live: watch::Sender<u64>,
    /// Bumped, after the lock is released, whenever a member's open set changes or goes (the
    /// hub's needs-you counter, see `Feed::needs_you_counter`).
    needs_you: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// The sessions to each member, oldest first; all started by the same machine (see
    /// `admit`), but for those a newer one replaces once confirmed (see `register`).
    sessions: HashMap<Uuid, Vec<Session>>,
    /// The members each member is linked to, as last reported.
    linked: HashMap<Uuid, Vec<Uuid>>,
    /// Each member's open `needs_you` entries, as its newest set: its rev and the notes.
    notes: HashMap<Uuid, (u64, Vec<NeedsYouNote>)>,
    /// Per member, the address the last link this machine started reached it at.
    last_worked: HashMap<Uuid, String>,
    /// Per member, how many rounds of tries its attempt loop started (tests).
    attempts: HashMap<Uuid, u64>,
    next_id: u64,
    /// This machine is leaving its network (`Links::leave`): no new link is taken.
    leaving: bool,
}

/// How the registry reaches a running link session.
struct Handles {
    out: mpsc::Sender<PeerMsg>,
    stop: watch::Sender<bool>,
    /// Makes its writer send what is queued and then end the link.
    finish: watch::Sender<bool>,
    /// Makes its writer send a ping now.
    ping: Arc<Notify>,
    /// When anything last arrived on it.
    heard: watch::Receiver<Instant>,
    /// The relayed streams it carries.
    streams: Arc<Streams>,
}

/// One running link session, as the registry sees it.
struct Session {
    id: u64,
    /// The machine that started it.
    initiator: Uuid,
    handles: Handles,
    /// The far end showed it keeps it: something arrived after the hellos.
    confirmed: bool,
    /// The sessions it replaces once confirmed (see `register`).
    replaces: Vec<u64>,
}

impl Session {
    /// Queues `msg`. A link too far behind is closed (its next one starts over with hellos).
    fn deliver(&self, msg: PeerMsg) {
        if let Err(TrySendError::Full(_)) = self.handles.out.try_send(msg) {
            log::line("a link fell too far behind; closing it");
            self.stop();
        }
    }

    fn stop(&self) {
        self.handles.stop.send_replace(true);
    }

    /// Ends it once what is queued now went out.
    fn finish(&self) {
        self.handles.finish.send_replace(true);
    }

    fn probe(&self) -> Probe {
        Probe {
            id: self.id,
            ping: Arc::clone(&self.handles.ping),
            heard: self.handles.heard.clone(),
        }
    }
}

/// What it takes to ask a running session whether its far end still answers.
struct Probe {
    id: u64,
    ping: Arc<Notify>,
    heard: watch::Receiver<Instant>,
}

/// The sessions among `probes` whose far end sends nothing within `PROBE_TIMEOUT` of a ping
/// (a session that ended meanwhile counts too).
async fn silent(probes: Vec<Probe>) -> Vec<u64> {
    let since = Instant::now();
    for probe in &probes {
        probe.ping.notify_one();
    }
    let deadline = since + PROBE_TIMEOUT;
    let mut silent = Vec::new();
    for mut probe in probes {
        let answered = timeout_at(deadline, probe.heard.wait_for(|at| *at >= since))
            .await
            .is_ok_and(|heard| heard.is_ok());
        if !answered {
            silent.push(probe.id);
        }
    }
    silent
}

impl State {
    /// This machine's `linked` list.
    fn own_linked(&self, me: Uuid) -> PeerMsg {
        let mut to: Vec<Uuid> = self.sessions.keys().copied().collect();
        to.sort_unstable();
        PeerMsg::Linked { from: me, to }
    }

    /// Queues `msg` on every session, but not on those to the members in `except`.
    fn send_all(&self, msg: &PeerMsg, except: &[Uuid]) {
        for (peer, list) in &self.sessions {
            if !except.contains(peer) {
                for session in list {
                    session.deliver(msg.clone());
                }
            }
        }
    }
}

/// What happens to a new link to a member that has links already.
#[derive(Debug, PartialEq, Eq)]
enum Admit {
    /// It joins them (or is the first).
    Add,
    /// It replaces them: they are closed.
    Replace,
    /// It is closed.
    Refuse,
}

/// Whether a new link between `me` and `peer` started by `new` stays, when the (newest) link
/// there was started by `existing`. Of links started from both sides, those the lower machine id
/// started stay (both sides decide alike). Of two this machine started, the newer stays (it
/// gave up the older one). Of two the peer started, both stay until the peer closes one: the
/// peer keeps only one, and this side can't tell which (two parallel tries may both arrive).
fn admit(me: Uuid, peer: Uuid, existing: Option<Uuid>, new: Uuid) -> Admit {
    match existing {
        None => Admit::Add,
        Some(old) if old != new => {
            if new == me.min(peer) {
                Admit::Replace
            } else {
                Admit::Refuse
            }
        }
        Some(_) if new == me => Admit::Replace,
        Some(_) => Admit::Add,
    }
}

impl Links {
    /// `needs_you`: bumped whenever a member's open set changes (see `Links::needs_you`).
    pub(crate) fn new(needs_you: watch::Sender<u64>) -> Links {
        Links {
            state: Mutex::default(),
            live: watch::Sender::new(0),
            needs_you,
        }
    }

    /// The members with a live link, sorted.
    pub(crate) fn online(&self) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self
            .state
            .lock()
            .unwrap()
            .sessions
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Whether a link to `peer` is up.
    pub(crate) fn is_live(&self, peer: Uuid) -> bool {
        self.state.lock().unwrap().sessions.contains_key(&peer)
    }

    /// The members `member` reported links to (empty if it never did).
    pub(crate) fn linked_to(&self, member: Uuid) -> Vec<Uuid> {
        let state = self.state.lock().unwrap();
        state.linked.get(&member).cloned().unwrap_or_default()
    }

    /// Every session running, as (member, started by), sorted.
    pub(crate) fn sessions(&self) -> Vec<(Uuid, Uuid)> {
        let state = self.state.lock().unwrap();
        let mut all: Vec<(Uuid, Uuid)> = state
            .sessions
            .iter()
            .flat_map(|(peer, list)| list.iter().map(|s| (*peer, s.initiator)))
            .collect();
        all.sort_unstable();
        all
    }

    fn last_worked(&self, member: Uuid) -> Option<String> {
        self.state.lock().unwrap().last_worked.get(&member).cloned()
    }

    fn set_last_worked(&self, member: Uuid, addr: String) {
        self.state.lock().unwrap().last_worked.insert(member, addr);
    }

    fn count_attempt(&self, member: Uuid) {
        *self
            .state
            .lock()
            .unwrap()
            .attempts
            .entry(member)
            .or_default() += 1;
    }

    /// How many rounds of tries the attempt loop for `member` started.
    pub(crate) fn attempts(&self, member: Uuid) -> u64 {
        let state = self.state.lock().unwrap();
        state.attempts.get(&member).copied().unwrap_or_default()
    }

    /// A counter that changes whenever the set of linked members does.
    fn watch_live(&self) -> watch::Receiver<u64> {
        self.live.subscribe()
    }

    /// Adds a session to `peer` started by `initiator` (see `admit`, against the newest session
    /// there), after closing and dropping the sessions to `peer` listed in `evict` (found
    /// silent): its id, and whether `peer` just came online. If it is refused, the handles come
    /// back with what it takes to probe the sessions it was refused for (nothing while this
    /// machine leaves its network). The new session gets this machine's `linked` list, those
    /// of the other members linked here, and every member's open set held here but `peer`'s
    /// own (this machine's own it sends itself, see `push_needs_you`).
    ///
    /// One that replaces the others closes them only once it is confirmed (`confirm`): a try
    /// given up after its hello (the far end turned out to be another member, or a link came up
    /// meanwhile) never costs the link that works.
    fn register(
        &self,
        me: Uuid,
        peer: Uuid,
        initiator: Uuid,
        handles: Handles,
        evict: &[u64],
    ) -> Result<(u64, bool), (Handles, Vec<Probe>)> {
        let (id, came_online) = {
            let mut state = self.state.lock().unwrap();
            if state.leaving {
                return Err((handles, Vec::new()));
            }
            let was_live = state.sessions.contains_key(&peer);
            if let Some(list) = state.sessions.get_mut(&peer) {
                list.retain(|s| {
                    let stale = evict.contains(&s.id);
                    if stale {
                        s.stop();
                    }
                    !stale
                });
                if list.is_empty() {
                    state.sessions.remove(&peer);
                }
            }
            let existing = state
                .sessions
                .get(&peer)
                .and_then(|list| list.last())
                .map(|s| s.initiator);
            let replaces = match admit(me, peer, existing, initiator) {
                Admit::Refuse => {
                    let probes = state.sessions[&peer].iter().map(Session::probe).collect();
                    return Err((handles, probes));
                }
                Admit::Replace => state
                    .sessions
                    .get(&peer)
                    .map(|list| list.iter().map(|s| s.id).collect())
                    .unwrap_or_default(),
                Admit::Add => Vec::new(),
            };
            state.next_id += 1;
            let id = state.next_id;
            state.sessions.entry(peer).or_default().push(Session {
                id,
                initiator,
                handles,
                confirmed: false,
                replaces,
            });
            let own = state.own_linked(me);
            let new = state.sessions[&peer].last().expect("just added");
            let came_online = !was_live;
            if came_online {
                state.send_all(&own, &[]);
            } else {
                new.deliver(own);
            }
            for (from, to) in &state.linked {
                if *from != peer && state.sessions.contains_key(from) {
                    new.deliver(PeerMsg::Linked {
                        from: *from,
                        to: to.clone(),
                    });
                }
            }
            for (from, (rev, notes)) in &state.notes {
                if *from != peer {
                    new.deliver(PeerMsg::NeedsYouOpen {
                        from: *from,
                        rev: *rev,
                        notes: notes.clone(),
                    });
                }
            }
            (id, came_online)
        };
        if came_online {
            self.live.send_modify(|n| *n += 1);
        }
        Ok((id, came_online))
    }

    /// Session `id` to `peer` heard from the far end after the hellos: the far end keeps it.
    /// The sessions it replaces (see `register`) are closed now.
    fn confirm(&self, peer: Uuid, id: u64) {
        let mut state = self.state.lock().unwrap();
        let Some(list) = state.sessions.get_mut(&peer) else {
            return;
        };
        let Some(session) = list.iter_mut().find(|s| s.id == id) else {
            return;
        };
        session.confirmed = true;
        let replaced = std::mem::take(&mut session.replaces);
        list.retain(|s| {
            let old = replaced.contains(&s.id);
            if old {
                s.stop();
            }
            !old
        });
    }

    /// The streams of the link to `peer` that relayed streams go over (the newest confirmed
    /// session, else the newest); `None` without a link to it.
    pub(crate) fn streams_to(&self, peer: Uuid) -> Option<Arc<Streams>> {
        let state = self.state.lock().unwrap();
        let list = state.sessions.get(&peer)?;
        let session = list.iter().rev().find(|s| s.confirmed).or(list.last())?;
        Some(Arc::clone(&session.handles.streams))
    }

    /// The send credit left of every relayed stream on every link (tests).
    pub(crate) fn stream_credits(&self) -> Vec<u64> {
        let streams: Vec<Arc<Streams>> = {
            let state = self.state.lock().unwrap();
            state
                .sessions
                .values()
                .flatten()
                .map(|s| Arc::clone(&s.handles.streams))
                .collect()
        };
        streams.iter().flat_map(|s| s.credits()).collect()
    }

    /// Removes session `id` to `peer`: true if `peer` went offline (then the others hear it).
    fn unregister(&self, me: Uuid, peer: Uuid, id: u64) -> bool {
        {
            let mut state = self.state.lock().unwrap();
            let Some(list) = state.sessions.get_mut(&peer) else {
                return false;
            };
            list.retain(|s| s.id != id);
            if !list.is_empty() {
                return false;
            }
            state.sessions.remove(&peer);
            let own = state.own_linked(me);
            state.send_all(&own, &[]);
        }
        self.live.send_modify(|n| *n += 1);
        true
    }

    /// Queues `msg` on every link to `member`: false if there is none.
    pub(crate) fn send_to(&self, member: Uuid, msg: PeerMsg) -> bool {
        let state = self.state.lock().unwrap();
        let Some(list) = state.sessions.get(&member) else {
            return false;
        };
        for session in list {
            session.deliver(msg.clone());
        }
        !list.is_empty()
    }

    /// Queues `msg` on every link.
    pub(crate) fn send_all(&self, msg: &PeerMsg) {
        self.state.lock().unwrap().send_all(msg, &[]);
    }

    /// Queues `msg` on every link but those to the members in `except`.
    fn send_others(&self, msg: &PeerMsg, except: &[Uuid]) {
        self.state.lock().unwrap().send_all(msg, except);
    }

    /// Closes every link to `peer`.
    fn close(&self, peer: Uuid) {
        let state = self.state.lock().unwrap();
        for session in state.sessions.get(&peer).into_iter().flatten() {
            session.stop();
        }
    }

    /// Closes every link (a changed key: Reset).
    fn close_all(&self) {
        let state = self.state.lock().unwrap();
        for session in state.sessions.values().flatten() {
            session.stop();
        }
    }

    /// This machine leaves its network: `msg` (its `leaving`) goes out on every link, each of
    /// which ends once it went out, and no new link is taken until `reset`.
    pub(crate) fn leave(&self, msg: &PeerMsg) {
        let mut state = self.state.lock().unwrap();
        state.leaving = true;
        for session in state.sessions.values().flatten() {
            session.deliver(msg.clone());
            session.finish();
        }
    }

    /// Waits until no link runs any more, for at most `within`: true if none does. Blocking.
    pub(crate) fn wait_gone(&self, within: Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        loop {
            if self.state.lock().unwrap().sessions.is_empty() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// After a reset: every link that is still up is closed (none is for the network this
    /// machine is in now), what was kept about the members (their open sets too) is dropped,
    /// and links are taken again.
    pub(crate) fn reset(&self) {
        let had_notes = {
            let mut state = self.state.lock().unwrap();
            for session in state.sessions.values().flatten() {
                session.stop();
            }
            state.linked.clear();
            state.last_worked.clear();
            state.leaving = false;
            let had_notes = !state.notes.is_empty();
            state.notes.clear();
            had_notes
        };
        if had_notes {
            self.needs_you.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// A member that is gone: its links are closed and what was kept about it (its open set
    /// too) dropped.
    fn forget(&self, member: Uuid) {
        self.close(member);
        let had_notes = {
            let mut state = self.state.lock().unwrap();
            state.linked.remove(&member);
            state.last_worked.remove(&member);
            state.notes.remove(&member).is_some()
        };
        if had_notes {
            self.needs_you.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// Member `from`'s open set at its `rev`, arriving from `via` (from itself, or passed on by
    /// another member). Kept if it is newer than the set held for `from`, and then passed on
    /// once to the other links (not back to `via`, nor to `from`); an older or equal one is
    /// dropped. Nothing about this machine is taken. At most `MAX_NOTES` notes are kept, each
    /// project name at most 40 characters and each text 500, both without control or bidi
    /// control characters.
    pub(crate) fn on_needs_you(
        &self,
        me: Uuid,
        via: Uuid,
        from: Uuid,
        rev: u64,
        mut notes: Vec<NeedsYouNote>,
    ) {
        if from == me {
            return;
        }
        notes.truncate(MAX_NOTES);
        let cut = |text: &str, lines: bool, max: usize| -> String {
            strip_controls(text, lines).chars().take(max).collect()
        };
        for note in &mut notes {
            note.project = (note.project.as_deref())
                .map(|p| cut(p, false, NOTE_PROJECT_CHARS))
                .filter(|p| !p.trim().is_empty());
            note.text = cut(&note.text, true, NOTE_TEXT_CHARS);
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.notes.get(&from).is_some_and(|(held, _)| *held >= rev) {
                return;
            }
            state.notes.insert(from, (rev, notes.clone()));
            state.send_all(&PeerMsg::NeedsYouOpen { from, rev, notes }, &[via, from]);
        }
        self.needs_you.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The open sets held of `members`, in that order (members with none left out).
    pub(crate) fn notes_of(&self, members: &[Uuid]) -> Vec<Vec<NeedsYouNote>> {
        let state = self.state.lock().unwrap();
        members
            .iter()
            .filter_map(|m| state.notes.get(m).map(|(_, notes)| notes.clone()))
            .collect()
    }

    /// A `linked` list about `from`, arriving from `via`. What a member says about itself is
    /// kept and, if new, passed on once to the other links. What another member passes on is
    /// kept unless this machine is linked to `from` itself (then `from` tells it directly),
    /// and goes no further.
    fn on_linked(&self, me: Uuid, via: Uuid, from: Uuid, mut to: Vec<Uuid>) {
        if from == me {
            return;
        }
        to.sort_unstable();
        to.dedup();
        to.truncate(MAX_LINKED);
        let mut state = self.state.lock().unwrap();
        if from == via {
            if state.linked.get(&from) == Some(&to) {
                return;
            }
            state.linked.insert(from, to.clone());
            state.send_all(&PeerMsg::Linked { from, to }, &[via]);
        } else if !state.sessions.contains_key(&from) {
            state.linked.insert(from, to);
        }
    }
}

/// A session's place in the registry, given up when dropped.
struct Registration {
    hub: Arc<Hub>,
    me: Uuid,
    peer: Uuid,
    id: u64,
}

impl Registration {
    /// Registers a session (see `Links::register`). One refused because of the links there
    /// already is let in after all if none of them answers a ping within `PROBE_TIMEOUT`: they
    /// are half-open (the far end slept or moved and connects anew), and are closed. `None` if
    /// it stays refused.
    async fn new(
        hub: &Arc<Hub>,
        me: Uuid,
        peer: Uuid,
        initiator: Uuid,
        mut handles: Handles,
    ) -> Option<Registration> {
        let mut evict = Vec::new();
        let (id, came_online) = loop {
            match hub.links.register(me, peer, initiator, handles, &evict) {
                Ok(registered) => break registered,
                // Probed once already: what is there now answers, or came meanwhile. Or this
                // machine is leaving its network.
                Err((_, probes)) if !evict.is_empty() || probes.is_empty() => return None,
                Err((back, probes)) => {
                    let count = probes.len();
                    let dead = silent(probes).await;
                    if dead.is_empty() || dead.len() < count {
                        return None;
                    }
                    log::line(format!(
                        "link with {}: the link there doesn't answer; replacing it",
                        name_of(hub, peer)
                    ));
                    handles = back;
                    evict = dead;
                }
            }
        };
        if came_online {
            hub.network_touched();
        }
        // The join requests held here, for the member's windows (it forgets those of a link
        // that went down; a repeat is ignored).
        for request in hub.joins.held() {
            hub.links.send_to(peer, PeerMsg::JoinRequest { request });
        }
        Some(Registration {
            hub: Arc::clone(hub),
            me,
            peer,
            id,
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if self.hub.links.unregister(self.me, self.peer, self.id) {
            // Its requests can't be decided from here any more, and their end would go unheard.
            self.hub.joins.forget_holder(self.peer);
            self.hub.network_touched();
        }
    }
}

// --- One link -----------------------------------------------------------------------------

/// What this machine says when a link opens, and what it knew then.
struct Me {
    id: Uuid,
    network_id: Uuid,
    key: NetworkKey,
    members: Vec<MemberInfo>,
}

impl Me {
    fn of(hub: &Hub) -> Option<Me> {
        hub.with_network(|s| Me {
            id: s.machine_id,
            network_id: s.network_id,
            key: s.key.clone(),
            members: s.member_infos(),
        })
    }

    fn hello(&self) -> String {
        PeerMsg::Hello {
            machine_id: self.id,
            network_id: self.network_id,
            members: self.members.clone(),
        }
        .to_json()
    }
}

/// An open secure connection to another member, both hellos exchanged.
struct Conn {
    ws: Ws,
    sealer: Sealer,
    opener: Opener,
    /// How it was reached, for the log: `at <address>` or `from <address>`.
    via: String,
    /// The address this machine reached the member at (a link it started), recorded as
    /// working once the far end shows it keeps the link.
    worked: Option<String>,
}

/// A member's name for the log, without control characters (its id if it isn't listed).
pub(crate) fn name_of(hub: &Hub, id: Uuid) -> String {
    hub.with_network(|s| {
        s.members.iter().find(|m| m.id == id).map(|m| {
            m.name
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect()
        })
    })
    .flatten()
    .unwrap_or_else(|| id.to_string())
}

/// Changes the membership on the blocking pool (a change saves the file): whether `f` changed
/// something.
async fn change(
    hub: &Arc<Hub>,
    f: impl FnOnce(&mut NetworkState) -> bool + Send + 'static,
) -> bool {
    let hub = Arc::clone(hub);
    blocking(move || hub.network_mut(f)).await
}

/// Ends the streams of a link when dropped: also when the task running the link is aborted
/// (`follow` does so once its member is gone), so that whoever holds one never waits for good.
struct EndStreams(Arc<Streams>);

impl Drop for EndStreams {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// What a member that sent `members` is told first: that the members among them that left
/// this network did (it may have been away), except about itself.
fn stale_news(hub: &Hub, peer: Uuid, members: &[MemberInfo]) -> Vec<PeerMsg> {
    hub.with_network(|s| s.stale_left(members))
        .unwrap_or_default()
        .into_iter()
        .filter(|(id, _)| *id != peer)
        .map(|(id, rev)| PeerMsg::Leaving { id, rev })
        .collect()
}

/// Runs a link to `peer` (started by `initiator`) until either side ends it, it goes silent,
/// `stop` fires, the registry closes it or this machine's network or key changes. `greet` goes
/// out first. False if it was refused at once: another link to `peer` stays (see `admit` and
/// `Registration::new`), or this machine is leaving its network.
#[allow(clippy::too_many_arguments)]
async fn run_session(
    hub: &Arc<Hub>,
    me: &Me,
    conn: Conn,
    peer: Uuid,
    initiator: Uuid,
    changes: watch::Receiver<u64>,
    greet: Vec<PeerMsg>,
    stop: &mut broadcast::Receiver<()>,
) -> bool {
    let Conn {
        ws,
        sealer,
        opener,
        via,
        worked,
    } = conn;
    let name = name_of(hub, peer);
    let (out, queue) = mpsc::channel(QUEUE);
    let (stop_tx, mut stopped) = watch::channel(false);
    let (finish_tx, mut finish) = watch::channel(false);
    let ping = Arc::new(Notify::new());
    let (heard, heard_at) = watch::channel(Instant::now());
    let streams = Streams::new(me.id, peer);
    let handles = Handles {
        out: out.clone(),
        stop: stop_tx,
        finish: finish_tx,
        ping: Arc::clone(&ping),
        heard: heard_at,
        streams: Arc::clone(&streams),
    };
    let Some(registration) = Registration::new(hub, me.id, peer, initiator, handles).await else {
        log::line(format!(
            "link with {name} {via}: another link with it stays, or this machine is leaving its \
             network; closing this one"
        ));
        close(ws, Vec::new()).await;
        return false;
    };
    let carried = EndStreams(Arc::clone(&streams));
    let started = if initiator == me.id { "here" } else { "there" };
    log::line(format!("link with {name} {via}: up (started {started})"));
    for msg in greet {
        let _ = out.try_send(msg);
    }
    let (mut sink, mut stream) = ws.split();
    let reader = Reader {
        hub,
        me: me.id,
        network_id: me.network_id,
        peer,
        session: registration.id,
        heard,
        worked,
        streams: Arc::clone(&streams),
    };
    tokio::select! {
        // Owns the sealer: once this branch is cancelled, nothing is sealed any more.
        () = write_link(&mut sink, sealer, queue, &streams, &ping, &mut finish) => {}
        () = reader.run(&mut stream, opener) => {}
        () = push_members(hub, changes, me, &out) => {}
        () = push_needs_you(hub, me.id, &out) => {}
        () = push_controllers(hub, &out) => {}
        _ = stopped.wait_for(|stop| *stop) => {}
        _ = stop.recv() => {}
    }
    // Every stream it carried ends with it.
    drop(carried);
    drop(registration);
    log::line(format!("link with {name} {via}: down"));
    if let Ok(ws) = sink.reunite(stream) {
        close(ws, Vec::new()).await;
    }
    true
}

/// Sends what is queued for the link: one message at a time, every frame of it before the
/// next (a sealer numbers its frames), and a ping every `PING_EVERY` and whenever `asked`.
/// Once `finish` is set it sends what is queued by then and returns (the link ends).
///
/// Relayed streams have queues of their own (`streams`), each holding no more than its credit
/// allows: the writer takes one message of one stream at a time, the streams in turn and in
/// turn with the link's own queue, so a stream that is busy or stalled never holds up another.
async fn write_link(
    sink: &mut SplitSink<Ws, Message>,
    mut sealer: Sealer,
    mut queue: mpsc::Receiver<PeerMsg>,
    streams: &Streams,
    asked: &Notify,
    finish: &mut watch::Receiver<bool>,
) {
    let mut ping = interval_at(Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            // Also when the registry dropped the session (it is being closed anyway).
            () = async { drop(finish.wait_for(|finish| *finish).await) } => {
                while let Ok(msg) = queue.try_recv() {
                    if !feed(sink, &mut sealer, &msg).await {
                        return;
                    }
                }
                let _ = sink.flush().await;
                return;
            }
            () = asked.notified() => {
                if sink.feed(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
            msg = queue.recv() => {
                let Some(msg) = msg else { return };
                if !feed(sink, &mut sealer, &msg).await {
                    return;
                }
            }
            msg = streams.next_out() => {
                if !feed(sink, &mut sealer, &msg).await {
                    return;
                }
            }
            _ = ping.tick() => {
                if sink.feed(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
        }
        // What else is ready goes out before the flush: a message of the link's own, then one
        // of a stream, in turn.
        for _ in 0..BATCH {
            let own = queue.try_recv().ok();
            let relayed = streams.take_next();
            if own.is_none() && relayed.is_none() {
                break;
            }
            for msg in own.iter().chain(relayed.iter()) {
                if !feed(sink, &mut sealer, msg).await {
                    return;
                }
            }
        }
        if sink.flush().await.is_err() {
            return;
        }
    }
}

/// Feeds every frame of `msg`; false once the link can't go on.
async fn feed(sink: &mut SplitSink<Ws, Message>, sealer: &mut Sealer, msg: &PeerMsg) -> bool {
    // Only a message over 16 MiB can't be sealed; peer messages are far smaller.
    let Ok(frames) = sealer.seal(&msg.to_json()) else {
        return false;
    };
    for frame in frames {
        if sink.feed(frame).await.is_err() {
            return false;
        }
    }
    true
}

/// The reading side of a link.
struct Reader<'a> {
    hub: &'a Arc<Hub>,
    me: Uuid,
    /// The network the link was made in: nothing it brings is taken into another (after a
    /// Reset, or a join), and the link ends once this machine is in another.
    network_id: Uuid,
    peer: Uuid,
    /// Its session in the registry.
    session: u64,
    /// When anything last arrived (what probes look at).
    heard: watch::Sender<Instant>,
    /// See `Conn::worked`.
    worked: Option<String>,
    /// The relayed streams it carries.
    streams: Arc<Streams>,
}

impl Reader<'_> {
    /// Reads the link and acts on each message, until it ends, goes silent for
    /// `SILENCE_LIMIT` or breaks the format.
    async fn run(self, stream: &mut SplitStream<Ws>, mut opener: Opener) {
        let Reader {
            hub,
            me,
            network_id,
            peer,
            session,
            heard,
            worked,
            streams,
        } = self;
        // The far end sends its linked list as soon as it keeps the link: a link refused there
        // ends without a message, and is never confirmed (see `Links::register`), recorded as
        // seen, nor its address as working.
        let mut unseen = Some(worked);
        let mut told_unknown = false;
        loop {
            let frame = match timeout(SILENCE_LIMIT, stream.next()).await {
                Err(_) => {
                    log::line(format!(
                        "link with {}: silent for {} s; closing",
                        name_of(hub, peer),
                        SILENCE_LIMIT.as_secs()
                    ));
                    return;
                }
                Ok(None | Some(Err(_))) => return,
                Ok(Some(Ok(frame))) => frame,
            };
            heard.send_replace(Instant::now());
            let text = match frame {
                Message::Binary(data) => match opener.open(&data) {
                    Ok(Some(text)) if text.len() <= MAX_MESSAGE => text,
                    Ok(Some(_)) => {
                        log::line(format!(
                            "link with {}: a message too large; closing",
                            name_of(hub, peer)
                        ));
                        return;
                    }
                    Ok(None) => continue,
                    // `SecureError` never carries key material.
                    Err(e) => {
                        log::line(format!(
                            "link with {}: frame refused ({e}); closing",
                            name_of(hub, peer)
                        ));
                        return;
                    }
                },
                Message::Text(_) => {
                    log::line(format!(
                        "link with {}: a Text frame; closing",
                        name_of(hub, peer)
                    ));
                    return;
                }
                Message::Close(_) => return,
                // Pings are answered by tungstenite; pongs only show the link is alive.
                _ => continue,
            };
            // A link of the network before (Reset, or a join): it is being closed.
            if hub.with_network(|s| s.network_id) != Some(network_id) {
                return;
            }
            if let Some(worked) = unseen.take() {
                hub.links.confirm(peer, session);
                if let Some(addr) = &worked {
                    hub.links.set_last_worked(peer, addr.clone());
                }
                let at = now();
                change(hub, move |s| {
                    if s.network_id != network_id {
                        return false;
                    }
                    let recorded = worked.is_some_and(|addr| s.record_worked(peer, &addr, at));
                    recorded | s.mark_seen(peer, at)
                })
                .await;
            }
            match PeerMsg::from_json(&text) {
                Ok(msg) => {
                    if !handle(hub, me, network_id, peer, &streams, msg).await {
                        return;
                    }
                }
                // Another build may know more message types.
                Err(_) => {
                    if !told_unknown {
                        told_unknown = true;
                        log::line(format!(
                            "link with {}: a message this build doesn't know; ignored",
                            name_of(hub, peer)
                        ));
                    }
                }
            }
        }
    }
}

/// Acts on one message from `peer`, on a link of network `network_id` carrying `streams`;
/// false ends the link. Membership changes are taken only while this machine is still in that
/// network (checked with the change itself). Stream messages never wait.
async fn handle(
    hub: &Arc<Hub>,
    me: Uuid,
    network_id: Uuid,
    peer: Uuid,
    streams: &Arc<Streams>,
    msg: PeerMsg,
) -> bool {
    match msg {
        // Only the first message is a hello.
        PeerMsg::Hello { .. } => {}
        PeerMsg::Members { members } => {
            let hub = Arc::clone(hub);
            blocking(move || {
                let news = stale_news(&hub, peer, &members);
                hub.network_mut(|s| s.merge_in(network_id, &members));
                if hub.with_network(|s| s.network_id) == Some(network_id) {
                    for msg in news {
                        hub.links.send_to(peer, msg);
                    }
                }
            })
            .await;
        }
        PeerMsg::Rename { id, name } => {
            // A member's name changes on that member only; the others learn it from its record.
            if id == me {
                match check_machine_name(&name) {
                    Ok(name) => {
                        change(hub, move |s| {
                            s.network_id == network_id && s.set_own_name(name)
                        })
                        .await;
                    }
                    Err(why) => log::line(format!(
                        "link with {}: rename refused ({why})",
                        name_of(hub, peer)
                    )),
                }
            }
        }
        PeerMsg::Leaving { id, rev } => {
            // In one go, on the blocking pool: once the member is dropped, its links are closed
            // (this one, if it came from it), which must not cut the passing on short.
            let hub = Arc::clone(hub);
            blocking(move || on_leaving(&hub, network_id, peer, id, rev)).await;
            if id == peer {
                return false;
            }
        }
        PeerMsg::Linked { from, to } => {
            let known = hub
                .with_network(|s| s.members.iter().any(|m| m.id == from))
                .unwrap_or(false);
            if known {
                hub.links.on_linked(me, peer, from, to);
            }
        }
        // Taken from anyone with the key, whoever it is about: only members' sets are shown.
        PeerMsg::NeedsYouOpen { from, rev, notes } => {
            hub.links.on_needs_you(me, peer, from, rev, notes)
        }
        PeerMsg::ControllerState {
            paused,
            paused_rev,
            claims,
        } => {
            let theirs = Sharing {
                paused,
                paused_rev,
                claims,
            };
            let hub = Arc::clone(hub);
            blocking(move || hub.on_controller_state(network_id, &theirs)).await;
        }
        PeerMsg::JoinRequest { request } => hub.joins.on_request(peer, request),
        PeerMsg::JoinDecision { id, approve } => join::on_decision(hub, peer, id, approve),
        PeerMsg::JoinEnded { id } => hub.joins.on_ended(peer, id),
        // Join connections only.
        PeerMsg::Join { .. }
        | PeerMsg::JoinConfirm
        | PeerMsg::JoinCancel
        | PeerMsg::Admitted { .. }
        | PeerMsg::Refused { .. }
        | PeerMsg::JoinAdopted => {}
        msg @ (PeerMsg::StreamOpen { .. }
        | PeerMsg::StreamOpened { .. }
        | PeerMsg::StreamData { .. }
        | PeerMsg::StreamAck { .. }
        | PeerMsg::StreamClose { .. }) => relay::on_link_message(hub, streams, me, msg),
    }
    true
}

/// A `leaving` of member `id` (its record's `rev` as it left) from `peer`, on a link of network
/// `network_id`: the member itself, or another passing it on. If it is news here (and this
/// machine is still in that network), the member is dropped and remembered as left, its links
/// are closed, and it is passed on once to the other links. A link from the member itself is
/// closed either way. Blocking (a change saves the membership file).
fn on_leaving(hub: &Hub, network_id: Uuid, peer: Uuid, id: Uuid, rev: u64) {
    let name = name_of(hub, id);
    if hub.network_mut(|s| s.leave_in(network_id, id, rev)) {
        if id == peer {
            log::line(format!("{name} left the network"));
        } else {
            let via = name_of(hub, peer);
            log::line(format!("{name} left the network (told by {via})"));
        }
        // With the rev it was taken at (the one known here, if it came without one).
        let rev = hub
            .with_network(|s| s.left.iter().find(|l| l.id == id).map(|l| l.rev))
            .flatten()
            .unwrap_or(rev);
        hub.links.forget(id);
        hub.links
            .send_others(&PeerMsg::Leaving { id, rev }, &[peer, id]);
    } else if id == peer {
        hub.links.forget(id);
    }
}

/// Sends the full member list whenever it changes from what was sent last (the hello's, at
/// first). Ends when the link falls too far behind, or when this machine's network or key
/// is no longer the one the link was made with (`me`): it was reset, or joined another, and
/// nothing of the new one goes out on a link of the old.
async fn push_members(
    hub: &Hub,
    mut changes: watch::Receiver<u64>,
    me: &Me,
    out: &mpsc::Sender<PeerMsg>,
) {
    let mut sent = me.members.clone();
    while changes.changed().await.is_ok() {
        changes.borrow_and_update();
        let Some((same, members)) = hub.with_network(|s| {
            let same = s.network_id == me.network_id && s.key == me.key;
            (same, s.member_infos())
        }) else {
            continue;
        };
        if !same {
            log::line("this machine's network changed: closing a link of the one before");
            return;
        }
        if members == sent {
            continue;
        }
        let msg = PeerMsg::Members {
            members: members.clone(),
        };
        match out.try_send(msg) {
            Ok(()) => sent = members,
            Err(TrySendError::Full(_)) => {
                log::line("a link fell too far behind; closing it");
                return;
            }
            Err(TrySendError::Closed(_)) => return,
        }
    }
}

/// Sends this machine's open `needs_you` entries on the link: at once (right after the hellos),
/// then after every change of them (each time with a newer rev; the newest `MAX_NOTES` if there
/// are ever more). Ends when the link falls too far behind.
async fn push_needs_you(hub: &Hub, me: Uuid, out: &mpsc::Sender<PeerMsg>) {
    // Before the set is read, so that no change falls in between.
    let mut changes = hub.watch_needs_you();
    let mut sent = None;
    loop {
        changes.borrow_and_update();
        // The counter moves for the members' sets too: only a new rev of the own one goes out.
        let (rev, mut notes) = hub.own_needs_you();
        if sent != Some(rev) {
            notes.drain(..notes.len().saturating_sub(MAX_NOTES));
            match out.try_send(PeerMsg::NeedsYouOpen {
                from: me,
                rev,
                notes,
            }) {
                Ok(()) => sent = Some(rev),
                Err(TrySendError::Full(_)) => {
                    log::line("a link fell too far behind; closing it");
                    return;
                }
                Err(TrySendError::Closed(_)) => return,
            }
        }
        if changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Sends this machine's pause and claims on the link: at once (right after the hellos), then
/// after every change of them (also one taken in from a member). Ends when the link falls too
/// far behind.
async fn push_controllers(hub: &Hub, out: &mpsc::Sender<PeerMsg>) {
    // Before the state is read, so that no change falls in between.
    let mut changes = hub.watch_controllers();
    let mut sent = None;
    loop {
        changes.borrow_and_update();
        // The counter moves for the settings too: only a new state goes out.
        let state = hub.controller_state();
        if sent.as_ref() != Some(&state) {
            match out.try_send(state.message()) {
                Ok(()) => sent = Some(state),
                Err(TrySendError::Full(_)) => {
                    log::line("a link fell too far behind; closing it");
                    return;
                }
                Err(TrySendError::Closed(_)) => return,
            }
        }
        if changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Serves an inbound link: checks the `hello` (this network, not this machine itself),
/// answers with this machine's own, takes in the far end's list and runs the link until it
/// ends or `stop` fires.
pub(crate) async fn serve_inbound(
    hub: &Arc<Hub>,
    inbound: Inbound,
    from: SocketAddr,
    stop: &mut broadcast::Receiver<()>,
) {
    let Inbound {
        mut ws,
        mut sealer,
        opener,
        hello,
    } = inbound;
    // Before the hello is made, so that no change falls in between.
    let mut changes = hub.watch_network();
    changes.borrow_and_update();
    let Some(me) = Me::of(hub) else {
        close(ws, Vec::new()).await;
        return;
    };
    if hello.network_id != me.network_id {
        log::line(format!("{from}: a hello from another network; closing"));
        close(ws, Vec::new()).await;
        return;
    }
    if hello.machine_id == me.id {
        log::line(format!("{from}: a hello from this machine itself; closing"));
        close(ws, Vec::new()).await;
        return;
    }
    match timeout(TRY_TIMEOUT, send_text(&mut ws, &mut sealer, &me.hello())).await {
        Ok(Ok(())) => {}
        Ok(Err(why)) => {
            log::line(format!("{from}: can't answer its hello ({why})"));
            return;
        }
        Err(_) => {
            log::line(format!("{from}: can't answer its hello in time"));
            return;
        }
    }
    let peer = hello.machine_id;
    let members = hello.members;
    let news = stale_news(hub, peer, &members);
    // Saves only when the list brings something new; seen once the link is kept (`Reader`).
    // Not if this machine is in another network by now (a Reset meanwhile).
    let network_id = me.network_id;
    change(hub, move |s| s.merge_in(network_id, &members)).await;
    let conn = Conn {
        ws,
        sealer,
        opener,
        via: format!("from {from}"),
        worked: None,
    };
    run_session(hub, &me, conn, peer, peer, changes, news, stop).await;
}

// --- Reaching a member --------------------------------------------------------------------

/// A try that passed: the far end's `hello` named the member tried, in this network.
struct Reached {
    conn: Conn,
    /// The far end's list, from its hello.
    members: Vec<MemberInfo>,
}

/// The addresses to try for a member, in order: the one that last worked from here, then the
/// member's own list (newest first). Each once; only `ip:port` ones.
fn try_order(last_worked: Option<&str>, addresses: &[String]) -> Vec<(String, SocketAddr)> {
    let mut order: Vec<(String, SocketAddr)> = Vec::new();
    for addr in last_worked
        .into_iter()
        .chain(addresses.iter().map(String::as_str))
    {
        let Ok(sa) = addr.parse::<SocketAddr>() else {
            continue;
        };
        if sa.ip().is_unspecified() || sa.port() == 0 || order.iter().any(|(_, s)| *s == sa) {
            continue;
        }
        order.push((addr.to_owned(), sa));
    }
    order
}

/// Seals `text` and sends all its frames.
async fn send_text(ws: &mut Ws, sealer: &mut Sealer, text: &str) -> Result<(), String> {
    for frame in sealer.seal(text).map_err(|e| e.to_string())? {
        ws.feed(frame).await.map_err(|e| e.to_string())?;
    }
    ws.flush().await.map_err(|e| e.to_string())
}

/// The first whole text the far end sends.
async fn first_text(ws: &mut Ws, opener: &mut Opener) -> Result<String, String> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(frame))) => match opener.open(&frame) {
                Ok(Some(text)) if text.len() <= MAX_MESSAGE => return Ok(text),
                Ok(Some(_)) => return Err("a message too large".to_owned()),
                Ok(None) => {}
                Err(e) => return Err(e.to_string()),
            },
            Some(Ok(Message::Text(_))) => return Err("a Text frame".to_owned()),
            Some(Ok(Message::Close(_))) | None => return Err("closed".to_owned()),
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(_)) => {}
        }
    }
}

/// One try: connects to `sa`, runs the member handshake, sends this machine's hello and reads
/// the far end's, which must be of this network and name another machine than this one. The
/// machine it names (`member`, or another member the address reaches: the same private
/// address at another site), or why it failed.
async fn try_address(me: &Me, addr: &str, sa: SocketAddr) -> Result<(Uuid, Reached), String> {
    let attempt = async {
        let tcp = TcpStream::connect(sa)
            .await
            .map_err(|e| format!("can't connect ({e})"))?;
        // Small messages, to go out at once.
        let _ = tcp.set_nodelay(true);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (mut ws, _) = client_async_with_config(format!("ws://{sa}/"), tcp, Some(config))
            .await
            .map_err(|e| format!("no WebSocket ({e})"))?;
        // `SecureError` never carries key material.
        let session = initiate(&mut ws, Mode::Member(&me.key))
            .await
            .map_err(|e| e.to_string())?;
        let (mut sealer, mut opener) = session.into_halves();
        send_text(&mut ws, &mut sealer, &me.hello()).await?;
        // Only now, with a frame that opened, is the far end known to hold the key.
        let text = first_text(&mut ws, &mut opener).await?;
        match PeerMsg::from_json(&text) {
            Ok(PeerMsg::Hello {
                machine_id,
                network_id,
                members,
            }) => {
                if network_id != me.network_id {
                    Err("another network answered".to_owned())
                } else if machine_id == me.id {
                    Err("this machine answered".to_owned())
                } else {
                    let reached = Reached {
                        conn: Conn {
                            ws,
                            sealer,
                            opener,
                            via: format!("at {addr}"),
                            worked: Some(addr.to_owned()),
                        },
                        members,
                    };
                    Ok((machine_id, reached))
                }
            }
            _ => Err("no hello".to_owned()),
        }
    };
    timeout(TRY_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| Err("no answer in time".to_owned()))
}

/// Tries `order` in parallel, each try started `TRY_STAGGER` after the one before (or at once
/// when every try so far has failed). The first that reaches `member` wins and the others are
/// dropped; if none does, why each failed.
///
/// A try that reaches another member instead fails for `member` (its address is never recorded
/// for it), and is kept as the link to the member it reached if no link to that one is up
/// (into `kept`, with `changes`, the watch subscribed before `me` was made); else it is closed,
/// and the link that is up stays as it is.
async fn try_all(
    hub: &Arc<Hub>,
    me: Arc<Me>,
    member: Uuid,
    order: Vec<(String, SocketAddr)>,
    changes: &watch::Receiver<u64>,
    kept: &mut JoinSet<()>,
) -> Result<Reached, Vec<String>> {
    let mut tries = JoinSet::new();
    let mut waiting = order.into_iter();
    let mut failures = Vec::new();
    let mut next = Instant::now();
    loop {
        let more = waiting.len() > 0;
        if !more && tries.is_empty() {
            return Err(failures);
        }
        tokio::select! {
            () = sleep_until(next), if more => {
                let (addr, sa) = waiting.next().expect("more to try");
                let me = Arc::clone(&me);
                tries.spawn(async move {
                    let reached = try_address(&me, &addr, sa).await;
                    (addr, reached)
                });
                next = Instant::now() + TRY_STAGGER;
            }
            Some(done) = tries.join_next(), if !tries.is_empty() => {
                match done {
                    // Dropping `tries` aborts the others.
                    Ok((_, Ok((who, reached)))) if who == member => return Ok(reached),
                    Ok((addr, Ok((who, reached)))) => {
                        let name = name_of(hub, who);
                        failures.push(format!("{addr}: {name} answered"));
                        keep_or_close(hub, &me, who, reached, changes, kept);
                    }
                    Ok((addr, Err(why))) => failures.push(format!("{addr}: {why}")),
                    Err(_) => {}
                }
                if tries.is_empty() {
                    next = Instant::now();
                }
            }
        }
    }
}

/// A try that reached member `who` instead of the member tried: kept as the link to `who`
/// (into `kept`) if none is up, its address recorded for nobody; else closed (the far end
/// never confirms it, so the link that is up stays there too).
fn keep_or_close(
    hub: &Arc<Hub>,
    me: &Arc<Me>,
    who: Uuid,
    mut reached: Reached,
    changes: &watch::Receiver<u64>,
    kept: &mut JoinSet<()>,
) {
    let name = name_of(hub, who);
    let via = reached.conn.via.clone();
    if hub.links.is_live(who) {
        log::line(format!(
            "a try {via} reached {name}, which is linked already; closing it"
        ));
        return;
    }
    log::line(format!(
        "a try {via} reached {name}: keeping it as the link with it"
    ));
    reached.conn.worked = None;
    let (hub, me, changes) = (Arc::clone(hub), Arc::clone(me), changes.clone());
    kept.spawn(async move { established(&hub, &me, who, reached, changes).await });
}

/// After a try passed: takes in the far end's list and runs the link until it ends. The
/// address is recorded as working once the far end keeps the link (see `Reader`).
async fn established(
    hub: &Arc<Hub>,
    me: &Me,
    member: Uuid,
    reached: Reached,
    changes: watch::Receiver<u64>,
) {
    let Reached { conn, members } = reached;
    let news = stale_news(hub, member, &members);
    // Saves only when the list brings something new. Not if this machine is in another
    // network by now (a Reset just after the try passed).
    let network_id = me.network_id;
    change(hub, move |s| s.merge_in(network_id, &members)).await;
    let mut stop = hub.on_disconnect();
    run_session(hub, me, conn, member, me.id, changes, news, &mut stop).await;
}

/// Returns once `done(links)` holds, checked whenever the set of linked members changes.
async fn until(hub: &Hub, live: &mut watch::Receiver<u64>, done: impl Fn(&Links) -> bool) {
    loop {
        live.borrow_and_update();
        if done(&hub.links) {
            return;
        }
        if live.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Returns when kicked (never if the kicks have stopped).
async fn kicked(kick: &mut watch::Receiver<u64>) {
    if kick.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Waits `wait`, less if `member` comes online, less still if kicked: true if kicked.
async fn pause(
    wait: Duration,
    kick: &mut watch::Receiver<u64>,
    hub: &Hub,
    live: &mut watch::Receiver<u64>,
    member: Uuid,
) -> bool {
    tokio::select! {
        () = sleep(wait) => false,
        () = kicked(kick) => true,
        () = until(hub, live, |links| links.is_live(member)) => false,
    }
}

/// The wait before an attempt loop's next round: `link_retry` (the first step, doubling to the
/// longest).
struct Backoff {
    first: Duration,
    longest: Duration,
    next: Duration,
}

impl Backoff {
    fn new((first, longest): (Duration, Duration)) -> Backoff {
        Backoff {
            first,
            longest,
            next: first,
        }
    }

    /// Back to the first step.
    fn reset(&mut self) {
        self.next = self.first;
    }

    /// Waits the next step (see `pause`); the step after doubles, or starts over if kicked.
    async fn wait(
        &mut self,
        kick: &mut watch::Receiver<u64>,
        hub: &Hub,
        live: &mut watch::Receiver<u64>,
        member: Uuid,
    ) {
        let kicked = pause(self.next, kick, hub, live, member).await;
        self.next = if kicked {
            self.first
        } else {
            (self.next * 2).min(self.longest)
        };
    }
}

/// Keeps a link to `member` while it is a member: tries its addresses whenever no link to it
/// is up, backing off while it can't be reached; `kick` (a change of addresses) starts it
/// over at once from the first step. A link that ends within `SETTLED` counts as a failed
/// round: a far end that closes links at once (it keeps another one, or is broken) is not
/// tried again every second.
async fn member_loop(hub: Arc<Hub>, member: Uuid, mut kick: watch::Receiver<u64>) {
    let retry = hub.network_config().map_or(DEFAULT_RETRY, |c| c.link_retry);
    let mut live = hub.links.watch_live();
    let mut backoff = Backoff::new(retry);
    let mut failing = false;
    // Links to other members that tries for this one reached (see `try_all`); aborted with
    // this loop, like the links it starts itself.
    let mut kept = JoinSet::new();
    loop {
        while kept.try_join_next().is_some() {}
        if hub.links.is_live(member) {
            // Whoever started it: once it ends, try again.
            let up = Instant::now();
            until(&hub, &mut live, |links| !links.is_live(member)).await;
            if up.elapsed() >= SETTLED {
                backoff.reset();
                failing = false;
            }
            kick.borrow_and_update();
            backoff.wait(&mut kick, &hub, &mut live, member).await;
            continue;
        }
        kick.borrow_and_update();
        // Before the hello is made, so that no change falls in between.
        let mut changes = hub.watch_network();
        changes.borrow_and_update();
        let Some(me) = Me::of(&hub) else { return };
        let Some(addresses) = hub
            .with_network(|s| {
                let m = s.members.iter().find(|m| m.id == member)?;
                Some(
                    m.addresses
                        .iter()
                        .map(|a| a.addr.clone())
                        .collect::<Vec<_>>(),
                )
            })
            .flatten()
        else {
            return;
        };
        let order = try_order(hub.links.last_worked(member).as_deref(), &addresses);
        hub.links.count_attempt(member);
        let me = Arc::new(me);
        let round = tokio::select! {
            result = try_all(&hub, Arc::clone(&me), member, order, &changes, &mut kept) => {
                Some(result)
            }
            // It linked here meanwhile.
            () = until(&hub, &mut live, |links| links.is_live(member)) => None,
        };
        match round {
            None => {}
            Some(Ok(reached)) => {
                let up = Instant::now();
                established(&hub, &me, member, reached, changes).await;
                if up.elapsed() >= SETTLED {
                    backoff.reset();
                    failing = false;
                }
                kick.borrow_and_update();
                backoff.wait(&mut kick, &hub, &mut live, member).await;
            }
            Some(Err(why)) => {
                if !failing {
                    failing = true;
                    let why = if why.is_empty() {
                        "no address".to_owned()
                    } else {
                        why.join("; ")
                    };
                    log::line(format!(
                        "can't reach {} ({why}); trying again",
                        name_of(&hub, member)
                    ));
                }
                backoff.wait(&mut kick, &hub, &mut live, member).await;
            }
        }
    }
}

// --- Keeping them all ---------------------------------------------------------------------

/// Starts the links of `hub`: an attempt loop per member (started and stopped as members come
/// and go) and the own-address poll. Runs until aborted (which stops the loops and the links
/// they started); returns at once without a network. Only the background part (`cli`) and
/// tests call it, never `Hub::new`. Inbound links are served without it.
pub fn spawn(hub: Arc<Hub>) -> JoinHandle<()> {
    tokio::spawn(supervise(hub))
}

/// What the supervisor compares between network changes.
struct View {
    me: Uuid,
    network_id: Uuid,
    key: NetworkKey,
    /// Every member's addresses, this machine's own included.
    addresses: HashMap<Uuid, Vec<String>>,
}

impl View {
    fn of(hub: &Hub) -> Option<View> {
        hub.with_network(|s| View {
            me: s.machine_id,
            network_id: s.network_id,
            key: s.key.clone(),
            addresses: s
                .members
                .iter()
                .map(|m| (m.id, m.addresses.iter().map(|a| a.addr.clone()).collect()))
                .collect(),
        })
    }
}

/// A member's attempt loop.
struct Loop {
    task: AbortHandle,
    kick: watch::Sender<u64>,
}

async fn supervise(hub: Arc<Hub>) {
    let Some(poll_every) = hub.network_config().map(|c| c.address_poll) else {
        return;
    };
    let mut changes = hub.watch_network();
    // Dropped with this task: aborts every loop, and with it the links the loops started.
    let mut tasks = JoinSet::new();
    let mut loops: HashMap<Uuid, Loop> = HashMap::new();
    let mut before: Option<View> = None;
    let mut poll = interval(poll_every);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        changes.borrow_and_update();
        // A hub whose network file couldn't be read has no network: nothing to link.
        let Some(view) = View::of(&hub) else { return };
        follow(&hub, &view, before.as_ref(), &mut loops, &mut tasks);
        before = Some(view);
        tokio::select! {
            _ = poll.tick() => poll_addresses(&hub).await,
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            Some(_) = tasks.join_next() => {}
        }
    }
}

/// Brings the attempt loops in line with `view`: one running for every member but this
/// machine (a loop that ended is started again), kicked when its addresses change; all kicked
/// when this machine's own addresses change; and every link closed when the network or its key
/// changes (Reset).
fn follow(
    hub: &Arc<Hub>,
    view: &View,
    before: Option<&View>,
    loops: &mut HashMap<Uuid, Loop>,
    tasks: &mut JoinSet<()>,
) {
    let mut kick_all = false;
    if let Some(before) = before {
        if before.network_id != view.network_id || before.key != view.key {
            hub.links.close_all();
            kick_all = true;
        }
        if before.addresses.get(&view.me) != view.addresses.get(&view.me) {
            kick_all = true;
        }
    }
    loops.retain(|id, l| {
        let member = view.addresses.contains_key(id);
        if !member {
            l.task.abort();
            hub.links.forget(*id);
        }
        // A loop that ended while its machine is still a member (it found the member gone for
        // a moment between two of these looks) gets a new one below.
        member && !l.task.is_finished()
    });
    for (id, addresses) in &view.addresses {
        if *id == view.me {
            continue;
        }
        match loops.get(id) {
            Some(l) => {
                let moved = before.is_some_and(|b| b.addresses.get(id) != Some(addresses));
                if kick_all || moved {
                    l.kick.send_modify(|n| *n += 1);
                }
            }
            None => {
                let (kick, kicks) = watch::channel(0);
                let task = tasks.spawn(member_loop(Arc::clone(hub), *id, kicks));
                loops.insert(*id, Loop { task, kick });
            }
        }
    }
}

/// Reads this machine's own addresses again (or the forced ones); a change is saved and goes
/// out on every link (see `push_members` and `follow`).
async fn poll_addresses(hub: &Arc<Hub>) {
    let hub = Arc::clone(hub);
    blocking(move || {
        if let Some(addrs) = hub.own_addresses() {
            hub.network_mut(|s| s.set_own_addresses(addrs));
        }
    })
    .await;
}

/// Test hook: one try to reach `member` at `addr`, whatever links are up; if it passes, the
/// link runs on (in a task of its own) under the usual rules. Resolves to whether it passed.
#[doc(hidden)]
pub fn test_connect(hub: Arc<Hub>, member: Uuid, addr: String) -> JoinHandle<bool> {
    tokio::spawn(async move {
        let mut changes = hub.watch_network();
        changes.borrow_and_update();
        let (Some(me), Ok(sa)) = (Me::of(&hub), addr.parse::<SocketAddr>()) else {
            return false;
        };
        let Ok((who, reached)) = try_address(&me, &addr, sa).await else {
            return false;
        };
        if who != member {
            return false;
        }
        tokio::spawn(async move { established(&hub, &me, member, reached, changes).await });
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[tokio::test]
    async fn a_member_whose_loop_ended_gets_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(crate::HubConfig {
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig {
                discovery: None,
                addresses: Some(Vec::new()),
                ..crate::network::NetworkConfig::new(dir.path().join("network.toml"), 47123)
            }),
            ..crate::HubConfig::default()
        });
        let other = id(42);
        hub.network_mut(|s| {
            s.merge(&[MemberInfo {
                id: other,
                name: "other".into(),
                arch: None,
                addresses: Vec::new(),
                rev: 1,
            }])
        });
        let view = View::of(&hub).unwrap();
        let mut tasks = JoinSet::new();
        let mut loops = HashMap::new();
        // Its loop ended (it saw the member gone for a moment, say), but it is still listed.
        let ended = tasks.spawn(async {});
        let ended_id = ended.id();
        loops.insert(
            other,
            Loop {
                task: ended,
                kick: watch::channel(0).0,
            },
        );
        tasks.join_next().await.unwrap().unwrap();
        follow(&hub, &view, Some(&view), &mut loops, &mut tasks);
        let l = loops.get(&other).expect("a loop for the member");
        assert_ne!(l.task.id(), ended_id, "the ended loop was kept");
        assert!(!l.task.is_finished());
        // A running loop is left as it is.
        let running = l.task.id();
        follow(&hub, &view, Some(&view), &mut loops, &mut tasks);
        assert_eq!(loops[&other].task.id(), running);
        tasks.abort_all();
    }

    #[test]
    fn of_links_from_both_sides_the_lower_ids_stays() {
        let (low, high) = (id(1), id(2));
        // Seen from the lower machine.
        assert_eq!(admit(low, high, None, high), Admit::Add);
        assert_eq!(admit(low, high, Some(high), low), Admit::Replace);
        assert_eq!(admit(low, high, Some(low), high), Admit::Refuse);
        // Seen from the higher one: the same links stay.
        assert_eq!(admit(high, low, Some(high), low), Admit::Replace);
        assert_eq!(admit(high, low, Some(low), high), Admit::Refuse);
    }

    #[test]
    fn of_two_links_one_machine_started_it_keeps_the_newer() {
        let (me, peer) = (id(5), id(3));
        // Started here: the older one was given up.
        assert_eq!(admit(me, peer, Some(me), me), Admit::Replace);
        // Started there: both until the peer closes the one it doesn't keep.
        assert_eq!(admit(me, peer, Some(peer), peer), Admit::Add);
    }

    #[test]
    fn the_address_that_last_worked_is_tried_first() {
        let list = vec![
            "10.0.0.1:7777".to_owned(),
            "not an address".to_owned(),
            "10.0.0.2:7777".to_owned(),
            "0.0.0.0:7777".to_owned(),
            "10.0.0.3:0".to_owned(),
            "[fd00::1]:7777".to_owned(),
        ];
        let order: Vec<String> = try_order(Some("10.0.0.2:7777"), &list)
            .into_iter()
            .map(|(a, _)| a)
            .collect();
        assert_eq!(order, ["10.0.0.2:7777", "10.0.0.1:7777", "[fd00::1]:7777"]);
        let order: Vec<String> = try_order(Some("10.9.9.9:1"), &list[..1])
            .into_iter()
            .map(|(a, _)| a)
            .collect();
        assert_eq!(order, ["10.9.9.9:1", "10.0.0.1:7777"]);
        assert!(try_order(None, &[]).is_empty());
    }

    /// A session's handles, and its ends of them: what it is sent, whether it was told to stop,
    /// and when it heard something last.
    fn session() -> (
        Handles,
        mpsc::Receiver<PeerMsg>,
        watch::Receiver<bool>,
        watch::Sender<Instant>,
    ) {
        let (out, queue) = mpsc::channel(QUEUE);
        let (stop, stopped) = watch::channel(false);
        let (heard, heard_at) = watch::channel(Instant::now());
        let handles = Handles {
            out,
            stop,
            finish: watch::channel(false).0,
            ping: Arc::new(Notify::new()),
            heard: heard_at,
            streams: Streams::new(id(1), id(2)),
        };
        (handles, queue, stopped, heard)
    }

    /// `Links::register` with nothing to evict: `None` if refused.
    fn add(links: &Links, me: Uuid, peer: Uuid, by: Uuid, handles: Handles) -> Option<(u64, bool)> {
        links.register(me, peer, by, handles, &[]).ok()
    }

    fn drain(queue: &mut mpsc::Receiver<PeerMsg>) -> Vec<PeerMsg> {
        let mut got = Vec::new();
        while let Ok(msg) = queue.try_recv() {
            got.push(msg);
        }
        got
    }

    fn linked(from: Uuid, to: &[Uuid]) -> PeerMsg {
        PeerMsg::Linked {
            from,
            to: to.to_vec(),
        }
    }

    #[test]
    fn the_registry_keeps_one_link_per_pair_and_says_who_is_linked() {
        let links = Links::new(watch::Sender::new(0));
        let (me, b, c) = (id(1), id(2), id(3));
        let mut live = links.watch_live();
        // B starts a link: B comes online, and both lists go to it.
        let (handles, mut queue_b, stopped_b, _) = session();
        let (first_b, online) = add(&links, me, b, b, handles).unwrap();
        assert!(online);
        assert!(live.has_changed().unwrap());
        live.borrow_and_update();
        assert_eq!(drain(&mut queue_b), [linked(me, &[b])]);
        // This machine's own link to B replaces it (the lower id started it), once B keeps it.
        let (handles, mut queue, _, _) = session();
        let (second_b, online) = add(&links, me, b, me, handles).unwrap();
        assert!(!online);
        assert_eq!(drain(&mut queue), [linked(me, &[b])]);
        links.confirm(b, second_b);
        assert!(*stopped_b.borrow(), "the link B started stays open");
        assert_eq!(links.sessions(), [(b, me)]);
        // The replaced one ends: nothing changes.
        assert!(!links.unregister(me, b, first_b));
        assert!(!live.has_changed().unwrap());
        // Another one B starts is refused, with what it takes to probe the one there.
        let (handles, _, _, _) = session();
        match links.register(me, b, b, handles, &[]) {
            Err((_, probes)) => {
                assert_eq!(probes.iter().map(|p| p.id).collect::<Vec<_>>(), [second_b])
            }
            Ok(_) => panic!("B's second link got in"),
        }
        // C comes online: everyone hears; C hears of B's links too, once B told them.
        links.on_linked(me, b, b, vec![me, c]);
        let (handles, mut queue_c, _, _) = session();
        add(&links, me, c, c, handles).unwrap();
        assert_eq!(drain(&mut queue), [linked(me, &[b, c])]);
        assert_eq!(
            drain(&mut queue_c),
            [linked(me, &[b, c]), linked(b, &[me, c])]
        );
        assert_eq!(links.online(), [b, c]);
        // B goes: C hears it.
        assert!(links.unregister(me, b, second_b));
        assert_eq!(drain(&mut queue_c), [linked(me, &[c])]);
        assert_eq!(links.online(), [c]);
    }

    #[test]
    fn a_link_replaces_others_only_once_the_far_end_keeps_it() {
        let links = Links::new(watch::Sender::new(0));
        let (me, b) = (id(1), id(2));
        // B started a link.
        let (handles, _queue_b, stopped_b, _) = session();
        let (first, _) = add(&links, me, b, b, handles).unwrap();
        // A link this machine started (the lower id's) would replace it, but only once B shows
        // it keeps the new one: a try given up after its hello must not cost the link there.
        let (handles, _queue, _, _) = session();
        let (second, online) = add(&links, me, b, me, handles).unwrap();
        assert!(!online);
        assert!(
            !*stopped_b.borrow(),
            "B's link closed for a link not kept yet"
        );
        // The new one ends without a word from B: B's link stays, and B stays online.
        assert!(!links.unregister(me, b, second));
        assert!(!*stopped_b.borrow());
        assert_eq!(links.sessions(), [(b, b)]);
        assert_eq!(links.online(), [b]);
        // Another one, which B keeps: B's link is closed then.
        let (handles, _queue, _, _) = session();
        let (third, _) = add(&links, me, b, me, handles).unwrap();
        links.confirm(b, third);
        assert!(*stopped_b.borrow(), "B's link stays beside the kept one");
        assert_eq!(links.sessions(), [(b, me)]);
        // The closed one's end changes nothing.
        assert!(!links.unregister(me, b, first));
        assert_eq!(links.online(), [b]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_answers_no_ping_gives_way_and_one_that_answers_does_not() {
        let links = Links::new(watch::Sender::new(0));
        let (me, b) = (id(1), id(2));
        // This machine started a link to B: links B starts are refused for it.
        let (handles, _queue, stopped, heard) = session();
        let ping = Arc::clone(&handles.ping);
        let (old, _) = add(&links, me, b, me, handles).unwrap();
        let (handles, _, _, _) = session();
        let Err((handles, probes)) = links.register(me, b, b, handles, &[]) else {
            panic!("B's link got in");
        };
        // The far end answers the ping: B's link stays out.
        let answer = tokio::spawn(async move {
            ping.notified().await;
            heard.send_replace(Instant::now());
            heard
        });
        assert!(silent(probes).await.is_empty());
        let _heard = answer.await.unwrap();
        // Later it no longer answers (3 s of silence): B's link gets in, the old one is closed.
        tokio::time::advance(Duration::from_millis(10)).await;
        let Err((handles, probes)) = links.register(me, b, b, handles, &[]) else {
            panic!("B's link got in");
        };
        let dead = silent(probes).await;
        assert_eq!(dead, [old]);
        let (_, online) = links.register(me, b, b, handles, &dead).ok().unwrap();
        assert!(!online, "B was online all along");
        assert!(*stopped.borrow());
        assert_eq!(links.sessions(), [(b, b)]);
        // The old one's end changes nothing.
        assert!(!links.unregister(me, b, old));
        assert_eq!(links.online(), [b]);
    }

    #[test]
    fn a_machine_that_leaves_sends_its_leaving_and_takes_no_new_link() {
        let links = Links::new(watch::Sender::new(0));
        let (me, b, c) = (id(1), id(2), id(3));
        let (handles, mut queue, stopped, _) = session();
        let finish = handles.finish.subscribe();
        add(&links, me, b, b, handles).unwrap();
        drain(&mut queue);
        let leaving = PeerMsg::Leaving { id: me, rev: 4 };
        links.leave(&leaving);
        // Queued, then the link ends once it went out (not cut before).
        assert_eq!(drain(&mut queue), [leaving]);
        assert!(*finish.borrow(), "the link isn't ended after its leaving");
        assert!(
            !*stopped.borrow(),
            "the link is cut before its leaving went out"
        );
        // No new link meanwhile, and nothing to probe for one.
        let (handles, _, _, _) = session();
        match links.register(me, c, c, handles, &[]) {
            Err((_, probes)) => assert!(probes.is_empty()),
            Ok(_) => panic!("a link got in while leaving"),
        }
        // After the reset: what is left is closed, and new links are taken again.
        links.reset();
        assert!(*stopped.borrow());
        let (handles, _, _, _) = session();
        assert!(add(&links, me, c, c, handles).is_some());
    }

    fn notes(texts: &[&str]) -> Vec<NeedsYouNote> {
        texts
            .iter()
            .map(|text| NeedsYouNote {
                id: Uuid::new_v4(),
                project: None,
                text: (*text).into(),
            })
            .collect()
    }

    fn open(from: Uuid, rev: u64, notes: &[NeedsYouNote]) -> PeerMsg {
        PeerMsg::NeedsYouOpen {
            from,
            rev,
            notes: notes.to_vec(),
        }
    }

    #[test]
    fn needs_you_sets_keep_the_newest_and_are_passed_on_once() {
        let watch = watch::Sender::new(0);
        let mut changes = watch.subscribe();
        let links = Links::new(watch);
        let (me, b, c, d) = (id(1), id(2), id(3), id(4));
        let (handles, mut queue_b, _, _) = session();
        add(&links, me, b, b, handles).unwrap();
        let (handles, mut queue_c, _, _) = session();
        add(&links, me, c, c, handles).unwrap();
        drain(&mut queue_b);
        drain(&mut queue_c);
        changes.borrow_and_update();

        // B passes on D's set: kept, and passed on to C only.
        let first = notes(&["Deploy?"]);
        links.on_needs_you(me, b, d, 5, first.clone());
        assert_eq!(links.notes_of(&[d]), std::slice::from_ref(&first));
        assert_eq!(drain(&mut queue_c), [open(d, 5, &first)]);
        assert!(drain(&mut queue_b).is_empty());
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        // The same rev again (from C, which had it from elsewhere), or an older one: dropped,
        // and passed on to nobody.
        links.on_needs_you(me, c, d, 5, first.clone());
        links.on_needs_you(me, b, d, 4, notes(&["older"]));
        assert_eq!(links.notes_of(&[d]), std::slice::from_ref(&first));
        assert!(drain(&mut queue_b).is_empty() && drain(&mut queue_c).is_empty());
        assert!(!changes.has_changed().unwrap());
        // A newer one, from D's link to C: kept, passed on to B (and not back to D).
        links.on_needs_you(me, c, d, 9, Vec::new());
        assert_eq!(links.notes_of(&[d]), [Vec::new()]);
        assert_eq!(drain(&mut queue_b), [open(d, 9, &[])]);
        assert!(drain(&mut queue_c).is_empty());
        assert!(changes.has_changed().unwrap());
        // B's own: passed on to C. Nothing about this machine is taken from others.
        let of_b = notes(&["Which region?", "Rotate?"]);
        links.on_needs_you(me, b, b, 7, of_b.clone());
        assert_eq!(drain(&mut queue_c), [open(b, 7, &of_b)]);
        links.on_needs_you(me, b, me, 99, notes(&["mine?"]));
        assert!(links.notes_of(&[me]).is_empty());
        assert!(drain(&mut queue_c).is_empty());
        // In the order asked for; members with no set left out.
        assert_eq!(links.notes_of(&[d, c, b]), [Vec::new(), of_b.clone()]);
        // A set larger than a link takes is cut.
        let many: Vec<NeedsYouNote> = (0..MAX_NOTES + 3)
            .map(|i| notes(&[&i.to_string()]).remove(0))
            .collect();
        links.on_needs_you(me, c, c, 3, many.clone());
        assert_eq!(links.notes_of(&[c]), [many[..MAX_NOTES].to_vec()]);
        drain(&mut queue_b);
        // A project name is kept to 40 characters, without control or bidi characters.
        let mut long = notes(&["Deploy?"]);
        long[0].project = Some(format!("\u{202E}Ac\u{7}me{}", "x".repeat(50)));
        links.on_needs_you(me, c, c, 4, long);
        let kept = links.notes_of(&[c]).remove(0).remove(0);
        assert_eq!(kept.project, Some(format!("Acme{}", "x".repeat(36))));
        drain(&mut queue_b);

        // A new link gets every set held but its far end's own.
        let e = id(5);
        let (handles, mut queue_e, _, _) = session();
        add(&links, me, e, e, handles).unwrap();
        let got = drain(&mut queue_e);
        let sets: Vec<Uuid> = got
            .iter()
            .filter_map(|m| match m {
                PeerMsg::NeedsYouOpen { from, .. } => Some(*from),
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 3, "{got:?}");
        assert!(sets.contains(&b) && sets.contains(&c) && sets.contains(&d));
        let (handles, mut queue_b2, _, _) = session();
        add(&links, me, b, me, handles).unwrap();
        assert!(
            !drain(&mut queue_b2)
                .iter()
                .any(|m| matches!(m, PeerMsg::NeedsYouOpen { from, .. } if *from == b)),
            "B got its own set back"
        );

        // A member that is forgotten (it left) loses its set; a reset drops them all.
        changes.borrow_and_update();
        links.forget(d);
        assert!(links.notes_of(&[d]).is_empty());
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        links.forget(d);
        assert!(!changes.has_changed().unwrap(), "nothing changed");
        links.reset();
        assert!(links.notes_of(&[b, c]).is_empty());
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn a_members_own_list_is_passed_on_once_and_others_go_no_further() {
        let links = Links::new(watch::Sender::new(0));
        let (me, b, c, d) = (id(1), id(2), id(3), id(4));
        let (handles, mut queue_b, _, _) = session();
        add(&links, me, b, b, handles).unwrap();
        let (handles, mut queue_c, _, _) = session();
        add(&links, me, c, c, handles).unwrap();
        drain(&mut queue_b);
        drain(&mut queue_c);
        // B about itself: kept, and passed on to C only.
        links.on_linked(me, b, b, vec![d, me]);
        assert_eq!(links.linked_to(b), [me, d]);
        assert_eq!(drain(&mut queue_c), [linked(b, &[me, d])]);
        assert!(drain(&mut queue_b).is_empty());
        // Again: nothing new, nothing passed on.
        links.on_linked(me, b, b, vec![me, d]);
        assert!(drain(&mut queue_c).is_empty());
        // B passing on D's list: kept, not passed on.
        links.on_linked(me, b, d, vec![b]);
        assert_eq!(links.linked_to(d), [b]);
        assert!(drain(&mut queue_c).is_empty());
        // B passing on C's list: C tells this machine itself, so it is ignored.
        links.on_linked(me, b, c, vec![b, d]);
        assert!(links.linked_to(c).is_empty());
        // Nothing about this machine is taken from others.
        links.on_linked(me, b, me, vec![d]);
        assert!(links.linked_to(me).is_empty());
        // A member that is forgotten loses its list.
        links.forget(b);
        assert!(links.linked_to(b).is_empty());
    }
}
