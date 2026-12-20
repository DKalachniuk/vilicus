#![cfg(windows)]

#[path = "../../../benches/pty_keys.rs"]
mod pty_keys;
#[path = "../../../benches/timing.rs"]
mod timing;

#[test]
#[ignore = "release performance baseline"]
fn key_round_trip() {
    let _load = timing::CpuLoad::from_env();
    pty_keys::workloads(|name, client, id, wait_marker| {
        let mut key = b'a';
        timing::measure(name, 101, || {
            client.input(0, id, vec![key], (100, 30));
            wait_marker(if key == b'a' { "ack-a" } else { "ack-b" });
            key = if key == b'a' { b'b' } else { b'a' };
        });
    });
}
