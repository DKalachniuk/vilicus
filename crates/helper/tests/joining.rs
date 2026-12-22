//! Asking to join and approving: a lone machine's window asks a member by address, both sides
//! show the same code, a window of any member approves, and the asking window confirms; only
//! both together let the machine in (Review Focus 2). Several in-process background parts on
//! scratch loopback ports and scratch files.

#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    collections::VecDeque,
    mem::{Discriminant, discriminant},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use common::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_tungstenite::tungstenite::Message;
use vilicus_helper::{
    HubConfig, links,
    network::{NetworkConfig, NetworkState, load_or_create, save},
    serve,
    shell::default_shell,
};
use vilicus_protocol::{
    ClientMsg, FEATURE_NETWORK, JoinProgress, JoinRequestInfo, MemberInfo, PROTOCOL_VERSION,
    PeerMsg, ServerMsg, Uuid,
};
use vilicus_secure::{Mode, Opener, Sealer, initiate};

/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);
/// What a member answers a second request of a machine that has one open.
const ALREADY_OPEN: &str = "a request from this machine is already open";
/// What a member answers a request beyond the third open one in the network.
const TOO_MANY: &str = "too many requests to join are open; try again later";

/// One background part under test, serving and linking (as a real one does).
struct Node {
    hub: TestHub,
    addr: SocketAddr,
    id: Uuid,
    links: JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.links.abort();
    }
}

impl Node {
    fn state(&self) -> NetworkState {
        self.hub.test_network_state().unwrap()
    }

    fn online(&self) -> Vec<Uuid> {
        self.hub.network_info(false).unwrap().online
    }
}

/// Starts the background part `name` on `listener`, its membership in `file`.
fn node(name: &str, file: PathBuf, listener: TcpListener, join_timeout: Duration) -> Node {
    let addr = listener.local_addr().unwrap();
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: None,
            addresses: Some(vec![addr.to_string()]),
            join_timeout,
            link_retry: (Duration::from_millis(200), Duration::from_secs(2)),
            ..NetworkConfig::new(file, addr.port())
        }),
        ..Default::default()
    });
    tokio::spawn(serve(listener, Arc::clone(&hub)));
    let links = links::spawn(Arc::clone(&hub));
    let id = hub.test_network_state().unwrap().machine_id;
    Node {
        hub,
        addr,
        id,
        links,
    }
}

/// A and B in one network (linked), and N alone.
struct Net {
    a: Node,
    b: Node,
    n: Node,
    _dir: tempfile::TempDir,
}

fn member(id: Uuid, name: &str, addr: SocketAddr) -> MemberInfo {
    MemberInfo {
        id,
        name: name.into(),
        arch: None,
        addresses: vec![addr.to_string()],
        rev: 1,
    }
}

async fn net(join_timeout: Duration) -> Net {
    let dir = tempfile::tempdir().unwrap();
    let arch = vilicus_build::Arch::current().as_str();
    let files = ["alpha", "beta", "november"].map(|n| dir.path().join(format!("{n}.toml")));
    let mut a = load_or_create(&files[0], "alpha", arch).unwrap();
    let mut b = load_or_create(&files[1], "beta", arch).unwrap();
    let (la, lb, ln) = (scratch().await, scratch().await, scratch().await);
    b.network_id = a.network_id;
    b.key = a.key.clone();
    a.merge(&[member(b.machine_id, "beta", lb.local_addr().unwrap())]);
    b.merge(&[member(a.machine_id, "alpha", la.local_addr().unwrap())]);
    save(&files[0], &a).unwrap();
    save(&files[1], &b).unwrap();
    let [fa, fb, fnov] = files;
    let net = Net {
        a: node("alpha", fa, la, join_timeout),
        b: node("beta", fb, lb, join_timeout),
        n: node("november", fnov, ln, join_timeout),
        _dir: dir,
    };
    let (a, b) = (&net.a, &net.b);
    eventually("A and B linked", WAIT, || {
        a.online().contains(&b.id) && b.online().contains(&a.id)
    })
    .await;
    assert!(net.n.state().is_alone());
    net
}

async fn scratch() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

/// Waits until `check` holds, failing the test after `within`.
async fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// A window of a background part (this computer's: a token login over loopback, announcing
/// `network`), keeping what it hasn't looked at yet.
struct Window {
    ws: Ws,
    kept: VecDeque<ServerMsg>,
}

impl Window {
    async fn of(node: &Node) -> Window {
        let (ws, _) = connect_with_features(node.addr, TOKEN, &[FEATURE_NETWORK]).await;
        Window {
            ws,
            kept: VecDeque::new(),
        }
    }

    async fn send(&mut self, msg: ClientMsg) {
        send(&mut self.ws, msg).await;
    }

    /// The first message, kept or new, that `pred` takes, within `wait`; `None` if none comes.
    /// The messages of its kind before it are dropped (they are older news), others kept.
    async fn within(
        &mut self,
        wait: Duration,
        pred: impl Fn(&ServerMsg) -> bool,
    ) -> Option<ServerMsg> {
        let found = |kept: &mut VecDeque<ServerMsg>, i: usize| {
            let msg = kept.remove(i).unwrap();
            let kind: Discriminant<ServerMsg> = discriminant(&msg);
            let mut n = 0;
            kept.retain(|m| {
                n += 1;
                n > i || discriminant(m) != kind
            });
            msg
        };
        if let Some(i) = self.kept.iter().position(&pred) {
            return Some(found(&mut self.kept, i));
        }
        let deadline = Instant::now() + wait;
        loop {
            match next(
                &mut self.ws,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await
            {
                Next::Msg(msg) => {
                    self.kept.push_back(msg);
                    if pred(self.kept.back().unwrap()) {
                        let i = self.kept.len() - 1;
                        return Some(found(&mut self.kept, i));
                    }
                }
                Next::TimedOut => return None,
                Next::Ended => panic!("the window's connection ended"),
            }
        }
    }

    async fn take(&mut self, what: &str, pred: impl Fn(&ServerMsg) -> bool) -> ServerMsg {
        match self.within(WAIT, pred).await {
            Some(msg) => msg,
            None => panic!("{what}: nothing within {WAIT:?} (kept: {:?})", self.kept),
        }
    }

    /// The answer to request `id`: `ok`, or the error's message.
    async fn reply(&mut self, id: u64) -> Result<(), String> {
        let msg = self
            .take("an answer", |m| match m {
                ServerMsg::Ok { request } => *request == id,
                ServerMsg::Error { request, .. } => *request == Some(id),
                _ => false,
            })
            .await;
        match msg {
            ServerMsg::Error { message, .. } => Err(message),
            _ => Ok(()),
        }
    }

    /// The next progress `pred` takes.
    async fn progress(&mut self, pred: impl Fn(&JoinProgress) -> bool) -> JoinProgress {
        let msg = self
            .take(
                "join progress",
                |m| matches!(m, ServerMsg::JoinProgress { progress } if pred(progress)),
            )
            .await;
        let ServerMsg::JoinProgress { progress } = msg else {
            unreachable!()
        };
        progress
    }

    /// The next list of join requests `pred` takes.
    async fn requests(
        &mut self,
        pred: impl Fn(&[JoinRequestInfo]) -> bool,
    ) -> Vec<JoinRequestInfo> {
        let msg = self
            .take(
                "join requests",
                |m| matches!(m, ServerMsg::JoinRequests { requests } if pred(requests)),
            )
            .await;
        let ServerMsg::JoinRequests { requests } = msg else {
            unreachable!()
        };
        requests
    }
}

fn is_progress(msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::JoinProgress { .. })
}

fn is_code(p: &JoinProgress) -> bool {
    matches!(p, JoinProgress::Code { .. })
}

fn is_over(p: &JoinProgress) -> bool {
    matches!(p, JoinProgress::Joined { .. } | JoinProgress::Ended { .. })
}

/// N's window asks A; the code N shows, and the request as A's window shows it.
async fn ask(nw: &mut Window, a: &Node, aw: &mut Window) -> (String, JoinRequestInfo) {
    nw.send(ClientMsg::AskToJoin {
        address: a.addr.to_string(),
        request: Some(1),
    })
    .await;
    assert_eq!(nw.reply(1).await, Ok(()));
    let JoinProgress::Code { code, to } = nw.progress(is_code).await else {
        unreachable!()
    };
    assert_eq!(to, "alpha");
    let on_a = aw.requests(|r| !r.is_empty()).await;
    assert_eq!(on_a.len(), 1, "{on_a:?}");
    (code, on_a[0].clone())
}

fn approve(id: Uuid, request: u64) -> ClientMsg {
    ClientMsg::ApproveJoin {
        id,
        request: Some(request),
    }
}

fn deny(id: Uuid, request: u64) -> ClientMsg {
    ClientMsg::DenyJoin {
        id,
        request: Some(request),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approve_and_confirm_admit_the_machine() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    let (code, request) = ask(&mut nw, &a, &mut aw).await;
    assert_eq!(request.code, code, "the codes differ");
    assert_eq!(request.name, "november");
    assert_eq!(code.len(), 6);
    // B's windows show it too.
    let on_b = bw.requests(|r| !r.is_empty()).await;
    assert_eq!(on_b, std::slice::from_ref(&request));

    // Approved on B, confirmed on N.
    bw.send(approve(request.id, 2)).await;
    assert_eq!(bw.reply(2).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );

    eventually("three members everywhere", WAIT, || {
        [&a, &b, &n].iter().all(|x| x.state().members.len() == 3)
    })
    .await;
    let (sa, sn) = (a.state(), n.state());
    assert!(sn.key == sa.key, "N's key isn't A's");
    assert_eq!(sn.network_id, sa.network_id);
    assert_eq!(sn.machine_id, n.id, "N's machine id changed");
    // The request is gone everywhere.
    aw.requests(|r| r.is_empty()).await;
    bw.requests(|r| r.is_empty()).await;
    assert!(a.hub.join_requests().is_empty());
    assert!(b.hub.join_requests().is_empty());
    // N links to the others, and A's windows reach it with the key.
    eventually("N linked to A and B", WAIT, || {
        let online = n.online();
        online.contains(&a.id) && online.contains(&b.id)
    })
    .await;
    let mut member = connect_secure(n.addr, &hub_key(&a.hub), &[]).await;
    member.send(ClientMsg::List).await;
    assert!(
        member
            .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), TIMEOUT)
            .await
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approve_alone_does_not_admit() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let before = n.state();
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));

    // Two seconds later N still shows the code, and nothing changed anywhere.
    let changed = nw.within(Duration::from_secs(2), is_progress).await;
    assert!(changed.is_none(), "N's progress moved on: {changed:?}");
    let after = n.state();
    assert_eq!(after.network_id, before.network_id);
    assert!(after.key == before.key, "N's key changed");
    assert!(after.is_alone());
    assert_eq!(a.state().members.len(), 2);
    assert_eq!(b.state().members.len(), 2);
    assert_eq!(a.hub.join_requests(), [request]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn confirm_alone_does_not_admit() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let before = n.state();
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (code, request) = ask(&mut nw, &a, &mut aw).await;
    nw.send(ClientMsg::ConfirmJoin).await;
    let confirmed = nw.progress(|p| !is_code(p)).await;
    assert_eq!(
        confirmed,
        JoinProgress::Confirmed {
            code,
            to: "alpha".into()
        }
    );

    let changed = nw.within(Duration::from_secs(2), is_progress).await;
    assert!(changed.is_none(), "N's progress moved on: {changed:?}");
    let after = n.state();
    assert_eq!(after.network_id, before.network_id);
    assert!(after.is_alone());
    assert_eq!(a.state().members.len(), 2);
    assert_eq!(b.state().members.len(), 2);
    // Still waiting for a member's approval.
    assert_eq!(a.hub.join_requests(), [request]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deny_ends_on_both_sides() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    bw.requests(|r| !r.is_empty()).await;
    // Denied on B, the member that doesn't hold the connection.
    bw.send(deny(request.id, 3)).await;
    assert_eq!(bw.reply(3).await, Ok(()));
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Ended {
            reason: "denied on beta".into()
        }
    );
    aw.requests(|r| r.is_empty()).await;
    bw.requests(|r| r.is_empty()).await;
    assert!(a.hub.join_requests().is_empty() && b.hub.join_requests().is_empty());
    assert!(n.state().is_alone());
    assert_eq!(a.state().members.len(), 2);
    // A decision on a request that is over is an error.
    aw.send(approve(request.id, 4)).await;
    assert!(aw.reply(4).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_ends_on_both_sides() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    ask(&mut nw, &a, &mut aw).await;
    bw.requests(|r| !r.is_empty()).await;
    nw.send(ClientMsg::CancelJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Ended {
            reason: "cancelled".into()
        }
    );
    aw.requests(|r| r.is_empty()).await;
    bw.requests(|r| r.is_empty()).await;
    assert!(n.state().is_alone());
    // Nothing runs any more: confirming is an error, and a new ask may start.
    nw.send(ClientMsg::ConfirmJoin).await;
    nw.take("an error", |m| {
        matches!(m, ServerMsg::Error { request: None, .. })
    })
    .await;
    ask(&mut nw, &a, &mut aw).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_expires() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(1)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    ask(&mut nw, &a, &mut aw).await;
    assert!(matches!(
        nw.progress(is_over).await,
        JoinProgress::Ended { .. }
    ));
    aw.requests(|r| r.is_empty()).await;
    bw.requests(|r| r.is_empty()).await;
    eventually("the request gone on A and B", WAIT, || {
        a.hub.join_requests().is_empty() && b.hub.join_requests().is_empty()
    })
    .await;
    assert!(n.state().is_alone());
    assert_eq!(a.state().members.len(), 2);
}

/// A join connection driven by hand: the join handshake, then `join` for `machine_id`.
struct RawJoin {
    ws: Ws,
    sealer: Sealer,
    opener: Opener,
}

impl RawJoin {
    /// The join handshake with `addr`.
    async fn open(addr: SocketAddr) -> (Ws, Sealer, Opener) {
        let mut ws = open(addr).await;
        let session = timeout(TIMEOUT, initiate(&mut ws, Mode::Join))
            .await
            .expect("the join handshake ends in time")
            .expect("the join handshake");
        let (sealer, opener) = session.into_halves();
        (ws, sealer, opener)
    }

    /// Asks `addr` to let `machine_id` (named `name`) join: the connection and the answer.
    async fn ask(addr: SocketAddr, machine_id: Uuid, name: &str) -> (RawJoin, PeerMsg) {
        let (mut ws, mut sealer, mut opener) = RawJoin::open(addr).await;
        let join = PeerMsg::Join {
            machine_id,
            name: name.into(),
            arch: None,
            addresses: vec![],
            rev: 1,
        };
        send_sealed(&mut ws, &mut sealer, &join.to_json()).await;
        let answer = next_peer(&mut ws, &mut opener, TIMEOUT)
            .await
            .expect("an answer to join");
        (RawJoin { ws, sealer, opener }, answer)
    }

    /// True if the member closes the connection within `TIMEOUT`.
    async fn closes(&mut self) -> bool {
        closes(&mut self.ws, &mut self.opener).await
    }

    /// Sends `msg`; false if the member has closed the connection meanwhile.
    async fn send(&mut self, msg: &PeerMsg) -> bool {
        for frame in self.sealer.seal(&msg.to_json()).unwrap() {
            if self.ws.feed(frame).await.is_err() {
                return false;
            }
        }
        self.ws.flush().await.is_ok()
    }

    /// The member's next message; `None` once the connection ends or after `wait`.
    async fn next(&mut self, wait: Duration) -> Option<PeerMsg> {
        next_peer(&mut self.ws, &mut self.opener, wait).await
    }
}

async fn send_sealed(ws: &mut Ws, sealer: &mut Sealer, text: &str) {
    for frame in sealer.seal(text).unwrap() {
        ws.feed(frame).await.unwrap();
    }
    ws.flush().await.unwrap();
}

/// The next peer message; `None` once the connection ends or after `wait`.
async fn next_peer(ws: &mut Ws, opener: &mut Opener, wait: Duration) -> Option<PeerMsg> {
    let deadline = Instant::now() + wait;
    loop {
        match timeout_at(deadline, ws.next()).await {
            Ok(Some(Ok(Message::Binary(frame)))) => match opener.open(&frame) {
                Ok(Some(text)) => return Some(PeerMsg::from_json(&text).unwrap()),
                Ok(None) => {}
                Err(e) => panic!("a frame from the member failed to open: {e}"),
            },
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return None,
        }
    }
}

/// True if the far end closes within `TIMEOUT` (messages before are skipped).
async fn closes(ws: &mut Ws, opener: &mut Opener) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match timeout_at(deadline, ws.next()).await {
            Err(_) => return false,
            Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return true,
            Ok(Some(Ok(Message::Binary(frame)))) => {
                let _ = opener.open(&frame);
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

fn refused(reason: &str) -> PeerMsg {
    PeerMsg::Refused {
        reason: reason.into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_request_per_machine_and_three_per_network() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, first) = ask(&mut nw, &a, &mut aw).await;

    // The same machine again, on another connection: refused, and nobody is asked.
    let (mut again, answer) = RawJoin::ask(a.addr, n.id, "november").await;
    assert_eq!(answer, refused(ALREADY_OPEN));
    assert!(again.closes().await, "the second request stays open");

    // Two more machines: three open in the network.
    let (_x, answer) = RawJoin::ask(a.addr, Uuid::new_v4(), "xray").await;
    // Who the member is, for a machine nobody approved yet: its name, nothing that
    // recognises it elsewhere or says where it is.
    assert_eq!(
        answer,
        PeerMsg::Members {
            members: vec![MemberInfo {
                id: Uuid::nil(),
                name: "alpha".into(),
                arch: None,
                addresses: vec![],
                rev: 0,
            }]
        }
    );
    let (mut y, answer) = RawJoin::ask(a.addr, Uuid::new_v4(), "yankee").await;
    assert!(matches!(answer, PeerMsg::Members { .. }), "{answer:?}");
    aw.requests(|r| r.len() == 3).await;
    eventually("B knows all three", WAIT, || {
        b.hub.join_requests().len() == 3
    })
    .await;

    // A fourth, at another member: refused, and nobody is asked.
    let (mut z, answer) = RawJoin::ask(b.addr, Uuid::new_v4(), "zulu").await;
    assert_eq!(answer, refused(TOO_MANY));
    assert!(z.closes().await);
    let (mut w, answer) = RawJoin::ask(a.addr, Uuid::new_v4(), "whiskey").await;
    assert_eq!(answer, refused(TOO_MANY));
    assert!(w.closes().await);
    sleep(Duration::from_millis(500)).await;
    let on_a = a.hub.join_requests();
    assert_eq!(on_a.len(), 3, "{on_a:?}");
    assert_eq!(on_a[0], first);
    assert_eq!(b.hub.join_requests(), on_a);

    // A machine that goes away clears its request everywhere.
    y.ws.close(None).await.unwrap();
    eventually("yankee's request gone on A and B", WAIT, || {
        a.hub.join_requests().len() == 2 && b.hub.join_requests().len() == 2
    })
    .await;
    assert!(a.hub.join_requests().iter().all(|r| r.name != "yankee"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_cannot_ask() {
    let Net { a, n, _dir, .. } = net(Duration::from_secs(120)).await;
    let mut aw = Window::of(&a).await;
    aw.send(ClientMsg::AskToJoin {
        address: n.addr.to_string(),
        request: Some(9),
    })
    .await;
    assert_eq!(
        aw.reply(9).await,
        Err("leave this network first: Reset network…".to_owned())
    );
    sleep(Duration::from_millis(500)).await;
    assert!(n.hub.join_requests().is_empty(), "A asked N anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_machines_own_window_asks() {
    let Net { a, n, _dir, .. } = net(Duration::from_secs(120)).await;
    // A window that came with N's key (another member's, as far as N can tell).
    let mut keyed = connect_secure(n.addr, &hub_key(&n.hub), &[FEATURE_NETWORK]).await;
    keyed
        .send(ClientMsg::AskToJoin {
            address: a.addr.to_string(),
            request: Some(5),
        })
        .await;
    let answer = keyed
        .recv_until(
            |m| {
                matches!(
                    m,
                    ServerMsg::Error {
                        request: Some(5),
                        ..
                    } | ServerMsg::Ok { request: 5 }
                )
            },
            TIMEOUT,
        )
        .await;
    assert!(
        matches!(&answer, Some(ServerMsg::Error { message, .. }) if message == "only this machine's window can ask to join"),
        "{answer:?}"
    );
    sleep(Duration::from_millis(500)).await;
    assert!(a.hub.join_requests().is_empty(), "N asked A anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_joiner_keeps_its_sessions() {
    let Net { a, n, _dir, .. } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let session = spawn(&mut nw.ws, "Write-Output vilicus-before-joining").await;
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    nw.send(ClientMsg::ConfirmJoin).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );
    assert_eq!(n.state().machine_id, n.id);
    // Its own window (this computer) stays connected and still lists and shows the session.
    nw.send(ClientMsg::List).await;
    nw.take("the session listed", |m| {
        matches!(m, ServerMsg::Sessions { sessions } if sessions.iter().any(|s| s.id == session.id))
    })
    .await;
    attach_until(&mut nw.ws, session.id, 100, 30, |row| {
        row == "vilicus-before-joining"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_that_joins_closes_what_came_with_its_old_key() {
    let Net { a, n, _dir, .. } = net(Duration::from_secs(120)).await;
    let old_key = hub_key(&n.hub);
    // A window with N's own key (as a window of N's network of one would have it).
    let mut keyed = connect_secure(n.addr, &old_key, &[FEATURE_NETWORK]).await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    nw.send(ClientMsg::ConfirmJoin).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );
    assert!(
        keyed.ends_within(WAIT).await,
        "the old-key window stays open"
    );
    let again = open_secure(n.addr, &old_key).await;
    assert!(again.is_err(), "N's old key still opens it");
    // The network's key does.
    let mut member = connect_secure(n.addr, &hub_key(&a.hub), &[]).await;
    member.send(ClientMsg::List).await;
    assert!(
        member
            .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), TIMEOUT)
            .await
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_ends_every_request_to_join() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    // A holds N's request; B shows it too. A resets: the request ends everywhere.
    ask(&mut nw, &a, &mut aw).await;
    bw.requests(|r| !r.is_empty()).await;
    aw.send(ClientMsg::ResetNetwork { request: Some(5) }).await;
    assert_eq!(aw.reply(5).await, Ok(()));
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Ended {
            reason: "this member left its network".into()
        }
    );
    eventually("the request gone on A and B", WAIT, || {
        a.hub.join_requests().is_empty() && b.hub.join_requests().is_empty()
    })
    .await;
    assert!(n.state().is_alone());
    assert!(a.state().is_alone());
    // A machine that resets while it asks gives its ask up.
    nw.send(ClientMsg::AskToJoin {
        address: b.addr.to_string(),
        request: Some(7),
    })
    .await;
    assert_eq!(nw.reply(7).await, Ok(()));
    let JoinProgress::Code { to, .. } = nw.progress(is_code).await else {
        unreachable!()
    };
    assert_eq!(to, "beta");
    bw.requests(|r| !r.is_empty()).await;
    nw.send(ClientMsg::ResetNetwork { request: Some(6) }).await;
    assert_eq!(nw.reply(6).await, Ok(()));
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Ended {
            reason: "cancelled".into()
        }
    );
    eventually("the request gone on B", WAIT, || {
        b.hub.join_requests().is_empty()
    })
    .await;
    assert_eq!(b.state().members.len(), 1, "B still lists A after A left");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eleventh_join_attempt_within_the_window_is_closed_at_once() {
    let (addr, hub, _dir) = start_network("busy").await;
    // Ten join connections, each abandoned right after the handshake.
    for i in 0..10 {
        let mut ws = open(addr).await;
        let session = timeout(TIMEOUT, initiate(&mut ws, Mode::Join))
            .await
            .expect("the handshake ends in time");
        assert!(session.is_ok(), "attempt {} was refused", i + 1);
    }
    // The eleventh is closed before the handshake.
    let mut ws = open(addr).await;
    let started = Instant::now();
    let session = timeout(TIMEOUT, initiate(&mut ws, Mode::Join))
        .await
        .expect("the eleventh ends in time");
    assert!(session.is_err(), "the eleventh join connection was served");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "not closed at once: {:?}",
        started.elapsed()
    );
    // Windows are not affected, with the token or with the key.
    let mut plain = connect(addr, TOKEN).await;
    send(&mut plain, ClientMsg::List).await;
    assert!(
        sessions_until(&mut plain, |_| true, TIMEOUT)
            .await
            .is_some()
    );
    let mut keyed = connect_secure(addr, &hub_key(&hub), &[]).await;
    keyed.send(ClientMsg::List).await;
    assert!(
        keyed
            .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), TIMEOUT)
            .await
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_join_message_is_refused_before_it_is_gathered() {
    let (addr, hub, _dir) = start_network("terse").await;
    // About 2 MiB: under the 4 MiB a window may send, over what a join needs.
    let (mut ws, mut sealer, mut opener) = RawJoin::open(addr).await;
    let long = PeerMsg::Join {
        machine_id: Uuid::new_v4(),
        name: "x".repeat(2 * 1024 * 1024),
        arch: None,
        addresses: vec![],
        rev: 1,
    };
    send_sealed(&mut ws, &mut sealer, &long.to_json()).await;
    // Closed without an answer (a name that long would otherwise be refused with a reason).
    assert_eq!(next_peer(&mut ws, &mut opener, TIMEOUT).await, None);
    assert!(hub.join_requests().is_empty());
    // A join of a normal size is still served.
    let (_ok, answer) = RawJoin::ask(addr, Uuid::new_v4(), "normal").await;
    assert!(matches!(answer, PeerMsg::Members { .. }), "{answer:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_connection_is_never_a_window_or_a_link() {
    let (addr, hub, _dir) = start_network("strict").await;
    let state = hub.test_network_state().unwrap();

    // A window's auth after the join handshake: closed, never answered.
    let (mut ws, mut sealer, mut opener) = RawJoin::open(addr).await;
    let auth = ClientMsg::Auth {
        token: TOKEN.into(),
        protocol: PROTOCOL_VERSION,
        client: "c".into(),
        features: vec![FEATURE_NETWORK.into()],
    };
    send_sealed(&mut ws, &mut sealer, &auth.to_json()).await;
    assert_eq!(next_peer(&mut ws, &mut opener, TIMEOUT).await, None);

    // A member's hello, in the right network: closed, no link.
    let (mut ws, mut sealer, mut opener) = RawJoin::open(addr).await;
    let hello = PeerMsg::Hello {
        machine_id: Uuid::new_v4(),
        network_id: state.network_id,
        members: vec![],
    };
    send_sealed(&mut ws, &mut sealer, &hello.to_json()).await;
    assert_eq!(next_peer(&mut ws, &mut opener, TIMEOUT).await, None);
    assert!(hub.test_links().is_empty());
    assert!(hub.join_requests().is_empty());
    assert_eq!(hub.test_network_state().unwrap().members.len(), 1);
}

// --- Fix round 1 ------------------------------------------------------------------------------

/// What a member answers a join from a machine id that is already in its network.
const ALREADY_MEMBER: &str = "a machine with this id is in this network already";
/// What a member answers a join from the nil machine id.
const NOT_AN_ID: &str = "that is not a machine id";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deny_after_an_approval_still_ends_it() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw, mut bw) = (
        Window::of(&n).await,
        Window::of(&a).await,
        Window::of(&b).await,
    );
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    bw.requests(|r| !r.is_empty()).await;
    // Approved on A while N still compares the codes; then denied on B.
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    bw.send(deny(request.id, 3)).await;
    assert_eq!(bw.reply(3).await, Ok(()));
    // The deny ends it everywhere...
    aw.requests(|r| r.is_empty()).await;
    bw.requests(|r| r.is_empty()).await;
    // ...so N's confirmation comes too late, and N is told why.
    nw.send(ClientMsg::ConfirmJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Ended {
            reason: "denied on beta".into()
        }
    );
    sleep(Duration::from_secs(1)).await;
    assert!(n.state().is_alone());
    assert_eq!(a.state().members.len(), 2);
    assert_eq!(b.state().members.len(), 2);
    // A decision on it now is an error.
    aw.send(deny(request.id, 4)).await;
    assert!(aw.reply(4).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirm_around_the_deadline_adds_no_machine_that_did_not_take_the_network() {
    let wait = Duration::from_secs(1);
    let Net { a, b, _dir, .. } = net(wait).await;
    let mut aw = Window::of(&a).await;
    // The confirmation reaches A from well before its deadline to just after it; the asking
    // machine never says it took the network, and goes.
    for (i, offset_ms) in [-250i64, -80, -20, 0, 20, 80].into_iter().enumerate() {
        let name = format!("raw{i}");
        let (mut raw, answer) = RawJoin::ask(a.addr, Uuid::new_v4(), &name).await;
        // A's deadline started just before its answer was sent.
        let asked = Instant::now();
        assert!(matches!(answer, PeerMsg::Members { .. }), "{answer:?}");
        let listed = aw.requests(|r| r.iter().any(|q| q.name == name)).await;
        let request = listed.into_iter().find(|q| q.name == name).unwrap();
        let id = 10 + i as u64;
        aw.send(approve(request.id, id)).await;
        assert_eq!(aw.reply(id).await, Ok(()));
        let at = if offset_ms < 0 {
            asked + wait - Duration::from_millis(offset_ms.unsigned_abs())
        } else {
            asked + wait + Duration::from_millis(offset_ms as u64)
        };
        tokio::time::sleep_until(at).await;
        raw.send(&PeerMsg::JoinConfirm).await;
        let verdict = raw.next(Duration::from_secs(5)).await;
        drop(raw);
        eventually("the request over on A", WAIT, || {
            a.hub.join_requests().iter().all(|q| q.name != name)
        })
        .await;
        assert_eq!(
            a.state().members.len(),
            2,
            "confirmed {offset_ms} ms from the deadline ({verdict:?}): a machine that never took \
             the network was added"
        );
    }
    sleep(Duration::from_millis(500)).await;
    assert_eq!(a.state().members.len(), 2);
    assert_eq!(b.state().members.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joiner_that_goes_without_taking_the_network_is_not_added() {
    let Net { a, b, _dir, .. } = net(Duration::from_secs(120)).await;
    let mut aw = Window::of(&a).await;
    let (mut raw, _) = RawJoin::ask(a.addr, Uuid::new_v4(), "fickle").await;
    let request = aw.requests(|r| !r.is_empty()).await.remove(0);
    raw.send(&PeerMsg::JoinConfirm).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    // It gets the network (never printed: `Debug` hides the key)...
    let admitted = raw.next(TIMEOUT).await;
    assert!(
        matches!(admitted, Some(PeerMsg::Admitted { .. })),
        "{admitted:?}"
    );
    // ...and goes without saying it took it.
    drop(raw);
    eventually("the request over on A", WAIT, || {
        a.hub.join_requests().is_empty()
    })
    .await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(a.state().members.len(), 2, "A added it anyway");
    assert_eq!(b.state().members.len(), 2, "B was told of it anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirm_at_the_deadline_ends_alike_on_both_sides() {
    let wait = Duration::from_secs(2);
    let Net { a, n, _dir, .. } = net(wait).await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    let shown = Instant::now();
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    tokio::time::sleep_until(shown + wait).await;
    nw.send(ClientMsg::ConfirmJoin).await;
    // Whichever way it goes, both sides agree.
    match nw.progress(is_over).await {
        JoinProgress::Joined { members } => {
            assert_eq!(members, 3);
            eventually("A lists N", WAIT, || {
                a.state().members.iter().any(|m| m.id == n.id)
            })
            .await;
            assert!(n.state().key == a.state().key, "N's key isn't A's");
        }
        JoinProgress::Ended { reason } => {
            eventually("the request over on A", WAIT, || {
                a.hub.join_requests().is_empty()
            })
            .await;
            sleep(Duration::from_millis(500)).await;
            assert!(n.state().is_alone(), "{reason}");
            assert_eq!(
                a.state().members.len(),
                2,
                "N ended ({reason}) but A added it"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listed_or_nil_machine_id_is_refused_without_a_prompt() {
    let Net { a, b, _dir, .. } = net(Duration::from_secs(120)).await;
    for (id, why) in [
        (Uuid::nil(), NOT_AN_ID),
        (b.id, ALREADY_MEMBER),
        (a.id, ALREADY_MEMBER),
    ] {
        let (mut raw, answer) = RawJoin::ask(a.addr, id, "impostor").await;
        assert_eq!(answer, refused(why), "{id}");
        assert!(raw.closes().await);
    }
    sleep(Duration::from_millis(500)).await;
    assert!(a.hub.join_requests().is_empty());
    assert!(b.hub.join_requests().is_empty());
    assert_eq!(a.state().members.len(), 2);
}

// --- Task 7 -----------------------------------------------------------------------------------

/// A and B in one network (linked), and N alone, which A still lists (as `november-old`, at an
/// address nothing answers at): N left while A was away, say.
async fn net_where_a_lists_n() -> Net {
    let dir = tempfile::tempdir().unwrap();
    let arch = vilicus_build::Arch::current().as_str();
    let files = ["alpha", "beta", "november"].map(|n| dir.path().join(format!("{n}.toml")));
    let mut a = load_or_create(&files[0], "alpha", arch).unwrap();
    let mut b = load_or_create(&files[1], "beta", arch).unwrap();
    let n = load_or_create(&files[2], "november", arch).unwrap();
    let (la, lb, ln) = (scratch().await, scratch().await, scratch().await);
    let nowhere = scratch().await.local_addr().unwrap();
    b.network_id = a.network_id;
    b.key = a.key.clone();
    a.merge(&[
        member(b.machine_id, "beta", lb.local_addr().unwrap()),
        member(n.machine_id, "november-old", nowhere),
    ]);
    b.merge(&[member(a.machine_id, "alpha", la.local_addr().unwrap())]);
    save(&files[0], &a).unwrap();
    save(&files[1], &b).unwrap();
    let [fa, fb, fnov] = files;
    let wait = Duration::from_secs(120);
    let net = Net {
        a: node("alpha", fa, la, wait),
        b: node("beta", fb, lb, wait),
        n: node("november", fnov, ln, wait),
        _dir: dir,
    };
    let (a, b) = (&net.a, &net.b);
    eventually("A and B linked", WAIT, || {
        a.online().contains(&b.id) && b.online().contains(&a.id)
    })
    .await;
    assert!(net.n.state().is_alone());
    net
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listed_member_without_a_link_may_join_again() {
    let Net { a, b, n, _dir } = net_where_a_lists_n().await;
    assert!(!a.online().contains(&n.id));
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (code, request) = ask(&mut nw, &a, &mut aw).await;
    assert_eq!(request.code, code);
    assert!(request.rejoin, "the request doesn't say it is a re-join");
    assert_eq!(request.name, "november");
    // The codes are still compared and approved as for any request.
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );
    eventually("N listed once, by its new name, everywhere", WAIT, || {
        [&a, &b, &n].iter().all(|x| {
            let s = x.state();
            s.members.len() == 3
                && s.members
                    .iter()
                    .any(|m| m.id == n.id && m.name == "november")
        })
    })
    .await;
    assert!(n.state().key == a.state().key, "N's key isn't A's");
    eventually("N linked to A", WAIT, || a.online().contains(&n.id)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_left_may_join_again_and_stays() {
    let Net { a, b, n, _dir } = net(Duration::from_secs(120)).await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    // N joins, then leaves: A and B remember it left.
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );
    eventually("N linked to A and B", WAIT, || {
        let online = n.online();
        online.contains(&a.id) && online.contains(&b.id)
    })
    .await;
    nw.send(ClientMsg::ResetNetwork { request: Some(3) }).await;
    assert_eq!(nw.reply(3).await, Ok(()));
    eventually("A and B drop N", WAIT, || {
        [&a, &b]
            .iter()
            .all(|x| x.state().left.iter().any(|l| l.id == n.id))
    })
    .await;
    // N is alone again, but remembers it was a member (it keeps refusing remote tokens), also
    // in its file.
    assert!(n.state().is_alone());
    assert!(n.state().was_member, "N forgot it was a member");
    let arch = vilicus_build::Arch::current().as_str();
    let kept = load_or_create(&_dir.path().join("november.toml"), "november", arch).unwrap();
    assert!(kept.was_member, "the file forgot it");
    // It asks again, and is let in: listed everywhere, and it stays listed.
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    assert!(!request.rejoin, "A still lists N");
    aw.send(approve(request.id, 4)).await;
    assert_eq!(aw.reply(4).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    assert_eq!(
        nw.progress(is_over).await,
        JoinProgress::Joined { members: 3 }
    );
    let listed = |x: &Node| x.state().members.iter().any(|m| m.id == n.id);
    eventually("A and B list N again", WAIT, || listed(&a) && listed(&b)).await;
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        assert!(listed(&a) && listed(&b), "N was dropped again");
        sleep(Duration::from_millis(20)).await;
    }
    assert!([&a, &b].iter().all(|x| x.state().left.is_empty()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admitted_machine_is_listed_at_its_own_rev() {
    // A machine that left a network bumped its rev past every record of it there, so a
    // member that remembers it left takes its record again only above that rev.
    let Net { a, b, _dir, .. } = net(Duration::from_secs(120)).await;
    let mut aw = Window::of(&a).await;
    let id = Uuid::new_v4();
    let (mut ws, mut sealer, mut opener) = RawJoin::open(a.addr).await;
    let join = PeerMsg::Join {
        machine_id: id,
        name: "returner".into(),
        arch: None,
        addresses: vec![],
        rev: 7,
    };
    send_sealed(&mut ws, &mut sealer, &join.to_json()).await;
    let answer = next_peer(&mut ws, &mut opener, TIMEOUT).await;
    assert!(
        matches!(answer, Some(PeerMsg::Members { .. })),
        "{answer:?}"
    );
    let mut raw = RawJoin { ws, sealer, opener };
    let request = aw.requests(|r| !r.is_empty()).await.remove(0);
    raw.send(&PeerMsg::JoinConfirm).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    let admitted = raw.next(TIMEOUT).await;
    assert!(
        matches!(admitted, Some(PeerMsg::Admitted { .. })),
        "{admitted:?}"
    );
    raw.send(&PeerMsg::JoinAdopted).await;
    let record = |x: &Node| x.state().members.into_iter().find(|m| m.id == id);
    eventually("A and B list it", WAIT, || {
        record(&a).is_some() && record(&b).is_some()
    })
    .await;
    assert_eq!(record(&a).unwrap().rev, 7);
    assert_eq!(record(&b).unwrap().rev, 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listed_member_with_a_live_link_is_refused() {
    let Net { a, b, _dir, .. } = net(Duration::from_secs(120)).await;
    assert!(a.online().contains(&b.id));
    let (mut raw, answer) = RawJoin::ask(a.addr, b.id, "beta").await;
    assert_eq!(answer, refused(ALREADY_MEMBER));
    assert!(raw.closes().await);
    assert!(a.hub.join_requests().is_empty());
}

/// What a chatty member keeps sending.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Chatter {
    /// A message of a type no build knows.
    Unknown,
    /// `members` again: known, but never expected after the first answer.
    Members,
    /// WebSocket pings, no message at all.
    Pings,
}

/// A stand-in member at a scratch address: it takes a join connection, answers `join` with
/// `members` (its name), then keeps sending `chatter` as fast as it can until the connection
/// ends.
async fn chatty_member(chatter: Chatter) -> SocketAddr {
    let listener = scratch().await;
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let Some(Ok(Message::Binary(first))) = ws.next().await else {
                    return;
                };
                let Ok(session) = vilicus_secure::respond(&mut ws, &first, Mode::Join).await else {
                    return;
                };
                let (mut sealer, mut opener) = session.into_halves();
                // Its `join`.
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Binary(frame))) => match opener.open(&frame) {
                            Ok(Some(_)) => break,
                            Ok(None) => {}
                            Err(_) => return,
                        },
                        Some(Ok(_)) => {}
                        _ => return,
                    }
                }
                let members = PeerMsg::Members {
                    members: vec![MemberInfo {
                        id: Uuid::nil(),
                        name: "chatty".into(),
                        arch: None,
                        addresses: vec![],
                        rev: 0,
                    }],
                };
                for frame in sealer.seal(&members.to_json()).unwrap() {
                    if ws.feed(frame).await.is_err() {
                        return;
                    }
                }
                let text = match chatter {
                    Chatter::Unknown => r#"{"type":"chatter","text":"still here"}"#.to_owned(),
                    Chatter::Members | Chatter::Pings => members.to_json(),
                };
                loop {
                    if chatter == Chatter::Pings {
                        if ws.feed(Message::Ping(vec![7; 8].into())).await.is_err() {
                            return;
                        }
                    } else {
                        for frame in sealer.seal(&text).unwrap() {
                            if ws.feed(frame).await.is_err() {
                                return;
                            }
                        }
                    }
                    if ws.flush().await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_keeps_talking_cannot_hold_an_ask_open() {
    // (what the member keeps sending, the ask's time, whether the window cancels, and how the
    // ask ends)
    let cases = [
        (
            Chatter::Unknown,
            Duration::from_secs(1),
            false,
            "no answer in time",
        ),
        (
            Chatter::Members,
            Duration::from_secs(1),
            false,
            "chatty sent something unexpected",
        ),
        (
            Chatter::Unknown,
            Duration::from_secs(120),
            true,
            "cancelled",
        ),
        (
            Chatter::Pings,
            Duration::from_secs(1),
            false,
            "no answer in time",
        ),
        (Chatter::Pings, Duration::from_secs(120), true, "cancelled"),
    ];
    for (chatter, wait, cancel, reason) in cases {
        let dir = tempfile::tempdir().unwrap();
        let n = node(
            "november",
            dir.path().join("november.toml"),
            scratch().await,
            wait,
        );
        let mut nw = Window::of(&n).await;
        let chatty = chatty_member(chatter).await;
        nw.send(ClientMsg::AskToJoin {
            address: chatty.to_string(),
            request: Some(1),
        })
        .await;
        assert_eq!(nw.reply(1).await, Ok(()));
        let asked = Instant::now();
        // The code shows, unless the ask is over so soon that its end is all a window sees.
        let shown = nw.progress(|p| is_code(p) || is_over(p)).await;
        match &shown {
            JoinProgress::Code { to, .. } => assert_eq!(to, "chatty"),
            _ => assert!(
                !cancel,
                "{chatter:?}: over before the code showed: {shown:?}"
            ),
        }
        if cancel {
            nw.send(ClientMsg::CancelJoin).await;
        }
        // Over by its deadline (1 s), or at once, with some room, however much is said.
        let over = match shown {
            over @ JoinProgress::Ended { .. } => Some(ServerMsg::JoinProgress { progress: over }),
            _ => {
                nw.within(
                    Duration::from_secs(10),
                    |m| matches!(m, ServerMsg::JoinProgress { progress } if is_over(progress)),
                )
                .await
            }
        };
        let ended = JoinProgress::Ended {
            reason: reason.into(),
        };
        assert!(
            matches!(&over, Some(ServerMsg::JoinProgress { progress }) if *progress == ended),
            "{chatter:?}, {reason}: still open after {:?}, or ended otherwise: {over:?}",
            asked.elapsed()
        );
        assert!(n.state().is_alone());
    }
}

/// Two machines that never had another member, their files `alpha.toml` and `november.toml`.
async fn two_alone() -> (Node, Node, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let wait = Duration::from_secs(120);
    let file = |name: &str| dir.path().join(format!("{name}.toml"));
    let a = node("alpha", file("alpha"), scratch().await, wait);
    let n = node("november", file("november"), scratch().await, wait);
    (a, n, dir)
}

/// Makes every save of the membership file `name` in `dir` fail: a folder is in its place.
fn block_saves(dir: &tempfile::TempDir, name: &str) {
    let file = dir.path().join(name);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    std::fs::write(file.join("in-the-way"), "").unwrap();
}

/// `was_member` in the membership file `name` in `dir`.
fn was_member_on_disk(dir: &tempfile::TempDir, name: &str) -> bool {
    let arch = vilicus_build::Arch::current().as_str();
    load_or_create(&dir.path().join(name), "unused", arch)
        .unwrap()
        .was_member
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joiner_that_cannot_save_the_network_has_not_joined() {
    let (a, n, dir) = two_alone().await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    let own_network = n.state().network_id;
    block_saves(&dir, "november.toml");
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    match nw.progress(is_over).await {
        JoinProgress::Ended { reason } => {
            assert!(reason.contains("can't save the network"), "{reason}");
        }
        other => panic!("N says it joined, but its file doesn't have the network: {other:?}"),
    }
    assert!(n.state().is_alone());
    assert_eq!(n.state().network_id, own_network);
    // A hears it at once, and doesn't list it.
    eventually("the request over on A", Duration::from_secs(5), || {
        a.hub.join_requests().is_empty()
    })
    .await;
    assert!(a.state().is_alone(), "A added it anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_cannot_save_lets_no_machine_in() {
    let (a, n, dir) = two_alone().await;
    let (mut nw, mut aw) = (Window::of(&n).await, Window::of(&a).await);
    let (_, request) = ask(&mut nw, &a, &mut aw).await;
    block_saves(&dir, "alpha.toml");
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    nw.send(ClientMsg::ConfirmJoin).await;
    match nw.progress(is_over).await {
        JoinProgress::Ended { reason } => {
            assert!(reason.contains("can't save"), "{reason}");
        }
        other => panic!("A let N in, but its file doesn't say it had a member: {other:?}"),
    }
    assert!(n.state().is_alone());
    assert!(a.state().is_alone());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_file_says_was_member_before_the_key_goes_out() {
    let (a, _n, dir) = two_alone().await;
    let mut aw = Window::of(&a).await;
    let (mut raw, _) = RawJoin::ask(a.addr, Uuid::new_v4(), "fickle").await;
    let request = aw.requests(|r| !r.is_empty()).await.remove(0);
    raw.send(&PeerMsg::JoinConfirm).await;
    aw.send(approve(request.id, 2)).await;
    assert_eq!(aw.reply(2).await, Ok(()));
    let admitted = raw.next(TIMEOUT).await;
    assert!(
        matches!(admitted, Some(PeerMsg::Admitted { .. })),
        "{admitted:?}"
    );
    assert!(
        was_member_on_disk(&dir, "alpha.toml"),
        "the key is out, and a restart now would take tokens from other computers again"
    );
    // It gives up instead: this machine still never had another member.
    raw.send(&PeerMsg::JoinCancel).await;
    eventually("the request over on A", WAIT, || {
        a.hub.join_requests().is_empty()
    })
    .await;
    assert!(!a.state().was_member);
    assert!(!was_member_on_disk(&dir, "alpha.toml"));
}
