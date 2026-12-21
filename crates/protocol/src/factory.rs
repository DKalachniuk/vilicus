//! Source-neutral project automations. Only the controller host changes the board.
use crate::{AgentProvider, Uuid};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const FEATURE: &str = "project_factory";
pub const MAX_STEPS: usize = 4;
pub const MAX_EVENTS: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    pub sources: Vec<Source>,
    pub items: Vec<Item>,
}

impl Board {
    /// A stage has to end before it can hand off. Never pin its worker as a watcher.
    pub fn watcher_available(&self, source: Uuid, worker: Uuid) -> bool {
        !self
            .sources
            .iter()
            .any(|s| s.rule.id != source && s.watcher == Some(worker))
            && !self.items.iter().any(|i| {
                i.phase == Phase::Running && i.attempts.last().is_some_and(|a| a.session == worker)
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub rule: Rule,
    pub next_at: u64,
    pub checkpoint: String,
    pub watcher: Option<Uuid>,
    pub scan: Option<Uuid>,
    pub started: u64,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub minutes: u32,
    pub provider: AgentProvider,
    /// Reuse a specific worker, or let the supervisor start and reuse one.
    pub session: Option<Uuid>,
    pub instruction: String,
    pub kind: String,
    pub filter_key: String,
    pub filter_value: String,
    /// An empty workflow means notify only.
    pub steps: Vec<Step>,
}

impl Rule {
    pub fn matches(&self, event: &Event) -> bool {
        event.kind == self.kind
            && (self.filter_key.is_empty()
                || event.attributes.get(&self.filter_key) == Some(&self.filter_value))
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_nil() || self.minutes == 0 || self.minutes > 525600 {
            return Err("Use a scan interval between 1 minute and 1 year".into());
        }
        field("Source name", &self.name, 64)?;
        field("Watcher instructions", &self.instruction, 3000)?;
        field("Event type", &self.kind, 80)?;
        if !self.filter_key.is_empty() || !self.filter_value.is_empty() {
            field("Attribute", &self.filter_key, 64)?;
            field("Value", &self.filter_value, 128)?;
        }
        if self.steps.len() > MAX_STEPS {
            return Err("Use up to four stages".into());
        }
        for step in &self.steps {
            field("Stage name", &step.name, 48)?;
            field("Outcome", &step.goal, 3000)?;
        }
        Ok(())
    }
}

fn field(label: &str, value: &str, max: usize) -> Result<(), String> {
    if value.trim().is_empty() || value.len() > max || value.contains('\0') {
        Err(format!("{label} must contain 1–{max} bytes of text"))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub name: String,
    pub provider: AgentProvider,
    pub goal: String,
    pub approval: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub kind: String,
    pub external_id: String,
    pub revision: String,
    pub title: String,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

impl Event {
    pub fn validate(&self) -> Result<(), String> {
        field("Event type", &self.kind, 80)?;
        field("External ID", &self.external_id, 160)?;
        field("Revision", &self.revision, 128)?;
        field("Title", &self.title, 320)?;
        if self.attributes.len() > 12
            || self
                .attributes
                .iter()
                .any(|(k, v)| field("Key", k, 64).is_err() || field("Value", v, 256).is_err())
            || serde_json::to_vec(self).map_err(|e| e.to_string())?.len() > 2048
        {
            return Err("Supply up to 12 short attributes and at most 2 KiB per event".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Approval,
    Queued,
    Running,
    Failed,
    Done,
    Skipped,
    Notified,
}

impl Phase {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Done | Self::Skipped | Self::Notified)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: Uuid,
    pub source: Uuid,
    pub event: Event,
    pub at: u64,
    pub stage: usize,
    pub phase: Phase,
    pub attempts: Vec<Attempt>,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub stage: usize,
    pub session: Uuid,
    pub at: u64,
    pub report: Option<Report>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub success: bool,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Save {
        rule: Rule,
    },
    Enable {
        source: Uuid,
        enabled: bool,
    },
    Remove {
        source: Uuid,
    },
    Scan {
        source: Uuid,
    },
    Decide {
        item: Uuid,
        stage: usize,
        attempts: usize,
        approve: bool,
    },
    CompleteScan {
        worker: Uuid,
        scan: Uuid,
        events: Vec<Event>,
        checkpoint: String,
        error: Option<String>,
    },
    FinishStep {
        worker: Uuid,
        report: Report,
    },
}
