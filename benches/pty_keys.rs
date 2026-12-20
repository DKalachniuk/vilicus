#[allow(dead_code)]
#[path = "../crates/client/tests/common/mod.rs"]
mod common;

use common::{Helper, TIMEOUT, TOKEN, TestClient, connected, wait_for};
use vilicus_client::{Client, Uuid};

/// Each child pins its acknowledgement on row one while optionally redrawing below it.
pub fn workloads(mut run: impl FnMut(&str, &Client, Uuid, &dyn Fn(&str))) {
    let helper = Helper::start();
    let c = TestClient::new("bench", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    for (name, redraw) in [("pty_key_idle", false), ("pty_key_during_output", true)] {
        let program = r#"
            $esc = [char]27
            $a = ('x' * 95 + "`r`n") * 24
            $b = ('o' * 95 + "`r`n") * 24
            $flip = $false
            [Console]::Write("${esc}[2J${esc}[Hready")
            while ($true) {
                if ([Console]::KeyAvailable) {
                    $key = [Console]::ReadKey($true).KeyChar
                    [Console]::Write("${esc}[Hack-$key")
                }
                if (REDRAW) {
                    $flip = !$flip
                    $frame = if ($flip) { $a } else { $b }
                    [Console]::Write("${esc}[3;1H$frame")
                }
                [Threading.Thread]::Sleep(1)
            }
        "#
        .replace("REDRAW", if redraw { "$true" } else { "$false" });
        c.client.spawn(0, &program, None, 100, 30);
        wait_for(&c, 0, |s| s.spawned.is_some(), TIMEOUT);
        let id = c.client.lock(0).spawned.take().unwrap();
        c.client.attach(0, id, 100, 30);
        let wait_marker = |marker: &str| {
            wait_for(
                &c,
                0,
                |s| {
                    s.screens.get(&id).is_some_and(|screen| {
                        screen.vt().rows(0, 5).next().as_deref() == Some(marker)
                    })
                },
                TIMEOUT,
            );
        };
        wait_marker("ready");
        if redraw {
            for expected in ["x", "o"] {
                wait_for(
                    &c,
                    0,
                    |s| {
                        s.screens[&id]
                            .vt()
                            .cell(2, 0)
                            .is_some_and(|cell| cell.contents() == expected)
                    },
                    TIMEOUT,
                );
            }
        }
        run(name, &c.client, id, &wait_marker);
        c.client.detach(0, id);
        c.client.close(0, id);
    }
}
