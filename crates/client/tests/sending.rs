#![cfg(windows)]
//! Sending builds: the client against real in-process helpers that take updates. Every "exe"
//! is a fake file in a temp dir; each helper's `on_checked` records what arrived, and nothing
//! is installed.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread::sleep,
    time::Duration,
};

use common::{
    Helper, Path as NetPath, Proxy, TIMEOUT, TOKEN, TestClient, connected, machine, offline,
    wait_for,
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use vilicus_build::{Arch, Build, BuildId, testing::fake_exe};
use vilicus_client::{ClientOptions, MachineConfig, UpdateNote};
use vilicus_helper::{
    HubConfig,
    update::{Checked, UpdateConfig},
};
use vilicus_protocol::{
    ClientMsg, FEATURE_UPDATE, PROTOCOL_VERSION, ServerMsg, UPDATE_PIECE, UpdateStatus,
};
use vilicus_release::{WINDOWS, testing as signing};

/// What every helper runs, unless a test says otherwise.
const RUNNING: &str = "20261125T120000Z-aaaaaaa";
const NEWER: &str = "20261125T130000Z-bbbbbbb";
const OLDER: &str = "20261125T110000Z-ccccccc";

fn pe_machine(arch: Arch) -> u16 {
    match arch {
        Arch::Arm64 => 0xAA64,
        Arch::X64 => 0x8664,
    }
}

/// A fake exe for `arch` stamped `stamp` (`<id>|<0|1>`), padded with `extra` bytes.
fn exe_bytes(arch: Arch, stamp: &str, extra: usize) -> Vec<u8> {
    let mut bytes = fake_exe(pe_machine(arch), Some(stamp));
    bytes.extend((0..extra).map(|i| (i % 251) as u8));
    bytes
}

/// Writes `bytes` as `vilicus.exe` in a new temp dir, with a release manifest signed by the
/// trusted test key next to it: (dir, exe).
fn exe_file(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("vilicus.exe");
    fs::write(&exe, bytes).unwrap();
    sign_files(1, &[&exe]);
    (dir, exe)
}

/// Writes one release manifest, signed with test key `key`, that names every exe in `exes`
/// (as Windows files of the processor type and build their stamps say) into each exe's folder,
/// as `build-release.ps1 -Publish` does for `dist\arm64` and `dist\x64`.
fn sign_files(key: u8, exes: &[&std::path::Path]) {
    let mut build = None;
    let mut files = Vec::new();
    for exe in exes {
        let info = vilicus_build::read_file(exe).unwrap();
        let (Some(arch), Some(stamp)) = (info.arch, info.build) else {
            return;
        };
        build = Some(stamp.id.as_str().to_owned());
        let size = fs::metadata(exe).unwrap().len();
        files.push((arch, size, vilicus_build::sha256_file(exe).unwrap()));
    }
    let rows: Vec<(&str, Arch, u64, &str)> = files
        .iter()
        .map(|(arch, size, sha)| (WINDOWS, *arch, *size, sha.as_str()))
        .collect();
    let text = signing::signed(&signing::key(key), &build.unwrap(), &rows);
    for exe in exes {
        fs::write(exe.with_file_name(vilicus_release::FILE_NAME), &text).unwrap();
    }
}

/// A helper that takes updates, and what its `on_checked` received: (build, the file's bytes).
struct Target {
    helper: Helper,
    arrived: mpsc::Receiver<(String, Vec<u8>)>,
    /// Holds the failed-builds file, and the exe's folder unless the test gave the exe.
    dir: tempfile::TempDir,
}

impl Target {
    /// `hostname` running `build` (published) on `arch`; its exe is `exe`, or `vilicus.exe`
    /// in a temp folder.
    fn start(hostname: &str, build: Option<&str>, arch: Arch, exe: Option<PathBuf>) -> Target {
        let dir = tempfile::tempdir().unwrap();
        let exe = exe.unwrap_or_else(|| dir.path().join("vilicus.exe"));
        let build = build.map(|b| Build {
            id: BuildId::parse(b).expect("valid id"),
            published: true,
        });
        let mut cfg = UpdateConfig::new(exe, build, arch, dir.path().join("failed.toml"));
        cfg.keys = signing::keys(1);
        let (tx, arrived) = mpsc::channel();
        let tx = Mutex::new(tx);
        cfg.on_checked = Some(Arc::new(move |checked: Checked| {
            let bytes = fs::read(&checked.temp).unwrap();
            let _ = tx
                .lock()
                .unwrap()
                .send((checked.build.as_str().to_owned(), bytes));
        }));
        let helper = Helper::start_with(
            "127.0.0.1:0".parse().unwrap(),
            HubConfig {
                hostname: hostname.into(),
                update: Some(cfg),
                ..Default::default()
            },
        );
        Target {
            helper,
            arrived,
            dir,
        }
    }

    /// The usual target: `test-host` running `RUNNING` on this machine's processor type.
    fn usual() -> Target {
        Target::start("test-host", Some(RUNNING), Arch::current(), None)
    }

    fn machine(&self, name: &str) -> MachineConfig {
        machine(name, self.helper.addr, TOKEN)
    }

    /// Fails if anything arrived.
    fn assert_nothing_arrived(&self) {
        if let Ok((build, _)) = self.arrived.try_recv() {
            panic!("build {build} arrived");
        }
    }
}

/// The tests' options: computer name `test-host`, rescans every 200 ms, retries a busy
/// helper after 300 ms.
fn options(own_exe: Option<PathBuf>) -> ClientOptions {
    ClientOptions {
        own_exe,
        computer_name: "test-host".into(),
        rescan: Duration::from_millis(200),
        busy_retry: Duration::from_millis(300),
        publisher_keys: signing::keys(1),
    }
}

fn installing(build: &str) -> UpdateNote {
    UpdateNote::Installing {
        build: build.into(),
    }
}

fn is_installing(note: &UpdateNote) -> bool {
    matches!(note, UpdateNote::Installing { .. })
}

#[test]
fn a_newer_published_build_is_sent_and_checked() {
    let target = Target::usual();
    // Eight pieces.
    let bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 2_000_000);
    let (_own, exe) = exe_file(&bytes);
    let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe)));
    let mut seen = Vec::new();
    wait_for(
        &c,
        0,
        |s| {
            seen.push(s.update.clone());
            is_installing(&s.update)
        },
        TIMEOUT,
    );
    let size = bytes.len() as u64;
    assert!(
        seen.iter().any(|note| matches!(note,
            UpdateNote::Sending { build, sent, size: of }
                if build == NEWER && *of == size && *sent < size)),
        "never seen sending: {seen:?}"
    );
    let (build, arrived) = target.arrived.recv_timeout(TIMEOUT).expect("checked");
    assert_eq!(build, NEWER);
    assert!(arrived == bytes, "the checked file differs from the exe");
    let s = c.client.lock(0);
    assert_eq!(s.update, installing(NEWER));
    assert_eq!(s.helper.build.as_deref(), Some(RUNNING));
    assert!(s.helper.published);
    assert_eq!(s.helper.arch.as_deref(), Some(Arch::current().as_str()));
    let helper_exe = target.dir.path().join("vilicus.exe");
    assert_eq!(s.helper.exe.as_deref(), helper_exe.to_str());
    assert_eq!(s.helper.failed, None);
    assert!(s.features.iter().any(|f| f == FEATURE_UPDATE));
}

#[test]
fn nothing_is_sent_to_a_helper_without_a_build_id() {
    let target = Target::start("test-host", None, Arch::current(), None);
    let (_own, exe) = exe_file(&exe_bytes(Arch::current(), &format!("{NEWER}|1"), 1000));
    let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe)));
    wait_for(&c, 0, connected, TIMEOUT);
    sleep(Duration::from_secs(1));
    target.assert_nothing_arrived();
    let s = c.client.lock(0);
    assert_eq!(s.update, UpdateNote::None);
    assert_eq!(s.helper.build, None);
}

#[test]
fn an_unpublished_or_older_file_is_not_sent() {
    let target = Target::usual();
    for stamp in [
        format!("{NEWER}|0"),
        format!("{OLDER}|1"),
        format!("{RUNNING}|1"),
    ] {
        let (_own, exe) = exe_file(&exe_bytes(Arch::current(), &stamp, 1000));
        let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe)));
        wait_for(&c, 0, connected, TIMEOUT);
        sleep(Duration::from_secs(1));
        target.assert_nothing_arrived();
        assert_eq!(c.client.lock(0).update, UpdateNote::None, "{stamp}");
    }
}

#[test]
fn a_refusal_is_shown_and_not_retried_until_reconnect() {
    // The exe's folder is a file: nothing can be written next to the exe.
    let blocker = tempfile::tempdir().unwrap();
    let file = blocker.path().join("not-a-folder");
    fs::write(&file, b"x").unwrap();
    let target = Target::start(
        "test-host",
        Some(RUNNING),
        Arch::current(),
        Some(file.join("vilicus.exe")),
    );
    // Offered from a `dist\<arch>` folder, so that the other processor type can appear later.
    let own = tempfile::tempdir().unwrap();
    let dist = own.path().join("dist");
    let other_arch = match Arch::current() {
        Arch::Arm64 => Arch::X64,
        Arch::X64 => Arch::Arm64,
    };
    let exe = dist.join(Arch::current().as_str()).join("vilicus.exe");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(
        &exe,
        exe_bytes(Arch::current(), &format!("{NEWER}|1"), 1000),
    )
    .unwrap();
    sign_files(1, &[&exe]);
    let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe.clone())));
    let refused = |s: &vilicus_client::MachineState| matches!(s.update, UpdateNote::Refused { .. });
    wait_for(&c, 0, refused, TIMEOUT);
    let note = c.client.lock(0).update.clone();
    let UpdateNote::Refused { build, reason } = &note else {
        unreachable!()
    };
    assert_eq!(build, NEWER);
    assert!(reason.starts_with("can't write next to"), "{reason}");
    // Every answer of the helper wakes the UI, so another offer would show as a wake-up.
    let wakes = c.wake_count();
    // New offers make the client decide again; the refused build stays refused.
    let sibling = dist.join(other_arch.as_str()).join("vilicus.exe");
    fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    fs::write(&sibling, exe_bytes(other_arch, &format!("{NEWER}|1"), 1000)).unwrap();
    sign_files(1, &[&exe, &sibling]);
    sleep(Duration::from_secs(2));
    assert_eq!(c.client.lock(0).update, note);
    assert_eq!(
        c.wake_count(),
        wakes,
        "offered again on the same connection"
    );
    target.assert_nothing_arrived();

    // A new connection clears the note and decides again.
    target.helper.hub.disconnect_all();
    wait_for(&c, 0, offline, TIMEOUT);
    wait_for(&c, 0, |s| connected(s) && refused(s), TIMEOUT);
    target.assert_nothing_arrived();
}

#[test]
fn a_dropped_transfer_is_sent_again_after_reconnect() {
    let target = Target::usual();
    let proxy = Proxy::start(&target.helper.rt, target.helper.addr);
    // About 32 pieces: far from done when the path stalls.
    let bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 8_000_000);
    let (_own, exe) = exe_file(&bytes);
    let c = TestClient::with_options(
        vec![machine("Laptop", proxy.addr, TOKEN)],
        options(Some(exe)),
    );
    let piece = UPDATE_PIECE as u64;
    wait_for(
        &c,
        0,
        |s| matches!(s.update, UpdateNote::Sending { sent, .. } if sent >= 2 * piece),
        TIMEOUT,
    );
    proxy.set(NetPath::Stalled);
    sleep(Duration::from_millis(300));
    target.assert_nothing_arrived();
    proxy.set(NetPath::Down);
    wait_for(&c, 0, offline, TIMEOUT);
    // The transfer ended with the connection.
    assert_eq!(c.client.lock(0).update, UpdateNote::None);
    proxy.set(NetPath::Up);

    let (build, arrived) = target.arrived.recv_timeout(TIMEOUT).expect("sent again");
    assert_eq!(build, NEWER);
    assert!(arrived == bytes, "the checked file differs from the exe");
    wait_for(&c, 0, |s| is_installing(&s.update), TIMEOUT);
    sleep(Duration::from_millis(500));
    target.assert_nothing_arrived();
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Another sender: logs in to `addr` and offers `bytes` as `build`; returns once the helper
/// said `go`, so the helper's one transfer is taken.
async fn take_the_claim(addr: SocketAddr, build: &str, bytes: &[u8], sha256: String) -> Ws {
    let (mut ws, _) = connect_async(format!("ws://{addr}/")).await.unwrap();
    let send = |msg: ClientMsg| Message::text(msg.to_json());
    ws.send(send(ClientMsg::Auth {
        token: TOKEN.into(),
        protocol: PROTOCOL_VERSION,
        client: "vilicus-tests".into(),
        features: vec![FEATURE_UPDATE.into()],
    }))
    .await
    .unwrap();
    ws.send(send(ClientMsg::UpdateBegin {
        build: build.into(),
        size: bytes.len() as u64,
        sha256: sha256.clone(),
        manifest: Some(signing::signed(
            &signing::key(1),
            build,
            &[(WINDOWS, Arch::current(), bytes.len() as u64, &sha256)],
        )),
    }))
    .await
    .unwrap();
    let go = tokio::time::timeout(TIMEOUT, async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Text(text) = frame
                && let Ok(ServerMsg::Update { status }) = ServerMsg::from_json(text.as_str())
            {
                return Some(status);
            }
        }
        None
    })
    .await;
    assert_eq!(go, Ok(Some(UpdateStatus::Go)));
    ws
}

#[test]
fn busy_is_retried() {
    let target = Target::usual();
    let bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 600_000);
    let (_own, exe) = exe_file(&bytes);
    let sha256 = vilicus_build::sha256_file(&exe).unwrap();
    let other =
        target
            .helper
            .rt
            .block_on(take_the_claim(target.helper.addr, NEWER, &bytes, sha256));

    let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe)));
    wait_for(&c, 0, connected, TIMEOUT);
    // Offered meanwhile, and told the helper is busy.
    sleep(Duration::from_secs(1));
    target.assert_nothing_arrived();
    assert_eq!(c.client.lock(0).update, UpdateNote::None);

    // The other sender goes away: its transfer is discarded and the claim released.
    target.helper.rt.block_on(async move {
        let mut other = other;
        let _ = other.close(None).await;
    });
    let (build, arrived) = target
        .arrived
        .recv_timeout(TIMEOUT)
        .expect("sent after busy");
    assert_eq!(build, NEWER);
    assert!(arrived == bytes, "the checked file differs from the exe");
    wait_for(&c, 0, |s| s.update == installing(NEWER), TIMEOUT);
}

#[test]
fn the_local_helpers_exe_is_offered() {
    // The local helper runs from `dist\arm64`; the x64 build next to it is newer.
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    let local_exe = dist.join("arm64").join("vilicus.exe");
    let x64_exe = dist.join("x64").join("vilicus.exe");
    let x64 = exe_bytes(Arch::X64, &format!("{NEWER}|1"), 600_000);
    for (exe, bytes) in [
        (
            &local_exe,
            exe_bytes(Arch::Arm64, &format!("{RUNNING}|1"), 1000),
        ),
        (&x64_exe, x64.clone()),
    ] {
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(exe, bytes).unwrap();
    }
    sign_files(1, &[&x64_exe]);
    let local = Target::start("test-host", Some(RUNNING), Arch::Arm64, Some(local_exe));
    let other = Target::start("other-host", Some(RUNNING), Arch::X64, None);
    let c = TestClient::with_options(
        vec![local.machine("Here"), other.machine("There")],
        ClientOptions {
            // The hostname matches in any case.
            computer_name: "TEST-HOST".into(),
            ..options(None)
        },
    );
    let (build, arrived) = other.arrived.recv_timeout(TIMEOUT).expect("x64 sent");
    assert_eq!(build, NEWER);
    assert!(arrived == x64, "the checked file differs from the x64 exe");
    wait_for(&c, 1, |s| s.update == installing(NEWER), TIMEOUT);
    local.assert_nothing_arrived();
    assert_eq!(c.client.lock(0).update, UpdateNote::None);
}

#[test]
fn only_a_client_with_options_updates_the_local_helper_from_its_exe() {
    // The build machine: a newer published build landed where the local helper runs from.
    let bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 1000);
    let (_dir, exe) = exe_file(&bytes);
    let target = Target::start("test-host", Some(RUNNING), Arch::current(), Some(exe));

    let plain = TestClient::new("Laptop", target.helper.addr, TOKEN);
    wait_for(&plain, 0, connected, TIMEOUT);
    sleep(Duration::from_secs(1));
    target.assert_nothing_arrived();
    assert_eq!(plain.client.lock(0).update, UpdateNote::None);
    drop(plain);

    let c = TestClient::with_options(vec![target.machine("Laptop")], options(None));
    let (build, arrived) = target.arrived.recv_timeout(TIMEOUT).expect("sent");
    assert_eq!(build, NEWER);
    assert!(arrived == bytes, "the checked file differs from the exe");
    wait_for(&c, 0, |s| s.update == installing(NEWER), TIMEOUT);
}

/// Only a file with a release manifest next to it, signed by a key the window trusts and naming
/// exactly that file, is offered; the helper would refuse anything else.
#[test]
fn a_build_without_a_trusted_signed_manifest_is_not_offered() {
    let target = Target::usual();
    let bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 1000);
    let other_bytes = exe_bytes(Arch::current(), &format!("{NEWER}|1"), 2000);
    // Newer than the helper's build, older than the build a rollback undid.
    let last_good = exe_bytes(Arch::current(), "20261125T125000Z-eeeeeee|1", 1000);
    type Prepare = Box<dyn Fn(&std::path::Path)>;
    let cases: Vec<(&str, Vec<u8>, Prepare)> = vec![
        (
            "no manifest",
            bytes.clone(),
            Box::new(|exe| {
                fs::remove_file(exe.with_file_name(vilicus_release::FILE_NAME)).unwrap()
            }),
        ),
        (
            "signed by an untrusted key",
            bytes.clone(),
            Box::new(|exe| sign_files(2, &[exe])),
        ),
        (
            "the manifest names another file of the same build",
            bytes.clone(),
            Box::new(move |exe| {
                let (_dir, other) = exe_file(&other_bytes);
                fs::copy(
                    other.with_file_name(vilicus_release::FILE_NAME),
                    exe.with_file_name(vilicus_release::FILE_NAME),
                )
                .unwrap();
            }),
        ),
        (
            // A rollback put the last good exe back; the manifest of the failed build stays.
            "the manifest of a newer build left after a rollback",
            last_good,
            Box::new(move |exe| {
                let (_dir, newer) = exe_file(&bytes);
                fs::copy(
                    newer.with_file_name(vilicus_release::FILE_NAME),
                    exe.with_file_name(vilicus_release::FILE_NAME),
                )
                .unwrap();
            }),
        ),
    ];
    for (name, file, prepare) in cases {
        let (_own, exe) = exe_file(&file);
        prepare(&exe);
        let c = TestClient::with_options(vec![target.machine("Laptop")], options(Some(exe)));
        wait_for(&c, 0, connected, TIMEOUT);
        sleep(Duration::from_secs(1));
        target.assert_nothing_arrived();
        assert_eq!(c.client.lock(0).update, UpdateNote::None, "{name}");
    }
}
