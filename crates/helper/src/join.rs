//! Asking to join and approving.
//!
//! - **Asking** (`ask`). Only this machine's own window asks, only while this machine has no
//!   other members, one ask at a time. The background part connects to the address given, runs
//!   the join handshake (`vilicus_secure`, `Mode::Join`: no key, a six-digit code instead) and
//!   sends `join`; the member answers `members` (itself, by name only: nobody approved the
//!   asking machine yet) or `refused`. Its windows then show the code
//!   (`JoinProgress::Code`). `confirm_join` sends `join_confirm`; `cancel_join` and
//!   `join_timeout` send `join_cancel` (once confirmed, it listens `VERDICT_GRACE` longer for
//!   the member's verdict, and a verdict already received wins over a cancel). On `admitted`
//!   (taken only after `join_confirm`) this machine takes on the network (keeping its machine
//!   id and its sessions) once it is saved, and answers `join_adopted`; if it can't be saved,
//!   the ask ends without joining. The links start through the network watch. Anything else from the member ends the ask, but a type this build doesn't
//!   know and a ping: those are ignored, and never hold up a cancel or the deadline. The end
//!   is shown first; the last message (`join_cancel` or `join_adopted`) and the close follow,
//!   so that a member that doesn't read can't hold the end up either.
//! - **Holding** (`serve`). A member holds every join connection made to it as a `Pending`
//!   request: at most one per asking machine, at most `MAX_OPEN` in the network as far as this
//!   member knows (its own and those other members told it of), and none while this machine
//!   asks to join elsewhere. A nil machine id, this machine's, or that of a member with a live
//!   link here is refused too. More are refused without a prompt. A listed member without a
//!   link may ask again (it left while this one was away, or lost its network): its request
//!   says `rejoin`, and an admission replaces its record. A request is shown on this member's
//!   windows (`join_requests`) and sent to every linked member (`join_request`), which show it
//!   on theirs. It completes only when a member approved it **and** the asking machine
//!   confirmed the code, in either order, before `join_timeout` (the deadline wins a tie): the
//!   asking machine gets `admitted` (the network id, the key and the members; only once the
//!   file here says this machine had a member, else `refused`), and is added
//!   only once it answers `join_adopted` (within `SEND_TIMEOUT`), and only if this machine is
//!   still in that network. A deny (before admission starts, after an approval too) or the
//!   timeout gives `refused`, and so does a Reset of this machine (`Joins::reset`), which also
//!   ends its own ask. However it ends, every member hears `join_ended`.
//! - **Deciding** (`decide`). Approve and deny come from any window of any member: the member
//!   holding the request takes them directly, the others pass them on as `join_decision`. The
//!   first approve wins; a deny ends the request unless admission has started.
//! - **Join attempts.** A member takes at most `JOIN_ATTEMPTS` join connections (whatever
//!   becomes of them) per rolling `join_attempt_window`; beyond that it closes them before the
//!   handshake, and says so in the log at most once per window. Without it, an attacker could
//!   try again and again, giving up each try before `join`, until a code happened to match.
//!   Messages on a join connection are kept short (`MAX_FRAMES`), refused before they are
//!   gathered.
//!
//! Nothing here logs the key or a code. The state's lock is a leaf: nothing else is taken
//! while it is held (sends are on unbounded channels and watches).

use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpStream,
    sync::{broadcast, mpsc, watch},
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use uuid::Uuid;
use vilicus_protocol::{DEFAULT_PORT, JoinProgress, JoinRequestInfo, MemberInfo, PeerMsg};
use vilicus_secure::{Mode, NetworkKey, Opener, Sealer, initiate};

use crate::{
    hub::Hub,
    links::name_of,
    log,
    network::{NetworkState, check_machine_name},
    server::{Ws, blocking, close},
};

/// The join connections a member takes per `join_attempt_window`.
pub const JOIN_ATTEMPTS: usize = 10;
/// The most open requests to join in a network.
pub const MAX_OPEN: usize = 3;
/// Reaching a member: connecting, the handshake and the member's first answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Sending one message on a join connection; also how long a member waits for `join_adopted`
/// after `admitted`.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an asking machine that confirmed the code keeps listening past its own deadline,
/// so that the member's verdict (`admitted` or `refused`), sent at the member's deadline at the
/// latest and within `SEND_TIMEOUT`, lands before it gives up.
const VERDICT_GRACE: Duration = Duration::from_secs(15);
/// The largest message on a join connection (an `admitted` with a long member list fits).
const MAX_TEXT: usize = 1024 * 1024;
/// The text one sealed frame carries at most (`vilicus_secure`).
const FRAME_TEXT: usize = 65_518;
/// The most frames one message on a join connection may take: anyone can open a join
/// connection, so a long message is refused before it is gathered, not after.
pub(crate) const MAX_FRAMES: usize = MAX_TEXT.div_ceil(FRAME_TEXT);
/// The most addresses taken from an asking machine.
const MAX_ADDRESSES: usize = 8;
/// The longest address a window may ask at.
const MAX_ADDRESS_LEN: usize = 255;
/// `join_timeout` and `join_attempt_window` without a network configuration (never used in
/// practice: without a network nothing joins).
const DEFAULT_WINDOW: Duration = Duration::from_secs(120);

pub(crate) const LEAVE_FIRST: &str = "leave this network first: Reset network…";
pub(crate) const ALREADY_OPEN: &str = "a request from this machine is already open";
pub(crate) const TOO_MANY: &str = "too many requests to join are open; try again later";
const ASKING_ELSEWHERE: &str = "this machine is asking to join another network";
pub(crate) const ALREADY_MEMBER: &str = "a machine with this id is in this network already";
pub(crate) const NOT_AN_ID: &str = "that is not a machine id";
const ALREADY_ASKING: &str = "this machine is already asking to join";
const ANSWER_FIRST: &str = "another machine is asking to join this one: answer it first";
const NOT_ASKING: &str = "this machine isn't asking to join";
const NO_CODE: &str = "there is no code to confirm yet";
const OVER: &str = "this request to join is over";
const NO_ANSWER: &str = "no answer in time";
const CANCELLED: &str = "cancelled";
const STOPPED: &str = "this machine's background part stopped";
/// What an asking machine is told when the member it asked can't save its membership file.
const UNSAVED: &str = "the other machine can't save its network file now";
/// What an asking machine is told when the member it asked leaves its network (Reset).
const LEFT: &str = "this member left its network";

// --- The registry -------------------------------------------------------------------------

/// The join requests this member knows of, this machine's own ask, and the join attempts.
pub(crate) struct Joins {
    state: Mutex<State>,
    /// What windows show: every open request this member knows of.
    requests: watch::Sender<Vec<JoinRequestInfo>>,
    /// How this machine's own ask stands (the last one, once over).
    progress: watch::Sender<Option<JoinProgress>>,
    /// Bumped when this machine leaves its network: every request held here ends.
    reset: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// The requests this member holds the connection of, oldest first.
    held: Vec<Pending>,
    /// The requests other members hold and told this one of, oldest first.
    forwarded: Vec<Forwarded>,
    /// This machine's own ask, while it runs: how windows reach it.
    asking: Option<mpsc::UnboundedSender<Ask>>,
    attempts: Attempts,
}

/// A request this member holds the connection of.
pub(crate) struct Pending {
    info: JoinRequestInfo,
    /// The asking machine.
    machine_id: Uuid,
    /// Approvals and denials, to the task holding the connection.
    decide: mpsc::UnboundedSender<Decision>,
}

/// A request another member holds.
struct Forwarded {
    holder: Uuid,
    info: JoinRequestInfo,
}

/// An approve or a deny, and the member it was pressed on.
struct Decision {
    approve: bool,
    by: String,
}

/// What a window tells this machine's own ask.
enum Ask {
    Confirm,
    Cancel,
}

/// Where a decision on a request goes.
enum Route {
    Held(mpsc::UnboundedSender<Decision>),
    Holder(Uuid),
    Unknown,
}

/// The join connections taken within the window, and when a refusal was last logged.
#[derive(Default)]
struct Attempts {
    taken: VecDeque<std::time::Instant>,
    logged: Option<std::time::Instant>,
}

impl Attempts {
    /// Whether a join connection arriving at `now` is taken: at most `JOIN_ATTEMPTS` within
    /// any `window`. A refusal is `Err(log)`, `log` true at most once per `window`.
    fn take(&mut self, now: std::time::Instant, window: Duration) -> Result<(), bool> {
        while self
            .taken
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            self.taken.pop_front();
        }
        if self.taken.len() < JOIN_ATTEMPTS {
            self.taken.push_back(now);
            return Ok(());
        }
        let log = self
            .logged
            .is_none_or(|at| now.saturating_duration_since(at) >= window);
        if log {
            self.logged = Some(now);
        }
        Err(log)
    }
}

impl State {
    fn list(&self) -> Vec<JoinRequestInfo> {
        self.held
            .iter()
            .map(|p| p.info.clone())
            .chain(self.forwarded.iter().map(|f| f.info.clone()))
            .collect()
    }

    fn open(&self) -> usize {
        self.held.len() + self.forwarded.len()
    }
}

impl Joins {
    pub(crate) fn new() -> Joins {
        Joins {
            state: Mutex::default(),
            requests: watch::Sender::new(Vec::new()),
            progress: watch::Sender::new(None),
            reset: watch::Sender::new(0),
        }
    }

    /// Changes when this machine leaves its network (see `reset`).
    fn watch_reset(&self) -> watch::Receiver<u64> {
        self.reset.subscribe()
    }

    /// This machine left its network (Reset): every request held here ends (the asking
    /// machine is told), those of other members are forgotten, and this machine's own ask is
    /// cancelled.
    pub(crate) fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.forwarded.clear();
        if let Some(asking) = &state.asking {
            let _ = asking.send(Ask::Cancel);
        }
        self.publish(&state);
        self.reset.send_modify(|n| *n += 1);
    }

    /// Publishes the requests if they changed (under the state's lock, so in order).
    fn publish(&self, state: &State) {
        let list = state.list();
        self.requests.send_if_modified(|current| {
            let changed = *current != list;
            if changed {
                *current = list;
            }
            changed
        });
    }

    /// Every open request this member knows of: those it holds, then those of other members.
    pub(crate) fn requests(&self) -> Vec<JoinRequestInfo> {
        self.requests.borrow().clone()
    }

    pub(crate) fn watch_requests(&self) -> watch::Receiver<Vec<JoinRequestInfo>> {
        self.requests.subscribe()
    }

    pub(crate) fn watch_progress(&self) -> watch::Receiver<Option<JoinProgress>> {
        self.progress.subscribe()
    }

    /// Whether a join connection arriving now is taken (see `Attempts::take`).
    pub(crate) fn attempt(&self, window: Duration) -> Result<(), bool> {
        let mut state = self.state.lock().unwrap();
        state.attempts.take(std::time::Instant::now(), window)
    }

    /// Opens a request of `machine_id`, held here; refused (why) beyond the limits or while
    /// this machine asks to join elsewhere.
    fn open(
        &self,
        machine_id: Uuid,
        info: JoinRequestInfo,
    ) -> Result<mpsc::UnboundedReceiver<Decision>, &'static str> {
        let mut state = self.state.lock().unwrap();
        if state.asking.is_some() {
            return Err(ASKING_ELSEWHERE);
        }
        if state.held.iter().any(|p| p.machine_id == machine_id) {
            return Err(ALREADY_OPEN);
        }
        if state.open() >= MAX_OPEN {
            return Err(TOO_MANY);
        }
        let (decide, decisions) = mpsc::unbounded_channel();
        state.held.push(Pending {
            info,
            machine_id,
            decide,
        });
        self.publish(&state);
        Ok(decisions)
    }

    /// Closes request `id` held here.
    fn end_held(&self, id: Uuid) {
        let mut state = self.state.lock().unwrap();
        state.held.retain(|p| p.info.id != id);
        self.publish(&state);
    }

    /// The requests held here.
    pub(crate) fn held(&self) -> Vec<JoinRequestInfo> {
        let state = self.state.lock().unwrap();
        state.held.iter().map(|p| p.info.clone()).collect()
    }

    fn route(&self, id: Uuid) -> Route {
        let state = self.state.lock().unwrap();
        if let Some(p) = state.held.iter().find(|p| p.info.id == id) {
            return Route::Held(p.decide.clone());
        }
        match state.forwarded.iter().find(|f| f.info.id == id) {
            Some(f) => Route::Holder(f.holder),
            None => Route::Unknown,
        }
    }

    /// A decision on request `id`, for the task holding it; false if it isn't held here.
    fn decide_held(&self, id: Uuid, decision: Decision) -> bool {
        let state = self.state.lock().unwrap();
        match state.held.iter().find(|p| p.info.id == id) {
            Some(p) => p.decide.send(decision).is_ok(),
            None => false,
        }
    }

    /// A request member `holder` holds, for this member's windows. Kept unless known already,
    /// malformed, or beyond `MAX_OPEN` from that member.
    pub(crate) fn on_request(&self, holder: Uuid, mut info: JoinRequestInfo) {
        let well_formed = info.code.len() == 6 && info.code.bytes().all(|b| b.is_ascii_digit());
        let Some(name) = clean_name(&info.name) else {
            return;
        };
        if !well_formed {
            return;
        }
        info.name = name;
        let mut state = self.state.lock().unwrap();
        let known = state.held.iter().any(|p| p.info.id == info.id)
            || state.forwarded.iter().any(|f| f.info.id == info.id);
        let from_holder = state
            .forwarded
            .iter()
            .filter(|f| f.holder == holder)
            .count();
        if known || from_holder >= MAX_OPEN {
            return;
        }
        state.forwarded.push(Forwarded { holder, info });
        self.publish(&state);
    }

    /// Request `id` that member `holder` held is over.
    pub(crate) fn on_ended(&self, holder: Uuid, id: Uuid) {
        let mut state = self.state.lock().unwrap();
        state
            .forwarded
            .retain(|f| !(f.holder == holder && f.info.id == id));
        self.publish(&state);
    }

    /// The link to `holder` is gone: its requests can't be decided from here any more (and
    /// their end would go unheard). It tells them again when it links again.
    pub(crate) fn forget_holder(&self, holder: Uuid) {
        let mut state = self.state.lock().unwrap();
        state.forwarded.retain(|f| f.holder != holder);
        self.publish(&state);
    }

    fn start_asking(&self, commands: mpsc::UnboundedSender<Ask>) -> Result<(), &'static str> {
        let mut state = self.state.lock().unwrap();
        if state.asking.is_some() {
            return Err(ALREADY_ASKING);
        }
        if !state.held.is_empty() {
            return Err(ANSWER_FIRST);
        }
        state.asking = Some(commands);
        Ok(())
    }

    fn set_progress(&self, progress: JoinProgress) {
        self.progress.send_replace(Some(progress));
    }

    /// The ask is over, with `progress`; another may start.
    fn finish_asking(&self, progress: JoinProgress) {
        let mut state = self.state.lock().unwrap();
        state.asking = None;
        self.progress.send_replace(Some(progress));
    }

    /// Passes a window's `confirm_join` or `cancel_join` to the ask.
    fn command(&self, ask: Ask) -> Result<(), &'static str> {
        let state = self.state.lock().unwrap();
        let Some(commands) = &state.asking else {
            return Err(NOT_ASKING);
        };
        if matches!(ask, Ask::Confirm) {
            let shown = matches!(
                *self.progress.borrow(),
                Some(JoinProgress::Code { .. } | JoinProgress::Confirmed { .. })
            );
            if !shown {
                return Err(NO_CODE);
            }
        }
        commands.send(ask).map_err(|_| NOT_ASKING)
    }
}

/// Whether `progress` is an ask still running (a window that connects now is told of it).
pub(crate) fn is_running(progress: &JoinProgress) -> bool {
    matches!(
        progress,
        JoinProgress::Connecting { .. }
            | JoinProgress::Code { .. }
            | JoinProgress::Confirmed { .. }
    )
}

/// A machine's name as another machine gave it: without control characters, checked like any
/// machine name; `None` if it isn't one.
fn clean_name(name: &str) -> Option<String> {
    check_machine_name(name).ok()
}

/// Text from a window or another machine, for the log: no control characters, at most 64.
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(64).collect()
}

/// The addresses an asking machine gave that are `ip:port`, at most `MAX_ADDRESSES`.
fn clean_addresses(addresses: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for addr in addresses {
        let Ok(sa) = addr.parse::<SocketAddr>() else {
            continue;
        };
        if sa.ip().is_unspecified() || sa.port() == 0 || out.contains(&sa.to_string()) {
            continue;
        }
        out.push(sa.to_string());
        if out.len() == MAX_ADDRESSES {
            break;
        }
    }
    out
}

/// Where to connect for `address`: `ip:port` or `host:port` as given, a bare IP or host name
/// on the default port.
fn target(address: &str) -> String {
    if address.parse::<SocketAddr>().is_ok() {
        return address.to_owned();
    }
    if let Ok(ip) = address.trim_matches(['[', ']']).parse::<IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_PORT).to_string();
    }
    if address.contains(':') {
        address.to_owned()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    }
}

// --- One join connection --------------------------------------------------------------------

/// A join connection's first message: who asks.
pub(crate) struct Hello {
    pub machine_id: Uuid,
    pub name: String,
    pub arch: Option<String>,
    pub addresses: Vec<String>,
    /// Its own record's rev.
    pub rev: u64,
}

/// A connection in join mode whose first message was `join` (see `server.rs`).
pub(crate) struct Joiner {
    pub ws: Ws,
    pub sealer: Sealer,
    pub opener: Opener,
    /// The six digits of this connection.
    pub code: String,
    pub hello: Hello,
}

/// Seals `msg` and sends all its frames, within `SEND_TIMEOUT`.
async fn send(ws: &mut Ws, sealer: &mut Sealer, msg: &PeerMsg) -> Result<(), String> {
    let sent = async {
        for frame in sealer.seal(&msg.to_json()).map_err(|e| e.to_string())? {
            ws.feed(frame).await.map_err(|e| e.to_string())?;
        }
        ws.flush().await.map_err(|e| e.to_string())
    };
    timeout(SEND_TIMEOUT, sent)
        .await
        .unwrap_or_else(|_| Err("can't send in time".to_owned()))
}

/// The receiving half of a join connection: the opener, and how many frames of the message
/// being gathered it has taken (kept here, so that reading may be cancelled between frames).
struct Reader<'a> {
    opener: &'a mut Opener,
    gathered: usize,
}

impl<'a> Reader<'a> {
    fn new(opener: &'a mut Opener) -> Reader<'a> {
        Reader {
            opener,
            gathered: 0,
        }
    }
}

/// The next message from the far end: `Ok(None)` for one this build doesn't know, and for a
/// control frame (a ping or a pong), so that a far end that sends nothing else still returns
/// control to the caller; `Err` once the connection ended or broke the format (a message over
/// `MAX_FRAMES` frames included). Safe to cancel between frames.
async fn next(ws: &mut Ws, reader: &mut Reader<'_>) -> Result<Option<PeerMsg>, String> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(frame))) => match reader.opener.open(&frame) {
                Ok(Some(text)) if text.len() <= MAX_TEXT => {
                    reader.gathered = 0;
                    return Ok(PeerMsg::from_json(&text).ok());
                }
                Ok(Some(_)) => return Err("a message too large".to_owned()),
                Ok(None) => {
                    reader.gathered += 1;
                    if reader.gathered >= MAX_FRAMES {
                        return Err("a message too large".to_owned());
                    }
                }
                // `SecureError` never carries key material.
                Err(e) => return Err(e.to_string()),
            },
            Some(Ok(Message::Text(_))) => return Err("a Text frame".to_owned()),
            Some(Ok(Message::Close(_))) | None => return Err("closed".to_owned()),
            Some(Err(e)) => return Err(e.to_string()),
            // Pings are answered by tungstenite.
            Some(Ok(_)) => return Ok(None),
        }
    }
}

/// How a request held here ended.
enum Outcome {
    Admitted {
        by: String,
    },
    /// It got the network but never said it took it: not added here.
    NotAdopted,
    /// The membership file can't be saved here, so it never got the network.
    Unsaved {
        why: String,
    },
    Denied {
        by: String,
    },
    Expired,
    Cancelled,
    /// Its id is a member's with a live link here now (it is back on its own).
    Listed,
    /// This machine left its network (Reset).
    Reset,
    Gone,
    Stopped,
}

/// Holds a join connection (see the module's documentation) until the request ends, `stop`
/// fires or the connection does. `peer`: where it comes from, for the log.
pub(crate) async fn serve(
    hub: &Arc<Hub>,
    joiner: Joiner,
    peer: SocketAddr,
    stop: &mut broadcast::Receiver<()>,
) {
    let Joiner {
        mut ws,
        mut sealer,
        mut opener,
        code,
        hello,
    } = joiner;
    // Subscribed before anything is read, so a reset from here on ends the request.
    let mut reset = hub.joins.watch_reset();
    reset.borrow_and_update();
    // Who this member is, for the asking machine: its name only. Anyone can open a join
    // connection, and like a discovery answer it learns nothing that recognises this machine
    // elsewhere (its id) or says where it can be reached (its addresses).
    let Some((listed, itself, own)) = hub.with_network(|s| {
        let own = MemberInfo {
            id: Uuid::nil(),
            name: s.own().name.clone(),
            arch: None,
            addresses: Vec::new(),
            rev: 0,
        };
        (
            is_listed(s, hello.machine_id),
            hello.machine_id == s.machine_id,
            own,
        )
    }) else {
        close(ws, Vec::new()).await;
        return;
    };
    // This machine's id, and a listed one with a live link here, are refused: that member is
    // right here, and an approval would replace its record with whatever the asking machine
    // says. A listed one without a link may ask again (it left while this member was away, or
    // lost its network): the request says so, and the codes are compared as for any.
    let live = hub.links.is_live(hello.machine_id);
    let name = match clean_name(&hello.name) {
        _ if hello.machine_id.is_nil() => Err(NOT_AN_ID),
        _ if itself || (listed && live) => Err(ALREADY_MEMBER),
        Some(name) => Ok(name),
        None => Err("Machine names must be 1–40 characters"),
    };
    let name = match name {
        Ok(name) => name,
        Err(reason) => {
            log::line(format!("{peer}: a request to join refused ({reason})"));
            refuse(ws, &mut sealer, reason).await;
            return;
        }
    };
    let id = Uuid::new_v4();
    let info = JoinRequestInfo {
        id,
        name: name.clone(),
        code,
        rejoin: listed,
    };
    let decisions = match hub.joins.open(hello.machine_id, info.clone()) {
        Ok(decisions) => decisions,
        Err(reason) => {
            log::line(format!(
                "{peer}: {name}'s request to join refused ({reason})"
            ));
            refuse(ws, &mut sealer, reason).await;
            return;
        }
    };
    let again = if listed { " again" } else { "" };
    log::line(format!("{peer}: {name} asks to join{again}"));
    hub.links.send_all(&PeerMsg::JoinRequest { request: info });
    // At its own rev: a machine that left this network bumped it past every record of it
    // here, so the members that remember it left take this one.
    let member = MemberInfo {
        id: hello.machine_id,
        name: name.clone(),
        arch: hello.arch.map(|a| printable(&a)),
        addresses: clean_addresses(&hello.addresses),
        rev: hello.rev.max(1),
    };
    let held = Held {
        hub,
        ws: &mut ws,
        sealer: &mut sealer,
        reader: Reader::new(&mut opener),
    };
    let outcome = held.run(own, member, decisions, &mut reset, stop).await;
    hub.joins.end_held(id);
    hub.links.send_all(&PeerMsg::JoinEnded { id });
    log::line(match outcome {
        Outcome::Admitted { by } => format!("{name} joined the network (approved on {by})"),
        Outcome::NotAdopted => format!(
            "{name} was let in (approved) but never said it took the network; not added here"
        ),
        Outcome::Unsaved { why } => format!("{name} was not let in: {why}"),
        Outcome::Denied { by } => format!("{name}'s request to join was denied on {by}"),
        Outcome::Expired => format!("{name}'s request to join got no answer in time"),
        Outcome::Cancelled => format!("{name} gave up its request to join"),
        Outcome::Listed => format!("{name}'s request to join ended: its id is a member's now"),
        Outcome::Reset => format!("{name}'s request to join ended: this machine left its network"),
        Outcome::Gone => format!("{name}'s request to join ended: the connection is gone"),
        Outcome::Stopped => format!("{name}'s request to join ended: stopping"),
    });
    close(ws, Vec::new()).await;
}

/// Whether `id` is a member of the network (this machine included).
fn is_listed(s: &NetworkState, id: Uuid) -> bool {
    s.members.iter().any(|m| m.id == id)
}

/// Sends `refused` with `reason`, then closes.
async fn refuse(mut ws: Ws, sealer: &mut Sealer, reason: &str) {
    let refused = PeerMsg::Refused {
        reason: reason.to_owned(),
    };
    let _ = send(&mut ws, sealer, &refused).await;
    close(ws, Vec::new()).await;
}

/// A join connection held here.
struct Held<'a> {
    hub: &'a Arc<Hub>,
    ws: &'a mut Ws,
    sealer: &'a mut Sealer,
    reader: Reader<'a>,
}

impl Held<'_> {
    /// Tells the asking machine who this member is (`own`: its name), then waits for an
    /// approval and the confirmation (both, in either order), a deny, a cancel or the
    /// timeout; on both, before the deadline, lets `member` in.
    ///
    /// The deadline wins over anything that is ready at the same time, and admission starts
    /// only before it. A deny ends the request whenever it comes before admission starts, an
    /// approval or not; once admission starts, decisions are no longer taken (`decide` says
    /// the request is over).
    async fn run(
        mut self,
        own: MemberInfo,
        member: MemberInfo,
        mut decisions: mpsc::UnboundedReceiver<Decision>,
        reset: &mut watch::Receiver<u64>,
        stop: &mut broadcast::Receiver<()>,
    ) -> Outcome {
        let wait = self
            .hub
            .network_config()
            .map_or(DEFAULT_WINDOW, |c| c.join_timeout);
        let deadline = Instant::now() + wait;
        let first = PeerMsg::Members { members: vec![own] };
        if send(self.ws, self.sealer, &first).await.is_err() {
            return Outcome::Gone;
        }
        let mut approved: Option<String> = None;
        let mut confirmed = false;
        loop {
            if confirmed && let Some(by) = approved.clone() {
                // No more decisions; a deny that came before still counts.
                decisions.close();
                while let Ok(decision) = decisions.try_recv() {
                    if !decision.approve {
                        return self.deny(decision.by).await;
                    }
                }
                if Instant::now() >= deadline {
                    return self.expire().await;
                }
                return self.admit(member, by, stop).await;
            }
            tokio::select! {
                biased;
                () = sleep_until(deadline) => return self.expire().await,
                _ = stop.recv() => return Outcome::Stopped,
                _ = reset.changed() => {
                    let left = PeerMsg::Refused {
                        reason: LEFT.to_owned(),
                    };
                    let _ = send(self.ws, self.sealer, &left).await;
                    return Outcome::Reset;
                }
                Some(decision) = decisions.recv() => {
                    if !decision.approve {
                        return self.deny(decision.by).await;
                    }
                    // The first approve wins.
                    approved.get_or_insert(decision.by);
                }
                msg = next(self.ws, &mut self.reader) => match msg {
                    Ok(Some(PeerMsg::JoinConfirm)) => confirmed = true,
                    Ok(Some(PeerMsg::JoinCancel)) => return Outcome::Cancelled,
                    // Nothing else is taken from an asking machine now.
                    Ok(_) => {}
                    Err(_) => return Outcome::Gone,
                },
            }
        }
    }

    /// Tells the asking machine it was denied on member `by`.
    async fn deny(&mut self, by: String) -> Outcome {
        let reason = format!("denied on {by}");
        let _ = send(self.ws, self.sealer, &PeerMsg::Refused { reason }).await;
        Outcome::Denied { by }
    }

    /// Tells the asking machine its time is up.
    async fn expire(&mut self) -> Outcome {
        let refused = PeerMsg::Refused {
            reason: NO_ANSWER.to_owned(),
        };
        let _ = send(self.ws, self.sealer, &refused).await;
        Outcome::Expired
    }

    /// Sends `admitted` (the network as it is, `member` added, or in place of its old record if
    /// it re-joins) and waits up to `SEND_TIMEOUT` for `join_adopted`: only then is `member`
    /// added here (the links tell the others), and only if this machine is still in that
    /// network. An asking machine that took the network but whose word got lost holds the
    /// key, so its own links add it later.
    async fn admit(
        mut self,
        member: MemberInfo,
        by: String,
        stop: &mut broadcast::Receiver<()>,
    ) -> Outcome {
        let id = member.id;
        let live = self.hub.links.is_live(id);
        let network = self.hub.with_network(|s| {
            if id == s.machine_id || (live && is_listed(s, id)) {
                return None;
            }
            let mut members: Vec<MemberInfo> = s
                .member_infos()
                .into_iter()
                .filter(|m| m.id != id)
                .collect();
            members.push(member.clone());
            Some((s.network_id, s.key.to_hex(), members))
        });
        let (network_id, key, members) = match network {
            Some(Some(network)) => network,
            Some(None) => {
                let refused = PeerMsg::Refused {
                    reason: ALREADY_MEMBER.to_owned(),
                };
                let _ = send(self.ws, self.sealer, &refused).await;
                return Outcome::Listed;
            }
            None => return Outcome::Gone,
        };
        // Before the key goes out: a machine that gave it away must not come back from a
        // restart as one that never had another member (it would take tokens from anywhere).
        let hub = Arc::clone(self.hub);
        if let Err(why) = blocking(move || hub.save_as_member()).await {
            let refused = PeerMsg::Refused {
                reason: UNSAVED.to_owned(),
            };
            let _ = send(self.ws, self.sealer, &refused).await;
            return Outcome::Unsaved { why };
        }
        let admitted = PeerMsg::Admitted {
            network_id,
            key,
            members,
        };
        if send(self.ws, self.sealer, &admitted).await.is_err() {
            self.not_let_in().await;
            return Outcome::Gone;
        }
        let adopted = async {
            loop {
                match next(self.ws, &mut self.reader).await {
                    Ok(Some(PeerMsg::JoinAdopted)) => return true,
                    // It gave up (it cancelled before it read `admitted`), or went.
                    Ok(Some(PeerMsg::JoinCancel)) | Err(_) => return false,
                    Ok(_) => {}
                }
            }
        };
        let adopted = tokio::select! {
            adopted = timeout(SEND_TIMEOUT, adopted) => adopted.unwrap_or(false),
            _ = stop.recv() => false,
        };
        if !adopted {
            self.not_let_in().await;
            return Outcome::NotAdopted;
        }
        let hub = Arc::clone(self.hub);
        let added =
            blocking(move || hub.network_mut(|s| s.network_id == network_id && s.admit(&member)))
                .await;
        if !added {
            return Outcome::Reset;
        }
        Outcome::Admitted { by }
    }

    /// The asking machine didn't take the network: the file says again what holds here (see
    /// `Hub::save_as_member`).
    async fn not_let_in(&self) {
        let hub = Arc::clone(self.hub);
        blocking(move || hub.save_network_as_is()).await;
    }
}

// --- Asking ---------------------------------------------------------------------------------

/// Starts asking the machine at `address` to let this machine join (see the module's
/// documentation); why not, if it can't start.
pub(crate) fn ask(hub: &Arc<Hub>, address: &str) -> Result<(), String> {
    let address = address.trim().to_owned();
    if address.is_empty() {
        return Err("give the address of the machine to ask".to_owned());
    }
    if address.len() > MAX_ADDRESS_LEN || address.chars().any(char::is_control) {
        return Err("that is not an address".to_owned());
    }
    match hub.with_network(NetworkState::is_alone) {
        None => return Err("this machine has no network".to_owned()),
        Some(false) => return Err(LEAVE_FIRST.to_owned()),
        Some(true) => {}
    }
    let (commands, asks) = mpsc::unbounded_channel();
    hub.joins.start_asking(commands)?;
    hub.joins.set_progress(JoinProgress::Connecting {
        to: address.clone(),
    });
    log::line(format!("asking to join at {address}"));
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        let (end, leftover) = asking(&hub, &address, asks).await;
        match &end {
            JoinProgress::Joined { members } => {
                log::line(format!("joined the network ({members} members)"));
            }
            JoinProgress::Ended { reason } => {
                log::line(format!(
                    "the request to join at {address} ended: {}",
                    printable(reason)
                ));
            }
            _ => {}
        }
        hub.joins.finish_asking(end);
        if let Some(leftover) = leftover {
            leftover.finish().await;
        }
    });
    Ok(())
}

/// Passes a window's `confirm_join` to this machine's ask.
pub(crate) fn confirm(hub: &Hub) -> Result<(), String> {
    hub.joins.command(Ask::Confirm).map_err(str::to_owned)
}

/// Passes a window's `cancel_join` to this machine's ask.
pub(crate) fn cancel(hub: &Hub) -> Result<(), String> {
    hub.joins.command(Ask::Cancel).map_err(str::to_owned)
}

/// Why reaching the member failed.
enum Failure {
    /// The member refused, with this reason.
    Refused(String),
    /// It couldn't be reached or broke the format.
    Unreachable(String),
}

/// A join connection to a member that answered `join` with who it is.
struct Reached {
    ws: Ws,
    sealer: Sealer,
    opener: Opener,
    code: String,
    /// The member's name.
    to: String,
}

/// Connects to `address`, runs the join handshake, sends `join` and reads the member's
/// answer.
async fn reach(hub: &Arc<Hub>, address: &str) -> Result<Reached, Failure> {
    use Failure::Unreachable;
    let target = target(address);
    let tcp = TcpStream::connect(&target)
        .await
        .map_err(|e| Unreachable(format!("can't connect ({e})")))?;
    // Small messages, to go out at once.
    let _ = tcp.set_nodelay(true);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_TEXT + 1024))
        .max_frame_size(Some(MAX_TEXT + 1024));
    let (mut ws, _) = client_async_with_config(format!("ws://{target}/"), tcp, Some(config))
        .await
        .map_err(|e| Unreachable(format!("no WebSocket ({e})")))?;
    let session = initiate(&mut ws, Mode::Join)
        .await
        .map_err(|e| Unreachable(e.to_string()))?;
    let code = session.code.clone();
    let (mut sealer, mut opener) = session.into_halves();
    let join = {
        let hub = Arc::clone(hub);
        blocking(move || {
            let addresses = hub.own_addresses().unwrap_or_default();
            hub.with_network(|s| PeerMsg::Join {
                machine_id: s.machine_id,
                name: s.own().name.clone(),
                arch: s.own().arch.clone(),
                addresses,
                rev: s.own().rev,
            })
        })
        .await
    };
    let join = join.ok_or_else(|| Unreachable("this machine has no network".to_owned()))?;
    send(&mut ws, &mut sealer, &join)
        .await
        .map_err(Unreachable)?;
    // Past pings and types this build doesn't know (within `CONNECT_TIMEOUT`, see `asking`).
    let answer = {
        let mut reader = Reader::new(&mut opener);
        loop {
            match next(&mut ws, &mut reader).await {
                Ok(None) => {}
                answer => break answer,
            }
        }
    };
    match answer {
        Ok(Some(PeerMsg::Members { members })) => {
            let to = members
                .first()
                .and_then(|m| clean_name(&m.name))
                .unwrap_or_else(|| printable(address));
            Ok(Reached {
                ws,
                sealer,
                opener,
                code,
                to,
            })
        }
        Ok(Some(PeerMsg::Refused { reason })) => Err(Failure::Refused(printable(&reason))),
        Ok(_) => Err(Unreachable(
            "an answer this machine doesn't know".to_owned(),
        )),
        Err(why) => Err(Unreachable(why)),
    }
}

/// Returns once a window cancels (never if the ask can't be reached any more).
async fn cancelled(asks: &mut mpsc::UnboundedReceiver<Ask>) {
    loop {
        match asks.recv().await {
            Some(Ask::Cancel) => return,
            // Nothing to confirm yet.
            Some(Ask::Confirm) => {}
            None => std::future::pending::<()>().await,
        }
    }
}

/// This machine's ask, from connecting to its end: how it ended, and what is left to do on
/// the connection (see `Leftover`).
async fn asking(
    hub: &Arc<Hub>,
    address: &str,
    mut asks: mpsc::UnboundedReceiver<Ask>,
) -> (JoinProgress, Option<Leftover>) {
    let ended = |reason: &str| JoinProgress::Ended {
        reason: reason.to_owned(),
    };
    let mut stop = hub.on_disconnect();
    let reached = tokio::select! {
        reached = timeout(CONNECT_TIMEOUT, reach(hub, address)) => reached
            .unwrap_or_else(|_| Err(Failure::Unreachable(NO_ANSWER.to_owned()))),
        () = cancelled(&mut asks) => return (ended(CANCELLED), None),
        _ = stop.recv() => return (ended(STOPPED), None),
    };
    let Reached {
        mut ws,
        mut sealer,
        mut opener,
        code,
        to,
    } = match reached {
        Ok(reached) => reached,
        Err(Failure::Refused(reason)) => return (ended(&reason), None),
        Err(Failure::Unreachable(why)) => {
            return (ended(&format!("can't reach {address}: {why}")), None);
        }
    };
    hub.joins.set_progress(JoinProgress::Code {
        code: code.clone(),
        to: to.clone(),
    });
    log::line(format!("asking {to} to let this machine join"));
    let wait = hub
        .network_config()
        .map_or(DEFAULT_WINDOW, |c| c.join_timeout);
    let deadline = Instant::now() + wait;
    let mut confirmed = false;
    // Set after a message that was ignored (or a ping): the next round leaves the member's side
    // alone, so that a member that never stops talking can't keep out a cancel or the deadline.
    let mut ignored = false;
    let mut reader = Reader::new(&mut opener);
    let cancel = Some(PeerMsg::JoinCancel);
    // How it ended, and what the member is told last (see `Leftover`).
    let (end, last) = loop {
        // Once this machine confirmed, the member may let it in up to its own deadline (a
        // moment before this one): its verdict is waited for a while longer.
        let give_up = if confirmed {
            deadline + VERDICT_GRACE
        } else {
            deadline
        };
        tokio::select! {
            // What the member sent comes first: an `admitted` (or `refused`) that is already
            // here when a cancel or the deadline is handled is taken.
            biased;
            msg = next(&mut ws, &mut reader), if !ignored => match msg {
                // Only after this machine confirmed the code: a member that lets it in before
                // is not followed.
                Ok(Some(PeerMsg::Admitted { network_id, key, members })) => {
                    if !confirmed {
                        let why = format!("{to} answered before the codes were compared");
                        break (ended(&why), None);
                    }
                    break match adopt(hub, network_id, &key, members, &to).await {
                        // The member adds this machine only once it hears `join_adopted`; if
                        // that gets lost, this machine's links add it (it holds the key now).
                        Ok(members) => {
                            (JoinProgress::Joined { members }, Some(PeerMsg::JoinAdopted))
                        }
                        // Not taken: the member hears so, and doesn't add this machine.
                        Err(why) => (ended(&why), cancel),
                    };
                }
                Ok(Some(PeerMsg::Refused { reason })) => break (ended(&printable(&reason)), None),
                // Nothing else comes from a member now.
                Ok(Some(_)) => break (ended(&format!("{to} sent something unexpected")), cancel),
                // A type this build doesn't know (another build may know more), or a ping:
                // ignored.
                Ok(None) => ignored = true,
                Err(_) => break (ended(&format!("the connection to {to} ended")), None),
            },
            _ = stop.recv() => break (ended(STOPPED), None),
            ask = asks.recv() => match ask {
                Some(Ask::Confirm) => {
                    if !confirmed {
                        // Within the ask's time, also when the member doesn't read.
                        let confirm = send(&mut ws, &mut sealer, &PeerMsg::JoinConfirm);
                        match timeout_at(give_up, confirm).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => {
                                break (ended(&format!("the connection to {to} ended")), None);
                            }
                            Err(_) => break (ended(NO_ANSWER), cancel),
                        }
                        confirmed = true;
                        hub.joins.set_progress(JoinProgress::Confirmed {
                            code: code.clone(),
                            to: to.clone(),
                        });
                    }
                }
                // Still taken after confirming: a member that let this machine in meanwhile
                // hears `join_cancel` instead of `join_adopted`, and adds nothing.
                Some(Ask::Cancel) | None => break (ended(CANCELLED), cancel),
            },
            () = sleep_until(give_up) => break (ended(NO_ANSWER), cancel),
            // Nothing else was ready after an ignored message: read the member again.
            () = std::future::ready(()), if ignored => ignored = false,
        }
    };
    (end, Some(Leftover { ws, sealer, last }))
}

/// What is left of a join connection once the ask is over: the member's last message
/// (`join_cancel` or `join_adopted`), then the close. Done after the end is shown, so that a
/// member that doesn't read (its sends wait up to `SEND_TIMEOUT`) never holds it up.
struct Leftover {
    ws: Ws,
    sealer: Sealer,
    last: Option<PeerMsg>,
}

impl Leftover {
    async fn finish(mut self) {
        if let Some(last) = &self.last {
            let _ = send(&mut self.ws, &mut self.sealer, last).await;
        }
        close(self.ws, Vec::new()).await;
    }
}

/// Takes on the network member `to` let this machine into, saved first: how many members it
/// has now, or why it didn't (a broken key, or a network file that can't be saved).
async fn adopt(
    hub: &Arc<Hub>,
    network_id: Uuid,
    key: &str,
    members: Vec<MemberInfo>,
    to: &str,
) -> Result<usize, String> {
    let key = NetworkKey::from_hex(key).ok_or_else(|| format!("{to} sent a broken network key"))?;
    let hub = Arc::clone(hub);
    blocking(move || {
        hub.adopt_network(network_id, key, &members)?;
        Ok(hub.with_network(|s| s.members.len()).unwrap_or(1))
    })
    .await
}

// --- Deciding -------------------------------------------------------------------------------

/// An approve (or a deny) of request `id` from a window of this member: to the task holding
/// it, or to the member that does.
pub(crate) fn decide(hub: &Hub, id: Uuid, approve: bool) -> Result<(), String> {
    match hub.joins.route(id) {
        Route::Held(decide) => {
            let by = hub
                .with_network(|s| s.own().name.clone())
                .unwrap_or_default();
            decide
                .send(Decision { approve, by })
                .map_err(|_| OVER.to_owned())
        }
        Route::Holder(holder) => {
            if hub
                .links
                .send_to(holder, PeerMsg::JoinDecision { id, approve })
            {
                Ok(())
            } else {
                Err(format!("can't reach {} now", name_of(hub, holder)))
            }
        }
        Route::Unknown => Err(OVER.to_owned()),
    }
}

/// An approve (or a deny) of request `id` pressed on member `from`, which passed it on: taken
/// if the request is held here.
pub(crate) fn on_decision(hub: &Hub, from: Uuid, id: Uuid, approve: bool) {
    let by = name_of(hub, from);
    hub.joins.decide_held(id, Decision { approve, by });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_join_connections_per_window_and_the_refusal_logged_once() {
        let mut attempts = Attempts::default();
        let window = Duration::from_secs(120);
        let start = std::time::Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        assert_eq!(attempts.take(at(0), window), Ok(()));
        for i in 1..10 {
            assert_eq!(attempts.take(at(5), window), Ok(()), "attempt {}", i + 1);
        }
        // The eleventh and later ones within the window: refused, logged once.
        assert_eq!(attempts.take(at(10), window), Err(true));
        assert_eq!(attempts.take(at(11), window), Err(false));
        assert_eq!(attempts.take(at(119), window), Err(false));
        // The window rolls: the first one leaves it at 120 s, and one more is taken (the
        // refusals never counted).
        assert_eq!(attempts.take(at(120), window), Ok(()));
        assert_eq!(attempts.take(at(121), window), Err(false));
        // A whole window later all ten are free again, and a refusal is logged again.
        for _ in 0..10 {
            assert_eq!(attempts.take(at(300), window), Ok(()));
        }
        assert_eq!(attempts.take(at(301), window), Err(true));
        assert_eq!(attempts.take(at(302), window), Err(false));
    }

    fn request(name: &str) -> JoinRequestInfo {
        JoinRequestInfo {
            id: Uuid::new_v4(),
            name: name.into(),
            code: "123456".into(),
            rejoin: false,
        }
    }

    #[test]
    fn one_open_request_per_machine_and_three_known_in_all() {
        let joins = Joins::new();
        let (n, x) = (Uuid::new_v4(), Uuid::new_v4());
        let first = request("n");
        let _first = joins.open(n, first.clone()).unwrap();
        assert_eq!(joins.open(n, request("n")).err(), Some(ALREADY_OPEN));
        // Two told by another member: three known, so a fourth is refused.
        let holder = Uuid::new_v4();
        joins.on_request(holder, request("b1"));
        let b2 = request("b2");
        joins.on_request(holder, b2.clone());
        assert_eq!(joins.requests().len(), 3);
        assert_eq!(joins.open(x, request("x")).err(), Some(TOO_MANY));
        // Held first, then the others', in order.
        assert_eq!(joins.requests()[0], first);
        // One ends there: room again.
        joins.on_ended(holder, b2.id);
        let _x = joins.open(x, request("x")).unwrap();
        assert_eq!(joins.requests().len(), 3);
        // A member's link goes: its requests go with it.
        joins.forget_holder(holder);
        assert_eq!(joins.requests().len(), 2);
        joins.end_held(first.id);
        assert_eq!(joins.requests().len(), 1);
    }

    #[test]
    fn requests_from_other_members_are_checked_and_capped() {
        let joins = Joins::new();
        let holder = Uuid::new_v4();
        let mut bad = request("x");
        bad.code = "12345a".into();
        joins.on_request(holder, bad);
        joins.on_request(holder, request("\u{7}"));
        assert!(joins.requests().is_empty());
        let mut named = request("lap\u{1b}top");
        named.name = "lap\u{1b}top".into();
        joins.on_request(holder, named.clone());
        assert_eq!(joins.requests()[0].name, "laptop");
        // Known already: kept once.
        joins.on_request(holder, named);
        for i in 0..5 {
            joins.on_request(holder, request(&format!("m{i}")));
        }
        assert_eq!(joins.requests().len(), MAX_OPEN);
    }

    #[test]
    fn no_ask_while_requests_are_held_and_none_held_while_asking() {
        let joins = Joins::new();
        let held = joins.open(Uuid::new_v4(), request("n")).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        assert_eq!(joins.start_asking(tx).err(), Some(ANSWER_FIRST));
        drop(held);
        let joins = Joins::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        joins.start_asking(tx).unwrap();
        let (tx, _rx2) = mpsc::unbounded_channel();
        assert_eq!(joins.start_asking(tx).err(), Some(ALREADY_ASKING));
        assert_eq!(
            joins.open(Uuid::new_v4(), request("n")).err(),
            Some(ASKING_ELSEWHERE)
        );
        // Nothing to confirm before the code shows.
        assert_eq!(joins.command(Ask::Confirm).err(), Some(NO_CODE));
        assert!(joins.command(Ask::Cancel).is_ok());
        joins.finish_asking(JoinProgress::Ended { reason: "x".into() });
        assert_eq!(joins.command(Ask::Cancel).err(), Some(NOT_ASKING));
    }

    #[test]
    fn where_an_address_is_reached() {
        assert_eq!(target("10.0.0.2:7000"), "10.0.0.2:7000");
        assert_eq!(target("10.0.0.2"), "10.0.0.2:7777");
        assert_eq!(target("fd00::1"), "[fd00::1]:7777");
        assert_eq!(target("[fd00::1]"), "[fd00::1]:7777");
        assert_eq!(target("[fd00::1]:7000"), "[fd00::1]:7000");
        assert_eq!(target("office"), "office:7777");
        assert_eq!(target("office:7000"), "office:7000");
    }

    #[test]
    fn what_is_taken_from_an_asking_machine() {
        assert_eq!(clean_name(" lap\u{0}top "), Some("laptop".into()));
        assert_eq!(clean_name("\u{7}"), None);
        assert_eq!(clean_name(&"x".repeat(41)), None);
        let many: Vec<String> = (1..=12).map(|i| format!("10.0.0.{i}:7777")).collect();
        let mut given = vec![
            "nonsense".to_owned(),
            "0.0.0.0:7777".to_owned(),
            "10.0.0.1:0".to_owned(),
            "10.0.0.1:7777".to_owned(),
        ];
        given.extend(many.clone());
        assert_eq!(clean_addresses(&given), many[..8].to_vec());
    }
}
