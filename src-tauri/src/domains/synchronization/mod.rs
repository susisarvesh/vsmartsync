//! Queue assigned application users for a COSEC device.
//!
//! `sync_assigned_users` plans durable jobs. It does not call Matrix. The
//! worker executes `set_user` and `set_pin` and records `provisioned_at` only
//! after the adapter confirms `set_user`. Failed jobs stay failed until
//! `retry_sync_job` puts that same row back to `pending`.

mod lease;
mod planner;
mod retry;
mod service;
mod worker;

#[cfg(test)]
mod live;
#[cfg(test)]
mod worker_live;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub use lease::{
    LeaseError, SyncWorkerConfig, DEFAULT_SYNC_IDLE, DEFAULT_SYNC_INITIAL_BACKOFF,
    DEFAULT_SYNC_MAX_ATTEMPTS, DEFAULT_SYNC_MAX_BACKOFF, RECOMMENDED_SYNC_LEASE,
};
pub use planner::{
    plan_device, PlanError, PlanReport, PlannedJob, SkippedAssignment, SKIP_CREDENTIAL_INACTIVE,
    SKIP_CREDENTIAL_MISSING, SKIP_CREDENTIAL_OWNERSHIP, SKIP_CREDENTIAL_UNSUPPORTED,
    SKIP_ENROLLMENT_NOT_DESIRED, SKIP_USER_INACTIVE, SKIP_USER_MISSING,
};
pub use retry::{retry_sync_job, RetriedSyncJob, SyncRetryError};
pub use service::sync_assigned_users;
pub use worker::{
    run_once, run_sync_worker, run_until_shutdown, shutdown_channel, DeviceCallGate, SyncContext,
    SyncShutdown, WorkerPass, SYNC_ENROLLMENT_MISMATCH, SYNC_ENROLLMENT_NOT_DESIRED,
    SYNC_ENROLLMENT_REQUIRED, SYNC_OPERATION_UNSUPPORTED, SYNC_USER_INVALID,
    SYNC_USER_NOT_PROVISIONED,
};

pub const SYNC_USER_LIMIT: usize = 200;

/// Matrix `name` is optional and limited to 15 alphanumeric characters.
/// Usernames outside that limit are omitted; identity still uses `user-id`.
pub fn matrix_display_name(username: &str) -> Option<String> {
    let value = username.trim();
    if value.is_empty() || value.chars().count() > 15 {
        return None;
    }
    if !value.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(value.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedDeviceUser {
    pub user_id: Uuid,
    pub username: String,
    pub matrix_user_id: String,
    pub matrix_ref_user_id: i64,
    pub provisioned_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncUserFailure {
    pub user_id: Uuid,
    pub username: Option<String>,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedDeviceUser {
    pub user_id: Uuid,
    pub username: String,
    /// `pending`, `claimed`, or `retry`. A queued job is not provisioning.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncUsersResult {
    pub device_id: Uuid,
    /// Users whose `device_users.provisioned_at` is already set.
    pub synced: Vec<SyncedDeviceUser>,
    /// Requested users with a `set_user` job that has not finished.
    pub queued: Vec<QueuedDeviceUser>,
    pub failed: Vec<SyncUserFailure>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SyncError {
    #[error("DEVICE_NOT_FOUND")]
    DeviceNotFound,
    #[error("DEVICE_INACTIVE")]
    DeviceInactive,
    #[error("DEVICE_INVALID_PORT")]
    InvalidPort,
    #[error("DEVICE_SECRET_UNAVAILABLE")]
    SecretUnavailable,
    #[error("DEVICE_SECRET_CORRUPT")]
    SecretCorrupt,
    #[error("SYNC_NO_USERS")]
    NoUsers,
    #[error("SYNC_TOO_MANY")]
    TooMany,
    #[error("DATABASE_UNAVAILABLE")]
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::matrix_display_name;

    #[test]
    fn display_name_keeps_short_alphanumeric_usernames() {
        assert_eq!(matrix_display_name(" DoorUser1 "), Some("DoorUser1".into()));
        assert_eq!(matrix_display_name("John Doe"), None);
        assert_eq!(matrix_display_name("ThisNameIsTooLong"), None);
        assert_eq!(matrix_display_name(""), None);
    }
}
