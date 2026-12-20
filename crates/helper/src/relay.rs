//! Relaying windows' connections over links (see `links`), for members a window can't reach
//! directly (the office/home case: home computers may not reach the laptop on the VPN, and
//! office computers without the VPN can't reach home at all).
//!
//! - **The window's entry** (`serve_window`). A window asks its own background part, over a
//!   connection from this computer whose first message is a Text `relay` with this machine's
//!   token (`server.rs`), and gets `relay_ok` once a stream to the member is open, or
//!   `relay_failed`. From then on every Binary message goes over the stream unchanged, every
//!   message from the stream comes back as a Binary message, and a Text message ends it. The
//!   window runs its own secure handshake with the member through it: a relaying background part
//!   never sees plaintext.
//! - **Routes** (`open`). Over this machine's own link to the member if one is up; else over the
//!   link to a member `Y` that is online here and lists a link to it (`links_of`), which splices
//!   the stream to one of its own over its direct link (`on_open`). A spliced stream never goes
//!   further: a route has at most two links.
//! - **Streams on a link** (`Streams`, one per link session). `stream_open`, `stream_opened`,
//!   `stream_data`, `stream_ack` and `stream_close` travel with the link's other messages. Ids
//!   are unique per link and direction: the machine with the lower id numbers its streams 2, 4,
//!   6…, the other 1, 3, 5….
//! - **Flow control.** Each direction of a stream may have at most `STREAM_CREDIT` bytes of data
//!   without a `stream_ack`; the receiver acks what its consumer takes (acks are merged until the
//!   writer gets to them). A sender out of credit waits on its own, and the link's writer takes
//!   one message per stream in turn, so one stalled stream never holds up another or the link.
//! - **The target end.** A `stream_open` naming this machine is answered with `stream_opened` and
//!   served by the usual connection handler over the stream (`RelayedWs`), as a relayed peer:
//!   never this computer, so only a secure (Binary) login gets in.
//! - **Endings.** A stream ends both ways with one `stream_close` (and why), from either end. A
//!   link that ends ends all its streams; whoever holds one (a window's entry, a splice, the
//!   connection handler) sees it end and ends its own side: the window's connection closes.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use futures_util::{
    Sink, SinkExt, Stream, StreamExt,
    future::poll_fn,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    sync::{Notify, broadcast, oneshot},
    time::timeout,
};
use tokio_tungstenite::tungstenite::{self, Bytes, Message, error::CapacityError};
use uuid::Uuid;
use vilicus_protocol::{PeerMsg, STREAM_CREDIT, ServerMsg};

use crate::{
    hub::Hub,
    links::name_of,
    log,
    server::{self, Peer, Transport, Ws},
};

/// The largest message a stream carries: the largest secure frame (a Noise message).
pub(crate) const MAX_STREAM_MESSAGE: usize = 65_535;
/// How long opening a stream may take (through a relay, the relay's own open included).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// The most streams one link carries at once, both ways together.
const MAX_STREAMS: usize = 256;
/// Why a stream can't be opened or spliced on.
const NO_ROUTE: &str = "no route";
/// Why a stream ends when its link does.
const LINK_ENDED: &str = "the link ended";

// --- The streams of one link --------------------------------------------------------------

/// The relayed streams of one link session: what each has to send, its credit, what it
/// received, and who waits on it. Its lock is a leaf: nothing else is taken while it is held.
pub(crate) struct Streams {
    /// The member at the other end of the link.
    peer: Uuid,
    /// The first id of this side's streams; the next ones follow two apart.
    first_id: u64,
    table: Mutex<Table>,
    /// Wakes the link's writer: a stream has something to send.
    ready: Notify,
}

struct Table {
    next_id: u64,
    entries: HashMap<u64, Entry>,
    /// The streams with something to send, in the order the writer takes them.
    turn: VecDeque<u64>,
    /// The link ended: no stream is opened or taken any more.
    ended: bool,
}

/// One stream, as this side of the link keeps it.
struct Entry {
    /// For the far end, in order.
    out: VecDeque<PeerMsg>,
    /// Bytes this side's consumer took that the far end hasn't been told of yet.
    ack: u64,
    /// In `turn`.
    scheduled: bool,
    /// Bytes this side may still send.
    credit: u64,
    send_waker: Option<Waker>,
    /// From the far end, not taken yet.
    inbox: VecDeque<Vec<u8>>,
    /// Bytes received and not acked yet (in the inbox, or taken and in `ack`).
    held: u64,
    recv_waker: Option<Waker>,
    /// Tells the opener whether the far end opened it.
    opening: Option<oneshot::Sender<Result<(), String>>>,
    /// It ended, and why: no more data either way (the inbox is still read).
    ended: Option<String>,
    /// Nothing more goes to the far end: this side's `stream_close` is queued, the far end's
    /// arrived, or the link ended.
    quiet: bool,
    /// A `StreamEnd` holds it.
    held_by_end: bool,
}

impl Entry {
    fn new() -> Entry {
        Entry {
            out: VecDeque::new(),
            ack: 0,
            scheduled: false,
            credit: STREAM_CREDIT,
            send_waker: None,
            inbox: VecDeque::new(),
            held: 0,
            recv_waker: None,
            opening: None,
            ended: None,
            quiet: false,
            held_by_end: true,
        }
    }

    fn wake(&mut self) {
        for waker in [self.send_waker.take(), self.recv_waker.take()]
            .into_iter()
            .flatten()
        {
            waker.wake();
        }
    }

    fn has_output(&self) -> bool {
        !self.out.is_empty() || self.ack > 0
    }

    /// Nobody holds it and nothing is left to send: it can go.
    fn done(&self) -> bool {
        !self.held_by_end && self.quiet && self.out.is_empty()
    }

    /// It ended for `reason` (unless it had already), and whoever waits on it hears so.
    fn finish(&mut self, reason: &str) {
        if self.ended.is_none() {
            self.ended = Some(reason.to_owned());
        }
        if let Some(opening) = self.opening.take() {
            let _ = opening.send(Err(reason.to_owned()));
        }
        self.wake();
    }
}

impl Table {
    /// Puts stream `id` in the writer's turn if it isn't: true if the writer should wake.
    fn schedule(&mut self, id: u64) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        if entry.scheduled || !entry.has_output() {
            return false;
        }
        entry.scheduled = true;
        self.turn.push_back(id);
        true
    }

    /// Ends stream `id` from this side: its `stream_close` goes out after what is queued (true
    /// if the writer should wake).
    fn end_here(&mut self, id: u64, reason: &str) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        entry.finish(reason);
        if entry.quiet {
            return false;
        }
        entry.quiet = true;
        entry.ack = 0;
        entry.out.push_back(PeerMsg::StreamClose {
            id,
            reason: reason.to_owned(),
        });
        self.schedule(id)
    }

    /// Drops stream `id` if it is done.
    fn tidy(&mut self, id: u64) {
        if self.entries.get(&id).is_some_and(Entry::done) {
            self.entries.remove(&id);
        }
    }
}

impl Streams {
    /// The streams of a new link session between `me` and `peer`.
    pub(crate) fn new(me: Uuid, peer: Uuid) -> Arc<Streams> {
        let first_id = if me < peer { 2 } else { 1 };
        Arc::new(Streams {
            peer,
            first_id,
            table: Mutex::new(Table {
                next_id: first_id,
                entries: HashMap::new(),
                turn: VecDeque::new(),
                ended: false,
            }),
            ready: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap()
    }

    fn wake_writer(&self, wake: bool) {
        if wake {
            self.ready.notify_one();
        }
    }

    /// Opens a stream to `to` on this link: its end, and what the far end answers. `None` once
    /// the link ended, or with too many streams on it.
    fn open(
        self: &Arc<Self>,
        to: Uuid,
    ) -> Option<(StreamEnd, oneshot::Receiver<Result<(), String>>)> {
        let mut table = self.lock();
        if table.ended || table.entries.len() >= MAX_STREAMS {
            return None;
        }
        let id = table.next_id;
        table.next_id += 2;
        let (answer, answered) = oneshot::channel();
        let mut entry = Entry::new();
        entry.opening = Some(answer);
        entry.out.push_back(PeerMsg::StreamOpen { id, to });
        table.entries.insert(id, entry);
        let wake = table.schedule(id);
        drop(table);
        self.wake_writer(wake);
        Some((
            StreamEnd {
                streams: Arc::clone(self),
                id,
            },
            answered,
        ))
    }

    /// Takes stream `id` that the far end opens, not answered yet. `None` for an id that isn't
    /// the far end's to give or is in use, once the link ended, or with too many streams (then
    /// the far end is told).
    fn accept(self: &Arc<Self>, id: u64) -> Option<StreamEnd> {
        let mut table = self.lock();
        let theirs = id != 0 && id % 2 != self.first_id % 2;
        if table.ended || !theirs || table.entries.contains_key(&id) {
            return None;
        }
        if table.entries.len() >= MAX_STREAMS {
            let mut refusal = Entry::new();
            refusal.held_by_end = false;
            table.entries.insert(id, refusal);
            let wake = table.end_here(id, "too many streams");
            drop(table);
            self.wake_writer(wake);
            return None;
        }
        table.entries.insert(id, Entry::new());
        Some(StreamEnd {
            streams: Arc::clone(self),
            id,
        })
    }

    /// The next message for the far end, if any stream has one: one message of the stream
    /// whose turn it is (an ack it owes first), which then goes to the back of the turn.
    pub(crate) fn take_next(&self) -> Option<PeerMsg> {
        let mut table = self.lock();
        let Table { entries, turn, .. } = &mut *table;
        while let Some(id) = turn.pop_front() {
            let Some(entry) = entries.get_mut(&id) else {
                continue;
            };
            let msg = if entry.ack > 0 && !entry.quiet {
                let bytes = std::mem::take(&mut entry.ack);
                entry.held = entry.held.saturating_sub(bytes);
                Some(PeerMsg::StreamAck { id, bytes })
            } else {
                entry.ack = 0;
                entry.out.pop_front()
            };
            if entry.has_output() {
                turn.push_back(id);
            } else {
                entry.scheduled = false;
            }
            let done = entry.done();
            if done {
                entries.remove(&id);
            }
            if msg.is_some() {
                return msg;
            }
        }
        None
    }

    /// Waits for the next message for the far end (see `take_next`). Cancel-safe.
    pub(crate) async fn next_out(&self) -> PeerMsg {
        loop {
            let ready = self.ready.notified();
            if let Some(msg) = self.take_next() {
                return msg;
            }
            ready.await;
        }
    }

    /// The link ended: so does every stream on it, and no new one is opened or taken.
    pub(crate) fn end(&self) {
        let mut table = self.lock();
        table.ended = true;
        table.turn.clear();
        for entry in table.entries.values_mut() {
            entry.quiet = true;
            entry.out.clear();
            entry.ack = 0;
            entry.scheduled = false;
            entry.finish(LINK_ENDED);
        }
        table.entries.retain(|_, entry| entry.held_by_end);
    }

    /// Acts on a stream message from the far end (`stream_open` is `on_open`'s).
    fn on_message(&self, msg: PeerMsg) {
        let mut table = self.lock();
        let wake = match msg {
            PeerMsg::StreamOpened { id } => {
                if let Some(opening) = table.entries.get_mut(&id).and_then(|e| e.opening.take()) {
                    let _ = opening.send(Ok(()));
                }
                false
            }
            PeerMsg::StreamData { id, data } => {
                let Some(entry) = table.entries.get_mut(&id) else {
                    return;
                };
                // Ended here: what was on its way is dropped.
                if entry.ended.is_some() {
                    return;
                }
                let len = data.len() as u64;
                if entry.held + len > STREAM_CREDIT {
                    table.end_here(id, "data past the stream's credit")
                } else {
                    entry.held += len;
                    entry.inbox.push_back(data);
                    if let Some(waker) = entry.recv_waker.take() {
                        waker.wake();
                    }
                    false
                }
            }
            PeerMsg::StreamAck { id, bytes } => {
                if let Some(entry) = table.entries.get_mut(&id) {
                    entry.credit = entry.credit.saturating_add(bytes).min(STREAM_CREDIT);
                    if let Some(waker) = entry.send_waker.take() {
                        waker.wake();
                    }
                }
                false
            }
            PeerMsg::StreamClose { id, reason } => {
                if let Some(entry) = table.entries.get_mut(&id) {
                    entry.quiet = true;
                    entry.out.clear();
                    entry.ack = 0;
                    entry.finish(&reason);
                }
                table.tidy(id);
                false
            }
            _ => false,
        };
        drop(table);
        self.wake_writer(wake);
    }

    /// The send credit left of every stream still open (tests).
    pub(crate) fn credits(&self) -> Vec<u64> {
        let table = self.lock();
        table
            .entries
            .values()
            .filter(|e| e.held_by_end && e.ended.is_none())
            .map(|e| e.credit)
            .collect()
    }
}

/// One end of a relayed stream: what its holder sends and receives over the link. Dropping it
/// ends the stream.
pub(crate) struct StreamEnd {
    streams: Arc<Streams>,
    id: u64,
}

impl StreamEnd {
    /// The member at the other end of its link.
    pub(crate) fn link_peer(&self) -> Uuid {
        self.streams.peer
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// `f` of its entry (`None` once it is gone), under the table's lock; wakes the writer if
    /// `f` says so.
    fn with<T>(&self, f: impl FnOnce(&mut Table, u64) -> (T, bool)) -> T {
        let mut table = self.streams.lock();
        let (out, wake) = f(&mut table, self.id);
        drop(table);
        self.streams.wake_writer(wake);
        out
    }

    /// The next message from the far end; `None` once the stream ended and all it brought was
    /// taken. Taking one acks it.
    pub(crate) fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<Vec<u8>>> {
        self.with(|table, id| {
            let Some(entry) = table.entries.get_mut(&id) else {
                return (Poll::Ready(None), false);
            };
            if let Some(data) = entry.inbox.pop_front() {
                if !entry.quiet {
                    entry.ack += data.len() as u64;
                }
                return (Poll::Ready(Some(data)), table.schedule(id));
            }
            if entry.ended.is_some() {
                return (Poll::Ready(None), false);
            }
            entry.recv_waker = Some(cx.waker().clone());
            (Poll::Pending, false)
        })
    }

    pub(crate) async fn recv(&self) -> Option<Vec<u8>> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Ready once `len` bytes may be sent (see `push`); why not, once it ended.
    pub(crate) fn poll_ready(&self, cx: &mut Context<'_>, len: usize) -> Poll<Result<(), String>> {
        self.with(|table, id| {
            let Some(entry) = table.entries.get_mut(&id) else {
                return (Poll::Ready(Err("closed".to_owned())), false);
            };
            if let Some(why) = &entry.ended {
                return (Poll::Ready(Err(why.clone())), false);
            }
            if entry.credit >= len as u64 {
                return (Poll::Ready(Ok(())), false);
            }
            entry.send_waker = Some(cx.waker().clone());
            (Poll::Pending, false)
        })
    }

    /// Queues `data` for the far end; only after `poll_ready` for its length (else it is
    /// dropped, as it is once the stream ended).
    pub(crate) fn push(&self, data: Vec<u8>) {
        self.with(|table, id| {
            let Some(entry) = table.entries.get_mut(&id) else {
                return ((), false);
            };
            let len = data.len() as u64;
            if entry.ended.is_some() || entry.credit < len {
                return ((), false);
            }
            entry.credit -= len;
            entry.out.push_back(PeerMsg::StreamData { id, data });
            ((), table.schedule(id))
        });
    }

    /// Sends `data` once the credit allows; why not, once the stream ended.
    pub(crate) async fn send(&self, data: Vec<u8>) -> Result<(), String> {
        poll_fn(|cx| self.poll_ready(cx, data.len())).await?;
        self.push(data);
        Ok(())
    }

    /// Tells the far end that this stream, which it opened, is open.
    fn opened(&self) {
        self.with(|table, id| {
            let Some(entry) = table.entries.get_mut(&id) else {
                return ((), false);
            };
            if entry.quiet {
                return ((), false);
            }
            entry.out.push_back(PeerMsg::StreamOpened { id });
            ((), table.schedule(id))
        });
    }

    /// Ends the stream both ways, telling the far end `reason` (after what is queued).
    pub(crate) fn close(&self, reason: &str) {
        self.with(|table, id| ((), table.end_here(id, reason)));
    }

    /// Why it ended ("closed" if it is gone).
    pub(crate) fn why(&self) -> String {
        let table = self.streams.lock();
        table
            .entries
            .get(&self.id)
            .and_then(|e| e.ended.clone())
            .unwrap_or_else(|| "closed".to_owned())
    }
}

impl Drop for StreamEnd {
    fn drop(&mut self) {
        self.with(|table, id| {
            let Some(entry) = table.entries.get_mut(&id) else {
                return ((), false);
            };
            entry.held_by_end = false;
            let wake = table.end_here(id, "closed");
            table.tidy(id);
            ((), wake)
        });
    }
}

// --- A stream as a connection ---------------------------------------------------------------

/// A relayed stream as the connection handler sees it (`server.rs`): a WebSocket that carries
/// Binary messages. What it sends goes out as stream data whatever its frame type (the handler
/// sends Text only to refuse a token login); a Close ends the stream.
pub(crate) struct RelayedWs {
    end: StreamEnd,
    /// Sent, waiting for credit.
    pending: Option<Vec<u8>>,
}

impl RelayedWs {
    pub(crate) fn new(end: StreamEnd) -> RelayedWs {
        RelayedWs { end, pending: None }
    }

    /// Queues what waits for credit, once the credit allows.
    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), tungstenite::Error>> {
        if let Some(data) = &self.pending {
            match self.end.poll_ready(cx, data.len()) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(_)) => {
                    self.pending = None;
                    return Poll::Ready(Err(tungstenite::Error::ConnectionClosed));
                }
                Poll::Ready(Ok(())) => {
                    let data = self.pending.take().expect("checked above");
                    self.end.push(data);
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl Stream for RelayedWs {
    type Item = Result<Message, tungstenite::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.end
            .poll_recv(cx)
            .map(|data| data.map(|data| Ok(Message::Binary(Bytes::from(data)))))
    }
}

impl Sink<Message> for RelayedWs {
    type Error = tungstenite::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_pending(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let data = match item {
            Message::Binary(data) => data.to_vec(),
            Message::Text(text) => text.as_bytes().to_vec(),
            Message::Close(_) => {
                this.end.close("closed");
                return Ok(());
            }
            // Pings mean nothing on a stream.
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => return Ok(()),
        };
        if data.len() > MAX_STREAM_MESSAGE {
            return Err(tungstenite::Error::Capacity(
                CapacityError::MessageTooLong {
                    size: data.len(),
                    max_size: MAX_STREAM_MESSAGE,
                },
            ));
        }
        this.pending = Some(data);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_pending(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        let flushed = std::task::ready!(this.poll_pending(cx));
        this.end.close("closed");
        Poll::Ready(flushed)
    }
}

impl Transport for RelayedWs {
    fn into_socket(self) -> Result<Ws, Self> {
        Err(self)
    }
}

// --- Routes ---------------------------------------------------------------------------------

/// The members to open a stream to `to` over, in order: `to` itself if a link to it is up,
/// then each member that a link is up to (so a member online here) and that lists a link to
/// `to` (a route of two links). Lists of members whose link went down, and machines that are
/// no members, never count.
pub(crate) fn routes(hub: &Hub, me: Uuid, to: Uuid) -> Vec<Uuid> {
    let online = hub.links.online();
    let members: HashSet<Uuid> = hub
        .with_network(|s| s.members.iter().map(|m| m.id).collect())
        .unwrap_or_default();
    let mut routes = Vec::new();
    if online.contains(&to) {
        routes.push(to);
    }
    for via in online {
        if via != to
            && via != me
            && members.contains(&via)
            && hub.links.linked_to(via).contains(&to)
        {
            routes.push(via);
        }
    }
    routes
}

/// Opens a stream to `to` on `link` and waits for the far end to open it: why not, if it
/// doesn't.
async fn open_on(link: &Arc<Streams>, to: Uuid) -> Result<StreamEnd, String> {
    let Some((end, answered)) = link.open(to) else {
        return Err("the link takes no more streams".to_owned());
    };
    match timeout(OPEN_TIMEOUT, answered).await {
        Ok(Ok(Ok(()))) => Ok(end),
        Ok(Ok(Err(why))) => Err(why),
        Ok(Err(_)) => Err(end.why()),
        Err(_) => {
            end.close("no answer in time");
            Err("no answer in time".to_owned())
        }
    }
}

/// Why [`open`] opened no stream.
pub(crate) struct NotOpened {
    /// For the window (`no route to <name>` when no route opened).
    pub(crate) reason: String,
    /// For the log: `over <name>: <why>` for each route that was tried and failed.
    pub(crate) tried: Vec<String>,
}

impl NotOpened {
    fn new(reason: impl Into<String>) -> NotOpened {
        NotOpened {
            reason: reason.into(),
            tried: Vec::new(),
        }
    }

    /// The reason, then the routes tried.
    fn detail(&self) -> String {
        std::iter::once(&self.reason)
            .chain(&self.tried)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Opens a stream to member `to` (see `routes`): its end once the member opened it, or why
/// not. Logs nothing: the caller logs through [`Quiet`].
pub(crate) async fn open(hub: &Arc<Hub>, to: Uuid) -> Result<StreamEnd, NotOpened> {
    let Some((me, member)) =
        hub.with_network(|s| (s.machine_id, s.members.iter().any(|m| m.id == to)))
    else {
        return Err(NotOpened::new("this machine has no network"));
    };
    if to == me {
        return Err(NotOpened::new("that is this machine"));
    }
    if !member {
        return Err(NotOpened::new("that machine is not in this network"));
    }
    let mut tried = Vec::new();
    for via in routes(hub, me, to) {
        let Some(link) = hub.links.streams_to(via) else {
            continue;
        };
        match open_on(&link, to).await {
            Ok(end) => return Ok(end),
            Err(why) => tried.push(format!("over {}: {why}", name_of(hub, via))),
        }
    }
    Err(NotOpened {
        reason: format!("no route to {}", name_of(hub, to)),
        tried,
    })
}

/// A `stream_open` of stream `id` to `to` from the far end of `link` (this machine is `me`):
/// served here if `to` is this machine, else spliced to a stream over this machine's own link
/// to `to` (never further), else answered with `stream_close` (`no route`).
pub(crate) fn on_open(hub: &Arc<Hub>, link: &Arc<Streams>, me: Uuid, id: u64, to: Uuid) {
    let Some(end) = link.accept(id) else {
        return;
    };
    if to == me {
        end.opened();
        tokio::spawn(server::serve_relayed(Arc::clone(hub), end));
        return;
    }
    let onward = if to == link.peer {
        None
    } else {
        hub.links.streams_to(to)
    };
    match onward {
        Some(onward) => {
            tokio::spawn(splice(Arc::clone(hub), end, onward, to));
        }
        None => end.close(NO_ROUTE),
    }
}

/// Acts on a stream message from the far end of `link` (this machine is `me`).
pub(crate) fn on_link_message(hub: &Arc<Hub>, link: &Arc<Streams>, me: Uuid, msg: PeerMsg) {
    match msg {
        PeerMsg::StreamOpen { id, to } => on_open(hub, link, me, id, to),
        msg => link.on_message(msg),
    }
}

/// Splices stream `from` (opened by the far end of its link, to `to`) to a new stream to `to`
/// over `onward` (this machine's own link to it), until either ends.
async fn splice(hub: Arc<Hub>, from: StreamEnd, onward: Arc<Streams>, to: Uuid) {
    let via = name_of(&hub, from.link_peer());
    let name = name_of(&hub, to);
    let to_end = match open_on(&onward, to).await {
        Ok(end) => {
            hub.relay_failures.ok(to);
            end
        }
        Err(why) => {
            if let Some(logged) = hub.relay_failures.failed(to, Instant::now()) {
                let who = format!("a stream from {via}");
                log::line(failure_line(who, &name, &why, &logged));
            }
            from.close(&why);
            return;
        }
    };
    from.opened();
    log::line(format!("relaying a stream from {via} to {name}"));
    let why = tokio::select! {
        why = pump(&from, &to_end) => why,
        why = pump(&to_end, &from) => why,
    };
    from.close(&why);
    to_end.close(&why);
    log::line(format!(
        "a stream relayed from {via} to {name} ended ({why})"
    ));
}

/// Passes what `a` brings on to `b` until either ends: why.
async fn pump(a: &StreamEnd, b: &StreamEnd) -> String {
    loop {
        let Some(data) = a.recv().await else {
            return a.why();
        };
        if let Err(why) = b.send(data).await {
            return why;
        }
    }
}

// --- Quiet failures -------------------------------------------------------------------------

/// After its first line, at most one line per this long about a member nothing can relay to.
pub(crate) const QUIET_FOR: Duration = Duration::from_secs(5 * 60);

/// Whether a relay failure is logged now, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Logged {
    /// The first failure since the member could last be relayed to.
    First,
    /// A failure at least [`QUIET_FOR`] after the last line; `missed` failed since unlogged.
    Again { missed: u32 },
}

/// The relay failures of each member since it could last be relayed to: every window and
/// `vilicus mcp` keeps trying a member that is off, and each try would log a line. Its lock
/// is a leaf.
pub(crate) struct Quiet {
    every: Duration,
    /// Per member: when its last line was logged, and the failures since.
    streaks: Mutex<HashMap<Uuid, (Instant, u32)>>,
}

impl Quiet {
    pub(crate) fn new(every: Duration) -> Quiet {
        Quiet {
            every,
            streaks: Mutex::new(HashMap::new()),
        }
    }

    /// A failure to relay to `member` at `now`: how to log it, or `None` to stay quiet.
    pub(crate) fn failed(&self, member: Uuid, now: Instant) -> Option<Logged> {
        let mut streaks = self.streaks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((logged, missed)) = streaks.get_mut(&member) else {
            streaks.insert(member, (now, 0));
            return Some(Logged::First);
        };
        if now.saturating_duration_since(*logged) < self.every {
            *missed += 1;
            return None;
        }
        let again = Logged::Again { missed: *missed };
        (*logged, *missed) = (now, 0);
        Some(again)
    }

    /// `member` could be relayed to: its next failure is logged at once.
    pub(crate) fn ok(&self, member: Uuid) {
        self.streaks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&member);
    }
}

/// The log line about failing to relay `peer`'s connection to `name` (`detail`: why).
fn failure_line(peer: impl Display, name: &str, detail: &str, logged: &Logged) -> String {
    match *logged {
        Logged::First => format!(
            "{peer}: can't relay to {name} ({detail}); repeats are logged at most every {} minutes",
            QUIET_FOR.as_secs() / 60
        ),
        Logged::Again { missed } => {
            let since = match missed {
                0 => "no other tries".to_owned(),
                1 => "1 more try failed".to_owned(),
                n => format!("{n} more tries failed"),
            };
            format!("{peer}: still can't relay to {name} ({detail}): {since} since the last line")
        }
    }
}

// --- The window's entry ---------------------------------------------------------------------

/// Serves a window's `relay` to member `to` (already checked: from this computer, with this
/// machine's token; see `server.rs`): `relay_failed` and a close if no route opens, else
/// `relay_ok` and the stream until either side ends it or `stop` fires.
pub(crate) async fn serve_window<S: Transport>(
    hub: &Arc<Hub>,
    mut ws: S,
    to: Uuid,
    peer: Peer,
    stop: &mut broadcast::Receiver<()>,
) {
    let name = name_of(hub, to);
    let opened = tokio::select! {
        opened = open(hub, to) => opened,
        _ = stop.recv() => return,
    };
    let end = match opened {
        Ok(end) => {
            hub.relay_failures.ok(to);
            end
        }
        Err(failed) => {
            if let Some(logged) = hub.relay_failures.failed(to, Instant::now()) {
                log::line(failure_line(peer, &name, &failed.detail(), &logged));
            }
            let reason = failed.reason;
            server::close(ws, vec![server::text(&ServerMsg::RelayFailed { reason })]).await;
            return;
        }
    };
    if ws.send(server::text(&ServerMsg::RelayOk)).await.is_err() {
        return;
    }
    log::line(format!("{peer}: relaying to {name}"));
    let (mut sink, mut stream) = ws.split();
    let why = tokio::select! {
        why = from_window(&mut stream, &end) => why,
        why = to_window(&mut sink, &end) => why,
        _ = stop.recv() => "this machine closes its connections".to_owned(),
    };
    end.close(&why);
    log::line(format!("{peer}: relaying to {name} ended ({why})"));
    if let Ok(ws) = sink.reunite(stream) {
        server::close(ws, Vec::new()).await;
    }
}

/// Passes the window's Binary messages on to the stream until either ends: why.
async fn from_window<S: Transport>(stream: &mut SplitStream<S>, end: &StreamEnd) -> String {
    loop {
        match stream.next().await {
            Some(Ok(Message::Binary(data))) => {
                if data.len() > MAX_STREAM_MESSAGE {
                    return "a message too large from the window".to_owned();
                }
                if let Err(why) = end.send(data.to_vec()).await {
                    return why;
                }
            }
            Some(Ok(Message::Text(_))) => return "a Text message from the window".to_owned(),
            // Pings are answered by tungstenite.
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                return "the window closed".to_owned();
            }
        }
    }
}

/// Passes what the stream brings on to the window as Binary messages until either ends: why.
async fn to_window<S: Transport>(sink: &mut SplitSink<S, Message>, end: &StreamEnd) -> String {
    while let Some(data) = end.recv().await {
        if sink.send(Message::Binary(Bytes::from(data))).await.is_err() {
            return "the window's connection broke".to_owned();
        }
    }
    end.why()
}

#[cfg(test)]
mod tests {
    use std::task::Wake;

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A waker that counts its wakes.
    #[derive(Default)]
    struct Count(std::sync::atomic::AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn drain(streams: &Streams) -> Vec<PeerMsg> {
        std::iter::from_fn(|| streams.take_next()).collect()
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn the_first_failure_is_logged() {
        let quiet = Quiet::new(QUIET_FOR);
        assert_eq!(quiet.failed(id(1), Instant::now()), Some(Logged::First));
    }

    #[test]
    fn failures_within_five_minutes_only_count() {
        let (quiet, t0) = (Quiet::new(QUIET_FOR), Instant::now());
        quiet.failed(id(1), t0);
        assert_eq!(quiet.failed(id(1), t0 + secs(1)), None);
        assert_eq!(quiet.failed(id(1), t0 + secs(299)), None);
    }

    #[test]
    fn a_failure_five_minutes_on_is_logged_with_the_count() {
        let (quiet, t0) = (Quiet::new(QUIET_FOR), Instant::now());
        quiet.failed(id(1), t0);
        quiet.failed(id(1), t0 + secs(1));
        quiet.failed(id(1), t0 + secs(299));
        assert_eq!(
            quiet.failed(id(1), t0 + secs(300)),
            Some(Logged::Again { missed: 2 })
        );
        // The next five minutes count from that line.
        assert_eq!(quiet.failed(id(1), t0 + secs(599)), None);
        assert_eq!(
            quiet.failed(id(1), t0 + secs(600)),
            Some(Logged::Again { missed: 1 })
        );
    }

    #[test]
    fn a_success_ends_the_streak() {
        let (quiet, t0) = (Quiet::new(QUIET_FOR), Instant::now());
        quiet.failed(id(1), t0);
        quiet.ok(id(1));
        assert_eq!(quiet.failed(id(1), t0 + secs(1)), Some(Logged::First));
    }

    #[test]
    fn members_have_their_own_streaks() {
        let (quiet, t0) = (Quiet::new(QUIET_FOR), Instant::now());
        quiet.failed(id(1), t0);
        assert_eq!(quiet.failed(id(2), t0 + secs(1)), Some(Logged::First));
        quiet.ok(id(2));
        assert_eq!(quiet.failed(id(1), t0 + secs(2)), None);
    }

    #[test]
    fn the_first_line_says_repeats_are_quieted() {
        assert_eq!(
            failure_line(
                "127.0.0.1:5000",
                "laptop",
                "no route to laptop",
                &Logged::First
            ),
            "127.0.0.1:5000: can't relay to laptop (no route to laptop); \
             repeats are logged at most every 5 minutes"
        );
    }

    #[test]
    fn a_later_line_counts_the_quiet_failures() {
        let line = |missed| {
            failure_line(
                "127.0.0.1:5000",
                "laptop",
                "no route to laptop; over desk: no answer in time",
                &Logged::Again { missed },
            )
        };
        assert_eq!(
            line(59),
            "127.0.0.1:5000: still can't relay to laptop \
             (no route to laptop; over desk: no answer in time): \
             59 more tries failed since the last line"
        );
        assert!(line(1).ends_with(": 1 more try failed since the last line"));
        assert!(line(0).ends_with(": no other tries since the last line"));
    }

    #[test]
    fn ids_are_unique_per_link_and_direction() {
        let (low, high) = (id(1), id(2));
        let a = Streams::new(low, high);
        let b = Streams::new(high, low);
        let (a1, _) = a.open(id(9)).unwrap();
        let (a2, _) = a.open(id(9)).unwrap();
        let (b1, _) = b.open(id(9)).unwrap();
        assert_eq!((a1.id(), a2.id(), b1.id()), (2, 4, 1));
        // Each side takes only the other's ids, once.
        assert!(a.accept(1).is_some());
        assert!(a.accept(1).is_none(), "an id in use");
        assert!(a.accept(6).is_none(), "one of its own ids");
        assert!(b.accept(2).is_some());
        assert!(b.accept(3).is_none(), "one of its own ids");
    }

    #[test]
    fn a_sender_waits_for_credit_and_an_ack_gives_it_back() {
        let streams = Streams::new(id(1), id(2));
        let (end, _) = streams.open(id(3)).unwrap();
        let count = Arc::new(Count::default());
        let waker = Waker::from(Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);
        let chunk = 64 * 1024;
        for _ in 0..4 {
            assert!(end.poll_ready(&mut cx, chunk).is_ready());
            end.push(vec![0; chunk]);
        }
        // 256 KiB on their way: out of credit.
        assert!(end.poll_ready(&mut cx, 1).is_pending());
        assert_eq!(streams.credits(), [0]);
        let sent = drain(&streams);
        assert_eq!(sent.len(), 5, "the open and four messages");
        streams.on_message(PeerMsg::StreamAck {
            id: end.id(),
            bytes: chunk as u64,
        });
        assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(end.poll_ready(&mut cx, chunk).is_ready());
        assert!(end.poll_ready(&mut cx, chunk + 1).is_pending());
    }

    #[test]
    fn the_receiver_acks_what_its_consumer_takes_and_refuses_data_past_the_credit() {
        let streams = Streams::new(id(2), id(1));
        let end = streams.accept(2).unwrap();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        streams.on_message(PeerMsg::StreamData {
            id: 2,
            data: vec![1; 100],
        });
        streams.on_message(PeerMsg::StreamData {
            id: 2,
            data: vec![2; 50],
        });
        // Nothing taken, nothing acked.
        assert!(drain(&streams).is_empty());
        assert!(matches!(end.poll_recv(&mut cx), Poll::Ready(Some(d)) if d == vec![1; 100]));
        assert!(matches!(end.poll_recv(&mut cx), Poll::Ready(Some(d)) if d == vec![2; 50]));
        // Acks merge until the writer gets to them.
        assert_eq!(drain(&streams), [PeerMsg::StreamAck { id: 2, bytes: 150 }]);
        assert!(end.poll_recv(&mut cx).is_pending());
        // A far end that sends past its credit ends the stream.
        streams.on_message(PeerMsg::StreamData {
            id: 2,
            data: vec![0; STREAM_CREDIT as usize],
        });
        streams.on_message(PeerMsg::StreamData {
            id: 2,
            data: vec![0; 1],
        });
        assert!(matches!(
            drain(&streams).as_slice(),
            [PeerMsg::StreamClose { id: 2, .. }]
        ));
        // What came within the credit is still read, then the end.
        assert!(matches!(end.poll_recv(&mut cx), Poll::Ready(Some(_))));
        assert!(matches!(end.poll_recv(&mut cx), Poll::Ready(None)));
    }

    #[test]
    fn the_writer_takes_one_message_per_stream_in_turn() {
        let streams = Streams::new(id(1), id(2));
        let (busy, _) = streams.open(id(3)).unwrap();
        let (quiet, _) = streams.open(id(3)).unwrap();
        // The opens go first.
        assert_eq!(drain(&streams).len(), 2);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        // One stream queues all its credit allows; the other one message after it.
        for _ in 0..64 {
            assert!(busy.poll_ready(&mut cx, 4096).is_ready());
            busy.push(vec![0; 4096]);
        }
        assert!(quiet.poll_ready(&mut cx, 10).is_ready());
        quiet.push(vec![7; 10]);
        // The second message out is the quiet stream's, not the busy one's 64th.
        let first_two: Vec<u64> = (0..2)
            .map(|_| match streams.take_next() {
                Some(PeerMsg::StreamData { id, .. }) => id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(first_two, [busy.id(), quiet.id()]);
        assert_eq!(drain(&streams).len(), 63);
    }

    #[test]
    fn a_stream_ends_both_ways_and_with_its_link() {
        let streams = Streams::new(id(1), id(2));
        let (opened, answered) = streams.open(id(3)).unwrap();
        let (other, mut other_answer) = streams.open(id(3)).unwrap();
        drain(&streams);
        // The far end refuses the first: its opener hears why.
        streams.on_message(PeerMsg::StreamClose {
            id: opened.id(),
            reason: NO_ROUTE.into(),
        });
        assert_eq!(answered.blocking_recv().unwrap(), Err(NO_ROUTE.to_owned()));
        assert_eq!(opened.why(), NO_ROUTE);
        // Closed from this side: the far end is told once, and nothing more goes out.
        streams.on_message(PeerMsg::StreamOpened { id: other.id() });
        assert_eq!(other_answer.try_recv().unwrap(), Ok(()));
        other.close("done");
        other.close("again");
        assert_eq!(
            drain(&streams),
            [PeerMsg::StreamClose {
                id: other.id(),
                reason: "done".into()
            }]
        );
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(other.poll_ready(&mut cx, 1), Poll::Ready(Err(_))));
        // The link ends: every stream on it ends, and no new one opens.
        let (last, _) = streams.open(id(3)).unwrap();
        streams.end();
        assert!(matches!(last.poll_recv(&mut cx), Poll::Ready(None)));
        assert_eq!(last.why(), LINK_ENDED);
        assert!(streams.open(id(3)).is_none());
        assert!(drain(&streams).is_empty());
        // Ends that go leave nothing behind.
        drop((opened, other, last));
        assert!(streams.lock().entries.is_empty());
    }
}
