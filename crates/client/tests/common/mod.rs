//! In-process helpers on random ports, a network path the tests can cut, and a client whose
//! wake-ups the tests wait on.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::watch,
    task::JoinHandle,
};
use vilicus_client::{
    Client, ClientOptions, ConnState, MachineConfig, MachineState, MemberInfo, NetworkKey, Uuid,
};
use vilicus_helper::{
    Hub, HubConfig, links,
    network::{DiscoveryConfig, NetworkConfig, load_or_create, save},
    serve,
    shell::default_shell,
};

pub const TOKEN: &str = "test-token-0123456789abcdef";
pub const TIMEOUT: Duration = Duration::from_secs(30);

pub fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// An in-process helper on its own runtime. Ends its sessions when dropped, so no shell is
/// left behind.
pub struct Helper {
    pub rt: Runtime,
    pub addr: SocketAddr,
    pub hub: Arc<Hub>,
}

impl Helper {
    pub fn start() -> Helper {
        Helper::start_at("127.0.0.1:0".parse().unwrap())
    }

    pub fn start_at(addr: SocketAddr) -> Helper {
        Helper::start_with(addr, HubConfig::default())
    }

    /// With `cfg`; the token, the shell (when empty) and the hostname (when empty) are the
    /// tests' own.
    pub fn start_with(addr: SocketAddr, cfg: HubConfig) -> Helper {
        let rt = runtime();
        let listener = rt.block_on(TcpListener::bind(addr)).unwrap();
        Helper::serve(rt, listener, cfg)
    }

    /// A helper named `name` on a scratch loopback port with a network kept in `file` (made if
    /// missing, so tests can prepare one). Its own addresses are `own`, or its listen address;
    /// it looks for machines as `discovery` says (`None`: it doesn't). Its links don't run
    /// (see [`Helper::link`]).
    pub fn start_network(
        name: &str,
        file: &std::path::Path,
        own: Option<Vec<String>>,
        discovery: Option<DiscoveryConfig>,
    ) -> Helper {
        let rt = runtime();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let network = NetworkConfig {
            discovery,
            addresses: Some(own.unwrap_or_else(|| vec![addr.to_string()])),
            link_retry: (Duration::from_millis(200), Duration::from_secs(2)),
            ..NetworkConfig::new(file.to_owned(), addr.port())
        };
        let cfg = HubConfig {
            hostname: name.into(),
            network: Some(network),
            ..Default::default()
        };
        Helper::serve(rt, listener, cfg)
    }

    fn serve(rt: Runtime, listener: TcpListener, cfg: HubConfig) -> Helper {
        let addr = listener.local_addr().unwrap();
        let hub = Hub::new(HubConfig {
            token: TOKEN.into(),
            hostname: if cfg.hostname.is_empty() {
                "test-host".into()
            } else {
                cfg.hostname.clone()
            },
            shell: if cfg.shell.is_empty() {
                default_shell()
            } else {
                cfg.shell.clone()
            },
            ..cfg
        });
        rt.spawn(serve(listener, hub.clone()));
        Helper { rt, addr, hub }
    }

    /// The network key, as this machine's own windows get it.
    pub fn key(&self) -> NetworkKey {
        let info = self
            .hub
            .network_info(true)
            .expect("the helper has a network");
        NetworkKey::from_hex(info.key.as_deref().expect("the key")).expect("a valid key")
    }

    /// This machine's id in its network.
    pub fn machine_id(&self) -> Uuid {
        self.hub.network_info(false).expect("a network").machine_id
    }

    /// The members its background part is linked to now (itself included).
    pub fn online(&self) -> Vec<Uuid> {
        self.hub.network_info(false).expect("a network").online
    }

    /// Starts its links to the other members, as a real background part does.
    pub fn link(&self) -> JoinHandle<()> {
        let _runtime = self.rt.enter();
        links::spawn(self.hub.clone())
    }
}

/// Membership files in `dir` for `names`, one per machine, all of one network (the first's id
/// and key); each lists only itself so far. The files and the machine ids, in order.
pub fn one_network(dir: &std::path::Path, names: &[&str]) -> Vec<(PathBuf, Uuid)> {
    let arch = vilicus_build::Arch::current().as_str();
    let mut first: Option<(Uuid, NetworkKey)> = None;
    let mut out = Vec::new();
    for name in names {
        let file = dir.join(format!("{name}.toml"));
        let mut state = load_or_create(&file, name, arch).unwrap();
        match &first {
            Some((network_id, key)) => {
                state.network_id = *network_id;
                state.key = key.clone();
                save(&file, &state).unwrap();
            }
            None => first = Some((state.network_id, state.key.clone())),
        }
        out.push((file, state.machine_id));
    }
    out
}

/// Writes into `owner`'s file (its machine is named `owner_name`) that member `id`, named
/// `name`, was seen at `addresses` (newest first).
pub fn knows(owner: &std::path::Path, owner_name: &str, id: Uuid, name: &str, addresses: &[&str]) {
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

/// A loopback address nothing listens on.
pub fn dead() -> String {
    free_addr().to_string()
}

/// A loopback listener that takes connections and never answers (it never accepts them: the
/// system completes the TCP handshake, then nothing comes), like an address that reaches a
/// machine that hangs. Silent while the returned listener lives.
pub fn silent() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

/// Waits until `check` holds, polling; fails the test after `within`.
pub fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Sessions outlive the hub.
        self.hub.end_all();
    }
}

/// An address nothing listens on (until a test binds it).
pub fn free_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// The state of a [`Proxy`]'s network path.
#[derive(Clone, Copy, PartialEq)]
pub enum Path {
    Up,
    /// Open connections are cut; new ones are dropped right after accepting them.
    Down,
    /// Open connections stay open but nothing gets through in either direction, like a peer
    /// that went to sleep; new ones are dropped right after accepting them.
    Stalled,
}

/// A TCP relay to `target` that a test can cut, stall and restore, like a network path.
pub struct Proxy {
    pub addr: SocketAddr,
    path: watch::Sender<Path>,
}

impl Proxy {
    pub fn start(rt: &Runtime, target: SocketAddr) -> Proxy {
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let (path, rx) = watch::channel(Path::Up);
        rt.spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    continue;
                };
                if *rx.borrow() != Path::Up {
                    continue;
                }
                let mut rx = rx.clone();
                tokio::spawn(async move {
                    let Ok(mut outbound) = TcpStream::connect(target).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => return,
                        _ = rx.wait_for(|path| *path != Path::Up) => {}
                    }
                    // Stalled: the sockets stay open, unread, until the path goes down.
                    if *rx.borrow() == Path::Stalled {
                        let _ = rx.wait_for(|path| *path == Path::Down).await;
                    }
                    drop((inbound, outbound));
                });
            }
        });
        Proxy { addr, path }
    }

    pub fn set(&self, path: Path) {
        self.path.send_replace(path);
    }
}

/// Counts the client's wake-ups.
#[derive(Default)]
pub struct Wakes {
    pub count: Mutex<u64>,
    pub changed: Condvar,
}

pub struct TestClient {
    pub client: Client,
    pub wakes: Arc<Wakes>,
}

impl TestClient {
    /// A client for one machine (`Client::new`: it never sends builds).
    pub fn new(name: &str, addr: SocketAddr, token: &str) -> TestClient {
        let wakes = Arc::new(Wakes::default());
        let client = Client::new(vec![machine(name, addr, token)], wake(&wakes));
        TestClient { client, wakes }
    }

    /// A client for `machines` (`Client::new`: it never sends builds).
    pub fn machines(machines: Vec<MachineConfig>) -> TestClient {
        let wakes = Arc::new(Wakes::default());
        let client = Client::new(machines, wake(&wakes));
        TestClient { client, wakes }
    }

    /// A client for `machines` with `options`.
    pub fn with_options(machines: Vec<MachineConfig>, options: ClientOptions) -> TestClient {
        let wakes = Arc::new(Wakes::default());
        let client = Client::new_with(machines, wake(&wakes), options);
        TestClient { client, wakes }
    }

    /// The number of wake-ups so far.
    pub fn wake_count(&self) -> u64 {
        *self.wakes.count.lock().unwrap()
    }
}

pub fn machine(name: &str, addr: SocketAddr, token: &str) -> MachineConfig {
    MachineConfig {
        name: name.into(),
        address: addr.to_string(),
        token: token.into(),
        ..Default::default()
    }
}

/// A member of a network, reached with `key` (and no token) at `addresses` (the first first),
/// where machine `id` must answer.
pub fn member(name: &str, key: &NetworkKey, id: Uuid, addresses: &[&str]) -> MachineConfig {
    let (first, rest) = addresses.split_first().expect("an address");
    MachineConfig {
        name: name.into(),
        address: first.to_string(),
        token: String::new(),
        key: Some(key.clone()),
        addresses: rest.iter().map(|a| a.to_string()).collect(),
        id: Some(id),
        relay: None,
    }
}

fn wake(wakes: &Arc<Wakes>) -> Arc<dyn Fn() + Send + Sync> {
    let w = wakes.clone();
    Arc::new(move || {
        *w.count.lock().unwrap() += 1;
        w.changed.notify_all();
    })
}

/// Waits until `pred` holds for machine `m`. Checks again only after each wake-up, so it also
/// fails when the client changes the state without calling `wake`.
pub fn wait_for(
    c: &TestClient,
    m: usize,
    mut pred: impl FnMut(&MachineState) -> bool,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let seen = *c.wakes.count.lock().unwrap();
        if pred(&c.client.lock(m)) {
            return;
        }
        let count = c.wakes.count.lock().unwrap();
        let left = deadline.saturating_duration_since(Instant::now());
        let (_count, waited) = c
            .wakes
            .changed
            .wait_timeout_while(count, left, |n| *n == seen)
            .unwrap();
        if waited.timed_out() {
            let s = c.client.lock(m);
            let screens: Vec<_> = s.screens.keys().map(|id| (id, rows(&s, *id))).collect();
            panic!(
                "timed out; conn: {:?}, sessions: {:?}, last_error: {:?}, spawned: {:?}, \
                 screens: {screens:?}, helper: {:?}, update: {:?}, machine_id: {:?}, via: {:?}, \
                 join: {:?}, join_requests: {:?}, outcomes: {:?}",
                s.conn,
                s.sessions,
                s.last_error,
                s.spawned,
                s.helper,
                s.update,
                s.machine_id,
                s.via,
                s.join,
                s.join_requests,
                s.outcomes
            );
        }
    }
}

pub fn connected(s: &MachineState) -> bool {
    matches!(s.conn, ConnState::Connected { .. })
}

pub fn offline(s: &MachineState) -> bool {
    matches!(s.conn, ConnState::Offline { .. })
}

/// The rows of session `id`'s screen, trimmed; empty when there is no screen.
pub fn rows(s: &MachineState, id: vilicus_client::Uuid) -> Vec<String> {
    s.screens.get(&id).map_or_else(Vec::new, |screen| {
        screen
            .vt()
            .contents()
            .lines()
            .map(|row| row.trim().to_owned())
            .collect()
    })
}
