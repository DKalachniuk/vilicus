use std::{fs, io, path::PathBuf};

use eframe::egui;
use vilicus_client::{AgentProvider, Client, Outcome, RequestId, Uuid};

use crate::tree::MachineView;

pub struct Onboarding {
    file: PathBuf,
    installed: Vec<AgentProvider>,
    requested: Option<AgentProvider>,
    request: Option<RequestId>,
    resume_request: bool,
    error: Option<String>,
}

fn name(provider: AgentProvider) -> &'static str {
    match provider {
        AgentProvider::Claude => "Claude Code",
        AgentProvider::Codex => "Codex",
    }
}

impl Onboarding {
    /// A pending welcome survives a window restart; a completed welcome stays dismissed.
    pub fn open(file: PathBuf, first_launch: bool) -> io::Result<Option<Self>> {
        let requested = match fs::read_to_string(&file) {
            Ok(value) => match value.as_str() {
                "choose" => None,
                "Claude Code" => Some(AgentProvider::Claude),
                "Codex" => Some(AgentProvider::Codex),
                _ => return Ok(None),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !first_launch {
                    return Ok(None);
                }
                fs::create_dir_all(file.parent().unwrap())?;
                vilicus_helper::config::write_atomic(&file, "choose")?;
                None
            }
            Err(e) => return Err(e),
        };
        Ok(Some(Self {
            file,
            installed: vilicus_helper::hub::installed_agents(),
            requested,
            request: None,
            resume_request: requested.is_some(),
            error: None,
        }))
    }

    fn remember(&mut self, value: &str) -> bool {
        if let Err(e) = vilicus_helper::config::write_atomic(&self.file, value) {
            self.error = Some(format!("Couldn't save first-run setup: {e}"));
            return false;
        }
        true
    }

    pub fn client_reset(&mut self) {
        self.request = None;
        self.resume_request = self.requested.is_some();
    }

    /// Finished setup can open the root terminal, including while its CLI needs sign-in.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        client: &Client,
        machines: &[MachineView],
    ) -> Option<Finished> {
        let local = machines.first()?;
        if let Some(request) = self.request
            && let Some(answer) = client.take_outcome(0, request)
        {
            self.request = None;
            if let Outcome::Failed(reason) = answer {
                self.error = Some(reason);
            }
        }
        let root = local
            .controllers
            .iter()
            .find(|c| c.settings.project.is_none());
        let starting =
            root.filter(|c| c.settings.on && Some(c.settings.provider) == self.requested);
        if local.online
            && let Some(id) = starting.and_then(|c| c.session)
            && local.sessions.iter().any(|s| s.id == id)
            && self.remember("done")
        {
            return Some(Finished::Open(id));
        }
        let configured = machines
            .iter()
            .any(|m| m.controllers.iter().any(|c| c.settings.project.is_none()));
        if configured && starting.is_none() && self.remember("done") {
            return Some(Finished::Dismiss);
        }
        let supported = local.online
            && client
                .lock(0)
                .supports(vilicus_protocol::FEATURE_ROOT_ONBOARDING);
        // The window can close after saving the choice but before its request arrives.
        // The helper atomically refuses to replace an already configured root.
        if supported && self.resume_request {
            self.resume_request = false;
            if !configured
                && let Some(provider) = self.requested
                && self.installed.contains(&provider)
            {
                self.request = Some(client.start_first_root(provider));
            }
        }
        let mut finished = None;
        egui::Modal::new(egui::Id::unique("first-run-setup")).show(ctx, |ui| {
            ui.set_max_width(410.0);
            ui.heading("Welcome to Vilicus");
            if !local.online {
                ui.label("Connecting to this computer’s background service…");
            } else if !supported {
                ui.label("Update this computer’s background service to set up your root controller here.");
            } else if self.request.is_some() || starting.is_some() {
                if starting.is_some_and(|c| c.gave_up) {
                    ui.label("The root controller couldn’t start. Open the feed for details.");
                } else if local.paused {
                    ui.label("Controllers are paused. Resume them from the feed to start your root controller.");
                } else {
                    ui.label("Starting your root controller…");
                }
            } else {
                ui.label("Your root controller helps you create projects and manage their work. Which AI should run it on this computer?");
                if self.installed.is_empty() {
                    ui.label("Install Claude Code or Codex CLI, then check again.");
                } else {
                    ui.label("The root controller starts with Skip permissions enabled. It can run commands without asking. Codex also runs outside its sandbox.");
                    ui.label("Its terminal will open for any sign-in or trust prompts.");
                }
                let mut choice = None;
                for &provider in &self.installed {
                    if ui.button(format!("Start with {}", name(provider))).clicked() {
                        choice = Some(provider);
                    }
                }
                if let Some(provider) = choice
                    && self.remember(name(provider))
                {
                    self.requested = Some(provider);
                    self.error = None;
                    self.request = Some(client.start_first_root(provider));
                }
                if ui.button("Check again").clicked() {
                    self.installed = vilicus_helper::hub::installed_agents();
                }
            }
            if let Some(error) = &self.error {
                ui.colored_label(crate::sidebar::ERROR, error);
            }
            if ui.button("Continue to Vilicus").clicked() && self.remember("done") {
                finished = Some(Finished::Dismiss);
            }
        });
        finished
    }
}

pub enum Finished {
    Open(Uuid),
    Dismiss,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_resumes_until_finished_and_skips_existing_installations() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("onboarding");
        assert!(Onboarding::open(file.clone(), false).unwrap().is_none());
        let mut first = Onboarding::open(file.clone(), true).unwrap().unwrap();
        assert!(first.requested.is_none());
        assert!(first.remember(name(AgentProvider::Codex)));
        let mut resumed = Onboarding::open(file.clone(), false).unwrap().unwrap();
        assert_eq!(resumed.requested, Some(AgentProvider::Codex));
        assert!(resumed.remember("done"));
        assert!(Onboarding::open(file, true).unwrap().is_none());
    }
}
