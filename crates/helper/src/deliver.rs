//! The delivery thread: types the messages queued for Claude sessions into their consoles.
//!
//! Every 50 ms it takes one step per record (`claude::Record::step`): with a message in
//! flight, the Enter after the paste's gap, or the failure once the next prompt hasn't
//! confirmed it in time (or a window typed there before the Enter); otherwise the head of the
//! queue, once that session's Claude is idle and nobody typed there lately. Each change is
//! saved under the records' lock, which is then released before anything is written into a
//! session; a message is written only while it is still in flight then (its Claude may have
//! ended meanwhile, and the shell would take it).

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    thread,
    time::Duration,
};

use uuid::Uuid;
use vilicus_protocol::{AgentProvider, SessionStatus};

use crate::{claude::now_ms, hub::Hub, link::HostLink, log};

/// How often the records are looked at.
const TICK: Duration = Duration::from_millis(50);

/// Starts typing into `hub`'s Claude sessions, on a thread of its own that ends once the hub
/// is gone.
pub(crate) fn spawn(hub: Weak<Hub>) {
    let started = thread::Builder::new()
        .name("vilicus-deliver".into())
        .spawn(move || {
            loop {
                thread::sleep(TICK);
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                tick(&hub);
            }
        });
    if let Err(e) = started {
        log::line(format!("can't start typing into Claude sessions: {e}"));
    }
}

/// One round over every record (see the module's comment).
fn tick(hub: &Hub) {
    let Some(claude) = hub.claude() else {
        return;
    };
    // Before the records' lock, which is a leaf: the sessions that can be typed into now.
    let sessions: HashMap<Uuid, Arc<HostLink>> = (hub.sessions().into_iter())
        .filter(|s| s.status() == SessionStatus::Running)
        .map(|s| (s.id(), s))
        .collect();
    // A Stop hook can ask Codex to continue the turn. Require the compositor's own
    // readiness as well as the recorded hook state before pasting or submitting.
    let idle: std::collections::HashSet<_> = sessions
        .values()
        .filter(|s| s.idle_codex_shell().is_some())
        .map(|s| s.id())
        .collect();
    let active = hub.controller_store().running_projects();
    let order = hub.input_order.lock().unwrap();
    let mut deliveries = claude.deliver(
        now_ms(),
        hub.paused(),
        hub.now(),
        &active,
        |id, provider| {
            sessions.contains_key(&id) && (provider != AgentProvider::Codex || idle.contains(&id))
        },
    );
    for delivery in &mut deliveries {
        if let Some((message, write)) = delivery.write.take()
            && let Some(session) = sessions.get(&delivery.id)
            && claude.in_flight(delivery.id, message, session.idle_codex_shell().is_some())
        {
            if let Some(provider) = claude.provider(delivery.id) {
                let stage = match write {
                    crate::claude::Write::Paste(_) => "paste_requested",
                    crate::claude::Write::Enter => {
                        if provider == AgentProvider::Claude {
                            delivery.effects.push(crate::claude::Effect::Changed);
                        }
                        "enter_requested"
                    }
                };
                crate::diagnostics::delivery(
                    &claude.cfg.diagnostics_dir(),
                    delivery.id,
                    message,
                    stage,
                    None,
                );
            }
            session.write(write.into_bytes());
        }
    }
    drop(order);
    for delivery in deliveries {
        hub.on_claude(delivery.id, &delivery.effects);
    }
}
