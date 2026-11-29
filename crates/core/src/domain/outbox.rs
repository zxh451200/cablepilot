use crate::domain::ids::DocumentId;
use crate::repository::OutboxEvent;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxMetadata {
    pub aggregate_type: Option<String>,
    pub aggregate_id: Option<DocumentId>,
    #[serde(default = "default_event_version")]
    pub event_version: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub occurred_at: Option<OffsetDateTime>,
}

impl Default for OutboxMetadata {
    fn default() -> Self {
        Self {
            aggregate_type: None,
            aggregate_id: None,
            event_version: 1,
            occurred_at: None,
        }
    }
}

fn default_event_version() -> i64 {
    1
}

#[derive(Debug, Clone)]
pub struct OutboxLease {
    pub event: OutboxEvent,
    pub lease_token: Uuid,
    pub attempt_count: i64,
    pub lease_until: OffsetDateTime,
}

pub const MAX_OUTBOX_ATTEMPTS: i64 = 20;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct OutboxStats {
    pub pending: i64,
    pub published: i64,
    pub retrying: i64,
    pub dead_lettered: i64,
}
