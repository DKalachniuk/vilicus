use super::{FormReply, MachineView, disabled_reason};
use eframe::egui::{self, Button, Id, Modal};
use std::collections::HashMap;
use vilicus_client::{Outcome, RequestId};
use vilicus_protocol::FolderListing;

#[derive(Clone, Debug)]
pub(super) struct FolderBrowser {
    pub machine: usize,
    pub pending: Option<RequestId>,
    pub append: bool,
    listing: Option<FolderListing>,
    pub error: Option<String>,
}

impl FolderBrowser {
    pub fn new(machine: usize) -> Self {
        Self {
            machine,
            pending: None,
            append: false,
            listing: None,
            error: None,
        }
    }

    pub fn take_answer(&mut self, machine: usize, outcomes: &mut HashMap<RequestId, Outcome>) {
        if machine != self.machine {
            return;
        }
        let Some(answer) = self.pending.and_then(|id| outcomes.remove(&id)) else {
            return;
        };
        self.pending = None;
        match answer {
            Outcome::Folders(page) => {
                if self.append
                    && let Some(listing) = &mut self.listing
                    && listing.path == page.path
                {
                    listing.folders.extend(page.folders);
                    listing.has_more = page.has_more;
                } else {
                    self.listing = Some(page);
                }
            }
            Outcome::Failed(reason) => self.error = Some(reason),
            _ => self.error = Some("Unexpected folder listing response".into()),
        }
    }

    fn navigate(&self, path: Option<String>, after: Option<String>) -> FormReply {
        FormReply::Browse {
            machine: self.machine,
            path,
            after,
        }
    }

    pub fn show(&self, ctx: &egui::Context, machines: &[MachineView]) -> Option<FormReply> {
        let Some(machine) = machines.get(self.machine) else {
            return Some(FormReply::FinishBrowse(None));
        };
        if crate::privacy::hidden(ctx) {
            return Some(FormReply::FinishBrowse(None));
        }
        let online = disabled_reason(machine).is_none() && machine.folder_browser;
        let mut action = None;
        let modal = Modal::new(Id::unique("project folder browser")).show(ctx, |ui| {
            ui.set_width(super::FORM_WIDTH);
            ui.heading(format!("Choose a folder on {}", machine.name));
            ui.add_enabled_ui(online && self.pending.is_none(), |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Locations").clicked() {
                        action = Some(self.navigate(None, None));
                    }
                    if let Some(listing) = self.listing.as_ref().filter(|l| l.path.is_some())
                        && ui.button("Up").clicked()
                    {
                        action = Some(self.navigate(listing.parent.clone(), None));
                    }
                });
                if let Some(listing) = &self.listing {
                    if let Some(path) = &listing.path {
                        ui.label(path);
                    }
                    if listing.folders.is_empty() {
                        ui.label("No subfolders");
                    }
                    egui::ScrollArea::vertical()
                        .id_salt(&listing.path)
                        .max_height(super::FOLDERS_HEIGHT)
                        .show_rows(
                            ui,
                            ui.spacing().interact_size.y,
                            listing.folders.len(),
                            |ui, rows| {
                                for entry in &listing.folders[rows] {
                                    if ui.button(&entry.name).clicked() {
                                        action =
                                            Some(self.navigate(Some(entry.path.clone()), None));
                                    }
                                }
                            },
                        );
                    if listing.has_more
                        && let Some(last) = listing.folders.last()
                        && ui.button("Show more folders").clicked()
                    {
                        action = Some(self.navigate(listing.path.clone(), Some(last.name.clone())));
                    }
                }
            });
            if !online {
                ui.label("Folder browsing is unavailable on this machine");
            } else if self.pending.is_some() {
                ui.label("Loading folders…");
            }
            if let Some(error) = &self.error {
                super::error_label(ui, error);
            }
            ui.horizontal(|ui| {
                let path = self.listing.as_ref().and_then(|l| l.path.as_ref());
                if ui
                    .add_enabled(
                        online && self.pending.is_none() && path.is_some(),
                        Button::new("Use this folder"),
                    )
                    .clicked()
                {
                    action = Some(FormReply::FinishBrowse(path.cloned()));
                }
                if ui.button("Cancel").clicked() {
                    action = Some(FormReply::FinishBrowse(None));
                }
            });
        });
        if modal.should_close() {
            return Some(FormReply::FinishBrowse(None));
        }
        action
    }
}
