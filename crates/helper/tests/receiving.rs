#![cfg(windows)]
//! Receiving an update file: the wire exchange, the checks and the clean-up; and installing it
//! at a quiet moment. Every folder is a temp dir and every "exe" a plain file; the hand-over is
//! a hook (`on_checked` or `on_placed`) that records what it was given.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use common::{Next, TIMEOUT, TOKEN, Ws, connect_with_features, next, send, start_with};
use sha2::{Digest, Sha256};
use vilicus_build::{Arch, Build, BuildId, testing::fake_exe};
use vilicus_helper::{
    Hub, HubConfig,
    update::{Checked, MAX_SIZE, PIECE, Placed, UpdateConfig, record_failed},
};
use vilicus_protocol::{ClientMsg, FEATURE_UPDATE, FailedUpdate, ServerMsg, UpdateStatus};
use vilicus_release::{WINDOWS, testing as signing};

const RUNNING: &str = "20261125T120000Z-aaaaaaa";
const NEWER: &str = "20261125T130000Z-bbbbbbb";
const OLDER: &str = "20261125T110000Z-ccccccc";

fn id(text: &str) -> BuildId {
    BuildId::parse(text).expect("valid id")
}

fn machine(arch: Arch) -> u16 {
    match arch {
        Arch::Arm64 => 0xAA64,
        Arch::X64 => 0x8664,
    }
}

/// A fake exe of about 600 KB (three pieces) for this machine's processor type.
fn exe_bytes(arch: Arch, stamp: &str) -> Vec<u8> {
    let mut bytes = fake_exe(machine(arch), Some(stamp));
    bytes.extend((0..600_000u32).map(|i| (i % 251) as u8));
    bytes
}

fn good(build: &str) -> Vec<u8> {
    exe_bytes(Arch::current(), &format!("{build}|1"))
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn running(published: bool) -> Option<Build> {
    Some(Build {
        id: id(RUNNING),
        published,
    })
}

/// A setup: a temp dir holding the exe's folder, the failed file and the checked files.
struct Setup {
    dir: tempfile::TempDir,
    checked: mpsc::Receiver<Checked>,
}

impl Setup {
    fn exe(&self) -> PathBuf {
        self.dir.path().join("vilicus.exe")
    }

    /// The update temp files next to the exe.
    fn temp_files(&self) -> Vec<String> {
        temp_files(self.dir.path())
    }
}

fn temp_files(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("vilicus-update-"))
        .collect()
}

/// A config for `exe` whose `on_checked` sends into the returned channel.
fn config(
    exe: PathBuf,
    build: Option<Build>,
    failed_file: PathBuf,
) -> (UpdateConfig, mpsc::Receiver<Checked>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let mut cfg = UpdateConfig::new(exe, build, Arch::current(), failed_file);
    cfg.keys = signing::keys(1);
    cfg.on_checked = Some(Arc::new(move |checked| {
        tx.lock().unwrap().send(checked).unwrap();
    }));
    (cfg, rx)
}

async fn start(setup_build: Option<Build>) -> (SocketAddr, common::TestHub, Setup) {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, checked) = config(
        dir.path().join("vilicus.exe"),
        setup_build,
        dir.path().join("failed.toml"),
    );
    let setup = Setup { dir, checked };
    let (addr, hub) = start_hub(cfg).await;
    (addr, hub, setup)
}

async fn start_hub(update: UpdateConfig) -> (SocketAddr, common::TestHub) {
    start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: vilicus_helper::shell::default_shell(),
        update: Some(update),
        ..Default::default()
    })
    .await
}

async fn connect(addr: SocketAddr) -> Ws {
    let (ws, features) = connect_with_features(addr, TOKEN, &["projects", FEATURE_UPDATE]).await;
    assert!(features.iter().any(|f| f == FEATURE_UPDATE));
    ws
}

async fn status(ws: &mut Ws) -> UpdateStatus {
    loop {
        match next(ws, TIMEOUT).await {
            Next::Msg(ServerMsg::Update { status }) => return status,
            Next::Msg(ServerMsg::Error { message, .. }) => panic!("error: {message}"),
            Next::Msg(_) => {}
            other => panic!("expected an update status, got {other:?}"),
        }
    }
}

/// A release manifest of build `build` for this machine, signed with the trusted test key.
fn manifest(build: &str, size: u64, sha256: &str) -> Option<String> {
    Some(signing::signed(
        &signing::key(1),
        build,
        &[(WINDOWS, Arch::current(), size, sha256)],
    ))
}

fn begin(build: &str, bytes: &[u8]) -> ClientMsg {
    ClientMsg::UpdateBegin {
        build: build.into(),
        size: bytes.len() as u64,
        sha256: sha(bytes),
        manifest: manifest(build, bytes.len() as u64, &sha(bytes)),
    }
}

async fn begin_and_status(ws: &mut Ws, msg: ClientMsg) -> UpdateStatus {
    send(ws, msg).await;
    status(ws).await
}

/// Sends every piece; returns the answers.
async fn send_pieces(ws: &mut Ws, bytes: &[u8]) -> Vec<UpdateStatus> {
    let mut answers = Vec::new();
    for (i, piece) in bytes.chunks(PIECE).enumerate() {
        send(
            ws,
            ClientMsg::UpdatePiece {
                offset: (i * PIECE) as u64,
                data: piece.to_vec(),
            },
        )
        .await;
        answers.push(status(ws).await);
    }
    answers
}

fn refused(reason: &str) -> UpdateStatus {
    UpdateStatus::Refused {
        reason: reason.into(),
    }
}

fn is_broken(s: &UpdateStatus) -> bool {
    matches!(s, UpdateStatus::Broken { .. })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_ok_announces_update_and_the_build() {
    let (addr, _hub, setup) = start(running(true)).await;
    let mut ws = common::open(addr).await;
    send(
        &mut ws,
        ClientMsg::Auth {
            token: TOKEN.into(),
            protocol: 1,
            client: "tests".into(),
            features: vec![],
        },
    )
    .await;
    let Next::Msg(ServerMsg::AuthOk {
        features,
        build,
        published,
        arch,
        exe,
        failed_update,
        ..
    }) = next(&mut ws, TIMEOUT).await
    else {
        panic!("expected auth_ok");
    };
    assert!(features.iter().any(|f| f == FEATURE_UPDATE));
    assert!(features.iter().any(|f| f == "projects"));
    assert_eq!(build.as_deref(), Some(RUNNING));
    assert!(published);
    assert_eq!(arch.as_deref(), Some(Arch::current().as_str()));
    assert_eq!(exe.as_deref(), Some(setup.exe().to_str().unwrap()));
    assert_eq!(failed_update, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_update_config_nothing_is_announced() {
    let (addr, _hub) = start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        ..Default::default()
    })
    .await;
    let (mut ws, features) = connect_with_features(addr, TOKEN, &[FEATURE_UPDATE]).await;
    assert!(!features.iter().any(|f| f == FEATURE_UPDATE));
    let bytes = good(NEWER);
    send(&mut ws, begin(NEWER, &bytes)).await;
    let reply = common::recv_until(
        &mut ws,
        |m| matches!(m, ServerMsg::Error { .. } | ServerMsg::Update { .. }),
        TIMEOUT,
    )
    .await;
    assert!(
        matches!(reply, Some(ServerMsg::Error { .. })),
        "got {reply:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_published_file_arrives_checked() {
    let (addr, _hub, setup) = start(running(true)).await;
    let mut ws = connect(addr).await;
    let bytes = good(NEWER);
    assert_eq!(
        begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
    let answers = send_pieces(&mut ws, &bytes).await;
    let (last, acks) = answers.split_last().unwrap();
    assert!(acks.len() >= 2, "several pieces");
    for (i, ack) in acks.iter().enumerate() {
        assert_eq!(
            *ack,
            UpdateStatus::Ack {
                next: ((i + 1) * PIECE) as u64
            }
        );
    }
    assert_eq!(*last, UpdateStatus::Installing);
    let checked = setup.checked.recv_timeout(TIMEOUT).expect("on_checked");
    assert_eq!(checked.build, id(NEWER));
    assert_eq!(fs::read(&checked.temp).unwrap(), bytes);
    assert_eq!(checked.temp.parent(), setup.exe().parent());
    assert_eq!(
        Some(checked.manifest),
        manifest(NEWER, bytes.len() as u64, &sha(&bytes))
    );
    assert!(setup.checked.try_recv().is_err(), "called once");
    // The claim is kept while installing: another sender is told Busy.
    let mut second = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut second, begin(NEWER, &bytes)).await,
        UpdateStatus::Busy
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals() {
    struct Row {
        name: &'static str,
        running: Option<Build>,
        failed: Option<FailedUpdate>,
        build: &'static str,
        size: Option<u64>,
        /// Make `cfg.exe` a path under a regular file.
        unwritable: bool,
        reason: Box<dyn Fn(&Path) -> String>,
    }
    let short = |t: &str| id(t).short();
    let rows = vec![
        Row {
            name: "older build",
            running: running(true),
            failed: None,
            build: OLDER,
            size: None,
            unwritable: false,
            reason: Box::new(move |_| {
                format!(
                    "build {} is not newer than the running build {}",
                    id(OLDER).short(),
                    id(RUNNING).short()
                )
            }),
        },
        Row {
            name: "same build",
            running: running(true),
            failed: None,
            build: RUNNING,
            size: None,
            unwritable: false,
            reason: Box::new(move |_| {
                format!(
                    "build {} is not newer than the running build {}",
                    id(RUNNING).short(),
                    id(RUNNING).short()
                )
            }),
        },
        Row {
            name: "development build",
            running: None,
            failed: None,
            build: NEWER,
            size: None,
            unwritable: false,
            reason: Box::new(|_| "this machine runs a development build".into()),
        },
        Row {
            name: "unparsable build",
            running: running(true),
            failed: None,
            build: "not-a-build",
            size: None,
            unwritable: false,
            reason: Box::new(|_| "\"not-a-build\" is not a build id".into()),
        },
        Row {
            name: "failed before",
            running: running(true),
            failed: Some(FailedUpdate {
                build: NEWER.into(),
                reason: "did not start".into(),
            }),
            build: NEWER,
            size: None,
            unwritable: false,
            reason: Box::new(move |_| {
                format!("build {} failed here before: did not start", short(NEWER))
            }),
        },
        Row {
            name: "size 0",
            running: running(true),
            failed: None,
            build: NEWER,
            size: Some(0),
            unwritable: false,
            reason: Box::new(|_| format!("a file of 0 bytes is not acceptable (1 to {MAX_SIZE})")),
        },
        Row {
            name: "too large",
            running: running(true),
            failed: None,
            build: NEWER,
            size: Some(MAX_SIZE + 1),
            unwritable: false,
            reason: Box::new(|_| {
                format!(
                    "a file of {} bytes is not acceptable (1 to {MAX_SIZE})",
                    MAX_SIZE + 1
                )
            }),
        },
        Row {
            name: "unwritable folder",
            running: running(true),
            failed: None,
            build: NEWER,
            size: None,
            unwritable: true,
            reason: Box::new(|exe| format!("can't write next to {}: ", exe.display())),
        },
    ];
    for row in rows {
        let dir = tempfile::tempdir().unwrap();
        let exe = if row.unwritable {
            let file = dir.path().join("a-file");
            fs::write(&file, b"x").unwrap();
            file.join("vilicus.exe")
        } else {
            dir.path().join("vilicus.exe")
        };
        let failed_file = dir.path().join("failed.toml");
        if let Some(failed) = &row.failed {
            record_failed(&failed_file, failed).unwrap();
        }
        let (cfg, checked) = config(exe.clone(), row.running.clone(), failed_file);
        let (addr, _hub) = start_hub(cfg).await;
        let mut ws = connect(addr).await;
        let bytes = good(NEWER);
        let msg = ClientMsg::UpdateBegin {
            build: row.build.into(),
            size: row.size.unwrap_or(bytes.len() as u64),
            sha256: sha(&bytes),
            manifest: manifest(NEWER, bytes.len() as u64, &sha(&bytes)),
        };
        let got = begin_and_status(&mut ws, msg).await;
        let want = (row.reason)(&exe);
        match got {
            UpdateStatus::Refused { reason } if row.unwritable => {
                assert!(reason.starts_with(&want), "{}: {reason}", row.name)
            }
            other => assert_eq!(other, refused(&want), "{}", row.name),
        }
        assert!(temp_files(dir.path()).is_empty(), "{}: temp file", row.name);
        assert!(checked.try_recv().is_err(), "{}", row.name);
        // Nothing is held: the next sender is not told Busy.
        let again = begin_and_status(&mut ws, begin(NEWER, &bytes)).await;
        assert_ne!(again, UpdateStatus::Busy, "{}: claim held", row.name);
    }
}

/// An offer is refused before anything is written unless a manifest signed by a trusted key
/// names exactly the offered file for this machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_without_a_trusted_signed_manifest_are_refused() {
    let current = Arch::current();
    let other = match current {
        Arch::Arm64 => Arch::X64,
        Arch::X64 => Arch::Arm64,
    };
    let bytes = good(NEWER);
    let (size, hash) = (bytes.len() as u64, sha(&bytes));
    let signed_by = |key: u8, build: &str, files: &[(&str, Arch, u64, &str)]| {
        Some(signing::signed(&signing::key(key), build, files))
    };
    // The payload of a manifest for this file under the signature of one for another file.
    let tampered = {
        let parse = |text: Option<String>| -> serde_json::Value {
            serde_json::from_str(&text.unwrap()).unwrap()
        };
        let mut v = parse(manifest(NEWER, size, &sha(b"another file")));
        v["payload"] = parse(manifest(NEWER, size, &hash))["payload"].clone();
        Some(v.to_string())
    };
    let cases: Vec<(&str, Option<String>, &str)> = vec![
        (
            "no manifest (an older window)",
            None,
            "carries no signed release manifest",
        ),
        (
            "an untrusted key",
            signed_by(2, NEWER, &[(WINDOWS, current, size, &hash)]),
            "keys this build doesn't trust",
        ),
        ("a changed payload", tampered, "is not valid"),
        ("not json", Some("{".into()), "can't be read"),
        (
            "another build",
            signed_by(1, OLDER, &[(WINDOWS, current, size, &hash)]),
            "is for build",
        ),
        (
            "only the other processor type",
            signed_by(1, NEWER, &[(WINDOWS, other, size, &hash)]),
            "names no file for windows",
        ),
        (
            "only linux",
            signed_by(1, NEWER, &[(vilicus_release::LINUX, current, size, &hash)]),
            "names no file for windows",
        ),
        (
            "another size",
            signed_by(1, NEWER, &[(WINDOWS, current, size + 1, &hash)]),
            "not the one the signed manifest names",
        ),
        (
            "another hash",
            signed_by(1, NEWER, &[(WINDOWS, current, size, &sha(b"x"))]),
            "not the one the signed manifest names",
        ),
    ];
    let (addr, _hub, setup) = start(running(true)).await;
    let mut ws = connect(addr).await;
    for (name, manifest, want) in cases {
        let msg = ClientMsg::UpdateBegin {
            build: NEWER.into(),
            size,
            sha256: hash.clone(),
            manifest,
        };
        match begin_and_status(&mut ws, msg).await {
            UpdateStatus::Refused { reason } => {
                assert!(reason.contains(want), "{name}: {reason}")
            }
            other => panic!("{name}: {other:?}"),
        }
        assert!(setup.temp_files().is_empty(), "{name}: temp file");
    }
    // Nothing was held: a properly signed offer goes ahead.
    assert_eq!(
        begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
}

/// A build with no publisher key compiled in takes no updates at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_without_publisher_keys_takes_no_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cfg, checked) = config(
        dir.path().join("vilicus.exe"),
        running(true),
        dir.path().join("failed.toml"),
    );
    cfg.keys = vilicus_release::Keys::default();
    let (addr, _hub) = start_hub(cfg).await;
    let mut ws = connect(addr).await;
    let bytes = good(NEWER);
    match begin_and_status(&mut ws, begin(NEWER, &bytes)).await {
        UpdateStatus::Refused { reason } => {
            assert!(reason.contains("trusts no publisher key"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    assert!(checked.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checks_after_the_last_piece() {
    let current = Arch::current();
    let other = match current {
        Arch::Arm64 => Arch::X64,
        Arch::X64 => Arch::Arm64,
    };
    let good_bytes = good(NEWER);
    let cases: Vec<(&str, Vec<u8>, String)> = vec![
        ("wrong sha256", good_bytes.clone(), sha(b"something else")),
        (
            "wrong arch",
            exe_bytes(other, &format!("{NEWER}|1")),
            String::new(),
        ),
        (
            "unpublished",
            exe_bytes(current, &format!("{NEWER}|0")),
            String::new(),
        ),
        (
            "other id in the stamp",
            exe_bytes(current, "20261125T140000Z-ddddddd|1"),
            String::new(),
        ),
        (
            "no stamp",
            {
                let mut b = fake_exe(machine(current), None);
                b.extend(std::iter::repeat_n(7u8, 1000));
                b
            },
            String::new(),
        ),
    ];
    for (name, bytes, sha_override) in cases {
        let (addr, _hub, setup) = start(running(true)).await;
        let mut ws = connect(addr).await;
        let announced = if sha_override.is_empty() {
            sha(&bytes)
        } else {
            sha_override
        };
        let msg = ClientMsg::UpdateBegin {
            build: NEWER.into(),
            size: bytes.len() as u64,
            sha256: announced.clone(),
            manifest: manifest(NEWER, bytes.len() as u64, &announced),
        };
        assert_eq!(begin_and_status(&mut ws, msg).await, UpdateStatus::Go);
        let answers = send_pieces(&mut ws, &bytes).await;
        assert!(is_broken(answers.last().unwrap()), "{name}: {answers:?}");
        assert!(setup.checked.try_recv().is_err(), "{name}: hook called");
        assert!(setup.temp_files().is_empty(), "{name}: temp file left");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pieces_out_of_order_break_the_transfer() {
    let (addr, _hub, setup) = start(running(true)).await;
    let bytes = good(NEWER);
    // A gap, a repeat and a piece past the end.
    let faults: Vec<(u64, Vec<u8>)> = vec![
        (PIECE as u64, bytes[PIECE..2 * PIECE].to_vec()),
        (0, bytes[..PIECE].to_vec()),
        (0, vec![0; bytes.len() + 1]),
    ];
    for (i, (offset, data)) in faults.into_iter().enumerate() {
        let mut ws = connect(addr).await;
        assert_eq!(
            begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
            UpdateStatus::Go
        );
        if i == 1 {
            // The first piece is fine, the repeat of it is not.
            send(
                &mut ws,
                ClientMsg::UpdatePiece {
                    offset: 0,
                    data: bytes[..PIECE].to_vec(),
                },
            )
            .await;
            assert_eq!(
                status(&mut ws).await,
                UpdateStatus::Ack { next: PIECE as u64 }
            );
        }
        send(&mut ws, ClientMsg::UpdatePiece { offset, data }).await;
        assert!(is_broken(&status(&mut ws).await), "fault {i}");
        assert!(setup.temp_files().is_empty(), "fault {i}: temp file left");
        // The transfer is gone: a piece now is broken too, and a new begin is welcome.
        send(
            &mut ws,
            ClientMsg::UpdatePiece {
                offset: 0,
                data: vec![1],
            },
        )
        .await;
        assert!(is_broken(&status(&mut ws).await), "fault {i}: no transfer");
        assert_eq!(
            begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
            UpdateStatus::Go,
            "fault {i}: claim was kept"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_sender_gets_busy_until_the_first_is_done() {
    let (addr, _hub, setup) = start(running(true)).await;
    let bytes = good(NEWER);
    let mut first = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut first, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
    send(
        &mut first,
        ClientMsg::UpdatePiece {
            offset: 0,
            data: bytes[..PIECE].to_vec(),
        },
    )
    .await;
    assert_eq!(
        status(&mut first).await,
        UpdateStatus::Ack { next: PIECE as u64 }
    );
    let mut second = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut second, begin(NEWER, &bytes)).await,
        UpdateStatus::Busy
    );
    drop(first);
    // The first connection's end is noticed on the server's own time.
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        match begin_and_status(&mut second, begin(NEWER, &bytes)).await {
            UpdateStatus::Go => break,
            UpdateStatus::Busy if std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("expected go after the first connection dropped: {other:?}"),
        }
    }
    drop(setup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_connection_discards_the_transfer() {
    let (addr, _hub, setup) = start(running(true)).await;
    let bytes = good(NEWER);
    let mut ws = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
    send(
        &mut ws,
        ClientMsg::UpdatePiece {
            offset: 0,
            data: bytes[..PIECE].to_vec(),
        },
    )
    .await;
    assert_eq!(
        status(&mut ws).await,
        UpdateStatus::Ack { next: PIECE as u64 }
    );
    assert_eq!(setup.temp_files().len(), 1, "a temp file while receiving");
    drop(ws);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !setup.temp_files().is_empty() {
        assert!(std::time::Instant::now() < deadline, "temp file left");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut again = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut again, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
    assert!(setup.checked.try_recv().is_err(), "nothing was checked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_sender_loses_its_transfer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cfg, checked) = config(
        dir.path().join("vilicus.exe"),
        running(true),
        dir.path().join("failed.toml"),
    );
    let idle = Duration::from_millis(500);
    cfg.transfer_idle = idle;
    let (addr, _hub) = start_hub(cfg).await;
    let bytes = good(NEWER);
    let mut first = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut first, begin(NEWER, &bytes)).await,
        UpdateStatus::Go
    );
    send(
        &mut first,
        ClientMsg::UpdatePiece {
            offset: 0,
            data: bytes[..PIECE].to_vec(),
        },
    )
    .await;
    assert_eq!(
        status(&mut first).await,
        UpdateStatus::Ack { next: PIECE as u64 }
    );
    let silent_from = Instant::now();
    let first_temp = temp_files(dir.path());
    assert_eq!(first_temp.len(), 1);
    // The first sender stays connected and says nothing more (a laptop asleep mid-transfer).
    let mut second = connect(addr).await;
    let deadline = silent_from + idle + Duration::from_secs(5);
    loop {
        match begin_and_status(&mut second, begin(NEWER, &bytes)).await {
            UpdateStatus::Go => break,
            UpdateStatus::Busy if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("expected go once the first transfer stalled: {other:?}"),
        }
    }
    assert!(
        silent_from.elapsed() >= idle,
        "discarded after only {:?}",
        silent_from.elapsed()
    );
    assert!(
        !dir.path().join(&first_temp[0]).exists(),
        "the stalled transfer's file is left"
    );
    // The first connection is still served: its transfer is gone.
    send(
        &mut first,
        ClientMsg::UpdatePiece {
            offset: PIECE as u64,
            data: bytes[PIECE..2 * PIECE].to_vec(),
        },
    )
    .await;
    assert!(is_broken(&status(&mut first).await));
    assert!(checked.try_recv().is_err(), "nothing was checked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_begin_on_the_same_connection_replaces_the_transfer() {
    let (addr, _hub, setup) = start(running(true)).await;
    let bytes = good(NEWER);
    let mut ws = connect(addr).await;
    for _ in 0..2 {
        assert_eq!(
            begin_and_status(&mut ws, begin(NEWER, &bytes)).await,
            UpdateStatus::Go
        );
        assert_eq!(setup.temp_files().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_without_the_feature_is_refused() {
    let (addr, _hub, setup) = start(running(true)).await;
    let (mut ws, features) = connect_with_features(addr, TOKEN, &["projects"]).await;
    assert!(features.iter().any(|f| f == FEATURE_UPDATE));
    let bytes = good(NEWER);
    send(&mut ws, begin(NEWER, &bytes)).await;
    loop {
        match next(&mut ws, TIMEOUT).await {
            Next::Msg(ServerMsg::Error { message, .. }) => {
                assert!(message.contains("update it"), "{message}");
                break;
            }
            Next::Msg(ServerMsg::Update { status }) => panic!("sent an update status: {status:?}"),
            Next::Msg(_) => {}
            other => panic!("expected an error, got {other:?}"),
        }
    }
    send(
        &mut ws,
        ClientMsg::UpdatePiece {
            offset: 0,
            data: vec![1],
        },
    )
    .await;
    assert!(matches!(
        next(&mut ws, TIMEOUT).await,
        Next::Msg(ServerMsg::Error { .. })
    ));
    assert!(setup.temp_files().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_update_is_reported_until_a_newer_build_runs() {
    async fn failed_update(
        running: Option<Build>,
        failed: &[FailedUpdate],
    ) -> Option<FailedUpdate> {
        let dir = tempfile::tempdir().unwrap();
        let failed_file = dir.path().join("failed.toml");
        for f in failed {
            record_failed(&failed_file, f).unwrap();
        }
        let (cfg, _checked) = config(dir.path().join("vilicus.exe"), running, failed_file);
        let (addr, _hub) = start_hub(cfg).await;
        let mut ws = common::open(addr).await;
        send(
            &mut ws,
            ClientMsg::Auth {
                token: TOKEN.into(),
                protocol: 1,
                client: "tests".into(),
                features: vec![],
            },
        )
        .await;
        match next(&mut ws, TIMEOUT).await {
            Next::Msg(ServerMsg::AuthOk { failed_update, .. }) => failed_update,
            other => panic!("expected auth_ok, got {other:?}"),
        }
    }
    let entry = |build: &str, reason: &str| FailedUpdate {
        build: build.into(),
        reason: reason.into(),
    };
    let both = [
        entry(OLDER, "old one"),
        entry(NEWER, "did not start"),
        entry("20261125T125000Z-eeeeeee", "middle"),
    ];
    // Newer than the running build: the newest of them.
    assert_eq!(
        failed_update(running(true), &both).await,
        Some(entry(NEWER, "did not start"))
    );
    // Only the older one is newer than a still older running build.
    assert_eq!(
        failed_update(running(true), &both[..1]).await,
        None,
        "older than the running build"
    );
    // The running build is newer than both.
    let newest = Some(Build {
        id: id("20261126T000000Z-fffffff"),
        published: true,
    });
    assert_eq!(failed_update(newest, &both).await, None);
    // A development build reports none.
    assert_eq!(failed_update(None, &both).await, None);
}

/// What `on_placed` was given, and when.
struct Handed {
    placed: Placed,
    build: BuildId,
    at: Instant,
}

const RUNNING_BYTES: &[u8] = b"the running exe";

/// A config that installs into `dir`: `own` is opened on a plain `vilicus.exe` holding
/// [`RUNNING_BYTES`], the quiet moment is `quiet`, and `on_placed` sends into the returned
/// channel (and returns, as a hand-over that failed does).
fn install_config(dir: &Path, quiet: Duration) -> (UpdateConfig, mpsc::Receiver<Handed>) {
    let exe = dir.join("vilicus.exe");
    fs::write(&exe, RUNNING_BYTES).unwrap();
    let mut cfg = UpdateConfig::new(
        exe.clone(),
        running(true),
        Arch::current(),
        dir.join("failed.toml"),
    );
    cfg.own = Some(fs::File::open(&exe).unwrap());
    cfg.quiet = quiet;
    cfg.keys = signing::keys(1);
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    cfg.on_placed = Some(Arc::new(
        move |_hub: &Hub, placed: Placed, build: BuildId| {
            let at = Instant::now();
            // The test may be over.
            let _ = tx.lock().unwrap().send(Handed { placed, build, at });
        },
    ));
    (cfg, rx)
}

async fn handed_over(rx: mpsc::Receiver<Handed>, within: Duration) -> Option<Handed> {
    tokio::task::spawn_blocking(move || rx.recv_timeout(within).ok())
        .await
        .unwrap()
}

/// Sends `bytes` as build `build` on a new connection and expects `Installing`.
async fn transfer(addr: SocketAddr, build: &str, bytes: &[u8]) -> Ws {
    let mut ws = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut ws, begin(build, bytes)).await,
        UpdateStatus::Go
    );
    let answers = send_pieces(&mut ws, bytes).await;
    assert_eq!(answers.last(), Some(&UpdateStatus::Installing));
    ws
}

/// Until the claim is released, a new offer is told Busy; then it is welcome. Returns the
/// connection that holds the new offer.
async fn wait_for_go(addr: SocketAddr, bytes: &[u8]) -> Ws {
    let mut ws = connect(addr).await;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match begin_and_status(&mut ws, begin(NEWER, bytes)).await {
            UpdateStatus::Go => return ws,
            UpdateStatus::Busy if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => panic!("expected go once the claim was released: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_waits_for_a_quiet_moment() {
    let dir = tempfile::tempdir().unwrap();
    let quiet = Duration::from_millis(400);
    let (cfg, handed) = install_config(dir.path(), quiet);
    let (addr, _hub) = start_hub(cfg).await;
    // Someone types into a session every 100 ms, from before the file arrives.
    let mut typist = connect(addr).await;
    let session = common::spawn(&mut typist, "").await;
    let typing = Arc::new(AtomicBool::new(true));
    let typer = tokio::spawn({
        let typing = typing.clone();
        async move {
            let mut last = Instant::now();
            while typing.load(Ordering::Relaxed) {
                let input = ClientMsg::Input {
                    id: session.id,
                    data: b"x".to_vec(),
                };
                send(&mut typist, input).await;
                last = Instant::now();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (typist, last)
        }
    });
    let bytes = good(NEWER);
    let _ws = transfer(addr, NEWER, &bytes).await;
    // Installing holds the claim: another sender is told Busy.
    let mut second = connect(addr).await;
    assert_eq!(
        begin_and_status(&mut second, begin(NEWER, &bytes)).await,
        UpdateStatus::Busy
    );
    // Typing goes on for 1 s, then stops.
    tokio::time::sleep(Duration::from_secs(1)).await;
    typing.store(false, Ordering::Relaxed);
    let (_typist, last_input) = typer.await.unwrap();
    let h = handed_over(handed, TIMEOUT).await.expect("on_placed");
    assert!(
        h.at >= last_input + quiet,
        "placed {:?} after the last input, before the quiet moment",
        h.at.saturating_duration_since(last_input)
    );
    let after = h.at - last_input;
    assert!(
        after < Duration::from_millis(1500),
        "placed only {after:?} after the last input"
    );
    assert_eq!(h.build, id(NEWER));
    assert_eq!(fs::read(&h.placed.exe).unwrap(), bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_file_is_in_place_and_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, handed) = install_config(dir.path(), Duration::from_millis(50));
    let exe = cfg.exe.clone();
    let (addr, _hub) = start_hub(cfg).await;
    let bytes = good(NEWER);
    let _ws = transfer(addr, NEWER, &bytes).await;
    let h = handed_over(handed, TIMEOUT).await.expect("on_placed");
    assert_eq!(h.build, id(NEWER));
    assert_eq!(h.placed.exe, exe);
    assert_eq!(fs::read(&h.placed.exe).unwrap(), bytes);
    assert_eq!(fs::read(&h.placed.last_good).unwrap(), RUNNING_BYTES);
    // The signed manifest that came with it is kept next to the exe, for this computer's window.
    let kept = fs::read_to_string(dir.path().join(vilicus_release::FILE_NAME)).unwrap();
    assert_eq!(
        Some(kept),
        manifest(NEWER, bytes.len() as u64, &sha(&bytes))
    );
    assert!(temp_files(dir.path()).is_empty(), "temp file left");
    // A hand-over that returns failed: the claim is released.
    let _again = wait_for_go(addr, &bytes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_handle_on_the_exe_nothing_is_installed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cfg, handed) = install_config(dir.path(), Duration::from_millis(50));
    cfg.own = None;
    let (addr, _hub) = start_hub(cfg).await;
    let bytes = good(NEWER);
    let _ws = transfer(addr, NEWER, &bytes).await;
    // The file is discarded and the claim released.
    let _again = wait_for_go(addr, &bytes).await;
    assert!(
        handed_over(handed, Duration::from_millis(200))
            .await
            .is_none()
    );
    assert_eq!(
        fs::read(dir.path().join("vilicus.exe")).unwrap(),
        RUNNING_BYTES
    );
    // Only the new offer's file.
    assert_eq!(temp_files(dir.path()).len(), 1);
    assert!(!dir.path().join(vilicus_release::FILE_NAME).exists());
}

/// A rollback after a signed install puts the last good exe back; the manifest that came with
/// the failed build stays next to it but no longer names the file at the exe's path, so a
/// window doesn't offer the restored exe on its strength.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_leaves_a_manifest_that_no_longer_matches_the_exe() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, handed) = install_config(dir.path(), Duration::from_millis(50));
    let exe = cfg.exe.clone();
    let (addr, _hub) = start_hub(cfg).await;
    let bytes = good(NEWER);
    let _ws = transfer(addr, NEWER, &bytes).await;
    let h = handed_over(handed, TIMEOUT).await.expect("on_placed");
    let manifest_path = dir.path().join(vilicus_release::FILE_NAME);
    let text = fs::read_to_string(&manifest_path).unwrap();
    let verified = vilicus_release::verify(&text, &signing::keys(1)).unwrap();
    let covers_exe = |manifest: &vilicus_release::Manifest| {
        let on_disk = fs::read(&exe).unwrap();
        manifest.covers(
            NEWER,
            WINDOWS,
            Arch::current(),
            on_disk.len() as u64,
            &sha(&on_disk),
        )
    };
    assert!(
        covers_exe(&verified.manifest).is_ok(),
        "names the installed file"
    );

    vilicus_helper::update::put_back(&h.placed).unwrap();
    assert_eq!(fs::read(&exe).unwrap(), RUNNING_BYTES);
    assert!(covers_exe(&verified.manifest).is_err());
}
