//! Machine-local launch settings. The host marker distinguishes a surviving terminal from
//! one that needs a new process. Each restored agent gets a new Vilicus credential.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vilicus_protocol::{
    AgentProvider, ClaudeSpawn, RestoreOffer, SessionInfo, SessionStatus, Uuid,
};

use crate::{config::write_atomic, hub::SpawnRequest, log, projects::key};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Agent {
    pub provider: AgentProvider,
    pub args: String,
    pub skip_permissions: bool,
    pub resume: Option<Uuid>,
    #[serde(default)]
    pub ended: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub project: Option<String>,
    pub task: Option<String>,
    pub agent: Option<Agent>,
}

impl Entry {
    pub fn request(&self) -> SpawnRequest {
        SpawnRequest {
            project: self.project.clone(),
            task: self.task.clone(),
            cwd: Some(self.cwd.clone()),
            cols: self.cols,
            rows: self.rows,
            claude: self.agent.as_ref().map(|a| ClaudeSpawn {
                args: a.args.clone(),
                skip_permissions: a.skip_permissions,
                prompt: None,
                from: None,
            }),
            provider: self.agent.as_ref().map(|a| a.provider).unwrap_or_default(),
            ..Default::default()
        }
    }

    fn label(&self) -> String {
        let agent = self.agent.as_ref().filter(|a| !a.ended);
        let kind = match agent.map(|a| a.provider) {
            None => "Shell",
            Some(AgentProvider::Claude) => "Claude",
            Some(AgentProvider::Codex) => "Codex",
        };
        let mut parts: Vec<&str> = self
            .project
            .iter()
            .chain(&self.task)
            .map(String::as_str)
            .collect();
        if parts.is_empty() {
            parts.push(&self.cwd);
        }
        parts.push(kind);
        let mut label = parts.join(" / ");
        if agent.is_some_and(|a| a.skip_permissions) {
            label.push_str(" (skip permissions)");
        }
        label
    }
}

/// Live-host markers have a directory of their own that empties when every host exits.
pub(crate) fn directory(markers: &Path) -> PathBuf {
    markers.with_added_extension("workspace")
}

pub(crate) fn cwd_file(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.cwd"))
}

type Entries = BTreeMap<Uuid, Entry>;

pub(crate) struct Workspace {
    dir: Option<PathBuf>,
    entries: Entries,
    pending: BTreeSet<Uuid>,
    settled: bool,
    pub offer: watch::Sender<Option<RestoreOffer>>,
}

impl Workspace {
    pub fn load(mut dir: Option<PathBuf>) -> Self {
        let mut entries = Entries::new();
        if let Some(path) = &dir {
            let result = fs::read(path.join("workspace.json")).and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| io::Error::other("invalid workspace.json"))
            });
            match result {
                Ok(saved) => entries = saved,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    log::line(format!("Cannot load workspace for restore: {e}"));
                    dir = None;
                }
            }
        }
        let pending = entries.keys().copied().collect();
        Self {
            dir,
            entries,
            pending,
            settled: false,
            offer: watch::Sender::new(None),
        }
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    fn save(&mut self, next: Entries) -> io::Result<()> {
        if let Some(dir) = &self.dir {
            fs::create_dir_all(dir)?;
            write_atomic(&dir.join("workspace.json"), &serde_json::to_string(&next)?)?;
            self.entries = next;
        }
        Ok(())
    }

    pub fn settled(&mut self, back: &[Uuid]) {
        if !self.settled {
            self.pending.retain(|id| !back.contains(id));
            self.settled = true;
            self.publish(None);
        }
    }

    fn publish(&self, error: Option<String>) {
        let mut sessions: Vec<_> = self
            .pending
            .iter()
            .filter_map(|id| self.entries.get(id))
            .map(Entry::label)
            .collect();
        sessions.sort();
        self.offer
            .send_replace((!sessions.is_empty()).then(|| RestoreOffer {
                id: Uuid::new_v4(),
                sessions,
                error,
            }));
    }

    /// Take one offer under the hub lock. All clients see it disappear before any spawn.
    pub fn claim(&mut self, offer: Uuid, restore: bool) -> io::Result<Vec<(Uuid, Entry)>> {
        if self.offer.borrow().as_ref().is_none_or(|o| o.id != offer) {
            return Ok(Vec::new());
        }
        let ids = self.pending.clone();
        let mut work = Vec::new();
        if restore {
            for id in ids {
                let Some(mut entry) = self.entries.get(&id).cloned() else {
                    continue;
                };
                if entry.agent.as_ref().is_some_and(|a| a.ended) {
                    entry.agent = None;
                }
                if entry.agent.is_none()
                    && let Some(dir) = &self.dir
                    && let Ok(cwd) = fs::read_to_string(cwd_file(dir, id))
                    && Path::new(&cwd).is_absolute()
                {
                    entry.cwd = cwd;
                }
                work.push((id, entry));
            }
        } else {
            self.remove(&ids)?;
        }
        self.pending.clear();
        self.publish(None);
        Ok(work)
    }

    /// Commit the new host id before starting it. Even a crash between its hello and the
    /// spawn reply leaves just one entry, associated with the marker of the replacement.
    pub fn record(&mut self, old: Option<Uuid>, id: Uuid, entry: Entry) -> io::Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        let mut next = self.entries.clone();
        if let Some(old) = old {
            next.remove(&old);
        }
        next.insert(id, entry);
        self.save(next)?;
        if let Some(old) = old {
            self.remove_cwd(old);
        }
        Ok(())
    }

    pub fn retry(&mut self, ids: &[Uuid], error: String) {
        self.pending
            .extend(ids.iter().filter(|id| self.entries.contains_key(id)));
        self.publish(Some(error));
    }

    pub fn remove(&mut self, ids: &BTreeSet<Uuid>) -> io::Result<()> {
        if !ids.iter().any(|id| self.entries.contains_key(id)) {
            return Ok(());
        }
        let mut next = self.entries.clone();
        next.retain(|id, _| !ids.contains(id));
        self.save(next)?;
        for id in ids {
            self.remove_cwd(*id);
        }
        Ok(())
    }

    fn remove_cwd(&self, id: Uuid) {
        if let Some(dir) = &self.dir {
            let file = cwd_file(dir, id);
            let _ = fs::remove_file(&file);
            #[cfg(windows)]
            let _ = fs::remove_file(file.with_extension("cwd.tmp"));
        }
    }

    pub fn rename(&mut self, previous: &str, name: &str) -> io::Result<()> {
        if self
            .entries
            .values()
            .any(|e| e.project.as_deref().is_some_and(|p| key(p) == previous))
        {
            let mut next = self.entries.clone();
            for entry in next
                .values_mut()
                .filter(|e| e.project.as_deref().is_some_and(|p| key(p) == previous))
            {
                entry.project = Some(name.to_string());
            }
            self.save(next)?;
            if !self.pending.is_empty() {
                self.publish(None);
            }
        }
        Ok(())
    }

    pub fn observe(&mut self, info: &SessionInfo, conversation: Option<Uuid>) -> io::Result<()> {
        if self.pending.remove(&info.id) && self.settled {
            self.publish(None);
        }
        let Some(entry) = self.entries.get(&info.id) else {
            return Ok(());
        };
        // Windows can terminate the child before the helper receives its shutdown message.
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
            // SAFETY: this reads a system metric and has no pointer arguments.
            if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
                return Ok(());
            }
        }
        if !matches!(info.status, SessionStatus::Running) {
            return self.remove(&[info.id].into());
        }
        let mut updated = entry.clone();
        updated.project.clone_from(&info.project);
        updated.task.clone_from(&info.task);
        updated.cols = info.cols;
        updated.rows = info.rows;
        if let Some(agent) = &mut updated.agent {
            if let Some(state) = info.managed() {
                agent.ended = state.state == vilicus_protocol::ClaudeState::Ended;
            }
            if conversation.is_some() {
                agent.resume = conversation;
            }
        }
        if updated != *entry {
            self.record(None, info.id, updated)?;
        }
        Ok(())
    }
}
