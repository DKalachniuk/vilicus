use axum::extract::ws::{Message, WebSocket};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, interval, sleep_until, timeout};
use vilicus_client::{Client, ConnState, MachineConfig, SessionInfo, SessionStatus};
use vilicus_helper::action_log::{Action, ActionSource};
use vilicus_protocol::ServerMsg;
use vilicus_term::{Key, Mods, encode_key, encode_paste};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Input {
    Text { text: String, enter: bool },
    Key { key: String },
}

impl Input {
    // The second value requests a separate Enter after the terminal processes the paste.
    fn encode(self, bracketed: bool, app_cursor: bool) -> Option<(Vec<u8>, bool)> {
        match self {
            Self::Text { text, enter } if text.is_empty() => enter.then(|| (vec![b'\r'], false)),
            Self::Text { text, enter } => Some((encode_paste(&text, bracketed), enter)),
            Self::Key { key } => {
                let key = match key.as_str() {
                    "Esc" => Key::Escape,
                    "Tab" => Key::Tab,
                    "Enter" => Key::Enter,
                    "Backspace" => Key::Backspace,
                    "Up" => Key::Up,
                    "Down" => Key::Down,
                    "Left" => Key::Left,
                    "Right" => Key::Right,
                    "Ctrl+C" => return Some((vec![3], false)),
                    _ => return None,
                };
                Some((encode_key(key, Mods::default(), app_cursor), false))
            }
        }
    }
}

pub async fn view(
    mut socket: WebSocket,
    machine: MachineConfig,
    session: SessionInfo,
    authorized: impl Fn() -> bool,
) {
    // Each viewer owns its attachment. Switching tabs or disconnecting only drops this client.
    let mut attachment = Some(Action::start(ActionSource::Web, "terminal.attach"));
    let client = Client::new(vec![machine], Arc::new(|| {}));
    let id = session.id;
    let mut frames = client.lock(0).stream_terminal(id);
    client.attach(0, id, session.cols, session.rows);
    let mut tick = interval(Duration::from_secs(1));
    let start = Instant::now();
    let mut last_pong = start;
    let mut last_ping = start;
    let mut ready = false;
    let mut enter_at = None;
    loop {
        tokio::select! {
            frame = frames.recv() => {
                let Some(frame) = frame else { break };
                ready |= matches!(frame, ServerMsg::Snapshot { .. });
                if !matches!(timeout(Duration::from_secs(10), socket.send(Message::Text(frame.to_json().into()))).await, Ok(Ok(()))) { break; }
                if ready && let Some(timing) = attachment.take() { timing.finish("ok"); }
            }
            _ = sleep_until(enter_at.unwrap_or(start)), if enter_at.is_some() => {
                client.input_without_resize(0, id, vec![b'\r']);
                enter_at = None;
            }
            incoming = socket.recv(), if enter_at.is_none() => match incoming {
                Some(Ok(Message::Text(raw))) if ready => {
                    let Ok(input) = serde_json::from_str::<Input>(&raw) else {
                        Action::start(ActionSource::Web, "terminal.input").finish("invalid");
                        break;
                    };
                    let timing = Action::start(ActionSource::Web,
                        match &input { Input::Key { .. } => "terminal.key", Input::Text { .. } => "terminal.text" });
                    let m = client.lock(0);
                    if !matches!(m.conn, ConnState::Connected { .. }) { timing.finish("offline"); break; }
                    if !m.sessions.iter().any(|s| s.id == id && s.status == SessionStatus::Running) { timing.finish("unavailable"); continue; }
                    let Some(screen) = m.screens.get(&id) else { timing.finish("not_ready"); continue };
                    let encoded = input.encode(screen.vt().bracketed_paste(), screen.vt().application_cursor());
                    drop(m);
                    if let Some((bytes, submit)) = encoded {
                        client.input_without_resize(0, id, bytes);
                        if submit {
                            // Match the helper's paste gap so prompt editors recognize Enter as a key.
                            enter_at = Some(Instant::now() + Duration::from_millis(400));
                        }
                        timing.finish("dispatched");
                    } else { timing.finish("ignored"); }
                }
                Some(Ok(Message::Pong(_))) => last_pong = tokio::time::Instant::now(),
                Some(Ok(Message::Ping(_))) => {}
                _ => break,
            },
            _ = tick.tick() => {
                if !authorized() { break; }
                if last_pong.elapsed() > Duration::from_secs(60) { break; }
                if last_ping.elapsed() >= Duration::from_secs(20) {
                    if !matches!(timeout(Duration::from_secs(5), socket.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) { break; }
                    last_ping = tokio::time::Instant::now();
                }
                let m = client.lock(0);
                if matches!(m.conn, ConnState::Offline { .. })
                    || (ready && !m.sessions.iter().any(|s| s.id == id))
                    || (!ready && start.elapsed() > Duration::from_secs(20)) { break; }
            }
        }
    }
    if let Some(timing) = attachment {
        timing.finish("disconnected");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_submits_after_paste_and_an_empty_send_only_presses_enter() {
        let draft = |text: &str, enter| {
            Input::Text {
                text: text.into(),
                enter,
            }
            .encode(true, false)
        };
        let paste = b"\x1b[200~a\rb\x1b[201~".to_vec();
        assert_eq!(draft("a\nb", true), Some((paste.clone(), true)));
        assert_eq!(draft("a\nb", false), Some((paste, false)));
        assert_eq!(draft("", true), Some((vec![b'\r'], false)));
        assert_eq!(draft("", false), None);
    }
}
