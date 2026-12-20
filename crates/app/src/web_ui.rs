use std::net::SocketAddr;

use eframe::egui::{self, Button, Ui};
use vilicus_client::{Client, ConnState};
use vilicus_protocol::{FEATURE_WEB_UI_STATUS, WebUiStatus};

pub(super) enum Status {
    Offline,
    Waiting,
    OlderHelper,
    Live(WebUiStatus),
}

impl Status {
    pub fn local(client: &Client) -> Self {
        let local = client.lock(0);
        match local.conn {
            ConnState::Connecting => Self::Waiting,
            ConnState::Offline { .. } => Self::Offline,
            ConnState::Connected { .. } if !local.supports(FEATURE_WEB_UI_STATUS) => {
                Self::OlderHelper
            }
            ConnState::Connected { .. } => local
                .web_ui_status
                .clone()
                .map_or(Self::Waiting, Self::Live),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Offline => "Background offline",
            Self::Waiting => "Connecting…",
            Self::OlderHelper => "Update needed",
            Self::Live(WebUiStatus::Disabled) => "Off",
            Self::Live(WebUiStatus::Starting { .. }) => "Starting…",
            Self::Live(WebUiStatus::Running { .. }) => "Running",
            Self::Live(WebUiStatus::Failed { .. }) => "Failed to start",
        }
    }

    fn address(&self) -> Option<SocketAddr> {
        match self {
            Self::Live(WebUiStatus::Starting { listen } | WebUiStatus::Running { listen }) => {
                Some(*listen)
            }
            Self::Live(WebUiStatus::Failed { listen, .. }) => *listen,
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Dialog {
    pub open: bool,
    address: String,
    message: String,
}

impl Dialog {
    pub fn button(&mut self, ui: &mut Ui, status: &Status, folded: bool) {
        let label = format!("Web UI · {}", status.label());
        let button = Button::new(if folded { "Web" } else { &label }).frame(false);
        if ui
            .add(button)
            .accessible_name(&label)
            .on_hover_text(&label)
            .clicked()
        {
            self.open = true;
            self.message.clear();
            self.address = status
                .address()
                .map(|addr| addr.to_string())
                .or_else(|| {
                    vilicus_helper::network::local_addresses(7780)
                        .into_iter()
                        .next()
                })
                .unwrap_or_else(|| "127.0.0.1:7780".into());
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, status: &Status) {
        if !self.open {
            return;
        }
        let mut open = true;
        egui::Window::new("Web UI on this computer")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.strong(status.label());
                match status {
                    Status::OlderHelper => {
                        ui.label(
                            "Restart the background process with the updated Vilicus executable.",
                        );
                        return;
                    }
                    Status::Waiting | Status::Offline => return,
                    Status::Live(WebUiStatus::Running { listen }) => {
                        ui.hyperlink(format!("https://{listen}"));
                        if ui.button("Open pairing card").clicked() {
                            match vilicus_web::pairing_card(*listen) {
                                Ok(path) => match url::Url::from_file_path(path) {
                                    Ok(url) => {
                                        ctx.open_url(egui::OpenUrl::new_tab(url.to_string()))
                                    }
                                    Err(()) => {
                                        self.message =
                                            "Could not open the pairing card path.".into()
                                    }
                                },
                                Err(e) => self.message = e.to_string(),
                            }
                        }
                    }
                    Status::Live(WebUiStatus::Failed { message, .. }) => {
                        ui.colored_label(crate::sidebar::ERROR, message);
                    }
                    _ => {}
                }
                ui.separator();
                ui.label("LAN or VPN address and port");
                ui.text_edit_singleline(&mut self.address);
                let enabled = !matches!(status, Status::Live(WebUiStatus::Disabled));
                ui.horizontal(|ui| {
                    let changed =
                        self.address.trim().parse::<SocketAddr>().ok() != status.address();
                    if ui
                        .add_enabled(
                            !enabled || changed,
                            Button::new(if enabled { "Apply address" } else { "Enable" }),
                        )
                        .clicked()
                    {
                        self.message = match vilicus_web::configure(Some(&self.address)) {
                            Ok(()) => "Address saved.".into(),
                            Err(e) => format!("{e:#}"),
                        };
                    }
                    if enabled && ui.button("Disable").clicked() {
                        self.message = match vilicus_web::configure(None) {
                            Ok(()) => "Disable requested.".into(),
                            Err(e) => format!("{e:#}"),
                        };
                    }
                });
                if !self.message.is_empty() {
                    ui.label(&self.message);
                }
            });
        self.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_opens_live_gateway_controls() {
        let ctx = egui::Context::default();
        let mut dialog = Dialog::default();
        let status = Status::Live(WebUiStatus::Running {
            listen: "127.0.0.1:7780".parse().unwrap(),
        });
        let mut frame = |events| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                dialog.button(ui, &status, false);
                dialog.show(ui.ctx(), &status);
            });
            let shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
            shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.job.text.clone(), t.visual_bounding_rect().center()))
                    }
                    _ => None,
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        let button = frame(vec![])["Web UI · Running"];
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(button),
                egui::Event::PointerButton {
                    pos: button,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        let controls = frame(vec![]);
        for label in ["https://127.0.0.1:7780", "Open pairing card", "Disable"] {
            assert!(controls.contains_key(label), "missing {label}");
        }
    }
}
