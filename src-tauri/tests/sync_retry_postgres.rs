//! Explicit retry of a failed sync job. Ignored unless PostgreSQL is available.
//!
//! Retry does not call Matrix. Planning still leaves a failed row alone.

use chrono::Utc;
use uuid::Uuid;
use vsmart_sync_lib::database::models::SyncJobRecord;
use vsmart_sync_lib::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository, NewSyncJob,
    SyncJobRepository, UserDeviceRepository, UserRepository, DELETE_USER, SET_PIN, SET_USER,
    STATUS_FAILED, STATUS_PENDING, STATUS_RETRY, STATUS_SUCCEEDED,
};
use vsmart_sync_lib::database::{run_isolated_test, IsolatedDatabase};
use vsmart_sync_lib::domains::credentials::create_credential;
use vsmart_sync_lib::domains::device_users::{ensure_mapping, mark_provisioned};
use vsmart_sync_lib::domains::devices::{create_device, deactivate_device};
use vsmart_sync_lib::domains::enrollments::{cancel_enrollment, create_enrollment};
use vsmart_sync_lib::domains::synchronization::{plan_device, retry_sync_job, SyncRetryError};
use vsmart_sync_lib::domains::user_devices::assign_user_device;
use vsmart_sync_lib::domains::users::{create_user, deactivate_user};
use vsmart_sync_lib::SecretVault;

const SAMPLE_PIN: &str = "91827364";
const SAMPLE_PASSWORD: &str = "door-secret-77";

struct Fixture {
    users: UserRepository,
    devices: DeviceRepository,
    assignments: UserDeviceRepository,
    device_users: DeviceUserRepository,
    credentials: CredentialRepository,
    enrollments: EnrollmentRepository,
    jobs: SyncJobRepository,
    vault: SecretVault,
    user_id: Uuid,
    device_id: Uuid,
}

async fn setup(db: &IsolatedDatabase, password: &str) -> Fixture {
    let pool = db.pool();
    let users = UserRepository::new(pool.clone());
    let devices = DeviceRepository::new(pool.clone());
    let assignments = UserDeviceRepository::new(pool.clone());
    let device_users = DeviceUserRepository::new(pool.clone());
    let credentials = CredentialRepository::new(pool.clone());
    let enrollments = EnrollmentRepository::new(pool.clone());
    let jobs = SyncJobRepository::new(pool);
    let vault = SecretVault::from_key([91u8; 32]).expect("vault");
    let user = create_user(&users, &format!("Retry {}", Uuid::new_v4()))
        .await
        .expect("user");
    let host = format!(
        "10.{}.{}.{}",
        (Uuid::new_v4().as_u128() % 200) + 20,
        Uuid::new_v4().as_u128() % 200,
        Uuid::new_v4().as_u128() % 200
    );
    let device = create_device(
        &devices,
        &vault,
        &format!("Door {}", Uuid::new_v4()),
        &host,
        Some(80),
        None,
        "admin",
        password,
    )
    .await
    .expect("device");
    db.track_user(user.id);
    db.track_device(device.id);
    Fixture {
        users,
        devices,
        assignments,
        device_users,
        credentials,
        enrollments,
        jobs,
        vault,
        user_id: user.id,
        device_id: device.id,
    }
}

async fn queue(
    fx: &Fixture,
    user_id: Uuid,
    operation: &str,
    enrollment_id: Option<Uuid>,
) -> SyncJobRecord {
    fx.jobs
        .insert(
            &NewSyncJob {
                id: Uuid::new_v4(),
                device_id: fx.device_id,
                user_id,
                enrollment_id,
                operation: operation.into(),
                next_attempt_at: None,
            },
            Utc::now(),
        )
        .await
        .expect("insert")
}

async fn fail_job(fx: &Fixture, job_id: Uuid) -> SyncJobRecord {
    let now = Utc::now();
    let claimed = fx
        .jobs
        .claim_eligible(Some(fx.device_id), now, 1)
        .await
        .expect("claim");
    assert_eq!(claimed[0].id, job_id);
    fx.jobs
        .record_failure(
            claimed[0].id,
            claimed[0].claim_generation,
            now,
            "MATRIX_AUTH_FAILED",
        )
        .await
        .expect("fail")
        .expect("row")
}

async fn retry(
    fx: &Fixture,
    job_id: Uuid,
) -> Result<vsmart_sync_lib::domains::synchronization::RetriedSyncJob, SyncRetryError> {
    retry_sync_job(
        &fx.jobs,
        &fx.users,
        &fx.devices,
        &fx.assignments,
        &fx.device_users,
        &fx.enrollments,
        &fx.credentials,
        &fx.vault,
        job_id,
        Utc::now(),
    )
    .await
}

async fn assign(fx: &Fixture, user_id: Uuid) {
    assign_user_device(
        &fx.users,
        &fx.devices,
        &fx.assignments,
        user_id,
        fx.device_id,
    )
    .await
    .expect("assign");
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn failed_set_user_is_requeued_on_the_same_row() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        assign(&fx, fx.user_id).await;
        let created = queue(&fx, fx.user_id, SET_USER, None).await;
        let failed = fail_job(&fx, created.id).await;
        let stale_generation = failed.claim_generation;

        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            Utc::now(),
        )
        .await
        .expect("plan leaves the failure");
        assert!(report.created.is_empty());

        let retried = retry(&fx, created.id).await.expect("retry");
        assert_eq!(retried.id, created.id);
        assert_eq!(retried.status, STATUS_PENDING);
        assert_eq!(retried.attempt_count, 0);
        assert_eq!(retried.claim_generation, stale_generation + 1);

        let again = retry(&fx, created.id).await.expect_err("second");
        assert_eq!(again, SyncRetryError::NotFailed);
        let rows = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, created.id);
        assert_eq!(rows[0].status, STATUS_PENDING);
        assert!(rows[0].last_error_code.is_none());
        assert!(rows[0].finished_at.is_none());
        assert!(rows[0].claimed_at.is_none());

        let planned = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            Utc::now(),
        )
        .await
        .expect("plan after retry");
        assert!(planned.created.is_empty());
        let still = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("still");
        assert_eq!(still.len(), 1);
        assert_eq!(still[0].id, created.id);

        let stale_success = fx
            .jobs
            .record_success(created.id, stale_generation, Utc::now())
            .await
            .expect("stale success");
        assert!(stale_success.is_none());
        let stale_failure = fx
            .jobs
            .record_failure(created.id, stale_generation, Utc::now(), "MATRIX_TIMEOUT")
            .await
            .expect("stale failure");
        assert!(stale_failure.is_none());
        let current = fx
            .jobs
            .find_by_id(created.id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(current.status, STATUS_PENDING);
        assert_eq!(current.claim_generation, stale_generation + 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn failed_set_pin_retries_only_after_provisioning_and_a_live_enrollment() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        let vault = SecretVault::from_key([91u8; 32]).expect("vault");
        let credential = create_credential(
            &fx.credentials,
            &fx.users,
            &vault,
            fx.user_id,
            "pin",
            "1234",
        )
        .await
        .expect("pin");
        let enrollment = create_enrollment(
            &fx.enrollments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            fx.user_id,
            credential.id,
            fx.device_id,
        )
        .await
        .expect("enrollment");
        let created = queue(&fx, fx.user_id, SET_PIN, Some(enrollment.id)).await;
        let failed = fail_job(&fx, created.id).await;

        let blocked = retry(&fx, created.id).await.expect_err("not provisioned");
        assert_eq!(blocked, SyncRetryError::NotProvisioned);
        let still_failed = fx
            .jobs
            .find_by_id(created.id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(still_failed.status, STATUS_FAILED);
        assert_eq!(still_failed.claim_generation, failed.claim_generation);

        let mapping = ensure_mapping(
            &fx.device_users,
            &fx.users,
            &fx.devices,
            fx.user_id,
            fx.device_id,
        )
        .await
        .expect("mapping");
        mark_provisioned(&fx.device_users, mapping.id)
            .await
            .expect("provisioned");
        let retried = retry(&fx, created.id).await.expect("retry");
        assert_eq!(retried.id, created.id);
        assert_eq!(retried.operation, SET_PIN);
        assert_eq!(retried.status, STATUS_PENDING);
        assert_eq!(retried.claim_generation, failed.claim_generation + 1);
        let rows = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn non_failed_and_unsupported_jobs_are_rejected() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        assign(&fx, fx.user_id).await;
        let pending = queue(&fx, fx.user_id, SET_USER, None).await;
        assert_eq!(
            retry(&fx, pending.id).await.expect_err("pending"),
            SyncRetryError::NotFailed
        );
        assert_eq!(
            fx.jobs
                .find_by_id(pending.id)
                .await
                .expect("job")
                .expect("row")
                .status,
            STATUS_PENDING
        );

        let now = Utc::now();
        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        assert_eq!(
            retry(&fx, claimed[0].id).await.expect_err("claimed"),
            SyncRetryError::NotFailed
        );
        fx.jobs
            .record_retry(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                now + chrono::Duration::hours(1),
                "MATRIX_TIMEOUT",
            )
            .await
            .expect("retry status")
            .expect("row");
        assert_eq!(
            retry(&fx, claimed[0].id).await.expect_err("retrying"),
            SyncRetryError::NotFailed
        );
        let retrying = fx
            .jobs
            .find_by_id(claimed[0].id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(retrying.status, STATUS_RETRY);

        let other = create_user(&fx.users, &format!("Done {}", Uuid::new_v4()))
            .await
            .expect("user");
        db.track_user(other.id);
        let succeeded = queue(&fx, other.id, SET_USER, None).await;
        let taken = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim success");
        assert_eq!(taken[0].id, succeeded.id);
        fx.jobs
            .record_success(taken[0].id, taken[0].claim_generation, now)
            .await
            .expect("success")
            .expect("row");
        assert_eq!(
            retry(&fx, succeeded.id).await.expect_err("succeeded"),
            SyncRetryError::NotFailed
        );
        assert_eq!(
            fx.jobs
                .find_by_id(succeeded.id)
                .await
                .expect("job")
                .expect("row")
                .status,
            STATUS_SUCCEEDED
        );

        let removal = queue(&fx, fx.user_id, DELETE_USER, None).await;
        let failed = fail_job(&fx, removal.id).await;
        assert_eq!(
            retry(&fx, removal.id).await.expect_err("delete"),
            SyncRetryError::Unsupported
        );
        let kept = fx
            .jobs
            .find_by_id(removal.id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(kept.status, STATUS_FAILED);
        assert_eq!(kept.claim_generation, failed.claim_generation);
        assert_eq!(kept.operation, DELETE_USER);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn ineligible_targets_stay_failed() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        let unassigned = queue(&fx, fx.user_id, SET_USER, None).await;
        let failed = fail_job(&fx, unassigned.id).await;
        assert_eq!(
            retry(&fx, unassigned.id).await.expect_err("unassigned"),
            SyncRetryError::NotEligible
        );

        assign(&fx, fx.user_id).await;
        deactivate_user(&fx.users, fx.user_id)
            .await
            .expect("deactivate user");
        assert_eq!(
            retry(&fx, unassigned.id).await.expect_err("inactive user"),
            SyncRetryError::UserInactive
        );
        let user = create_user(&fx.users, &format!("Active {}", Uuid::new_v4()))
            .await
            .expect("user");
        db.track_user(user.id);
        assign(&fx, user.id).await;
        let active_job = queue(&fx, user.id, SET_USER, None).await;
        fail_job(&fx, active_job.id).await;
        deactivate_device(&fx.devices, fx.device_id)
            .await
            .expect("deactivate device");
        assert_eq!(
            retry(&fx, active_job.id)
                .await
                .expect_err("inactive device"),
            SyncRetryError::DeviceInactive
        );
        let kept = fx
            .jobs
            .find_by_id(unassigned.id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(kept.status, STATUS_FAILED);
        assert_eq!(kept.claim_generation, failed.claim_generation);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn cancelled_pin_enrollment_is_rejected_without_exposing_the_secret() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, SAMPLE_PASSWORD).await;
        let vault = SecretVault::from_key([91u8; 32]).expect("vault");
        let credential = create_credential(
            &fx.credentials,
            &fx.users,
            &vault,
            fx.user_id,
            "pin",
            SAMPLE_PIN,
        )
        .await
        .expect("pin");
        let enrollment = create_enrollment(
            &fx.enrollments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            fx.user_id,
            credential.id,
            fx.device_id,
        )
        .await
        .expect("enrollment");
        let created = queue(&fx, fx.user_id, SET_PIN, Some(enrollment.id)).await;
        fail_job(&fx, created.id).await;
        let mapping = ensure_mapping(
            &fx.device_users,
            &fx.users,
            &fx.devices,
            fx.user_id,
            fx.device_id,
        )
        .await
        .expect("mapping");
        mark_provisioned(&fx.device_users, mapping.id)
            .await
            .expect("provisioned");
        cancel_enrollment(&fx.enrollments, enrollment.id)
            .await
            .expect("cancel");

        let error = retry(&fx, created.id).await.expect_err("cancelled");
        assert_eq!(error, SyncRetryError::EnrollmentNotDesired);
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains(SAMPLE_PIN));
        assert!(!rendered.contains(SAMPLE_PASSWORD));
        let kept = fx
            .jobs
            .find_by_id(created.id)
            .await
            .expect("job")
            .expect("row");
        assert_eq!(kept.status, STATUS_FAILED);
        assert!(!format!("{kept:?}").contains(SAMPLE_PIN));
        assert!(!format!("{kept:?}").contains(SAMPLE_PASSWORD));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn concurrent_retries_keep_one_row() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        assign(&fx, fx.user_id).await;
        let created = queue(&fx, fx.user_id, SET_USER, None).await;
        fail_job(&fx, created.id).await;
        let left = retry(&fx, created.id);
        let right = retry(&fx, created.id);
        let (left, right) = tokio::join!(left, right);
        let wins = [left.is_ok(), right.is_ok()]
            .into_iter()
            .filter(|won| *won)
            .count();
        assert_eq!(wins, 1);
        let rows = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, created.id);
        assert_eq!(rows[0].status, STATUS_PENDING);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn requeue_does_not_replace_another_active_job() {
    run_isolated_test(|db| async move {
        let fx = setup(&db, "secret").await;
        assign(&fx, fx.user_id).await;
        let failed_job = queue(&fx, fx.user_id, SET_USER, None).await;
        fail_job(&fx, failed_job.id).await;
        let active = queue(&fx, fx.user_id, SET_USER, None).await;
        let error = retry(&fx, failed_job.id).await.expect_err("conflict");
        assert_eq!(error, SyncRetryError::Conflict);
        let failed = fx
            .jobs
            .find_by_id(failed_job.id)
            .await
            .expect("failed")
            .expect("row");
        let pending = fx
            .jobs
            .find_by_id(active.id)
            .await
            .expect("active")
            .expect("row");
        assert_eq!(failed.status, STATUS_FAILED);
        assert_eq!(pending.status, STATUS_PENDING);
    })
    .await;
}
