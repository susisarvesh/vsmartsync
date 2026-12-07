use std::collections::{HashMap, HashSet};

use chrono::Utc;
use uuid::Uuid;

use crate::common::{DevicePasswordVault, SecretError};
use crate::database::models::{DeviceUserRecord, SyncJobRecord, UserRecord};
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    SyncJobRepository, UserDeviceRepository, UserRepository, SET_USER, STATUS_CLAIMED,
    STATUS_FAILED, STATUS_PENDING, STATUS_RETRY, STATUS_SUCCEEDED,
};
use crate::database::DatabaseError;
use crate::domains::devices::DeviceStatus;
use crate::domains::users::UserStatus;

use super::{
    PlanError, QueuedDeviceUser, SyncError, SyncUserFailure, SyncUsersResult, SyncedDeviceUser,
    SYNC_USER_LIMIT,
};

const USER_NOT_FOUND: &str = "USER_NOT_FOUND";
const USER_DEVICE_NOT_FOUND: &str = "USER_DEVICE_NOT_FOUND";
const USER_INACTIVE: &str = "USER_INACTIVE";
const SYNC_NOT_QUEUED: &str = "SYNC_NOT_QUEUED";
const SYNC_NOT_CONFIRMED: &str = "SYNC_NOT_CONFIRMED";
const SYNC_JOB_FAILED: &str = "SYNC_JOB_FAILED";

/// Queue `set_user` for assigned users through the durable planner.
///
/// This does not call Matrix and does not set `provisioned_at`. `synced`
/// contains only users already confirmed on the device. A failed `set_user`
/// job is left in place and reported; it is not replaced.
#[allow(clippy::too_many_arguments)]
pub async fn sync_assigned_users(
    users: &UserRepository,
    devices: &DeviceRepository,
    assignments: &UserDeviceRepository,
    device_users: &DeviceUserRepository,
    enrollments: &EnrollmentRepository,
    credentials: &CredentialRepository,
    jobs: &SyncJobRepository,
    vault: &DevicePasswordVault,
    device_id: Uuid,
    user_ids: &[Uuid],
) -> Result<SyncUsersResult, SyncError> {
    let user_ids = unique_ids(user_ids);
    if user_ids.is_empty() {
        return Err(SyncError::NoUsers);
    }
    if user_ids.len() > SYNC_USER_LIMIT {
        return Err(SyncError::TooMany);
    }

    let device = devices
        .find_by_id(device_id)
        .await
        .map_err(map_db_error)?
        .ok_or(SyncError::DeviceNotFound)?;
    if DeviceStatus::parse(&device.status).map_err(|_| SyncError::Unavailable)?
        != DeviceStatus::Active
    {
        return Err(SyncError::DeviceInactive);
    }
    let _port = u16::try_from(device.port).map_err(|_| SyncError::InvalidPort)?;
    let password = vault
        .decrypt(&device.password_ciphertext)
        .map_err(map_secret_error)?;
    drop(password);

    let loaded_users = users.find_by_ids(&user_ids).await.map_err(map_db_error)?;
    let users_by_id: HashMap<Uuid, UserRecord> = loaded_users
        .into_iter()
        .map(|user| (user.id, user))
        .collect();
    let assigned = assignments
        .assigned_user_ids(device_id, &user_ids)
        .await
        .map_err(map_db_error)?;
    let assigned: HashSet<Uuid> = assigned.into_iter().collect();

    super::plan_device(
        enrollments,
        assignments,
        users,
        credentials,
        devices,
        device_users,
        jobs,
        device_id,
        Utc::now(),
    )
    .await
    .map_err(map_plan_error)?;

    let mappings = device_users
        .list_for_device(device_id)
        .await
        .map_err(map_db_error)?;
    let mappings_by_user: HashMap<Uuid, DeviceUserRecord> =
        mappings.into_iter().map(|row| (row.user_id, row)).collect();
    let existing = jobs
        .find_for_device_users(device_id, &user_ids)
        .await
        .map_err(map_job_error)?;
    let jobs_by_user = set_user_jobs(&existing);

    let mut synced = Vec::new();
    let mut queued = Vec::new();
    let mut failed = Vec::new();
    for user_id in user_ids {
        match classify_user(
            user_id,
            users_by_id.get(&user_id),
            assigned.contains(&user_id),
            mappings_by_user.get(&user_id),
            jobs_by_user.get(&user_id).copied(),
        ) {
            UserOutcome::Synced(row) => synced.push(row),
            UserOutcome::Queued(row) => queued.push(row),
            UserOutcome::Failed(row) => {
                tracing::warn!(
                    device_id = %device_id,
                    user_id = %row.user_id,
                    code = %row.code,
                    "user was not confirmed on the device"
                );
                failed.push(row);
            }
        }
    }

    tracing::info!(
        device_id = %device_id,
        synced = synced.len(),
        queued = queued.len(),
        failed = failed.len(),
        "planned assigned users for device sync"
    );

    Ok(SyncUsersResult {
        device_id,
        synced,
        queued,
        failed,
    })
}

enum UserOutcome {
    Synced(SyncedDeviceUser),
    Queued(QueuedDeviceUser),
    Failed(SyncUserFailure),
}

fn classify_user(
    user_id: Uuid,
    user: Option<&UserRecord>,
    assigned: bool,
    mapping: Option<&DeviceUserRecord>,
    job: Option<&SyncJobRecord>,
) -> UserOutcome {
    if !assigned {
        return UserOutcome::Failed(fail(user_id, user, USER_DEVICE_NOT_FOUND));
    }
    let Some(user) = user else {
        return UserOutcome::Failed(fail(user_id, None, USER_NOT_FOUND));
    };
    if let Some(provisioned_at) = mapping.and_then(|row| row.provisioned_at) {
        return UserOutcome::Synced(SyncedDeviceUser {
            user_id,
            username: user.username.clone(),
            matrix_user_id: mapping
                .map(|row| row.matrix_user_id.clone())
                .unwrap_or_default(),
            matrix_ref_user_id: mapping.map(|row| row.matrix_ref_user_id).unwrap_or(0),
            provisioned_at,
        });
    }
    if UserStatus::parse(&user.status).ok() != Some(UserStatus::Active) {
        return UserOutcome::Failed(fail(user_id, Some(user), USER_INACTIVE));
    }
    let Some(job) = job else {
        return UserOutcome::Failed(fail(user_id, Some(user), SYNC_NOT_QUEUED));
    };
    match job.status.as_str() {
        STATUS_PENDING | STATUS_CLAIMED | STATUS_RETRY => UserOutcome::Queued(QueuedDeviceUser {
            user_id,
            username: user.username.clone(),
            status: job.status.clone(),
        }),
        STATUS_FAILED => UserOutcome::Failed(fail(user_id, Some(user), failure_code(job))),
        STATUS_SUCCEEDED => UserOutcome::Failed(fail(user_id, Some(user), SYNC_NOT_CONFIRMED)),
        _ => UserOutcome::Failed(fail(user_id, Some(user), SYNC_NOT_QUEUED)),
    }
}

fn set_user_jobs(rows: &[SyncJobRecord]) -> HashMap<Uuid, &SyncJobRecord> {
    let mut chosen: HashMap<Uuid, &SyncJobRecord> = HashMap::new();
    for row in rows {
        if row.operation != SET_USER {
            continue;
        }
        match chosen.get(&row.user_id) {
            Some(current) if job_rank(current) >= job_rank(row) => {}
            _ => {
                chosen.insert(row.user_id, row);
            }
        }
    }
    chosen
}

fn job_rank(job: &SyncJobRecord) -> u8 {
    match job.status.as_str() {
        STATUS_CLAIMED => 5,
        STATUS_RETRY => 4,
        STATUS_PENDING => 3,
        STATUS_FAILED => 2,
        STATUS_SUCCEEDED => 1,
        _ => 0,
    }
}

fn failure_code(job: &SyncJobRecord) -> &str {
    job.last_error_code
        .as_deref()
        .filter(|code| is_stable_code(code))
        .unwrap_or(SYNC_JOB_FAILED)
}

fn is_stable_code(code: &str) -> bool {
    let mut chars = code.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && code.len() <= 64
        && chars.all(|character| {
            character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
        })
}

fn fail(user_id: Uuid, user: Option<&UserRecord>, code: &str) -> SyncUserFailure {
    SyncUserFailure {
        user_id,
        username: user.map(|row| row.username.clone()),
        code: code.to_string(),
    }
}

fn unique_ids(user_ids: &[Uuid]) -> Vec<Uuid> {
    let mut unique = Vec::new();
    for id in user_ids {
        if !unique.contains(id) {
            unique.push(*id);
        }
    }
    unique
}

fn map_secret_error(error: SecretError) -> SyncError {
    tracing::error!(error = %error, "device secret vault failed");
    match error {
        SecretError::Unavailable => SyncError::SecretUnavailable,
        SecretError::Corrupt => SyncError::SecretCorrupt,
    }
}

fn map_db_error(error: DatabaseError) -> SyncError {
    tracing::error!(error = %error, "user sync persistence failed");
    SyncError::Unavailable
}

fn map_job_error(error: crate::database::repositories::SyncJobError) -> SyncError {
    tracing::error!(error = %error, "user sync job lookup failed");
    SyncError::Unavailable
}

fn map_plan_error(error: PlanError) -> SyncError {
    match error {
        PlanError::DeviceNotFound => SyncError::DeviceNotFound,
        PlanError::DeviceInactive => SyncError::DeviceInactive,
        PlanError::Unavailable => SyncError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_user, map_plan_error, UserOutcome};
    use crate::database::models::{DeviceUserRecord, SyncJobRecord, UserRecord};
    use crate::database::repositories::{
        STATUS_CLAIMED, STATUS_FAILED, STATUS_PENDING, STATUS_RETRY, STATUS_SUCCEEDED,
    };
    use crate::domains::synchronization::PlanError;
    use crate::domains::synchronization::SyncError;
    use chrono::Utc;
    use uuid::Uuid;

    fn user(status: &str) -> UserRecord {
        let now = Utc::now();
        UserRecord {
            id: Uuid::new_v4(),
            username: "DoorUser".into(),
            status: status.into(),
            matrix_user_id: None,
            short_name: None,
            full_name: None,
            reference_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn job(user_id: Uuid, status: &str, code: Option<&str>) -> SyncJobRecord {
        let now = Utc::now();
        SyncJobRecord {
            id: Uuid::new_v4(),
            device_id: Uuid::new_v4(),
            user_id,
            enrollment_id: None,
            operation: "set_user".into(),
            status: status.into(),
            attempt_count: 1,
            claim_generation: 1,
            next_attempt_at: None,
            last_error_code: code.map(str::to_string),
            claimed_at: None,
            finished_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn mapping(user_id: Uuid, provisioned: bool) -> DeviceUserRecord {
        let now = Utc::now();
        DeviceUserRecord {
            id: Uuid::new_v4(),
            user_id,
            device_id: Uuid::new_v4(),
            matrix_user_id: "VS000001".into(),
            matrix_ref_user_id: 10_000_001,
            provisioned_at: provisioned.then_some(now),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn unfinished_jobs_are_not_synced() {
        let person = user("active");
        for status in [STATUS_PENDING, STATUS_CLAIMED, STATUS_RETRY] {
            let row = job(person.id, status, None);
            let outcome = classify_user(person.id, Some(&person), true, None, Some(&row));
            match outcome {
                UserOutcome::Queued(queued) => assert_eq!(queued.status, status),
                UserOutcome::Synced(_) | UserOutcome::Failed(_) => {
                    panic!("unfinished job was reported as finished")
                }
            }
        }
    }

    #[test]
    fn a_failed_job_stays_failed() {
        let person = user("active");
        let row = job(person.id, STATUS_FAILED, Some("MATRIX_AUTH_FAILED"));
        let outcome = classify_user(person.id, Some(&person), true, None, Some(&row));
        match outcome {
            UserOutcome::Failed(failure) => assert_eq!(failure.code, "MATRIX_AUTH_FAILED"),
            UserOutcome::Synced(_) | UserOutcome::Queued(_) => panic!("failed job was not failed"),
        }
    }

    #[test]
    fn confirmed_provisioning_is_synced_and_a_succeeded_job_alone_is_not() {
        let person = user("active");
        let confirmed = mapping(person.id, true);
        match classify_user(person.id, Some(&person), true, Some(&confirmed), None) {
            UserOutcome::Synced(row) => {
                assert_eq!(row.matrix_user_id, "VS000001");
                assert!(row.provisioned_at == confirmed.provisioned_at.unwrap());
            }
            UserOutcome::Queued(_) | UserOutcome::Failed(_) => panic!("confirmed user was omitted"),
        }
        let succeeded = job(person.id, STATUS_SUCCEEDED, None);
        match classify_user(person.id, Some(&person), true, None, Some(&succeeded)) {
            UserOutcome::Failed(failure) => assert_eq!(failure.code, "SYNC_NOT_CONFIRMED"),
            UserOutcome::Synced(_) | UserOutcome::Queued(_) => {
                panic!("succeeded job was treated as provisioning")
            }
        }
    }

    #[test]
    fn planner_database_failure_is_a_command_error() {
        assert_eq!(
            map_plan_error(PlanError::Unavailable),
            SyncError::Unavailable
        );
        assert_eq!(
            map_plan_error(PlanError::DeviceInactive),
            SyncError::DeviceInactive
        );
    }
}
