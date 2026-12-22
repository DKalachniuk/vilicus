//! Relaying over links: a window asks its own background part (over loopback, with its token)
//! to relay it to a member it can't reach, and the background parts carry the window's
//! end-to-end secure connection over the links that exist, at most two of them, fairly. Several
//! in-process background parts on scratch loopback ports and scratch files; "dead" addresses are
//! closed loopback ports.

#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use common::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use vilicus_helper::{
    HubConfig, links,
    network::{NetworkConfig, NetworkState, load_or_create, save},
    serve,
    shell::default_shell,
};
use vilicus_protocol::{ClientMsg, FEATURE_NETWORK, MemberInfo, PROTOCOL_VERSION, ServerMsg, Uuid};

/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);

/// One background part under test.
struct Node {
    hub: TestHub,
    id: Uuid,
    /// Where it listens.
    addr: String,
    links: Option<JoinHandle<()>>,
}

impl Node {
    /// Starts its links: outgoing attempts and the own-address poll.
    fn link(&mut self) {
        self.links = Some(links::spawn(Arc::clone(&self.hub)));
    }

    fn online(&self) -> Vec<Uuid> {
        self.hub.network_info(false).unwrap().online
    }
}

/// Membership files in `dir` for `names`, one per machine, all of one network (the first's id
/// and key); each lists only itself so far. The files and the machine ids, in order.
fn network(dir: &Path, names: &[&str]) -> Vec<(PathBuf, Uuid)> {
    let arch = vilicus_build::Arch::current().as_str();
    let mut first: Option<NetworkState> = None;
    let mut out = Vec::new();
    for name in names {
        let file = dir.join(format!("{name}.toml"));
        let mut state = load_or_create(&file, name, arch).unwrap();
        match &first {
            Some(first) => {
                state.network_id = first.network_id;
                state.key = first.key.clone();
                save(&file, &state).unwrap();
            }
            None => first = Some(state.clone()),
        }
        out.push((file, state.machine_id));
    }
    out
}

/// Writes into `owner`'s file (its machine is named `owner_name`) that member `id`, named
/// `name`, was seen at `addresses` (newest first).
fn knows(owner: &Path, owner_name: &str, id: Uuid, name: &str, addresses: &[&str]) {
    let arch = vilicus_build::Arch::current().as_str();
    let mut state = load_or_create(owner, owner_name, arch).unwrap();
    state.merge_at(
        &[MemberInfo {
            id,
            name: name.into(),
            arch: None,
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            rev: 1,
        }],
        1,
    );
    save(owner, &state).unwrap();
}

/// A listener on a scratch loopback port.
async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

/// A loopback address nothing listens on.
fn dead() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

/// Starts the background part `name` on `listener`, its membership in `file`, its own
/// addresses forced to `own` (what it tells others). Its links don't run yet (`Node::link`).
async fn start(name: &str, file: &Path, listener: TcpListener, own: &[&str]) -> Node {
    let addr = listener.local_addr().unwrap();
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: None,
            addresses: Some(own.iter().map(|a| a.to_string()).collect()),
            ..NetworkConfig::new(file.to_owned(), addr.port())
        }),
        ..Default::default()
    });
    tokio::spawn(serve(listener, Arc::clone(&hub)));
    let id = hub.test_network_state().unwrap().machine_id;
    Node {
        hub,
        id,
        addr: addr.to_string(),
        links: None,
    }
}

/// Waits until `check` holds, failing the test after `within`.
async fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// A TCP relay from a scratch loopback address to `target`. Stalling it cuts every connection
/// through it the way a laptop going to sleep does: the target's side is closed, the other side
/// stays open and is never answered again.
struct Proxy {
    addr: String,
    stall: watch::Sender<bool>,
}

async fn proxy(target: String) -> Proxy {
    let (listener, addr) = listener().await;
    let (stall, stalled) = watch::channel(false);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let target = target.clone();
            let mut stalled = stalled.clone();
            tokio::spawn(async move {
                let Ok(mut server) = TcpStream::connect(&target).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => return,
                    _ = stalled.wait_for(|stall| *stall) => {}
                }
                drop(server);
                let _held = client;
                std::future::pending::<()>().await;
            });
        }
    });
    Proxy { addr, stall }
}

/// Home (H) and the laptop (L), one network. H can't reach L (its record of L has only a dead
/// address), so the only link is the one L starts into H, at `l_to_h` (H's address, unless a
/// test puts something in between).
async fn home_and_laptop(dir: &Path, l_to_h: Option<&str>) -> (Node, Node) {
    let files = network(dir, &["home", "laptop"]);
    let (h_id, l_id) = (files[0].1, files[1].1);
    let ((lh, ah), (ll, _)) = (listener().await, listener().await);
    let l_dead = dead();
    knows(&files[0].0, "home", l_id, "laptop", &[&l_dead]);
    knows(
        &files[1].0,
        "laptop",
        h_id,
        "home",
        &[l_to_h.unwrap_or(&ah)],
    );
    let mut h = start("home", &files[0].0, lh, &[&ah]).await;
    let mut l = start("laptop", &files[1].0, ll, &[&l_dead]).await;
    h.link();
    l.link();
    eventually("L linked into H", WAIT, || {
        h.online().contains(&l.id) && l.online().contains(&h.id)
    })
    .await;
    assert!(
        h.hub.test_links().iter().all(|(_, by)| *by == l.id),
        "H started a link to L: {:?}",
        h.hub.test_links()
    );
    (h, l)
}

fn sock(addr: &str) -> std::net::SocketAddr {
    addr.parse().unwrap()
}

/// The machine id a window's `auth_ok` names.
fn machine_id(ws: &SecureWs) -> Option<Uuid> {
    match &ws.auth_ok {
        Some(ServerMsg::AuthOk { machine_id, .. }) => *machine_id,
        _ => None,
    }
}

/// Reads messages into `view` until a row of session `id`'s screen satisfies `pred`; false
/// when that takes longer than `within`, or the stream ends.
async fn secure_watch_until(
    ws: &mut SecureWs,
    view: &mut View,
    id: Uuid,
    mut pred: impl FnMut(&str) -> bool,
    within: Duration,
) -> bool {
    let deadline = Instant::now() + within;
    while !view.rows().iter().any(|row| pred(row)) {
        match ws
            .next(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            Next::Msg(msg) => view.apply(id, &msg),
            Next::Ended | Next::TimedOut => return false,
        }
    }
    true
}

/// Lists the sessions through `ws` and checks they are `node`'s; spawns one there that prints
/// `marker`, and checks its output arrives.
async fn works_on(ws: &mut SecureWs, node: &Node, marker: &str) {
    ws.send(ClientMsg::List).await;
    let listed = ws
        .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), WAIT)
        .await;
    let Some(ServerMsg::Sessions { sessions }) = listed else {
        panic!("no session list: {listed:?}");
    };
    assert_eq!(sessions, node.hub.list(), "not the target's sessions");
    let session = ws.spawn(&format!("Write-Output {marker}")).await;
    assert!(
        node.hub.list().iter().any(|s| s.id == session.id),
        "the session didn't start on the target"
    );
    ws.attach_until(session.id, |row| row == marker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_and_relayed_member_connections_answer_pings() {
    let dir = tempfile::tempdir().unwrap();
    let (home, laptop) = home_and_laptop(dir.path(), None).await;
    let key = hub_key(&home.hub);
    let direct = connect_secure(sock(&laptop.addr), &key, &[]).await;
    let relayed = connect_relayed(sock(&home.addr), laptop.id, &key, &[]).await;

    async fn round_trip(conn: SecureWs, route: &'static [u8]) {
        let mut ws = conn.into_socket();
        ws.send(Message::Ping(route.into())).await.unwrap();
        loop {
            match ws.next().await.expect("member connection ended").unwrap() {
                Message::Pong(payload) if payload.as_ref() == route => return,
                Message::Close(frame) => panic!("member closed before pong: {frame:?}"),
                _ => {}
            }
        }
    }

    timeout(WAIT, async {
        tokio::join!(round_trip(direct, b"direct"), round_trip(relayed, b"relay"));
    })
    .await
    .expect("both routes should answer their own ping");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_reaches_a_member_over_the_members_own_link() {
    let dir = tempfile::tempdir().unwrap();
    let (h, l) = home_and_laptop(dir.path(), None).await;
    let key = hub_key(&h.hub);
    // A window on H, over loopback with H's token, relayed to L.
    let mut ws = connect_relayed(sock(&h.addr), l.id, &key, &[FEATURE_NETWORK]).await;
    assert_eq!(machine_id(&ws), Some(l.id), "{:?}", ws.auth_ok);
    works_on(&mut ws, &l, "relayed-to-laptop").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_route_of_two_links() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["home", "laptop", "office"]);
    let (h_id, l_id, o_id) = (files[0].1, files[1].1, files[2].1);
    let ((lh, ah), (ll, al), (lo, _)) = (listener().await, listener().await, listener().await);
    // The laptop links into home; the office computer links to the laptop; home and the office
    // computer never reach each other.
    let (l_dead, o_dead) = (dead(), dead());
    knows(&files[0].0, "home", l_id, "laptop", &[&l_dead]);
    knows(&files[0].0, "home", o_id, "office", &[&o_dead]);
    knows(&files[1].0, "laptop", h_id, "home", &[&ah]);
    knows(&files[1].0, "laptop", o_id, "office", &[&o_dead]);
    knows(&files[2].0, "office", l_id, "laptop", &[&al]);
    knows(&files[2].0, "office", h_id, "home", &[&dead()]);
    let mut h = start("home", &files[0].0, lh, &[&ah]).await;
    let mut l = start("laptop", &files[1].0, ll, &[&al]).await;
    let mut o = start("office", &files[2].0, lo, &[&o_dead]).await;
    h.link();
    l.link();
    o.link();
    eventually(
        "O–L and L–H linked, and H knows L's links",
        WAIT,
        || {
            l.online().contains(&h_id)
                && l.online().contains(&o_id)
                && h.hub.links_of(l_id).contains(&o_id)
        },
    )
    .await;
    assert!(!h.online().contains(&o_id), "H and O linked after all");
    let key = hub_key(&h.hub);
    let mut ws = connect_relayed(sock(&h.addr), o_id, &key, &[FEATURE_NETWORK]).await;
    assert_eq!(machine_id(&ws), Some(o_id), "{:?}", ws.auth_ok);
    works_on(&mut ws, &o, "relayed-to-office").await;
}

/// Less send credit than this left on a relayed stream, unchanged for a second, is a stalled
/// stream: nothing it sent was acked meanwhile (a flowing one gets its credit back at once).
const STALLED: u64 = 64 * 1024;

/// The credit of a stream of `node` that is stalled (see `STALLED`), if one is.
async fn stalled_credit(node: &Node) -> Option<u64> {
    let before = node.hub.test_stream_credits();
    if before.iter().all(|c| *c >= STALLED) {
        return None;
    }
    sleep(Duration::from_secs(1)).await;
    let after = node.hub.test_stream_credits();
    before
        .into_iter()
        .find(|c| *c < STALLED && after.contains(c))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_stream_does_not_block_another() {
    let dir = tempfile::tempdir().unwrap();
    let (h, l) = home_and_laptop(dir.path(), None).await;
    let key = hub_key(&h.hub);
    // Two relayed connections over the one link, each with a session of its own.
    let mut stalled = connect_relayed(sock(&h.addr), l.id, &key, &[]).await;
    let mut lively = connect_relayed(sock(&h.addr), l.id, &key, &[]).await;
    let heavy = stalled.spawn("").await;
    stalled.attach_until(heavy.id, is_prompt).await;
    let light = lively.spawn("").await;
    let mut view = lively.attach_until(light.id, is_prompt).await;
    assert!(
        l.hub
            .test_stream_credits()
            .iter()
            .all(|credit| *credit >= STALLED),
        "a stream is stalled before the test: {:?}",
        l.hub.test_stream_credits()
    );

    // Heavy output on one session whose window stops reading: once the window's connection
    // and the stream's credit are full, the laptop's side of that stream is out of credit and
    // stays so (more output, if that takes more).
    let deadline = Instant::now() + Duration::from_secs(120);
    let credit = 'stalled: loop {
        stalled
            .send(ClientMsg::Input {
                id: heavy.id,
                data: b"1..20000\r".to_vec(),
            })
            .await;
        let round = Instant::now() + Duration::from_secs(10);
        while Instant::now() < round {
            if let Some(credit) = stalled_credit(&l).await {
                break 'stalled credit;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert!(Instant::now() < deadline, "the stream never stalled");
    };

    // The other connection on the same link keeps working: each line typed shows within 2 s.
    for n in 1..=5 {
        let marker = format!("lively-{n}");
        lively
            .send(ClientMsg::Input {
                id: light.id,
                data: format!("Write-Output {marker}\r").into_bytes(),
            })
            .await;
        assert!(
            secure_watch_until(
                &mut lively,
                &mut view,
                light.id,
                |row| row == marker,
                Duration::from_secs(2)
            )
            .await,
            "{marker} didn't arrive within 2 s; rows: {:?}",
            view.rows()
        );
    }
    // It was stalled all along: not a byte of it acked meanwhile.
    assert!(
        l.hub.test_stream_credits().contains(&credit),
        "the stalled stream moved: {credit} then {:?}",
        l.hub.test_stream_credits()
    );
    drop(stalled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_needs_loopback_and_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let (h, l) = home_and_laptop(dir.path(), None).await;
    // A wrong token: refused before any route is tried, and closed.
    let mut ws = open(sock(&h.addr)).await;
    send(
        &mut ws,
        ClientMsg::Relay {
            to: l.id,
            token: "not-the-token".into(),
        },
    )
    .await;
    match next(&mut ws, WAIT).await {
        Next::Msg(ServerMsg::RelayFailed { reason }) => assert_eq!(reason, "invalid token"),
        other => panic!("expected relay_failed, got {other:?}"),
    }
    assert!(
        ends_within(&mut ws, WAIT).await,
        "the connection stays open"
    );
    // No token at all, likewise.
    assert_eq!(
        relay(sock(&h.addr), l.id, "").await.err().as_deref(),
        Some("invalid token")
    );
    assert!(
        l.hub.test_stream_credits().is_empty(),
        "a refused relay opened a stream"
    );
    // With the token, over loopback, it works.
    assert!(relay(sock(&h.addr), l.id, TOKEN).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_route_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["home", "laptop"]);
    let l_id = files[1].1;
    let (lh, ah) = listener().await;
    // The laptop isn't running: nothing links to it, and nobody lists a link to it.
    knows(&files[0].0, "home", l_id, "laptop", &[&dead()]);
    let mut h = start("home", &files[0].0, lh, &[&ah]).await;
    h.link();
    assert_eq!(
        relay(sock(&ah), l_id, TOKEN).await.err().as_deref(),
        Some("no route to laptop")
    );
    // A machine that isn't a member.
    let stranger = Uuid::new_v4();
    let refused = relay(sock(&ah), stranger, TOKEN).await;
    assert!(refused.is_err(), "relayed to a stranger");
    // The connection is closed after `relay_failed`.
    let mut ws = open(sock(&ah)).await;
    send(
        &mut ws,
        ClientMsg::Relay {
            to: l_id,
            token: TOKEN.into(),
        },
    )
    .await;
    assert!(matches!(
        next(&mut ws, WAIT).await,
        Next::Msg(ServerMsg::RelayFailed { .. })
    ));
    assert!(
        ends_within(&mut ws, WAIT).await,
        "the connection stays open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_connection_ends_when_its_link_does() {
    let dir = tempfile::tempdir().unwrap();
    // The laptop's link into home goes through a proxy that can cut it.
    let (lh, ah) = listener().await;
    let cut = proxy(ah.clone()).await;
    let files = network(dir.path(), &["home", "laptop"]);
    let (h_id, l_id) = (files[0].1, files[1].1);
    let (ll, _) = listener().await;
    let l_dead = dead();
    knows(&files[0].0, "home", l_id, "laptop", &[&l_dead]);
    knows(&files[1].0, "laptop", h_id, "home", &[&cut.addr]);
    let mut h = start("home", &files[0].0, lh, &[&ah]).await;
    let mut l = start("laptop", &files[1].0, ll, &[&l_dead]).await;
    h.link();
    l.link();
    eventually("L linked into H", WAIT, || h.online().contains(&l_id)).await;
    let key = hub_key(&h.hub);
    let mut ws = connect_relayed(sock(&h.addr), l_id, &key, &[]).await;
    ws.send(ClientMsg::List).await;
    assert!(
        ws.recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), WAIT)
            .await
            .is_some()
    );
    // The link goes away under it (home's side closes).
    cut.stall.send_replace(true);
    assert!(
        ws.ends_within(Duration::from_secs(5)).await,
        "the relayed connection outlived its link"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_peer_cannot_use_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let (h, l) = home_and_laptop(dir.path(), None).await;
    // A token login as the stream's first message (the relay carries Binary messages only):
    // the laptop answers `auth_failed` and closes, though the token is right.
    let mut ws = relay(sock(&h.addr), l.id, TOKEN).await.unwrap();
    let login = auth(TOKEN, PROTOCOL_VERSION).to_json();
    ws.send(Message::binary(login.into_bytes())).await.unwrap();
    let answer = timeout(WAIT, ws.next()).await.expect("an answer");
    match answer {
        Some(Ok(Message::Binary(data))) => {
            let text = String::from_utf8(data.to_vec()).unwrap();
            assert_eq!(
                ServerMsg::from_json(&text).unwrap(),
                ServerMsg::AuthFailed {
                    reason: "a relayed connection needs the network key".into()
                }
            );
        }
        other => panic!("expected auth_failed, got {other:?}"),
    }
    assert!(
        ends_within(&mut ws, WAIT).await,
        "the connection stays open"
    );
    // A Text message through the relay ends it: it never reaches the laptop.
    let mut ws = relay(sock(&h.addr), l.id, TOKEN).await.unwrap();
    send(&mut ws, auth(TOKEN, PROTOCOL_VERSION)).await;
    let mut got = Vec::new();
    loop {
        match timeout(WAIT, ws.next()).await.expect("the end") {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
            Some(Ok(msg)) => got.push(msg),
        }
    }
    assert!(
        got.iter().all(|m| !m.is_text() && !m.is_binary()),
        "{got:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_connection_with_the_old_key_ends_on_a_reset() {
    let dir = tempfile::tempdir().unwrap();
    let (h, l) = home_and_laptop(dir.path(), None).await;
    let key = hub_key(&h.hub);
    let mut ws = connect_relayed(sock(&h.addr), l.id, &key, &[]).await;
    let mut lw = connect_with_features(sock(&l.addr), TOKEN, &[FEATURE_NETWORK])
        .await
        .0;
    send(&mut lw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    assert!(
        recv_until(&mut lw, |m| matches!(m, ServerMsg::Ok { request: 1 }), WAIT)
            .await
            .is_some()
    );
    assert!(
        ws.ends_within(WAIT).await,
        "the relayed connection with the old key stays open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_connection_ends_when_its_links_task_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["home", "laptop"]);
    let (h_id, l_id) = (files[0].1, files[1].1);
    let ((lh, ah), (ll, al)) = (listener().await, listener().await);
    // Home starts the link, so it runs inside home's attempt loop for the laptop.
    knows(&files[0].0, "home", l_id, "laptop", &[&al]);
    knows(&files[1].0, "laptop", h_id, "home", &[&dead()]);
    let mut h = start("home", &files[0].0, lh, &[&ah]).await;
    let _l = start("laptop", &files[1].0, ll, &[&al]).await;
    h.link();
    eventually("H linked to L", WAIT, || h.online().contains(&l_id)).await;
    let key = hub_key(&h.hub);
    let mut ws = connect_relayed(sock(&h.addr), l_id, &key, &[]).await;
    // The loop is aborted with the link in it, as when a member is gone from the list.
    h.links.take().unwrap().abort();
    assert!(
        ws.ends_within(Duration::from_secs(5)).await,
        "the relayed connection outlived its link"
    );
}
