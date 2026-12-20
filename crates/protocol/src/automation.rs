use crate::Uuid;
use serde::{Deserialize, Serialize};

/// Bound the history returned both by each helper and by a merged project query.
pub const REQUEST_LIMIT: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationAction {
    Factory {
        action: Box<crate::factory::Action>,
    },
    Read,
    Suggest,
    Record {
        controller: Uuid,
        /// None records a completed analysis with no new suggestion.
        suggestion: Option<Suggestion>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionStatus {
    Proposed,
    Accepted,
    Adjusted,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    /// Stable, scoped name reused when the user responds.
    pub pattern: String,
    pub status: SuggestionStatus,
    /// Short description of the evidence or user's decision.
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSuggestion {
    pub suggestion: Suggestion,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationMemory {
    pub reviewed_at: Option<u64>,
    pub suggestions: Vec<SavedSuggestion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRequest {
    pub session: Uuid,
    pub task: Option<String>,
    pub asked_at: u64,
    pub prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRepeat {
    pub session: Uuid,
    pub minutes: u32,
    pub instruction: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationContext {
    pub requests: Vec<UserRequest>,
    pub omitted_requests: usize,
    pub repeats: Vec<WorkerRepeat>,
    pub memory: AutomationMemory,
}
