//! Explicit retry of one failed sync job.
//!
//! Ordinary planning does not call this. The same row returns to `pending`.
//! Matrix is not called here. A timeout on the previous attempt is not proof
//! that the device rejected the write; `set_user` and `set_pin` send the same
//! documented fields again when the worker runs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::common::{DevicePasswordVault, SecretError};
use crate::database::models::SyncJobRecord;
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentListQuery,
    EnrollmentRepository, SyncJobError, SyncJobRepository, UserDeviceRepository, UserRepository,
    DELETE_USER, SET_PIN, SET_USER, STATUS_FAILED,
};
use crate::database::DatabaseError;
use crate::domains::credentials::{CredentialStatus, CredentialType};
use crate::domains::devices::DeviceStatus;
use crate::domains::enrollments::EnrollmentStatus;
use crate::domains::users::UserStatus;

/// A failed job after it has been made eligible for the existing worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetriedSyncJob {
    pub id: Uuid,
    pub device_id: Uuid,
    pub user_id: Uuid,
    pub operation: String,
    pub status: String,
    pub attempt_count: i32,
    pub claim_generation: i64,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SyncRetryError {
    #[error("SYNC_JOB_NOT_FOUND")]
    NotFound,
    #[error("SYNC_JOB_NOT_FAILED")]
    NotFailed,
    #[error("SYNC_JOB_CONFLICT")]
    Conflict,
    #[error("SYNC_OPERATION_UNSUPPORTED")]
    Unsupported,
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
    #[error("USER_NOT_FOUND")]
    UserNotFound,
    #[error("USER_INACTIVE")]
    UserInactive,
    #[error("USER_DELETION_IN_PROGRESS")]
    DeletionInProgress,
    #[error("SYNC_NOT_ELIGIBLE")]
    NotEligible,
    #[error("SYNC_ALREADY_PROVISIONED")]
    AlreadyProvisioned,
    #[error("SYNC_USER_NOT_PROVISIONED")]
    NotProvisioned,
    #[error("SYNC_ENROLLMENT_REQUIRED")]
    EnrollmentRequired,
    #[error("SYNC_ENROLLMENT_MISMATCH")]
    EnrollmentMismatch,
    #[error("SYNC_ENROLLMENT_NOT_DESIRED")]
    EnrollmentNotDesired,
    #[error("CREDENTIAL_MISSING")]
    CredentialMissing,
    #[error("CREDENTIAL_INACTIVE")]
    CredentialInactive,
    #[error("CREDENTIAL_OWNERSHIP")]
    CredentialOwnership,
    #[error("CREDENTIAL_SYNC_UNSUPPORTED")]
    CredentialUnsupported,
    #[error("DATABASE_UNAVAILABLE")]
    Unavailable,
}

/// Requeue one failed job for the worker that is already running.
///
/// Authentication is not implemented. This is a local operator action, like
/// `sync_assigned_users`, and it does not accept a role from the caller.
/// There is no audit table; the log records the job, device, user, and
/// operation only.
#[allow(clippy::too_many_arguments)]
pub async fn retry_sync_job(
    jobs: &SyncJobRepository,
    users: &UserRepository,
    devices: &DeviceRepository,
    assignments: &UserDeviceRepository,
    device_users: &DeviceUserRepository,
    enrollments: &EnrollmentRepository,
    credentials: &CredentialRepository,
    vault: &DevicePasswordVault,
    job_id: Uuid,
    now: DateTime<Utc>,
) -> Result<RetriedSyncJob, SyncRetryError> {
    let job = jobs
        .find_by_id(job_id)
        .await
        .map_err(map_job_error)?
        .ok_or(SyncRetryError::NotFound)?;
    if job.status != STATUS_FAILED {
        return Err(SyncRetryError::NotFailed);
    }
    if job.operation == DELETE_USER || (job.operation != SET_USER && job.operation != SET_PIN) {
        return Err(SyncRetryError::Unsupported);
    }
    validate_target(
        users,
        devices,
        assignments,
        device_users,
        enrollments,
        credentials,
        vault,
        &job,
    )
    .await?;

    let updated = jobs
        .requeue_failed(job.id, job.claim_generation, now)
        .await
        .map_err(map_job_error)?;
    let Some(updated) = updated else {
        return Err(lost_race(jobs, job.id).await);
    };
    tracing::info!(
        job_id = %updated.id,
        device_id = %updated.device_id,
        user_id = %updated.user_id,
        operation = %updated.operation,
        claim_generation = updated.claim_generation,
        "requeued failed sync job"
    );
    Ok(RetriedSyncJob {
        id: updated.id,
        device_id: updated.device_id,
        user_id: updated.user_id,
        operation: updated.operation,
        status: updated.status,
        attempt_count: updated.attempt_count,
        claim_generation: updated.claim_generation,
    })
}

#[allow(clippy::too_many_arguments)]
async fn validate_target(
    users: &UserRepository,
    devices: &DeviceRepository,
    assignments: &UserDeviceRepository,
    device_users: &DeviceUserRepository,
    enrollments: &EnrollmentRepository,
    credentials: &CredentialRepository,
    vault: &DevicePasswordVault,
    job: &SyncJobRecord,
) -> Result<(), SyncRetryError> {
    let device = devices
        .find_by_id(job.device_id)
        .await
        .map_err(map_db_error)?
        .ok_or(SyncRetryError::DeviceNotFound)?;
    if DeviceStatus::parse(&device.status).map_err(|_| SyncRetryError::Unavailable)?
        != DeviceStatus::Active
    {
        return Err(SyncRetryError::DeviceInactive);
    }
    if u16::try_from(device.port).is_err() {
        return Err(SyncRetryError::InvalidPort);
    }
    let password = vault
        .decrypt(&device.password_ciphertext)
        .map_err(map_secret_error)?;
    drop(password);

    let user = users
        .find_by_id(job.user_id)
        .await
        .map_err(map_db_error)?
        .ok_or(SyncRetryError::UserNotFound)?;
    if UserStatus::parse(&user.status).map_err(|_| SyncRetryError::Unavailable)?
        != UserStatus::Active
    {
        return Err(SyncRetryError::UserInactive);
    }

    let provisioned = device_users
        .find_by_user_and_device(job.user_id, job.device_id)
        .await
        .map_err(map_db_error)?
        .is_some_and(|mapping| mapping.provisioned_at.is_some());

    if job.operation == SET_PIN {
        return validate_pin(enrollments, credentials, job, provisioned).await;
    }
    if provisioned {
        return Err(SyncRetryError::AlreadyProvisioned);
    }
    let assigned = assignments
        .contains_pair(job.user_id, job.device_id)
        .await
        .map_err(map_db_error)?;
    if assigned || has_desired_enrollment(enrollments, job.user_id, job.device_id).await? {
        return Ok(());
    }
    Err(SyncRetryError::NotEligible)
}

async fn validate_pin(
    enrollments: &EnrollmentRepository,
    credentials: &CredentialRepository,
    job: &SyncJobRecord,
    provisioned: bool,
) -> Result<(), SyncRetryError> {
    let Some(enrollment_id) = job.enrollment_id else {
        return Err(SyncRetryError::EnrollmentRequired);
    };
    let enrollment = enrollments
        .find_by_id(enrollment_id)
        .await
        .map_err(map_db_error)?
        .ok_or(SyncRetryError::EnrollmentRequired)?;
    if enrollment.user_id != job.user_id || enrollment.device_id != job.device_id {
        return Err(SyncRetryError::EnrollmentMismatch);
    }
    let desired = matches!(
        EnrollmentStatus::parse(&enrollment.status),
        Ok(EnrollmentStatus::Pending | EnrollmentStatus::Active)
    );
    if !desired {
        return Err(SyncRetryError::EnrollmentNotDesired);
    }
    let credential = credentials
        .find_by_id(enrollment.credential_id)
        .await
        .map_err(map_db_error)?
        .ok_or(SyncRetryError::CredentialMissing)?;
    if credential.user_id != job.user_id {
        return Err(SyncRetryError::CredentialOwnership);
    }
    if CredentialStatus::parse(&credential.status).ok() != Some(CredentialStatus::Active) {
        return Err(SyncRetryError::CredentialInactive);
    }
    if CredentialType::parse(&credential.credential_type).ok() != Some(CredentialType::Pin) {
        return Err(SyncRetryError::CredentialUnsupported);
    }
    if !provisioned {
        return Err(SyncRetryError::NotProvisioned);
    }
    Ok(())
}

async fn has_desired_enrollment(
    enrollments: &EnrollmentRepository,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<bool, SyncRetryError> {
    for status in [
        EnrollmentStatus::Pending.as_str(),
        EnrollmentStatus::Active.as_str(),
    ] {
        let page = enrollments
            .list(&EnrollmentListQuery {
                user_id: Some(user_id),
                device_id: Some(device_id),
                status: Some(status.to_string()),
                limit: Some(1),
                ..EnrollmentListQuery::default()
            })
            .await
            .map_err(map_db_error)?;
        if !page.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn lost_race(jobs: &SyncJobRepository, id: Uuid) -> SyncRetryError {
    match jobs.find_by_id(id).await {
        Ok(Some(row)) if row.status != STATUS_FAILED => SyncRetryError::NotFailed,
        Ok(Some(_) | None) => SyncRetryError::Conflict,
        Err(_) => SyncRetryError::Unavailable,
    }
}

fn map_secret_error(error: SecretError) -> SyncRetryError {
    tracing::error!(error = %error, "device secret vault failed during sync retry");
    match error {
        SecretError::Unavailable => SyncRetryError::SecretUnavailable,
        SecretError::Corrupt => SyncRetryError::SecretCorrupt,
    }
}

fn map_db_error(error: DatabaseError) -> SyncRetryError {
    tracing::error!(error = %error, "sync retry persistence failed");
    SyncRetryError::Unavailable
}

fn map_job_error(error: SyncJobError) -> SyncRetryError {
    match error {
        SyncJobError::Conflict => SyncRetryError::Conflict,
        SyncJobError::DeletionStarted => SyncRetryError::DeletionInProgress,
        SyncJobError::Rejected | SyncJobError::Database(_) => {
            tracing::error!(error = %error, "sync retry job update failed");
            SyncRetryError::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SyncRetryError;

    #[test]
    fn retry_errors_are_stable_codes_without_secrets() {
        let samples = [
            SyncRetryError::NotFound,
            SyncRetryError::NotFailed,
            SyncRetryError::Conflict,
            SyncRetryError::Unsupported,
            SyncRetryError::DeviceNotFound,
            SyncRetryError::DeviceInactive,
            SyncRetryError::InvalidPort,
            SyncRetryError::SecretUnavailable,
            SyncRetryError::SecretCorrupt,
            SyncRetryError::UserNotFound,
            SyncRetryError::UserInactive,
            SyncRetryError::DeletionInProgress,
            SyncRetryError::NotEligible,
            SyncRetryError::AlreadyProvisioned,
            SyncRetryError::NotProvisioned,
            SyncRetryError::EnrollmentRequired,
            SyncRetryError::EnrollmentMismatch,
            SyncRetryError::EnrollmentNotDesired,
            SyncRetryError::CredentialMissing,
            SyncRetryError::CredentialInactive,
            SyncRetryError::CredentialOwnership,
            SyncRetryError::CredentialUnsupported,
            SyncRetryError::Unavailable,
        ];
        for error in samples {
            let text = error.to_string();
            assert!(text.chars().next().unwrap().is_ascii_uppercase());
            assert!(!text.contains(' '));
            assert!(!text.to_lowercase().contains("password"));
            assert!(!text.contains("91827364"));
            assert!(!text.contains("door-secret-77"));
        }
    }
}
