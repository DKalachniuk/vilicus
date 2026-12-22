use std::net::SocketAddr;

use eframe::egui::{self, Ui};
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

    pub fn running(&self) -> bool {
        matches!(self, Self::Live(WebUiStatus::Running { .. }))
    }

    pub fn label(&self) -> &'static str {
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
            Self::Live(WebUiStatus::Starting { listen } | WebUiStatus::Running { listen, .. }) => {
                Some(*listen)
            }
            Self::Live(WebUiStatus::Failed { listen, .. }) => *listen,
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Controls {
    address: String,
    edited: bool,
    origin: String,
    last_origin: Option<String>,
    message: Option<Result<&'static str, String>>,
}

impl Controls {
    pub fn badge(&self, ui: &mut Ui, status: &Status) {
        use crate::theme::{self, color};
        let tone = color(match status {
            Status::Live(WebUiStatus::Running { .. }) => theme::RUNNING,
            Status::Live(WebUiStatus::Disabled) => theme::TEXT_DIM,
            _ => theme::WARNING,
        });
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(8, 2))
            .fill(tone.gamma_multiply(0.13))
            .corner_radius(10)
            .show(ui, |ui| {
                ui.label(egui::RichText::new(status.label()).size(12.0).color(tone));
            });
    }

    pub fn show(&mut self, ui: &mut Ui, status: &Status) {
        use crate::settings::{button, hint};
        match status {
            Status::OlderHelper => {
                hint(
                    ui,
                    "Restart the background process with the updated Vilicus executable.",
                );
                return;
            }
            Status::Waiting | Status::Offline => {
                hint(
                    ui,
                    "Connect to the local background process to manage phone access.",
                );
                return;
            }
            Status::Live(WebUiStatus::Running { listen, origin }) => {
                if self.last_origin != *origin {
                    self.last_origin.clone_from(origin);
                    self.origin = origin.clone().unwrap_or_default();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.hyperlink(
                        origin
                            .clone()
                            .unwrap_or_else(|| format!("https://{listen}")),
                    );
                    if ui.add(button("Open pairing card", false)).clicked() {
                        match vilicus_web::pairing_card(*listen) {
                            Ok(path) => match url::Url::from_file_path(path) {
                                Ok(url) => {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(url.to_string()))
                                }
                                Err(()) => {
                                    self.message =
                                        Some(Err("Could not open the pairing card path.".into()))
                                }
                            },
                            Err(e) => self.message = Some(Err(e.to_string())),
                        }
                    }
                });
            }
            Status::Live(WebUiStatus::Failed { message, .. }) => {
                ui.colored_label(crate::sidebar::ERROR, message);
            }
            _ => {}
        }
        // Follow a gateway address change until the user starts editing.
        if self.edited
            && status
                .address()
                .is_some_and(|address| Some(address) == self.address.trim().parse().ok())
        {
            self.edited = false;
        }
        if !self.edited {
            if let Some(addr) = status.address() {
                self.address = addr.to_string();
            } else if self.address.is_empty() {
                self.address = vilicus_helper::network::local_addresses(7780)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "127.0.0.1:7780".into());
            }
        }
        hint(
            ui,
            "Use this computer’s LAN or VPN address and port for phone access.",
        );
        let enabled = !matches!(status, Status::Live(WebUiStatus::Disabled));
        ui.horizontal_wrapped(|ui| {
            let room = ui.available_width();
            let space = room - if enabled { 194.0 } else { 83.0 };
            let width = if space >= 150.0 { space } else { room - 20.0 };
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.address)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(width)
                        .margin(egui::Margin::symmetric(8, 7)),
                )
                .accessible_name("LAN or VPN address and port")
                .changed()
            {
                self.edited = true;
                self.message = None;
            }
            let changed = self.address.trim().parse::<SocketAddr>().ok() != status.address();
            if ui
                .add_enabled(
                    !enabled || changed,
                    button(
                        if enabled { "Apply address" } else { "Enable" },
                        !enabled || changed,
                    ),
                )
                .clicked()
            {
                self.message = Some(
                    vilicus_web::configure(Some(&self.address))
                        .map(|()| "Address saved.")
                        .map_err(|e| format!("{e:#}")),
                );
            }
            if enabled && ui.add(button("Disable", false)).clicked() {
                self.message = Some(
                    vilicus_web::configure(None)
                        .map(|()| "Disable requested.")
                        .map_err(|e| format!("{e:#}")),
                );
            }
        });
        if status.running() {
            ui.collapsing("HTTPS hostname", |ui| {
                hint(ui, "Optional. Set up DNS and a trusted certificate first. Leave blank to use the IP address.");
                ui.add(egui::TextEdit::singleline(&mut self.origin)
                    .hint_text("https://vilicus.example.com")
                    .desired_width(f32::INFINITY));
                let value = self.origin.trim();
                let changed = value != self.last_origin.as_deref().unwrap_or_default();
                if ui.add_enabled(changed, button("Apply hostname", changed)).clicked() {
                    self.message = Some(
                        vilicus_web::configure_origin((!value.is_empty()).then_some(value))
                            .map(|()| "Hostname saved. The web gateway will restart.")
                            .map_err(|e| format!("{e:#}")),
                    );
                }
            });
        }
        if let Some(message) = &self.message {
            match message {
                Ok(note) => hint(ui, note),
                Err(e) => {
                    ui.colored_label(crate::sidebar::ERROR, e);
                }
            }
        }
    }
}
