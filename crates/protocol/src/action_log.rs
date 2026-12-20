use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSource {
    Ui,
    Web,
    Mcp,
    Helper,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// UTC Unix milliseconds when the operation began.
    pub timestamp_ms: u64,
    pub duration_us: u64,
    pub source: ActionSource,
    pub action: String,
    pub outcome: String,
    pub process_id: u32,
    /// Events lost to a full queue or a write failure in this process since its last write.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogQuery {
    pub source: Option<ActionSource>,
    pub since: u64,
    pub min_duration_ms: u64,
    pub limit: usize,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            source: None,
            since: 0,
            min_duration_ms: 0,
            limit: 100,
        }
    }
}

impl LogQuery {
    pub const MAX_LIMIT: usize = 500;

    pub fn matches(&self, record: &ActionRecord) -> bool {
        self.source.is_none_or(|s| s == record.source)
            && record.timestamp_ms >= self.since
            && record.duration_us / 1000 >= self.min_duration_ms
    }
}
