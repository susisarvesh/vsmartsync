use chrono::{DateTime, Utc};
use sqlx::FromRow;
use uuid::Uuid;

/// One durable device operation. `last_error_code` is a short stable code.
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct SyncJobRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    pub user_id: Uuid,
    pub enrollment_id: Option<Uuid>,
    pub operation: String,
    pub status: String,
    pub attempt_count: i32,
    /// Identity of the latest claim. Completion must present this value.
    pub claim_generation: i64,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_error_code: Option<String>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
