//! Delete a person locally and on every Matrix device that already has them.
//!
//! Hardware delete is `users?action=delete`. The CGI path stays in `matrix`.
//! Local rows are removed only after every device delete succeeds, so a
//! failed door does not leave the person only in the software. A pending,
//! claimed, retry, or failed sync job stops the delete before the first
//! device call. The deletion marker is committed before that call and cleared
//! if a device call or the local cleanup does not finish. After every device
//! call succeeds, succeeded history and the local person rows are removed in
//! one transaction.
//!
//! A worker that has already started its Matrix HTTP call is not stopped by
//! the marker. The marker only blocks new jobs, retries, and a claimed job
//! that has not called the device yet. A marker left by an earlier attempt
//! lets this delete continue. Before the first device call, this delete
//! acquires the `delete` operation lease in its own transaction. An unexpired
//! provision or delete lease sends no device request. Before each later
//! device, the same delete generation is renewed in its own transaction. An
//! expired or replaced generation sends no further request. Renewal cannot
//! cancel a request the device has already accepted, and it cannot stop
//! another operation from acquiring after this lease has expired. Only that
//! delete generation may clear the marker, release the lease, or remove
//! local rows.

use std::future::Future;

use chrono::{Duration, Utc};
use uuid::Uuid;

use crate::common::{DevicePasswordVault, SecretError};
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    EnrollmentSessionRepository, LocalRemovalError, MatrixOperation, MatrixOperationLeaseError,
    SyncJobRepository, UserDeviceRepository, UserRepository,
};
use crate::database::DatabaseError;
use crate::matrix::{MatrixAdapter, MatrixAdapterError};

use super::UserError;

/// How long this delete may be the only Matrix caller for the person.
///
/// One device call uses a 30-second HTTP timeout, so a single door fits.
/// Several doors in one delete can outlive 120 seconds. Expiry lets a later
/// operation acquire the next generation. It does not cancel a request already
/// sent, and this attempt cannot clear that generation or remove local rows.
const DELETE_LEASE: Duration = Duration::seconds(120);

/// Why this delete stopped. `Release` may clear this generation. `Hold`
/// leaves the marker and the lease unchanged.
enum DeleteStop {
    Release(UserError),
    Hold(UserError),
}

#[allow(clippy::too_many_arguments)]
pub async fn delete_user(
    users: &UserRepository,
    devices: &DeviceRepository,
    device_users: &DeviceUserRepository,
    assignments: &UserDeviceRepository,
    credentials: &CredentialRepository,
    enrollments: &EnrollmentRepository,
    sessions: &EnrollmentSessionRepository,
    jobs: &SyncJobRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    user_id: Uuid,
) -> Result<(), UserError> {
    delete_user_before_local_commit(
        users,
        devices,
        device_users,
        assignments,
        credentials,
        enrollments,
        sessions,
        jobs,
        vault,
        matrix,
        user_id,
        std::future::ready(()),
        std::future::ready(()),
    )
    .await
}

/// Same deletion as [`delete_user`].
///
/// `before_device_calls` runs after the delete lease commits and before the
/// first device request. `before_local_commit` runs after every device call
/// has succeeded and before the local transaction begins.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn delete_user_before_local_commit<BeforeHttp, BeforeCommit>(
    users: &UserRepository,
    devices: &DeviceRepository,
    device_users: &DeviceUserRepository,
    assignments: &UserDeviceRepository,
    credentials: &CredentialRepository,
    enrollments: &EnrollmentRepository,
    sessions: &EnrollmentSessionRepository,
    jobs: &SyncJobRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    user_id: Uuid,
    before_device_calls: BeforeHttp,
    before_local_commit: BeforeCommit,
) -> Result<(), UserError>
where
    BeforeHttp: Future<Output = ()> + Send,
    BeforeCommit: Future<Output = ()> + Send,
{
    delete_user_before_next_device(
        users,
        devices,
        device_users,
        assignments,
        credentials,
        enrollments,
        sessions,
        jobs,
        vault,
        matrix,
        user_id,
        before_device_calls,
        before_local_commit,
        std::future::ready(()),
        false,
    )
    .await
}

/// Same deletion as [`delete_user_before_local_commit`].
///
/// `before_next_device` runs after a device delete has returned and before
/// the next door's lease renewal. `fail_renew` reports a renewal database
/// failure without writing the lease or sending another device request.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn delete_user_before_next_device<BeforeHttp, BeforeCommit, BeforeNext>(
    users: &UserRepository,
    devices: &DeviceRepository,
    device_users: &DeviceUserRepository,
    _assignments: &UserDeviceRepository,
    _credentials: &CredentialRepository,
    _enrollments: &EnrollmentRepository,
    _sessions: &EnrollmentSessionRepository,
    _jobs: &SyncJobRepository,
    vault: &DevicePasswordVault,
    matrix: &MatrixAdapter,
    user_id: Uuid,
    before_device_calls: BeforeHttp,
    before_local_commit: BeforeCommit,
    before_next_device: BeforeNext,
    fail_renew: bool,
) -> Result<(), UserError>
where
    BeforeHttp: Future<Output = ()> + Send,
    BeforeCommit: Future<Output = ()> + Send,
    BeforeNext: Future<Output = ()> + Send,
{
    let user = users
        .find_by_id(user_id)
        .await
        .map_err(map_db_error)?
        .ok_or(UserError::NotFound)?;

    users
        .begin_local_deletion(user.id)
        .await
        .map_err(map_local_removal)?;

    let now = Utc::now();
    let lease = match users
        .acquire_matrix_operation(user.id, MatrixOperation::Delete, now, now + DELETE_LEASE)
        .await
    {
        Ok(lease) => lease,
        Err(error) => return Err(map_acquire_error(error)),
    };
    let generation = lease.generation;

    let outcome = async {
        before_device_calls.await;
        let mappings = device_users
            .list_for_user(user.id)
            .await
            .map_err(|error| DeleteStop::Release(map_db_error(error)))?;
        let mut before_next_device = Some(before_next_device);
        for (index, mapping) in mappings.into_iter().enumerate() {
            if index > 0 {
                if let Some(hook) = before_next_device.take() {
                    hook.await;
                }
                renew_delete_lease(users, user.id, generation, fail_renew).await?;
            }
            let device = devices
                .find_by_id(mapping.device_id)
                .await
                .map_err(|error| DeleteStop::Release(map_db_error(error)))?
                .ok_or(DeleteStop::Release(UserError::Unavailable))?;
            let password = vault
                .decrypt(&device.password_ciphertext)
                .map_err(|error| DeleteStop::Release(map_secret_error(error)))?;
            let port = u16::try_from(device.port)
                .map_err(|_| DeleteStop::Release(UserError::InvalidArgument))?;
            tracing::info!(
                user_id = %user.id,
                device_id = %device.id,
                "deleting user on device"
            );
            matrix
                .delete_user(
                    &device.host,
                    port,
                    &device.username,
                    &password,
                    &mapping.matrix_user_id,
                )
                .await
                .map_err(|error| DeleteStop::Release(map_matrix_error(error)))?;
        }

        before_local_commit.await;
        users
            .commit_local_removal_for_delete_lease(user.id, generation)
            .await
            .map_err(|error| DeleteStop::Release(map_local_removal(error)))?;
        Ok(())
    }
    .await;
    let Err(stopped) = outcome else {
        tracing::info!(user_id = %user.id, "deleted user locally and on assigned devices");
        return Ok(());
    };
    let error = match stopped {
        DeleteStop::Hold(error) => return Err(error),
        DeleteStop::Release(error) => error,
    };
    match users.abandon_matched_deletion(user.id, generation).await {
        Ok(()) => return Err(error),
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            tracing::info!(
                user_id = %user.id,
                generation,
                "delete lease release left the current lease unchanged"
            );
            return Err(error);
        }
        Err(MatrixOperationLeaseError::NotFound) => return Err(error),
        Err(clear_error) => {
            tracing::error!(
                delete_error = %error,
                clear_error = %clear_error,
                user_id = %user.id,
                "deletion marker was not cleared"
            );
            return Err(UserError::Unavailable);
        }
    }
}

async fn renew_delete_lease(
    users: &UserRepository,
    user_id: Uuid,
    generation: i64,
    fail_renew: bool,
) -> Result<(), DeleteStop> {
    if fail_renew {
        tracing::error!(user_id = %user_id, "delete lease was not renewed");
        return Err(DeleteStop::Hold(UserError::Unavailable));
    }
    let now = Utc::now();
    match users
        .renew_matrix_operation(
            user_id,
            MatrixOperation::Delete,
            generation,
            now,
            now + DELETE_LEASE,
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(
            MatrixOperationLeaseError::Expired
            | MatrixOperationLeaseError::Stale
            | MatrixOperationLeaseError::Inconsistent,
        ) => Err(DeleteStop::Release(UserError::MatrixOperationStale)),
        Err(MatrixOperationLeaseError::NotFound) => Err(DeleteStop::Release(UserError::NotFound)),
        Err(error) => {
            tracing::error!(error = %error, user_id = %user_id, "delete lease was not renewed");
            Err(DeleteStop::Hold(UserError::Unavailable))
        }
    }
}

fn map_local_removal(error: LocalRemovalError) -> UserError {
    match error {
        LocalRemovalError::NotFound => UserError::NotFound,
        LocalRemovalError::Blocked => UserError::HasSyncJobs,
        LocalRemovalError::Stale => UserError::MatrixOperationStale,
        LocalRemovalError::Database(error) => map_db_error(error),
    }
}

fn map_acquire_error(error: MatrixOperationLeaseError) -> UserError {
    match error {
        MatrixOperationLeaseError::Busy => UserError::MatrixOperationBusy,
        MatrixOperationLeaseError::Blocked => UserError::HasSyncJobs,
        MatrixOperationLeaseError::NotFound => UserError::NotFound,
        other => {
            tracing::error!(error = %other, "delete lease was not acquired");
            UserError::Unavailable
        }
    }
}

fn map_db_error(error: DatabaseError) -> UserError {
    tracing::error!(error = %error, "user delete persistence failed");
    UserError::Unavailable
}

fn map_secret_error(error: SecretError) -> UserError {
    tracing::error!(error = %error, "device secret vault failed");
    match error {
        SecretError::Unavailable => UserError::SecretUnavailable,
        SecretError::Corrupt => UserError::SecretCorrupt,
    }
}

fn map_matrix_error(error: MatrixAdapterError) -> UserError {
    match error {
        MatrixAdapterError::Timeout => UserError::Timeout,
        MatrixAdapterError::Unreachable => UserError::Unreachable,
        MatrixAdapterError::AuthFailed => UserError::AuthFailed,
        MatrixAdapterError::BadResponse => UserError::BadResponse,
        MatrixAdapterError::InvalidTarget | MatrixAdapterError::InvalidArgument => {
            UserError::InvalidArgument
        }
        MatrixAdapterError::ApiError { code } => UserError::ApiError { code },
    }
}
