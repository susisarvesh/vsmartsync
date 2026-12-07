//! Turn persisted device assignments and enrollments into durable jobs.
//!
//! `user_devices` can queue `set_user`. Enrollments can queue `set_user` and,
//! after that user is provisioned, `set_pin`. This does not call a Matrix
//! device and does not change enrollment status. Card, face, and `enrolluser`
//! capture are not queued.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

use crate::database::models::SyncJobRecord;
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentListQuery,
    EnrollmentRepository, NewSyncJob, SyncJobError, SyncJobRepository, UserDeviceRepository,
    UserRepository, ENROLLMENT_LIST_MAX_LIMIT, SET_PIN, SET_USER, STATUS_SUCCEEDED,
    USER_DEVICE_LIST_LIMIT,
};
use crate::database::DatabaseError;
use crate::domains::credentials::{CredentialStatus, CredentialType};
use crate::domains::devices::DeviceStatus;
use crate::domains::enrollments::EnrollmentStatus;
use crate::domains::users::UserStatus;

pub const SKIP_USER_MISSING: &str = "USER_MISSING";
pub const SKIP_USER_INACTIVE: &str = "USER_INACTIVE";
pub const SKIP_CREDENTIAL_MISSING: &str = "CREDENTIAL_MISSING";
pub const SKIP_CREDENTIAL_INACTIVE: &str = "CREDENTIAL_INACTIVE";
pub const SKIP_CREDENTIAL_OWNERSHIP: &str = "CREDENTIAL_OWNERSHIP";
pub const SKIP_CREDENTIAL_UNSUPPORTED: &str = "CREDENTIAL_SYNC_UNSUPPORTED";
pub const SKIP_ENROLLMENT_NOT_DESIRED: &str = "ENROLLMENT_NOT_DESIRED";
pub const SKIP_USER_DELETION: &str = "USER_DELETION_IN_PROGRESS";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedJob {
    pub id: Uuid,
    pub user_id: Uuid,
    pub enrollment_id: Option<Uuid>,
    pub operation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedAssignment {
    pub enrollment_id: Uuid,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReport {
    pub device_id: Uuid,
    pub created: Vec<PlannedJob>,
    pub already_present: u64,
    pub skipped: Vec<SkippedAssignment>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PlanError {
    #[error("DEVICE_NOT_FOUND")]
    DeviceNotFound,
    #[error("DEVICE_INACTIVE")]
    DeviceInactive,
    #[error("DATABASE_UNAVAILABLE")]
    Unavailable,
}

struct Assignment {
    enrollment_id: Uuid,
    user_id: Uuid,
    credential_id: Uuid,
    status: String,
    created_at: DateTime<Utc>,
}

enum AssignmentKind {
    Skip(&'static str),
    /// Person should exist on the device. No verified credential operation.
    Presence,
    Pin,
}

struct JobIndex {
    statuses: HashMap<(Uuid, String), Vec<String>>,
}

impl JobIndex {
    fn from_rows(rows: &[SyncJobRecord]) -> Self {
        let mut statuses = HashMap::new();
        for row in rows {
            statuses
                .entry((row.user_id, row.operation.clone()))
                .or_insert_with(Vec::new)
                .push(row.status.clone());
        }
        Self { statuses }
    }

    fn has_any(&self, user_id: Uuid, operation: &str) -> bool {
        self.statuses
            .get(&(user_id, operation.to_string()))
            .is_some_and(|rows| !rows.is_empty())
    }

    fn has_succeeded(&self, user_id: Uuid, operation: &str) -> bool {
        self.statuses
            .get(&(user_id, operation.to_string()))
            .is_some_and(|rows| rows.iter().any(|status| status == STATUS_SUCCEEDED))
    }

    fn note(&mut self, user_id: Uuid, operation: &str, status: &str) {
        self.statuses
            .entry((user_id, operation.to_string()))
            .or_default()
            .push(status.to_string());
    }
}

/// Plan one device from `user_devices` assignments and desired enrollments.
///
/// An active assigned user who is not provisioned gets one `set_user` job.
/// A PIN job is created only after `set_user` has succeeded or the person is
/// already provisioned. Any existing `set_user` row, including a failed one,
/// blocks another. Creating a job does not activate the enrollment or set
/// `provisioned_at`.
#[allow(clippy::too_many_arguments)]
pub async fn plan_device(
    enrollments: &EnrollmentRepository,
    assignments: &UserDeviceRepository,
    users: &UserRepository,
    credentials: &CredentialRepository,
    devices: &DeviceRepository,
    device_users: &DeviceUserRepository,
    jobs: &SyncJobRepository,
    device_id: Uuid,
    now: DateTime<Utc>,
) -> Result<PlanReport, PlanError> {
    let device = devices
        .find_by_id(device_id)
        .await
        .map_err(unavailable)?
        .ok_or(PlanError::DeviceNotFound)?;
    if DeviceStatus::parse(&device.status).map_err(|_| PlanError::Unavailable)?
        != DeviceStatus::Active
    {
        return Err(PlanError::DeviceInactive);
    }

    let enrollment_rows = load_assignments(enrollments, device_id).await?;
    let assigned_user_ids = load_assigned_users(assignments, device_id).await?;
    let mut user_ids: HashSet<Uuid> = enrollment_rows.iter().map(|row| row.user_id).collect();
    user_ids.extend(assigned_user_ids.iter().copied());
    let user_ids: Vec<Uuid> = user_ids.into_iter().collect();
    let credential_ids: Vec<Uuid> = enrollment_rows
        .iter()
        .map(|row| row.credential_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let user_rows = users.find_by_ids(&user_ids).await.map_err(unavailable)?;
    let credential_rows = credentials
        .find_by_ids(&credential_ids)
        .await
        .map_err(unavailable)?;
    let mappings = device_users
        .list_for_device(device_id)
        .await
        .map_err(unavailable)?;
    let existing = jobs
        .find_for_device_users(device_id, &user_ids)
        .await
        .map_err(job_error)?;

    let users_by_id: HashMap<Uuid, _> = user_rows.into_iter().map(|row| (row.id, row)).collect();
    let credentials_by_id: HashMap<Uuid, _> = credential_rows
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    let provisioned: HashSet<Uuid> = mappings
        .into_iter()
        .filter(|row| row.provisioned_at.is_some())
        .map(|row| row.user_id)
        .collect();
    let mut index = JobIndex::from_rows(&existing);

    let mut by_user: HashMap<Uuid, Vec<&Assignment>> = HashMap::new();
    for assignment in &enrollment_rows {
        by_user
            .entry(assignment.user_id)
            .or_default()
            .push(assignment);
    }
    let mut ordered_users: Vec<Uuid> = by_user.keys().copied().collect();
    ordered_users.sort();

    let mut report = PlanReport {
        device_id,
        created: Vec::new(),
        already_present: 0,
        skipped: Vec::new(),
    };

    for user_id in ordered_users {
        let rows = by_user.get(&user_id).map(Vec::as_slice).unwrap_or(&[]);
        let mut pin_enrollments: Vec<&Assignment> = Vec::new();
        let mut eligible = false;
        for row in rows {
            match classify(row, &users_by_id, &credentials_by_id) {
                AssignmentKind::Skip(code) => report.skipped.push(SkippedAssignment {
                    enrollment_id: row.enrollment_id,
                    code: code.to_string(),
                }),
                AssignmentKind::Presence => {
                    eligible = true;
                    report.skipped.push(SkippedAssignment {
                        enrollment_id: row.enrollment_id,
                        code: SKIP_CREDENTIAL_UNSUPPORTED.to_string(),
                    });
                }
                AssignmentKind::Pin => {
                    eligible = true;
                    pin_enrollments.push(row);
                }
            }
        }
        if !eligible {
            continue;
        }

        let user_on_device = provisioned.contains(&user_id);
        if !user_on_device {
            consider_job(
                jobs,
                &mut index,
                &mut report,
                device_id,
                user_id,
                None,
                SET_USER,
                now,
            )
            .await?;
        }
        let ready = user_on_device || index.has_succeeded(user_id, SET_USER);
        if !ready {
            continue;
        }
        pin_enrollments.sort_by_key(|row| row.created_at);
        if let Some(pin) = pin_enrollments.first() {
            consider_job(
                jobs,
                &mut index,
                &mut report,
                device_id,
                user_id,
                Some(pin.enrollment_id),
                SET_PIN,
                now,
            )
            .await?;
        }
    }

    let mut assigned_users: Vec<Uuid> = assigned_user_ids
        .into_iter()
        .filter(|user_id| {
            users_by_id
                .get(user_id)
                .is_some_and(|user| user.status == UserStatus::Active.as_str())
        })
        .collect();
    assigned_users.sort();
    for user_id in assigned_users {
        if provisioned.contains(&user_id) {
            continue;
        }
        consider_job(
            jobs,
            &mut index,
            &mut report,
            device_id,
            user_id,
            None,
            SET_USER,
            now,
        )
        .await?;
    }

    tracing::info!(
        device_id = %device_id,
        created = report.created.len(),
        already_present = report.already_present,
        skipped = report.skipped.len(),
        "planned sync jobs"
    );
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn consider_job(
    jobs: &SyncJobRepository,
    index: &mut JobIndex,
    report: &mut PlanReport,
    device_id: Uuid,
    user_id: Uuid,
    enrollment_id: Option<Uuid>,
    operation: &str,
    now: DateTime<Utc>,
) -> Result<(), PlanError> {
    if index.has_any(user_id, operation) {
        report.already_present += 1;
        return Ok(());
    }
    let created = jobs
        .insert(
            &NewSyncJob {
                id: Uuid::new_v4(),
                device_id,
                user_id,
                enrollment_id,
                operation: operation.to_string(),
                next_attempt_at: None,
            },
            now,
        )
        .await;
    match created {
        Ok(row) => {
            index.note(user_id, operation, &row.status);
            report.created.push(PlannedJob {
                id: row.id,
                user_id: row.user_id,
                enrollment_id: row.enrollment_id,
                operation: row.operation,
            });
            Ok(())
        }
        Err(SyncJobError::Conflict) => {
            index.note(user_id, operation, "pending");
            report.already_present += 1;
            Ok(())
        }
        Err(SyncJobError::DeletionStarted) => {
            tracing::info!(
                user_id = %user_id,
                operation,
                "sync job skipped because the user is being deleted"
            );
            if let Some(enrollment_id) = enrollment_id {
                report.skipped.push(SkippedAssignment {
                    enrollment_id,
                    code: SKIP_USER_DELETION.to_string(),
                });
            }
            Ok(())
        }
        Err(SyncJobError::Rejected | SyncJobError::Database(_)) => Err(PlanError::Unavailable),
    }
}

fn classify(
    assignment: &Assignment,
    users: &HashMap<Uuid, crate::database::models::UserRecord>,
    credentials: &HashMap<Uuid, crate::database::models::CredentialRecord>,
) -> AssignmentKind {
    if !is_desired_status(&assignment.status) {
        return AssignmentKind::Skip(SKIP_ENROLLMENT_NOT_DESIRED);
    }
    let Some(user) = users.get(&assignment.user_id) else {
        return AssignmentKind::Skip(SKIP_USER_MISSING);
    };
    if user.status != UserStatus::Active.as_str() {
        return AssignmentKind::Skip(SKIP_USER_INACTIVE);
    }
    let Some(credential) = credentials.get(&assignment.credential_id) else {
        return AssignmentKind::Skip(SKIP_CREDENTIAL_MISSING);
    };
    if credential.user_id != assignment.user_id {
        return AssignmentKind::Skip(SKIP_CREDENTIAL_OWNERSHIP);
    }
    if credential.status != CredentialStatus::Active.as_str() {
        return AssignmentKind::Skip(SKIP_CREDENTIAL_INACTIVE);
    }
    if credential.credential_type == CredentialType::Pin.as_str() {
        AssignmentKind::Pin
    } else {
        AssignmentKind::Presence
    }
}

fn is_desired_status(status: &str) -> bool {
    status == EnrollmentStatus::Pending.as_str() || status == EnrollmentStatus::Active.as_str()
}

async fn load_assignments(
    enrollments: &EnrollmentRepository,
    device_id: Uuid,
) -> Result<Vec<Assignment>, PlanError> {
    let mut rows = Vec::new();
    for status in [
        EnrollmentStatus::Pending.as_str(),
        EnrollmentStatus::Active.as_str(),
    ] {
        let mut offset = 0_i64;
        loop {
            let page = enrollments
                .list(&EnrollmentListQuery {
                    device_id: Some(device_id),
                    status: Some(status.to_string()),
                    limit: Some(ENROLLMENT_LIST_MAX_LIMIT),
                    offset: Some(offset),
                    ..EnrollmentListQuery::default()
                })
                .await
                .map_err(unavailable)?;
            let count = page.len() as i64;
            for record in page {
                rows.push(Assignment {
                    enrollment_id: record.id,
                    user_id: record.user_id,
                    credential_id: record.credential_id,
                    status: record.status,
                    created_at: record.created_at,
                });
            }
            if count < ENROLLMENT_LIST_MAX_LIMIT {
                break;
            }
            offset += count;
        }
    }
    Ok(rows)
}

async fn load_assigned_users(
    assignments: &UserDeviceRepository,
    device_id: Uuid,
) -> Result<Vec<Uuid>, PlanError> {
    let mut user_ids = Vec::new();
    let mut offset = 0_i64;
    loop {
        let page = assignments
            .list_assigned_user_ids(device_id, USER_DEVICE_LIST_LIMIT, offset)
            .await
            .map_err(unavailable)?;
        let count = page.len() as i64;
        user_ids.extend(page);
        if count < USER_DEVICE_LIST_LIMIT {
            break;
        }
        offset += count;
    }
    Ok(user_ids)
}

fn unavailable(_error: DatabaseError) -> PlanError {
    PlanError::Unavailable
}

fn job_error(_error: SyncJobError) -> PlanError {
    PlanError::Unavailable
}
